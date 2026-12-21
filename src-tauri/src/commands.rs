use crate::agent_loop;
use crate::files::{self, FileDoc, Recents};
use crate::library::{self, DirEntry};
use crate::logs::{self, LogEntry};
use crate::settings::UserSettings;
use crate::snapshots::{self, Snapshot};
use crate::state::AppState;
use cycletron_analysis as strudel;
use cycletron_midi as midi;
use midi_to_strudel::{InstrumentMode, SectionNamingStrategy, drums::DrumBank};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{Emitter, Manager, State};

/// Synchronize `editor_code` from the frontend into `Session` prior to an AI
/// turn: record the user's pre-turn text (including `""`) on the undo history,
/// clear `current_pattern` when the editor was emptied so no stale buffer is
/// injected into the system prompt, and invalidate `last_review` whenever the
/// buffer changed.
pub(crate) fn sync_editor_code_before_turn(state: &AppState, editor_code: Option<&str>) {
    let Some(code) = editor_code else {
        return;
    };
    let should_forget = {
        let mut session = state.session.lock();
        let prev = session.current_pattern.clone();
        session.record_baseline(code);
        if code.trim().is_empty() {
            session.current_pattern = None;
            true
        } else if prev.as_deref() != Some(code) {
            session.current_pattern = Some(code.to_string());
            true
        } else {
            false
        }
    };
    if should_forget {
        state.forget_review();
    }
}

/// Send a user message to the AI composer.
/// `editor_code` is the current content of the WASM REPL editor, passed
/// from the frontend so the AI always knows what's playing.
#[tauri::command]
pub async fn send_message(
    message: String,
    editor_code: Option<String>,
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<SendReply, String> {
    if state.agent_running.swap(true, Ordering::SeqCst) {
        return Err("the AI is still answering the previous message".to_string());
    }
    let _running = RunGuard(&state.agent_running);
    state.reset_agent_cancel();

    sync_editor_code_before_turn(&state, editor_code.as_deref());
    state.session.lock().add_user_message(message.clone());

    // Refresh subscription OAuth before building the client so the bearer is not
    // stale. `crate::oauth` owns which providers this applies to.
    {
        let active = state.user_settings.lock().llm.active.clone();
        if crate::oauth::refresh_if_stale(&active).await {
            state.rebuild_agent_client();
        }
    }

    let Some(client) = state.agent_client.lock().clone() else {
        let msg = if state.user_settings.lock().ai_consent {
            "AI is on, but the provider has no API key or server address. Add one in Preferences → AI (or sign in with SuperGrok)."
        } else {
            "AI is off. Turn it on with “Enable AI” in the AI panel, then pick a provider in Preferences → AI (or sign in with SuperGrok / add an API key)."
        };
        let mut session = state.session.lock();
        session.add_assistant_message(msg.to_string());
        return Ok(SendReply {
            text: msg.to_string(),
            notice: None,
        });
    };

    let messages = {
        let session = state.session.lock();
        session.messages.clone()
    };

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

    let handle = app_handle.clone();
    let forwarder = tokio::spawn(async move {
        let mut streamed_text = String::new();
        while let Some(event) = event_rx.recv().await {
            if let cycletron_agent::types::AgentEvent::TextDelta { text } = &event {
                streamed_text.push_str(text);
            }
            let _ = handle.emit("agent-event", &event);
        }
        streamed_text
    });

    let mut turn = agent_loop::run_agent_loop(client.as_ref(), &messages, &state, event_tx).await;
    if let Ok(streamed_text) = forwarder.await
        && matches!(turn.end, agent_loop::TurnEnd::Cancelled)
        && streamed_text.len() > turn.text.len()
    {
        turn.text = streamed_text;
    }

    let notice = turn.end.notice();
    {
        let mut session = state.session.lock();
        // Whatever landed is the assistant's turn, even when the provider
        // failed partway: a tool that rewrote the editor must stay on record.
        if !turn.text.is_empty() || !turn.tools.is_empty() {
            session.add_assistant_message_with_tools(turn.text.clone(), turn.tools);
        }
        if let Some(notice) = &notice {
            session.add_system_message(notice.clone());
        }
    }
    Ok(SendReply {
        text: turn.text,
        notice,
    })
}

/// Stop an in-flight AI turn. Returns `true` if a turn was running.
#[tauri::command]
pub fn cancel_message(state: State<'_, AppState>) -> bool {
    state.cancel_agent()
}

/// What `send_message` hands back: the assistant text, and a line to show
/// under it when the turn did not finish cleanly.
#[derive(Debug, serde::Serialize)]
pub struct SendReply {
    pub text: String,
    pub notice: Option<String>,
}

/// Clears `agent_running` on every way out of `send_message`, panics included.
struct RunGuard<'a>(&'a AtomicBool);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Inspect a pattern: evaluate it and return a structured digest of what it
/// actually emits (events per cycle, sounds, pitch range, loop length, silent
/// cycles). Lets the editor "see" a pattern, mirroring the agent's tool.
#[tauri::command]
pub fn inspect_pattern(
    code: String,
    cycles: Option<usize>,
) -> Result<strudel::PatternDigest, String> {
    strudel::Evaluated::new(&code, cycles.unwrap_or(8)).map(strudel::Evaluated::into_digest)
}

/// Analyze a pattern's arrangement: detect the loop period and segment it into
/// sections by active instrumentation, with the song form and wall-clock
/// lengths. Scans up to `max_cycles` (default 32).
#[tauri::command]
pub fn analyze_arrangement(
    code: String,
    max_cycles: Option<usize>,
) -> Result<strudel::ArrangementAnalysis, String> {
    strudel::Evaluated::new(&code, max_cycles.unwrap_or(32)).map(|ev| strudel::analyze(&ev))
}

/// Detect one-playthrough length for offline export (WAV/MIDI).
///
/// Unlike `analyze_arrangement` (short loop window for the agent), this scans
/// far enough to resolve full MIDI dumps and `pickRestart` forms. Returns
/// `None` fields when no clean length is found.
#[tauri::command]
pub fn detect_pattern_length(
    code: String,
    max_cycles: Option<usize>,
) -> Result<Option<strudel::PatternLength>, String> {
    strudel::detect_pattern_length(&code, max_cycles.unwrap_or(1024))
}

/// Reload the corpus index and genre recipes from disk. Recipes are otherwise
/// read once at startup, so a running app never picks up recipes edited on disk
/// until restart — this refreshes them in place. Returns the number of recipes now loaded, or why the corpus failed.
#[tauri::command]
pub fn reload_corpus(state: State<'_, AppState>) -> Result<usize, String> {
    state.load_knowledge().map_err(|e| format!("{e:#}"))
}

/// Clear the session — reset chat history and pattern state for a new composition.
#[tauri::command]
pub fn clear_session(state: State<'_, AppState>) -> Result<(), String> {
    // A reply in flight would land in the emptied history as its first turn.
    if state.agent_running.load(Ordering::SeqCst) {
        return Err("the AI is still answering — wait for it to finish".to_string());
    }
    // Only the AI's memory goes: the chat history and the review cache /
    // last-reviewed buffer. The open file, the editor code, the tempo and the
    // undo history are the user's, not the conversation's.
    state.session.lock().messages.clear();
    *state.agent_write.lock() = crate::state::AgentWriteState::default();
    Ok(())
}

// ---------------------------------------------------------------------------
// Native OS path dialogs & launch files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct DialogFilterSpec {
    pub name: String,
    pub extensions: Vec<String>,
}

fn has_song_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strudel") || e.eq_ignore_ascii_case("js"))
}

pub(crate) fn is_launchable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let is_show = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".show.toml"));
    if is_show || has_song_extension(path) {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mid") || e.eq_ignore_ascii_case("midi"))
}

fn check_song_read_allowed(state: &AppState, pb: &Path) -> Result<(), String> {
    if state.is_within_workspace(pb) {
        return Ok(());
    }
    if !has_song_extension(pb) {
        return Err(format!(
            "{}: expected a .strudel or .js song file",
            pb.display()
        ));
    }
    if !state.is_song_read_authorized(pb) {
        return Err(format!(
            "{} is outside the library — open it with File → Open first",
            pb.display()
        ));
    }
    Ok(())
}

fn check_write_allowed(state: &AppState, pb: &Path) -> Result<(), String> {
    if state.is_within_workspace(pb) || state.is_write_authorized(pb) {
        Ok(())
    } else {
        Err(format!(
            "{} is outside the library — choose a destination in the Save dialog first",
            pb.display()
        ))
    }
}

#[tauri::command]
pub async fn pick_open_path(
    directory: Option<bool>,
    title: Option<String>,
    default_path: Option<String>,
    filters: Option<Vec<DialogFilterSpec>>,
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt as _;

    let want_dir = directory.unwrap_or(false);
    let mut builder = app_handle.dialog().file();
    if let Some(window) = app_handle.get_webview_window("main") {
        builder = builder.set_parent(&window);
    }
    let dialog_title = title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Cycletron");
    builder = builder.set_title(dialog_title);

    if let Some(def) = default_path.as_deref().filter(|s| !s.is_empty()) {
        let def_pb = PathBuf::from(def);
        if def_pb.is_dir() {
            builder = builder.set_directory(&def_pb);
        } else {
            if let Some(parent) = def_pb
                .parent()
                .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
            {
                builder = builder.set_directory(parent);
            }
            if !want_dir && let Some(name) = def_pb.file_name().and_then(|n| n.to_str()) {
                builder = builder.set_file_name(name);
            }
        }
    }

    if !want_dir && let Some(specs) = filters {
        for spec in specs {
            let exts: Vec<&str> = spec.extensions.iter().map(String::as_str).collect();
            if !exts.is_empty() {
                builder = builder.add_filter(&spec.name, &exts);
            }
        }
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    if want_dir {
        builder.pick_folder(move |picked| {
            let _ = tx.send(picked);
        });
    } else {
        builder.pick_file(move |picked| {
            let _ = tx.send(picked);
        });
    }

    let picked = rx.await.map_err(|e| e.to_string())?;
    let Some(file_path) = picked else {
        return Ok(None);
    };
    let pb = file_path.into_path().map_err(|e| e.to_string())?;
    if want_dir {
        state.authorize_dir(&pb);
    } else {
        state.authorize_read(&pb);
    }
    Ok(Some(pb.to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn pick_save_path(
    title: Option<String>,
    default_path: Option<String>,
    filters: Option<Vec<DialogFilterSpec>>,
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt as _;

    let mut builder = app_handle.dialog().file();
    if let Some(window) = app_handle.get_webview_window("main") {
        builder = builder.set_parent(&window);
    }
    let dialog_title = title
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Cycletron");
    builder = builder.set_title(dialog_title);

    if let Some(def) = default_path.as_deref().filter(|s| !s.is_empty()) {
        let def_pb = PathBuf::from(def);
        if def_pb.is_dir() {
            builder = builder.set_directory(&def_pb);
        } else {
            if let Some(parent) = def_pb
                .parent()
                .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
            {
                builder = builder.set_directory(parent);
            }
            if let Some(name) = def_pb.file_name().and_then(|n| n.to_str()) {
                builder = builder.set_file_name(name);
            }
        }
    }

    if let Some(specs) = filters {
        for spec in specs {
            let exts: Vec<&str> = spec.extensions.iter().map(String::as_str).collect();
            if !exts.is_empty() {
                builder = builder.add_filter(&spec.name, &exts);
            }
        }
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    builder.save_file(move |picked| {
        let _ = tx.send(picked);
    });

    let picked = rx.await.map_err(|e| e.to_string())?;
    let Some(file_path) = picked else {
        return Ok(None);
    };
    let pb = file_path.into_path().map_err(|e| e.to_string())?;
    state.authorize_write(&pb);
    Ok(Some(pb.to_string_lossy().into_owned()))
}

#[tauri::command]
pub fn take_launch_files(state: State<'_, AppState>) -> Vec<String> {
    state.take_pending_launch_files()
}

// ---------------------------------------------------------------------------
// File lifecycle
// ---------------------------------------------------------------------------

/// Open a file and load its contents into the session.
#[tauri::command]
pub fn open_file(
    path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<FileDoc, String> {
    let pb = PathBuf::from(&path);
    check_song_read_allowed(&state, &pb)?;
    let doc = files::read_file(&pb).map_err(|e| format!("read {}: {e}", pb.display()))?;

    {
        let mut session = state.session.lock();
        session.load_code(doc.code.clone(), Some(pb.clone()));
        if let Some(fm) = &doc.frontmatter
            && let Some(bpm) = fm.bpm
        {
            session.tempo = bpm;
        }
    }
    // A different document: a review of the previous one must not be played.
    state.forget_review();
    push_recent(&state, pb.clone());
    rebuild_menu_after_recents_change(&app_handle);

    Ok(doc)
}

/// Read a song without opening it: a setlist loads the next song ahead of
/// playing it, while the session's file is still the one on screen.
#[tauri::command]
pub fn read_song(path: String, state: State<'_, AppState>) -> Result<FileDoc, String> {
    let pb = PathBuf::from(&path);
    check_song_read_allowed(&state, &pb)?;
    files::read_file(&pb).map_err(|e| format!("read {path}: {e}"))
}

/// Read a show file as is.
#[tauri::command]
pub fn read_text(path: String, state: State<'_, AppState>) -> Result<String, String> {
    show_file(&path)?;
    let pb = PathBuf::from(&path);
    if !state.is_within_workspace(&pb) && !state.is_read_authorized(&pb) {
        return Err(format!(
            "{} is outside the library — open it with File → Open first",
            pb.display()
        ));
    }
    let text = std::fs::read_to_string(&pb).map_err(|e| format!("read {path}: {e}"))?;
    *state.active_show_path.lock() = Some(pb);
    Ok(text)
}

/// A built visualizer pack found in the library, ready to load.
#[derive(serde::Serialize)]
pub struct VizPackSource {
    pub id: String,
    pub path: String,
    pub source: String,
}

/// The built visualizer packs in the library's enabled packs: every `viz`
/// folder with a `pack.json` and a `dist/index.js`. An unbuilt folder is
/// skipped with a log line, not an error.
#[tauri::command]
pub fn list_viz_packs(state: State<'_, AppState>) -> Result<Vec<VizPackSource>, String> {
    let root = crate::packs::packs_root(&state.library_root());
    let enabled = crate::packs::read_enabled(&root).enabled;
    let app_data = state.app_data_dir();
    let mut out = Vec::new();
    for (dir, m) in crate::packs::scan_installed(&root) {
        if !enabled.iter().any(|e| e == &m.id) {
            continue;
        }
        if !crate::packs::is_viz_trusted(app_data.as_deref(), &dir, &m) {
            tracing::warn!(
                "pack {}: visualizer code is not trusted, skipping (enable in Samples -> Packs first)",
                m.id
            );
            continue;
        }
        for v in crate::packs::viz_entries(&dir, &m) {
            if !v.built {
                tracing::warn!("{}: not built (no dist/index.js), skipped", v.dir);
                continue;
            }
            let built = std::path::Path::new(&v.dir).join("dist").join("index.js");
            match std::fs::read_to_string(&built) {
                Ok(source) => out.push(VizPackSource {
                    id: v.id,
                    path: v.dir,
                    source,
                }),
                Err(e) => tracing::warn!("{}: {e}", built.display()),
            }
        }
    }
    Ok(out)
}

/// Write a show file as is: no frontmatter, unlike a song.
#[tauri::command]
pub fn write_text(path: String, text: String, state: State<'_, AppState>) -> Result<(), String> {
    show_file(&path)?;
    let pb = PathBuf::from(&path);
    check_write_allowed(&state, &pb)?;
    files::write_text(&pb, &text).map_err(|e| format!("write {path}: {e}"))?;
    *state.active_show_path.lock() = Some(pb);
    Ok(())
}

/// The raw read and write commands serve show files only.
fn show_file(path: &str) -> Result<(), String> {
    if path.to_ascii_lowercase().ends_with(".show.toml") {
        Ok(())
    } else {
        Err(format!("{path}: not a show file (*.show.toml)"))
    }
}

/// The song form a `pickRestart` selector declares, in cycles — the same
/// sections a performance export times, so live playback agrees with it.
#[tauri::command]
pub fn song_form(code: String) -> Option<Vec<strudel::LabeledSection>> {
    strudel::pickrestart_sections(&code)
}

/// Save the current buffer to the session's existing file path. Errors if
/// there is no current file — the UI should fall back to `save_as` in that case.
#[tauri::command]
pub fn save_current(
    code: String,
    bpm: Option<f64>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let path = {
        // Written under the lock, so the change watcher never sees this save
        // on disk before it is recorded as saved.
        let mut session = state.session.lock();
        let path = session
            .file_path
            .clone()
            .ok_or_else(|| "no current file — use save_as".to_string())?;
        files::write_file(&path, &code, bpm)
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        session.mark_saved(path.clone(), code.clone());
        if let Some(b) = bpm {
            session.tempo = b;
        }
        path
    };

    if let Some(dir) = state.app_data_dir() {
        snapshots::record(&dir, &path, &code);
    }

    Ok(path.to_string_lossy().into_owned())
}

/// Save the current buffer to a new path.
#[tauri::command]
pub fn save_as(
    path: String,
    code: String,
    bpm: Option<f64>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let pb = PathBuf::from(&path);
    check_write_allowed(&state, &pb)?;
    {
        // Under the lock, as in `save_current`.
        let mut session = state.session.lock();
        files::write_file(&pb, &code, bpm).map_err(|e| format!("write {}: {e}", pb.display()))?;
        session.mark_saved(pb.clone(), code.clone());
        if let Some(b) = bpm {
            session.tempo = b;
        }
    }
    state.authorize_write(&pb);

    if let Some(dir) = state.app_data_dir() {
        snapshots::record(&dir, &pb, &code);
    }
    push_recent(&state, pb.clone());
    rebuild_menu_after_recents_change(&app_handle);

    Ok(pb.to_string_lossy().into_owned())
}

/// Clear the current file reference and editor buffer.
#[tauri::command]
pub fn new_file(state: State<'_, AppState>) -> Result<(), String> {
    state.session.lock().new_file();
    state.forget_review();
    Ok(())
}

/// The session's file: the backend owns this, the frontend mirrors it. Sent
/// back from `get_current_file` and pushed as `current-file-changed` whenever
/// the backend moves it on its own (a delete or rename in the library).
#[derive(Debug, Clone, serde::Serialize)]
pub struct CurrentFile {
    pub path: Option<String>,
    pub name: Option<String>,
    /// The code as last saved or loaded; None for a buffer with no file. The
    /// frontend compares the editor against it to know if it is dirty.
    pub saved_code: Option<String>,
}

fn current_file(session: &cycletron_core::session::Session) -> CurrentFile {
    let path = session.file_path.clone();
    CurrentFile {
        name: path
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())),
        path: path.map(|p| p.to_string_lossy().into_owned()),
        saved_code: session.last_saved_snapshot.clone(),
    }
}

#[tauri::command]
pub fn get_current_file(state: State<'_, AppState>) -> CurrentFile {
    current_file(&state.session.lock())
}

#[tauri::command]
pub fn get_recents(state: State<'_, AppState>) -> Vec<String> {
    state
        .recents
        .lock()
        .entries
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

#[tauri::command]
pub fn clear_recents(state: State<'_, AppState>) -> Result<(), String> {
    let dir = state
        .app_data_dir()
        .ok_or_else(|| "app data dir not initialized".to_string())?;
    let mut r = state.recents.lock();
    *r = Recents::new();
    r.save(&dir).map_err(|e| e.to_string())
}

fn push_recent(state: &State<'_, AppState>, path: PathBuf) {
    state.authorize_read(&path);
    {
        let mut recents = state.recents.lock();
        recents.push(path);
        if let Some(dir) = state.app_data_dir()
            && let Err(e) = recents.save(&dir)
        {
            tracing::warn!("failed to persist recents: {e}");
        }
    }
}

/// Rebuild the native menu so the Open Recent submenu stays fresh.
/// Called from `open_file` / `save_as` after `push_recent` has updated state.
fn rebuild_menu_after_recents_change(app: &tauri::AppHandle) {
    if let Err(e) = crate::menu::rebuild_menu(app) {
        tracing::warn!("rebuild_menu after recents change: {e}");
    }
}

// ---------------------------------------------------------------------------
// MIDI import
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
pub struct MidiImport {
    pub code: String,
    pub bpm: f64,
    pub source_path: String,
    /// In-memory cleanup stats (source file is never rewritten).
    pub cleanup: midi::CleanupReport,
}

/// Frontend-supplied MIDI conversion options. All fields optional; missing
/// fields fall back to the backend defaults. String-typed enums (instrument
/// mode, drum bank) are validated server-side.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportMidiOptions {
    pub notes_per_bar: Option<usize>,
    pub auto_resolution: Option<bool>,
    pub bar_limit: Option<usize>,
    pub compact: Option<bool>,
    pub compose: Option<bool>,
    pub section_naming: Option<String>,
    pub detect_drum_names: Option<bool>,
    pub instrument_mode: Option<String>,
    pub drum_bank: Option<String>,
    pub included_channels: Option<Vec<u8>>,
    /// Master switch for pre-conversion cleanup. When `Some(false)`, all
    /// cleanup is disabled regardless of the per-knob fields below.
    pub cleanup: Option<bool>,
    /// Drop notes shorter than 1/N of a quarter. 0 = off. Typical 16/32/64.
    pub short_note_divisor: Option<u32>,
    pub remove_duplicates: Option<bool>,
    /// Join same-pitch re-triggers when one note is shorter than 1/N of a
    /// quarter. 0 = off.
    pub merge_fragment_divisor: Option<u32>,
    /// Snap onsets/releases to N steps per bar. 0 = off.
    pub snap_per_bar: Option<usize>,
    /// `"off" | "moderate" | "strong"`.
    pub velocity_mode: Option<String>,
}

fn build_import_options(input: Option<ImportMidiOptions>) -> Result<midi::ImportOptions, String> {
    let mut opts = midi::ImportOptions::default();
    let Some(input) = input else {
        return Ok(opts);
    };
    if let Some(n) = input.notes_per_bar {
        opts.notes_per_bar = n;
    }
    if let Some(b) = input.auto_resolution {
        opts.auto_resolution = b;
    }
    if let Some(n) = input.bar_limit {
        opts.bar_limit = n;
    }
    if let Some(b) = input.compact {
        opts.compact = b;
    }
    if let Some(b) = input.compose {
        opts.compose = b;
    }
    if let Some(s) = input.section_naming.as_deref() {
        opts.section_naming = match s.to_ascii_lowercase().as_str() {
            "heuristic" => SectionNamingStrategy::Heuristic,
            "generic" => SectionNamingStrategy::Generic,
            other => return Err(format!("unknown section_naming: {other}")),
        };
    }
    if let Some(b) = input.detect_drum_names {
        opts.detect_drum_names = b;
    }
    if let Some(s) = input.instrument_mode.as_deref() {
        opts.instrument_mode =
            InstrumentMode::parse(s).ok_or_else(|| format!("unknown instrument_mode: {s}"))?;
    }
    if let Some(s) = input.drum_bank.as_deref() {
        opts.drum_bank = DrumBank::parse(s).ok_or_else(|| format!("unknown drum_bank: {s}"))?;
    }
    if let Some(chs) = input.included_channels {
        opts.included_channels = Some(chs);
    }

    // Cleanup knobs. Master `cleanup: false` forces everything off; otherwise
    // individual fields override the conservative defaults.
    if input.cleanup == Some(false) {
        opts.cleanup = midi::CleanupOptions::off();
    } else {
        if let Some(n) = input.short_note_divisor {
            opts.cleanup.short_note_divisor = n;
        }
        if let Some(b) = input.remove_duplicates {
            opts.cleanup.remove_duplicates = b;
        }
        if let Some(n) = input.merge_fragment_divisor {
            opts.cleanup.merge_fragment_divisor = n;
        }
        if let Some(n) = input.snap_per_bar {
            opts.cleanup.snap_per_bar = n;
        }
        if let Some(s) = input.velocity_mode.as_deref() {
            opts.cleanup.velocity_mode = midi::VelocityMode::parse(s)
                .ok_or_else(|| format!("unknown velocity_mode: {s}"))?;
        }
    }
    Ok(opts)
}

/// Convert a .mid file at `path` into strudel code. Does NOT touch the
/// session's current file — the UI treats the result as an unsaved buffer
/// derived from MIDI.
#[tauri::command]
pub fn import_midi(path: String, options: Option<ImportMidiOptions>) -> Result<MidiImport, String> {
    let pb = PathBuf::from(&path);
    let opts = build_import_options(options)?;
    let result = midi::convert_file(&pb, &opts).map_err(|e| format!("midi import: {e:#}"))?;
    Ok(MidiImport {
        code: result.code,
        bpm: result.bpm,
        source_path: pb.to_string_lossy().into_owned(),
        cleanup: result.cleanup,
    })
}

/// Inspect a .mid file without converting. Returns track-level metadata so
/// the MIDI Lab UI can render checkboxes + per-track stats.
#[tauri::command]
pub fn inspect_midi(path: String) -> Result<midi::MidiMetadata, String> {
    let pb = PathBuf::from(&path);
    midi::inspect_file(&pb).map_err(|e| format!("midi inspect: {e:#}"))
}

/// Convert a .mid file and write the resulting strudel into the user
/// library. `file_name` is optional — derived from `path` if absent.
/// Returns the absolute path of the written file so the caller can open it
/// via `fileManager.openPath`.
#[tauri::command]
pub fn save_midi_to_library(
    path: String,
    options: Option<ImportMidiOptions>,
    target_dir: Option<String>,
    file_name: Option<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let pb = PathBuf::from(&path);
    let opts = build_import_options(options)?;
    let result = midi::convert_file(&pb, &opts).map_err(|e| format!("midi import: {e:#}"))?;

    let dir = match target_dir.as_deref() {
        Some(d) if !d.is_empty() => {
            let candidate = PathBuf::from(d);
            if !state.is_within_workspace(&candidate) {
                return Err(format!("{} is outside the library", candidate.display()));
            }
            candidate
        }
        _ => state.library_root(),
    };
    library::ensure_root_exists(&dir).map_err(|e| e.to_string())?;

    let base = file_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::string::ToString::to_string)
        .unwrap_or_else(|| {
            pb.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "imported".to_string())
        });
    let with_ext = if base.ends_with(".strudel") || base.ends_with(".js") {
        base
    } else {
        format!("{base}.strudel")
    };
    let mut comps = std::path::Path::new(&with_ext).components();
    let is_single_name = matches!(comps.next(), Some(std::path::Component::Normal(_)))
        && comps.next().is_none()
        && !with_ext.contains('/')
        && !with_ext.contains('\\');
    if !is_single_name {
        return Err(format!("invalid file name: {with_ext:?}"));
    }

    let mut target = dir.join(&with_ext);
    if !library::within(&dir, &target) {
        return Err("target file is outside the library".into());
    }
    // Refuse silent overwrite — bump a numeric suffix instead.
    let mut suffix = 1u32;
    while target.exists() {
        let stem = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("imported")
            .trim_end_matches(|c: char| c.is_ascii_digit() || c == '-')
            .to_string();
        let ext = target
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("strudel");
        target = dir.join(format!("{stem}-{suffix}.{ext}"));
        suffix += 1;
    }
    if !library::within(&dir, &target) {
        return Err("target file is outside the library".into());
    }

    files::write_file(&target, &result.code, Some(result.bpm))
        .map_err(|e| format!("write {}: {e}", target.display()))?;

    let _ = app_handle.emit("library-changed", target.to_string_lossy().into_owned());
    Ok(target.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// Undo / redo (pattern history)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn session_undo(state: State<'_, AppState>) -> Option<String> {
    let code = state
        .session
        .lock()
        .undo()
        .map(std::string::ToString::to_string);
    // The document moved; a review of where it was does not carry over.
    if code.is_some() {
        state.forget_review();
    }
    code
}

#[tauri::command]
pub fn session_redo(state: State<'_, AppState>) -> Option<String> {
    let code = state
        .session
        .lock()
        .redo()
        .map(std::string::ToString::to_string);
    if code.is_some() {
        state.forget_review();
    }
    code
}

// ---------------------------------------------------------------------------
// User library (file explorer)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceFolder {
    pub path: String,
    pub name: String,
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WorkspaceRoots {
    pub library_root: String,
    pub folders: Vec<WorkspaceFolder>,
}

const ROOT_MUTATION_DENIED: &str =
    "cannot delete or rename a root folder — remove it from the list instead";
const FOLDER_AUTH_REQUIRED: &str =
    "Folder selection must be authorized via the file picker or drag-and-drop";

pub(crate) fn build_workspace_roots(state: &AppState) -> WorkspaceRoots {
    let library_root = state.library_root().to_string_lossy().into_owned();
    let folders = state
        .attached_folders()
        .into_iter()
        .map(|folder| {
            let name = folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| folder.to_string_lossy().into_owned());
            let available = folder.is_dir();
            WorkspaceFolder {
                path: folder.to_string_lossy().into_owned(),
                name,
                available,
            }
        })
        .collect();
    WorkspaceRoots {
        library_root,
        folders,
    }
}

/// Return the primary library root and all attached workspace folders.
#[tauri::command]
pub fn get_workspace_roots(state: State<'_, AppState>) -> Result<WorkspaceRoots, String> {
    Ok(build_workspace_roots(&state))
}

pub(crate) fn add_workspace_folder_inner(
    state: &AppState,
    path: &str,
) -> Result<(WorkspaceRoots, bool), String> {
    let pb = PathBuf::from(path);
    if pb.as_os_str().is_empty() {
        return Err("Choose a folder to add.".into());
    }
    if !library::within(&state.library_root(), &pb) && !state.is_read_authorized(&pb) {
        return Err(FOLDER_AUTH_REQUIRED.into());
    }
    if !pb.is_dir() {
        return Err(format!("{} is not an existing folder.", pb.display()));
    }
    let norm_pb = library::normalize_path(&pb)
        .ok_or_else(|| format!("Could not resolve folder {}.", pb.display()))?;

    let mut changed = false;
    {
        let mut lib = state.library.lock();
        let matches_root =
            lib.root == norm_pb || library::normalize_path(&lib.root).as_ref() == Some(&norm_pb);
        let already_attached = lib
            .folders
            .iter()
            .any(|f| f == &norm_pb || library::normalize_path(f).as_ref() == Some(&norm_pb));
        if !matches_root && !already_attached {
            lib.folders.push(norm_pb);
            lib.sanitize_folders();
            if let Some(dir) = state.app_data_dir() {
                lib.save(&dir)
                    .map_err(|e| format!("Could not save folder list: {e}"))?;
            }
            changed = true;
        }
    }
    Ok((build_workspace_roots(state), changed))
}

/// Attach an existing folder to the File Explorer workspace without creating
/// or writing any files inside it.
#[tauri::command]
pub fn add_workspace_folder(
    path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<WorkspaceRoots, String> {
    let (roots, changed) = add_workspace_folder_inner(&state, &path)?;
    if changed {
        let _ = app_handle.emit("library-changed", &path);
    }
    Ok(roots)
}

pub(crate) fn remove_workspace_folder_inner(
    state: &AppState,
    path: &str,
) -> Result<(WorkspaceRoots, bool), String> {
    let pb = PathBuf::from(path);
    let norm_pb = library::normalize_path(&pb);
    let mut changed = false;
    {
        let mut lib = state.library.lock();
        let before = lib.folders.len();
        lib.folders.retain(|entry| {
            !(entry == &pb || (norm_pb.is_some() && library::normalize_path(entry) == norm_pb))
        });
        if lib.folders.len() != before {
            if let Some(dir) = state.app_data_dir() {
                lib.save(&dir)
                    .map_err(|e| format!("Could not save folder list: {e}"))?;
            }
            changed = true;
        }
    }
    Ok((build_workspace_roots(state), changed))
}

/// Detach a folder from the workspace list while leaving all files on disk intact.
#[tauri::command]
pub fn remove_workspace_folder(
    path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<WorkspaceRoots, String> {
    let (roots, changed) = remove_workspace_folder_inner(&state, &path)?;
    if changed {
        let _ = app_handle.emit("library-changed", &path);
    }
    Ok(roots)
}

pub(crate) fn classify_dropped_path_inner(state: &AppState, path: &str) -> Result<String, String> {
    let pb = PathBuf::from(path);
    if !state.is_within_workspace(&pb) && !state.is_read_authorized(&pb) {
        return Err(FOLDER_AUTH_REQUIRED.into());
    }
    if !pb.is_dir() {
        return Ok("other".into());
    }
    if pb.join("pack.json").is_file() {
        return Ok("pack".into());
    }

    const MAX_SCAN_DEPTH: usize = 2;
    const MAX_SCAN_ENTRIES: usize = 200;
    const SKIP_DIRS: &[&str] = &["node_modules", "target", "dist"];

    let mut queue = std::collections::VecDeque::new();
    queue.push_back((pb, 0usize));
    let mut entries_read = 0usize;

    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if entries_read >= MAX_SCAN_ENTRIES {
                break;
            }
            entries_read += 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".strudel") || lower.ends_with(".show.toml") {
                    return Ok("workspace_folder".into());
                }
            } else if ft.is_dir() && depth + 1 < MAX_SCAN_DEPTH {
                if SKIP_DIRS.iter().any(|d| name.eq_ignore_ascii_case(d)) {
                    continue;
                }
                queue.push_back((entry.path(), depth + 1));
            }
        }
        if entries_read >= MAX_SCAN_ENTRIES {
            break;
        }
    }
    Ok("pack".into())
}

/// Classify a dropped path as `"pack"`, `"workspace_folder"`, or `"other"`.
#[tauri::command]
pub fn classify_dropped_path(path: String, state: State<'_, AppState>) -> Result<String, String> {
    classify_dropped_path_inner(&state, &path)
}

/// Return the current library root as a string.
#[tauri::command]
pub fn get_library_root(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state.library_root().to_string_lossy().into_owned())
}

pub(crate) fn set_library_root_inner(
    state: &AppState,
    path: &str,
    seed_demos: Option<bool>,
) -> Result<String, String> {
    let pb = PathBuf::from(path);
    if pb.as_os_str().is_empty() {
        return Err("Choose a folder for the library.".into());
    }
    let is_default = state.app_data_dir().is_some_and(|d| {
        let def = library::default_root(&d);
        pb == def
            || (library::normalize_path(&pb).is_some()
                && library::normalize_path(&pb) == library::normalize_path(&def))
    });
    if !state.is_within_workspace(&pb) && !state.is_read_authorized(&pb) && !is_default {
        return Err(FOLDER_AUTH_REQUIRED.into());
    }
    let seed = seed_demos.unwrap_or(false) || pb.join(".cycletron-demos").is_file() || is_default;
    library::prepare_root_with_options(&pb, seed)?;
    {
        let mut lib = state.library.lock();
        lib.root = pb.clone();
        lib.sanitize_folders();
        if let Some(dir) = state.app_data_dir()
            && let Err(e) = lib.save(&dir)
        {
            tracing::warn!("persist library settings: {e}");
        }
    }
    Ok(pb.to_string_lossy().into_owned())
}

/// Change the library root and persist the new setting.
/// Seeds `Demos/` only when requested, when resetting to the default app-data
/// library, or when the chosen folder already has `.cycletron-demos`.
#[tauri::command]
pub fn set_library_root(
    path: String,
    seed_demos: Option<bool>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let saved = set_library_root_inner(&state, &path, seed_demos)?;
    let _ = app_handle.emit("library-changed", &path);
    Ok(saved)
}

pub(crate) fn list_library_inner(
    state: &AppState,
    path: Option<&str>,
) -> Result<Vec<DirEntry>, String> {
    match path.filter(|p| !p.is_empty()) {
        None => {
            let root = state.library_root();
            library::ensure_root_exists(&root).map_err(|e| e.to_string())?;
            if !library::within(&root, &root) {
                return Err(format!("{} is outside the library", root.display()));
            }
            library::list_dir(&root).map_err(|e| format!("list {}: {e}", root.display()))
        }
        Some(p) => {
            let target = PathBuf::from(p);
            if !state.is_within_workspace(&target) {
                return Err(format!("{} is outside the library", target.display()));
            }
            library::list_dir(&target).map_err(|e| format!("list {}: {e}", target.display()))
        }
    }
}

/// List a directory inside the workspace. Defaults to the primary library root
/// when `path` is `None`.
#[tauri::command]
pub fn list_library(
    path: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<DirEntry>, String> {
    list_library_inner(&state, path.as_deref())
}

pub(crate) fn create_library_folder_inner(state: &AppState, path: &str) -> Result<(), String> {
    let target = guard_workspace_path(state, path)?;
    library::create_dir(&target).map_err(|e| format!("mkdir {}: {e}", target.display()))
}

#[tauri::command]
pub fn create_library_folder(
    path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    create_library_folder_inner(&state, &path)?;
    let _ = app_handle.emit("library-changed", &path);
    Ok(())
}

pub(crate) fn collect_workspace_songs(roots: &[PathBuf]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for s in crate::library_index::LibraryIndex::build(root).songs {
            let full = root.join(s.rel_path);
            let key = library::normalize_path(&full).unwrap_or_else(|| full.clone());
            if seen.insert(key) {
                out.push(full.to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// Every song across all available workspace roots, as absolute paths: what a
/// show's `source` can name.
#[tauri::command]
pub async fn list_library_songs(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let roots = state.workspace_roots();
    tauri::async_runtime::spawn_blocking(move || collect_workspace_songs(&roots))
        .await
        .map_err(|e| e.to_string())
}

pub(crate) fn create_library_file_inner(
    state: &AppState,
    path: &str,
    bpm: Option<f64>,
    text: Option<&str>,
) -> Result<(), String> {
    let target = guard_workspace_path(state, path)?;
    if target.exists() {
        return Err(format!("{} already exists", target.display()));
    }
    match text {
        Some(text) => files::write_text(&target, text),
        None => files::write_file(&target, "", bpm),
    }
    .map_err(|e| format!("write {}: {e}", target.display()))
}

/// Create a new file. With `text` (a show file), writes it as is; otherwise
/// an empty song with the standard frontmatter, so it round-trips through
/// `files::read_file`.
#[tauri::command]
pub fn create_library_file(
    path: String,
    bpm: Option<f64>,
    text: Option<String>,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    create_library_file_inner(&state, &path, bpm, text.as_deref())?;
    let _ = app_handle.emit("library-changed", &path);
    Ok(())
}

pub(crate) fn delete_library_path_inner(
    state: &AppState,
    path: &str,
) -> Result<Option<CurrentFile>, String> {
    if state.is_workspace_root(Path::new(path)) {
        return Err(ROOT_MUTATION_DENIED.to_string());
    }
    let target = guard_workspace_path(state, path)?;
    if state.is_workspace_root(&target) {
        return Err(ROOT_MUTATION_DENIED.to_string());
    }
    let norm_target = library::normalize_path(&target);
    library::delete_path(&target).map_err(|e| format!("delete {}: {e}", target.display()))?;
    {
        let mut active_show = state.active_show_path.lock();
        let show_hit = active_show.as_deref().is_some_and(|p| {
            p.starts_with(&target)
                || (norm_target.is_some()
                    && library::normalize_path(p)
                        .is_some_and(|np| np.starts_with(norm_target.as_deref().unwrap())))
        });
        if show_hit {
            *active_show = None;
        }
    }
    // The open file went with it (or with its folder): the buffer stays in
    // the editor as an unsaved document.
    let moved = {
        let mut session = state.session.lock();
        let hit = session.file_path.as_deref().is_some_and(|p| {
            p.starts_with(&target)
                || (norm_target.is_some()
                    && library::normalize_path(p)
                        .is_some_and(|np| np.starts_with(norm_target.as_deref().unwrap())))
        });
        if hit {
            session.file_path = None;
            session.last_saved_snapshot = None;
        }
        hit.then(|| current_file(&session))
    };
    Ok(moved)
}

#[tauri::command]
pub fn delete_library_path(
    path: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let moved = delete_library_path_inner(&state, &path)?;
    if let Some(file) = moved {
        let _ = app_handle.emit("current-file-changed", &file);
    }
    let _ = app_handle.emit("library-changed", &path);
    Ok(())
}

pub(crate) fn rename_library_path_inner(
    state: &AppState,
    from: &str,
    to: &str,
) -> Result<Option<CurrentFile>, String> {
    if state.is_workspace_root(Path::new(from)) || state.is_workspace_root(Path::new(to)) {
        return Err(ROOT_MUTATION_DENIED.to_string());
    }
    let src = guard_workspace_path(state, from)?;
    let dst = guard_workspace_path(state, to)?;
    if state.is_workspace_root(&src) || state.is_workspace_root(&dst) {
        return Err(ROOT_MUTATION_DENIED.to_string());
    }
    let norm_src = library::normalize_path(&src);
    library::rename_path(&src, &dst).map_err(|e| format!("rename: {e}"))?;
    {
        let mut active_show = state.active_show_path.lock();
        let next_show = active_show.as_deref().and_then(|p| {
            p.strip_prefix(&src)
                .ok()
                .map(|rest| dst.join(rest))
                .or_else(|| {
                    let ns = norm_src.as_deref()?;
                    let np = library::normalize_path(p)?;
                    np.strip_prefix(ns).ok().map(|rest| dst.join(rest))
                })
        });
        if let Some(next) = next_show {
            *active_show = Some(next);
        }
    }
    // The open file moved, by itself or inside a renamed folder.
    let moved = {
        let mut session = state.session.lock();
        let next = session.file_path.as_deref().and_then(|p| {
            p.strip_prefix(&src)
                .ok()
                .map(|rest| dst.join(rest))
                .or_else(|| {
                    let ns = norm_src.as_deref()?;
                    let np = library::normalize_path(p)?;
                    np.strip_prefix(ns).ok().map(|rest| dst.join(rest))
                })
        });
        next.map(|next| {
            session.file_path = Some(next);
            current_file(&session)
        })
    };
    Ok(moved)
}

#[tauri::command]
pub fn rename_library_path(
    from: String,
    to: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let moved = rename_library_path_inner(&state, &from, &to)?;
    if let Some(file) = moved {
        let _ = app_handle.emit("current-file-changed", &file);
    }
    let _ = app_handle.emit("library-changed", &to);
    Ok(())
}

/// Reveal `path` in the OS file manager (Finder / Explorer / xdg-open).
#[tauri::command]
pub fn reveal_in_os(path: String, state: State<'_, AppState>) -> Result<(), String> {
    let pb = PathBuf::from(&path);
    if !state.is_within_workspace(&pb) && !state.is_read_or_write_authorized(&pb) {
        return Err(format!("{} is outside the library", pb.display()));
    }
    library::reveal_in_os(&pb)
}

fn guard_workspace_path(state: &AppState, path: &str) -> Result<PathBuf, String> {
    let pb = PathBuf::from(path);
    if !state.is_within_workspace(&pb) {
        return Err(format!("{} is outside the library", pb.display()));
    }
    Ok(pb)
}

// ---------------------------------------------------------------------------
// User settings (Preferences modal)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_user_settings(state: State<'_, AppState>) -> UserSettings {
    state.user_settings.lock().clone()
}

/// Record that onboarding was seen. Sets just this flag, so the welcome flow
/// can't write back a stale copy of the rest of the settings.
#[tauri::command]
pub fn finish_first_run(state: State<'_, AppState>) -> Result<(), String> {
    let mut settings = state.user_settings.lock();
    settings.first_run_done = true;
    if let Some(dir) = state.app_data_dir() {
        settings.save(&dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Persist `settings` and rebuild dependent state (e.g. the AI client).
/// API keys are NOT part of `settings` — they go through `set_provider_key`
/// into the OS keychain.
#[tauri::command]
pub fn set_user_settings(
    settings: UserSettings,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    // A non-bundled sample set is only meaningful once it's on disk.
    if !crate::sample_sets::is_ready(&app_handle, &settings.samples.active) {
        return Err(format!(
            "Sample set '{}' is not downloaded — download it first (Samples manager).",
            settings.samples.active
        ));
    }

    // Persist to disk and swap in the new settings before rebuilding, so the
    // rebuild reads the just-selected provider profile.
    {
        let mut current = state.user_settings.lock();
        *current = settings;
        if let Some(dir) = state.app_data_dir() {
            current.save(&dir).map_err(|e| e.to_string())?;
        }
    }
    // The agent's sound catalog follows the active sample set.
    crate::sample_sets::refresh_bank_names(&app_handle);
    state.rebuild_agent_client();
    Ok(())
}

/// Store (or clear, when `key` is empty) a provider's API key, then rebuild
/// the client so the change takes effect immediately.
/// Debug: app-data file. Release: OS keychain.
/// `provider` is the provider id: `"anthropic"`, `"grok"`, `"openai"`, etc.
#[tauri::command]
pub fn set_provider_key(
    provider: String,
    key: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    crate::secrets::set_key(&provider, &key)?;
    state.rebuild_agent_client();
    Ok(())
}

/// Whether a usable key exists for `provider` (stored secret or env fallback).
/// The key value itself is never returned to the frontend.
#[tauri::command]
pub fn has_provider_key(provider: String) -> bool {
    crate::secrets::has_key(&provider)
}

#[derive(Debug, serde::Serialize)]
pub struct ProviderTestResult {
    pub latency_ms: u64,
    pub tools_supported: bool,
    pub message: String,
}

/// Probe `provider` + `profile` with a minimal streaming request and a single
/// probe tool so the user can verify credentials, network reachability, and
/// tool-calling support before starting an AI session. `unsaved_api_key` lets
/// Preferences test a newly typed key before clicking Save.
#[tauri::command]
pub async fn test_provider_connection(
    provider: String,
    profile: crate::settings::ProviderProfile,
    unsaved_api_key: Option<String>,
) -> Result<ProviderTestResult, String> {
    use cycletron_agent::types::{ApiMessage, ContentBlock, StopReason, ToolDefinition};

    let has_unsaved = unsaved_api_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    if !has_unsaved {
        let _ = crate::oauth::refresh_if_stale(&provider).await;
    }

    let mut probe_profile = profile.clone();
    probe_profile.max_tokens = profile.max_tokens.clamp(256, 1024);

    let client =
        AppState::build_provider_for(&provider, &probe_profile, unsaved_api_key.as_deref())?;

    let tools = [ToolDefinition {
        name: "ping_audio_engine".to_string(),
        description: "Verify connectivity and tool-calling support.".to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
    }];
    let messages = [ApiMessage {
        role: "user".to_string(),
        content: vec![ContentBlock::Text {
            text: "Call ping_audio_engine once with {}.".to_string(),
        }],
    }];

    let started = std::time::Instant::now();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let res = client
            .stream_message(
                "You are a connectivity diagnostic. Call ping_audio_engine immediately.",
                &messages,
                &tools,
                &tx,
            )
            .await;

        match res {
            Ok(resp) => {
                if let StopReason::Error(err) = resp.stop {
                    return Err(err);
                }
                let latency_ms = started.elapsed().as_millis() as u64;
                let tools_supported = resp
                    .content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
                let message = if tools_supported {
                    format!("Connected ({latency_ms} ms) — tool calling verified")
                } else {
                    format!(
                        "Connected ({latency_ms} ms) — chat replied, but model did not call tools (cannot drive audio)"
                    )
                };
                Ok(ProviderTestResult {
                    latency_ms,
                    tools_supported,
                    message,
                })
            }
            Err(first_err) if probe_profile.codec == "openai" => {
                // Local/custom OpenAI-compatible servers (e.g. Ollama models without
                // tool templates) reject `tools` with HTTP 400 while plain chat works.
                let fallback_msgs = [ApiMessage {
                    role: "user".to_string(),
                    content: vec![ContentBlock::Text {
                        text: "Reply with the single word OK.".to_string(),
                    }],
                }];
                let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
                if let Ok(resp) = client
                    .stream_message("Reply concisely.", &fallback_msgs, &[], &tx2)
                    .await
                    && !matches!(resp.stop, StopReason::Error(_))
                {
                    let latency_ms = started.elapsed().as_millis() as u64;
                    return Ok(ProviderTestResult {
                        latency_ms,
                        tools_supported: false,
                        message: format!(
                            "Connected ({latency_ms} ms) — chat works, but model rejects tool calling (cannot drive audio)"
                        ),
                    });
                }
                Err(first_err.to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|_| {
        "Connection timed out after 20 seconds. Check the server address and your network connection."
            .to_string()
    })?
}

// ---------------------------------------------------------------------------
// xAI SuperGrok / SuperHeavy OAuth
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn xai_oauth_status() -> crate::xai_oauth::OAuthStatus {
    crate::xai_oauth::status()
}

/// Copy a Grok Build / Grok CLI session from `~/.grok/auth.json` into Cycletron.
#[tauri::command]
pub fn xai_oauth_import_grok_build(
    state: State<'_, AppState>,
) -> Result<crate::xai_oauth::OAuthStatus, String> {
    let status = crate::xai_oauth::import_from_grok_build()?;
    state.rebuild_agent_client();
    Ok(status)
}

/// Begin device-code login. Opens the verification URL in the system browser.
#[tauri::command]
pub async fn xai_oauth_start_login(
    app: tauri::AppHandle,
) -> Result<crate::xai_oauth::DeviceStart, String> {
    let start = crate::xai_oauth::start_device_login().await?;
    let url = start
        .verification_uri_complete
        .clone()
        .unwrap_or_else(|| start.verification_uri.clone());
    // Best-effort browser open; UI also shows the code/URL.
    use tauri_plugin_opener::OpenerExt as _;
    let _ = app.opener().open_url(url, Option::<String>::None);
    Ok(start)
}

/// Select `provider_id` as the active LLM provider after subscription OAuth
/// sign-in, persist `settings.json`, and rebuild the agent client.
fn activate_oauth_provider(state: &AppState, provider_id: &str) {
    let mut us = state.user_settings.lock();
    if us.llm.active != provider_id {
        us.llm.active = provider_id.into();
        if let Some(dir) = state.app_data_dir() {
            let _ = us.save(&dir);
        }
    }
    drop(us);
    state.rebuild_agent_client();
}

/// Poll until the user approves the device code from [`xai_oauth_start_login`].
#[tauri::command]
pub async fn xai_oauth_poll_login(
    device_code: String,
    interval: u64,
    expires_in: u64,
    state: State<'_, AppState>,
) -> Result<crate::xai_oauth::OAuthStatus, String> {
    let status = crate::xai_oauth::poll_device_login(&device_code, interval, expires_in).await?;
    activate_oauth_provider(&state, "grok");
    Ok(status)
}

#[tauri::command]
pub fn xai_oauth_logout(state: State<'_, AppState>) -> Result<(), String> {
    crate::xai_oauth::logout()?;
    state.rebuild_agent_client();
    Ok(())
}

// ---------------------------------------------------------------------------
// ChatGPT / Codex OAuth (subscription)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn codex_oauth_status() -> crate::codex_oauth::CodexOAuthStatus {
    crate::codex_oauth::status()
}

/// Copy a Codex CLI session from `~/.codex/auth.json` into Cycletron.
#[tauri::command]
pub fn codex_oauth_import_cli(
    state: State<'_, AppState>,
) -> Result<crate::codex_oauth::CodexOAuthStatus, String> {
    let status = crate::codex_oauth::import_from_codex_cli()?;
    activate_oauth_provider(&state, "codex");
    Ok(status)
}

/// Browser PKCE login (same client as `codex login`). Binds localhost:1455.
#[tauri::command]
pub async fn codex_oauth_login(
    state: State<'_, AppState>,
) -> Result<crate::codex_oauth::CodexOAuthStatus, String> {
    let status = crate::codex_oauth::login_with_browser().await?;
    activate_oauth_provider(&state, "codex");
    Ok(status)
}

#[tauri::command]
pub fn codex_oauth_logout(state: State<'_, AppState>) -> Result<(), String> {
    crate::codex_oauth::logout()?;
    state.rebuild_agent_client();
    Ok(())
}

// ---------------------------------------------------------------------------
// App metadata (About modal)
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub identifier: String,
    pub tauri_version: String,
}

#[tauri::command]
pub fn get_app_info(app_handle: tauri::AppHandle) -> AppInfo {
    let package = app_handle.package_info();
    AppInfo {
        name: package.name.clone(),
        version: package.version.to_string(),
        identifier: app_handle.config().identifier.clone(),
        tauri_version: tauri::VERSION.to_string(),
    }
}

/// Record the running version as seen and return what What's New should
/// show, if anything. Called once at startup.
#[tauri::command]
pub fn take_whats_new(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<Option<crate::settings::WhatsNew>, String> {
    let current = app_handle.package_info().version.to_string();
    let mut settings = state.user_settings.lock();
    let whats_new = settings.take_whats_new(&current);
    if let Some(dir) = state.app_data_dir() {
        settings.save(&dir).map_err(|e| e.to_string())?;
    }
    Ok(whats_new)
}

/// List snapshots for a given file path (most recent first).
#[tauri::command]
pub fn list_snapshots(path: String, state: State<'_, AppState>) -> Result<Vec<Snapshot>, String> {
    let dir = state
        .app_data_dir()
        .ok_or_else(|| "app data dir not initialized".to_string())?;
    Ok(snapshots::list(&dir, std::path::Path::new(&path)))
}

/// Return the code of a specific snapshot (does NOT touch the editor).
#[tauri::command]
pub fn read_snapshot(
    path: String,
    snapshot_id: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let dir = state
        .app_data_dir()
        .ok_or_else(|| "app data dir not initialized".to_string())?;
    snapshots::read(&dir, std::path::Path::new(&path), &snapshot_id)
        .map_err(|e| format!("read snapshot: {e}"))
}

/// Set or clear the macOS dock / Linux taskbar badge.
/// `count == 0` clears the badge.
#[tauri::command]
pub fn set_dock_badge(count: u32, app_handle: tauri::AppHandle) -> Result<(), String> {
    let target = if count == 0 { None } else { Some(count) };
    if let Some(window) = app_handle.get_webview_window("main") {
        window
            .set_badge_count(target.map(|n| n as i64))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Return the in-memory ring buffer of recent log lines.
#[tauri::command]
pub fn get_logs() -> Vec<LogEntry> {
    logs::snapshot()
}

#[tauri::command]
pub fn clear_logs() {
    logs::clear()
}

/// Append a frontend-originated event into the same in-memory log ring
/// that powers the Logs modal. Used to capture drag-drop / menu / dialog
/// events from the webview so we can debug release builds where the JS
/// console isn't visible.
#[tauri::command]
pub fn log_diagnostic(level: String, target: String, message: String) {
    let tgt = if target.is_empty() {
        "cycletron::frontend".to_string()
    } else {
        target
    };
    match level.as_str() {
        "error" => tracing::error!(target: "cycletron::frontend", source = %tgt, "{}", message),
        "warn" => tracing::warn!(target: "cycletron::frontend", source = %tgt, "{}", message),
        "debug" => tracing::debug!(target: "cycletron::frontend", source = %tgt, "{}", message),
        _ => tracing::info!(target: "cycletron::frontend", source = %tgt, "{}", message),
    }
}

/// Produce a copy-and-paste diagnostic dump: app + OS version followed
/// by the recent log buffer. Useful for bug reports.
#[tauri::command]
pub fn diagnostic_dump(app_handle: tauri::AppHandle) -> String {
    let package = app_handle.package_info();
    let identifier = app_handle.config().identifier.clone();
    let mut out = String::new();
    out.push_str("=== Cycletron diagnostic dump ===\n");
    out.push_str(&format!(
        "App      : {} {}\n",
        package.name, package.version
    ));
    out.push_str(&format!("Bundle   : {}\n", identifier));
    out.push_str(&format!("Tauri    : {}\n", tauri::VERSION));
    out.push_str(&format!(
        "OS       : {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!("Time     : {}\n", chrono::Utc::now().to_rfc3339()));
    out.push_str("\n=== Recent logs ===\n");
    for entry in logs::snapshot() {
        out.push_str(&format!(
            "{} {:>5} {} - {}\n",
            chrono::DateTime::from_timestamp_millis(entry.ts_ms)
                .map(|d| d.to_rfc3339())
                .unwrap_or_default(),
            entry.level,
            entry.target,
            entry.message,
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Offline export (WAV / MP3 / stems / MIDI)
// ---------------------------------------------------------------------------

/// Offline-render the editor pattern to WAV and/or MP3 (same engine as
/// `strudio render`), optionally splitting multi-track stems.
///
/// `format` is `"wav"`, `"mp3"`, or `"both"`. MP3 requires ffmpeg (see `ffmpeg::find`).
/// `stems` splits `$:` tracks or a top-level `stack(...)` into separate files.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn export_audio(
    code: String,
    path: String,
    duration_secs: f64,
    bpm: Option<f64>,
    gain: Option<f32>,
    format: String,
    stems: bool,
    state: State<'_, AppState>,
) -> Result<crate::export::ExportAudioResult, String> {
    let out_pb = PathBuf::from(&path);
    check_write_allowed(&state, &out_pb)?;
    let fmt = crate::export::AudioFormat::parse(&format)?;
    let samples = state.sample_paths.lock().clone().ok_or_else(|| {
        "no sample set is available for offline rendering — pick or download one in the \
             Samples manager"
            .to_string()
    })?;
    // One export at a time: a second would compete for the CPU and could
    // write the same files.
    if EXPORT_RUNNING.swap(true, Ordering::SeqCst) {
        return Err("an export is already running".into());
    }
    let _running = RunGuard(&EXPORT_RUNNING);
    let path_for_export = path.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        crate::export::export_audio(
            &code,
            &path_for_export,
            duration_secs,
            bpm,
            gain,
            fmt,
            stems,
            &samples,
        )
    })
    .await
    .map_err(|e| format!("export task failed: {e}"))??;
    state.authorize_read(&out_pb);
    for p in &result.paths {
        state.authorize_read(Path::new(p));
    }
    for sp in &result.stem_paths {
        let sp_pb = Path::new(sp);
        state.authorize_read(sp_pb);
        if let Some(stem_dir) = sp_pb.parent() {
            state.authorize_dir(stem_dir);
        }
    }
    Ok(result)
}

static EXPORT_RUNNING: AtomicBool = AtomicBool::new(false);

/// Convert the current pattern to a Standard MIDI File (`strudio to-midi`).
#[tauri::command]
pub async fn export_midi(
    code: String,
    path: String,
    cycles: u32,
    bpm: Option<f64>,
    state: State<'_, AppState>,
) -> Result<crate::export::ExportMidiResult, String> {
    let out_pb = PathBuf::from(&path);
    check_write_allowed(&state, &out_pb)?;
    let result = tauri::async_runtime::spawn_blocking(move || {
        crate::export::export_midi(&code, &path, cycles, bpm)
    })
    .await
    .map_err(|e| format!("export task failed: {e}"))??;
    state.authorize_read(Path::new(&result.path));
    Ok(result)
}

// ---------------------------------------------------------------------------
// External-change watcher
// ---------------------------------------------------------------------------

/// Spawn a background thread that polls the current session file's mtime
/// and emits `file-externally-changed` when something else modifies it on
/// disk; a change that leaves it holding the last-saved code is our own
/// save. Polling is cheap (one stat call every ~1.5s) and is correct enough
/// for editor-style "reload?" prompts without dragging in `notify`.
///
/// Uses a plain `std::thread` rather than `tokio::spawn` so it works
/// regardless of whether a tokio runtime is currently entered — Tauri's
/// `setup` callback isn't inside one.
pub fn spawn_external_change_watcher(app_handle: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut last_path: Option<PathBuf> = None;
        let mut last_mtime: Option<std::time::SystemTime> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let state: tauri::State<'_, AppState> = app_handle.state::<AppState>();
            let current_path: Option<PathBuf> = {
                let session = state.session.lock();
                session.file_path.clone()
            };
            // Reset the baseline when the user opens a different file.
            if current_path != last_path {
                last_path = current_path.clone();
                last_mtime = current_path
                    .as_ref()
                    .and_then(|p| std::fs::metadata(p).ok())
                    .and_then(|m| m.modified().ok());
                continue;
            }
            let Some(path) = current_path else { continue };
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            // First sighting just records the baseline.
            let Some(prev) = last_mtime else {
                last_mtime = Some(modified);
                continue;
            };
            if modified != prev {
                last_mtime = Some(modified);
                // Our own save: the file holds what was last saved.
                let ours = files::read_file(&path).is_ok_and(|doc| {
                    state.session.lock().last_saved_snapshot.as_deref() == Some(doc.code.as_str())
                });
                if ours {
                    continue;
                }
                let _ = app_handle.emit(
                    "file-externally-changed",
                    path.to_string_lossy().into_owned(),
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Single-instance hand-off (file associations + CLI verbs)
// ---------------------------------------------------------------------------

/// Bring the main window forward. `set_focus` is a no-op for a background
/// client on Wayland, so on Hyprland (Omarchy) we also ask the compositor.
pub fn raise_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }

    #[cfg(target_os = "linux")]
    {
        let pid = std::process::id();
        let _ = std::process::Command::new("hyprctl")
            .args(["dispatch", "focuswindow", &format!("pid:{pid}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct ParsedInstanceArgs {
    pub verbs: Vec<&'static str>,
    pub tempo: Option<(&'static str, f64)>,
    pub files: Vec<PathBuf>,
    /// True when transport control verbs were passed with zero target files.
    pub transport_only: bool,
}

pub(crate) fn parse_instance_args(args: &[String], cwd: Option<&Path>) -> ParsedInstanceArgs {
    use crate::playback::topic;

    let mut out = ParsedInstanceArgs::default();
    let mut saw_transport_verb = false;

    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let mut it = rest.into_iter();
    while let Some(arg) = it.next() {
        match arg {
            "play" => {
                saw_transport_verb = true;
                out.verbs.push(topic::PLAY);
            }
            "pause" => {
                saw_transport_verb = true;
                out.verbs.push(topic::PAUSE);
            }
            "toggle" => {
                saw_transport_verb = true;
                out.verbs.push(topic::PLAY_PAUSE);
            }
            // "hush" is what a live coder reaches for; it is our stop.
            "stop" | "hush" => {
                saw_transport_verb = true;
                out.verbs.push(topic::STOP);
            }
            // Combined form (`tempo-nudge=-6`) survives GTK eating a bare `-6`
            // as an unknown option on the second-instance process.
            arg if arg.starts_with("tempo-nudge=") || arg.starts_with("tempo=") => {
                saw_transport_verb = true;
                let (verb, raw) = arg.split_once('=').unwrap();
                match raw.parse::<f64>() {
                    Ok(value) if verb == "tempo" => out.tempo = Some((topic::TEMPO, value)),
                    Ok(value) => out.tempo = Some((topic::TEMPO_NUDGE, value)),
                    Err(_) => tracing::warn!(
                        "`cycletron {verb}` needs a number, e.g. `tempo 128` or `tempo-nudge -2`"
                    ),
                }
            }
            verb @ ("tempo" | "tempo-nudge") => {
                saw_transport_verb = true;
                // `--` lets a negative nudge pass through GTK/glib option
                // parsing on the second process (`tempo-nudge -- -6`).
                let mut raw = it.next();
                if raw == Some("--") {
                    raw = it.next();
                }
                match raw.and_then(|v| v.parse::<f64>().ok()) {
                    Some(value) if verb == "tempo" => out.tempo = Some((topic::TEMPO, value)),
                    Some(value) => out.tempo = Some((topic::TEMPO_NUDGE, value)),
                    None => tracing::warn!(
                        "`cycletron {verb}` needs a number, e.g. `tempo 128` or `tempo-nudge -2`"
                    ),
                }
            }
            "--" => {}
            other if !other.starts_with('-') => {
                let candidate = match cwd.filter(|c| !c.as_os_str().is_empty()) {
                    Some(base) if !Path::new(other).is_absolute() => base.join(other),
                    _ => PathBuf::from(other),
                };
                if candidate.exists() {
                    out.files.push(candidate);
                } else {
                    tracing::warn!("ignoring unrecognized argument: {other}");
                }
            }
            other => tracing::warn!("ignoring unrecognized argument: {other}"),
        }
    }

    out.transport_only = saw_transport_verb && out.files.is_empty();
    out
}

/// Called by the single-instance plugin when a second launch happens — either
/// the user opened a `.strudel`/`.mid`/`.show.toml` file from the file manager,
/// or ran `cycletron <verb>` to drive the transport from a keybind or bar widget.
///
/// A transport verb deliberately does *not* raise the window: the whole point
/// of `cycletron toggle` on a hotkey is to keep playing whatever you were
/// looking at. Opening a file, or a bare relaunch, still brings us forward.
pub fn handle_second_instance(app: &tauri::AppHandle, args: Vec<String>, cwd: &str) {
    let cwd_path = (!cwd.is_empty()).then(|| Path::new(cwd));
    let parsed = parse_instance_args(&args, cwd_path);
    let state = app.state::<AppState>();

    let mut paths: Vec<String> = Vec::with_capacity(parsed.files.len());
    for pb in &parsed.files {
        if pb.is_dir() {
            state.authorize_dir(pb);
        } else {
            state.authorize_read(pb);
        }
        paths.push(pb.to_string_lossy().into_owned());
    }

    let should_raise = !paths.is_empty() || (parsed.verbs.is_empty() && parsed.tempo.is_none());
    if should_raise {
        raise_main_window(app);
    }

    for t in parsed.verbs {
        let _ = app.emit(t, ());
    }
    if let Some((t, value)) = parsed.tempo {
        let _ = app.emit(t, value);
    }
    if !paths.is_empty() {
        let _ = app.emit("open-files", paths);
    }
}

/// Installed-app path captured at startup. After an update installs, the
/// running executable has been *moved* to a temp backup (macOS: the updater
/// renames the live bundle to `$TMPDIR/tauri_current_app*` before dropping
/// the new one into place), so resolving `current_exe()` at relaunch time
/// points at the stale copy and boots the old version. Capturing before any
/// update can run pins the true install location.
static INSTALLED_APP: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Call once, early in `run()`, before the updater could possibly fire.
pub fn capture_installed_app_path() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // macOS: relaunch the .app bundle, not the inner binary.
    #[cfg(target_os = "macos")]
    let path = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(std::path::Path::to_path_buf)
        .unwrap_or(exe);
    #[cfg(not(target_os = "macos"))]
    let path = exe;
    let _ = INSTALLED_APP.set(path);
}

/// Relaunch into the *installed* app after an update, then exit.
///
/// Spawns a detached, slightly delayed launcher so this process is fully
/// gone before the new one starts — otherwise the single-instance plugin
/// forwards the fresh launch to the dying process and nothing comes up.
/// (`@tauri-apps/plugin-process` `relaunch()` is not used: the plugin was
/// never registered, and Tauri's restart resolves the moved executable —
/// the exact bug this replaces.)
#[tauri::command]
pub fn relaunch_app(app_handle: tauri::AppHandle) -> Result<(), String> {
    let installed = INSTALLED_APP
        .get()
        .ok_or("install path was not captured at startup")?;

    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("/bin/sh")
        .args(["-c", r#"sleep 1; /usr/bin/open -n "$0""#])
        .arg(installed)
        .spawn();
    #[cfg(target_os = "linux")]
    let spawned = {
        // AppImage runs from a mount point; $APPIMAGE is the real file.
        let target = std::env::var("APPIMAGE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| installed.clone());
        std::process::Command::new("/bin/sh")
            .args(["-c", r#"sleep 1; exec "$0""#])
            .arg(target)
            .spawn()
    };
    // Windows normally never gets here — the NSIS installer restarts the
    // app itself — but keep a best-effort fallback.
    #[cfg(target_os = "windows")]
    let spawned = std::process::Command::new("cmd")
        .args([
            "/C",
            &format!(
                r#"ping -n 2 127.0.0.1 >nul & start "" "{}""#,
                installed.display()
            ),
        ])
        .spawn();

    spawned.map_err(|e| format!("failed to spawn relauncher: {e}"))?;
    app_handle.exit(0);
    Ok(())
}

/// How this install can receive updates. The Tauri updater can only truly
/// self-update native bundles (macOS/Windows) and Linux AppImages; deb/rpm/
/// pacman installs are owned by the system package manager, and the plugin's
/// dpkg/rpm paths fail silently on other distros (issue #5).
///
/// - "native": macOS / Windows — self-update works.
/// - "appimage": Linux, actually running as an AppImage — self-update works.
/// - "package": any other Linux install — notify-only.
#[tauri::command]
pub fn updater_install_kind() -> &'static str {
    #[cfg(not(target_os = "linux"))]
    {
        "native"
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_some() {
            "appimage"
        } else {
            "package"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_instance_args_resolves_relative_files_against_cwd_and_flags_transport_only() {
        let tmp = tempfile::tempdir().unwrap();
        let song = tmp.path().join("groove.strudel");
        std::fs::write(&song, "s(\"bd\")").unwrap();

        let transport = parse_instance_args(
            &[
                "cycletron".into(),
                "tempo-nudge".into(),
                "--".into(),
                "-4".into(),
            ],
            Some(tmp.path()),
        );
        assert!(transport.transport_only);
        assert_eq!(
            transport.tempo,
            Some((crate::playback::topic::TEMPO_NUDGE, -4.0))
        );

        let stop = parse_instance_args(&["cycletron".into(), "hush".into()], Some(tmp.path()));
        assert!(stop.transport_only);
        assert_eq!(stop.verbs, vec![crate::playback::topic::STOP]);

        let with_file = parse_instance_args(
            &["cycletron".into(), "groove.strudel".into()],
            Some(tmp.path()),
        );
        assert!(!with_file.transport_only);
        assert_eq!(with_file.files, vec![song.clone()]);
        assert!(is_launchable_file(&song));
    }

    #[test]
    fn sync_editor_code_records_baseline_and_clears_empty_editor_and_stale_review() {
        use cycletron_core::types::ToolOutcome;

        let state = AppState::new();
        // Empty initial buffer is recorded on undo stack while current_pattern stays None.
        sync_editor_code_before_turn(&state, Some(""));
        assert!(state.session.lock().current_pattern.is_none());
        state.session.lock().set_pattern("s(\"bd*4\")".into());
        assert_eq!(state.session.lock().undo(), Some(""));

        // Populate pattern + last_review, then verify unchanged code keeps review.
        sync_editor_code_before_turn(&state, Some("s(\"bd*4\")"));
        state.agent_write.lock().last_review = Some(crate::state::LastReview::new(
            "s(\"bd*4\")".into(),
            ToolOutcome::ok("ready", "REVIEW"),
        ));
        sync_editor_code_before_turn(&state, Some("s(\"bd*4\")"));
        assert!(state.last_reviewed_code().is_some());

        // Clearing editor sets current_pattern = None and drops stale review.
        sync_editor_code_before_turn(&state, Some("   "));
        assert!(state.session.lock().current_pattern.is_none());
        assert!(state.last_reviewed_code().is_none());
    }

    #[test]
    fn outside_library_confinement_checks_extensions_and_authorizations() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        let ext = tmp.path().join("ext");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&ext).unwrap();

        let state = AppState::new();
        state.library.lock().root = lib.clone();

        let ext_song = ext.join("track.strudel");
        let ext_secret = ext.join("id_rsa");
        std::fs::write(&ext_song, "s(\"bd\")").unwrap();
        std::fs::write(&ext_secret, "secret").unwrap();

        assert!(check_song_read_allowed(&state, &ext_song).is_err());
        assert!(check_write_allowed(&state, &ext_song).is_err());

        state.authorize_read(&ext_song);
        assert!(check_song_read_allowed(&state, &ext_song).is_ok());
        // Even if authorized, non-song extensions are rejected by song read check.
        state.authorize_read(&ext_secret);
        assert!(check_song_read_allowed(&state, &ext_secret).is_err());
    }

    #[test]
    fn attached_folder_lifecycle_creates_zero_litter_and_preserves_user_files() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let lib_dir = tmp.path().join("lib");
        let attached = tmp.path().join("my_live_set");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&attached).unwrap();
        std::fs::write(attached.join("existing.strudel"), "s(\"bd*4\")").unwrap();

        let state = AppState::new();
        *state.app_data_dir.lock() = Some(data_dir.clone());
        state.library.lock().root = lib_dir.clone();

        // Unsolicited attach without picker/drop authorization is rejected.
        assert!(add_workspace_folder_inner(&state, attached.to_str().unwrap()).is_err());

        // Authorize via folder picker / drag-drop and attach.
        state.authorize_dir(&attached);
        let (roots, changed) =
            add_workspace_folder_inner(&state, attached.to_str().unwrap()).unwrap();
        assert!(changed);
        assert_eq!(roots.folders.len(), 1);
        assert_eq!(roots.folders[0].name, "my_live_set");
        assert!(roots.folders[0].available);

        // Re-attaching the same folder or library.root is a no-op.
        let (_, dup_changed) =
            add_workspace_folder_inner(&state, attached.to_str().unwrap()).unwrap();
        assert!(!dup_changed);
        state.authorize_dir(&lib_dir);
        let (_, root_changed) =
            add_workspace_folder_inner(&state, lib_dir.to_str().unwrap()).unwrap();
        assert!(!root_changed);

        // Listing, creating, renaming, and deleting inside the attached folder works.
        let entries = list_library_inner(&state, Some(attached.to_str().unwrap())).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "existing.strudel");

        let sub = attached.join("sketches");
        create_library_folder_inner(&state, sub.to_str().unwrap()).unwrap();
        let draft = sub.join("draft.strudel");
        create_library_file_inner(&state, draft.to_str().unwrap(), Some(128.0), None).unwrap();
        assert!(draft.is_file());

        let polished = sub.join("polished.strudel");
        rename_library_path_inner(&state, draft.to_str().unwrap(), polished.to_str().unwrap())
            .unwrap();
        assert!(!draft.exists());
        assert!(polished.is_file());

        // Workspace song listing includes songs from attached folders.
        let songs = collect_workspace_songs(&state.workspace_roots());
        assert!(songs.iter().any(|s| s.ends_with("existing.strudel")));
        assert!(songs.iter().any(|s| s.ends_with("polished.strudel")));

        delete_library_path_inner(&state, polished.to_str().unwrap()).unwrap();
        assert!(!polished.exists());

        // Zero litter inside the attached folder at every step.
        assert!(!attached.join("Demos").exists());
        assert!(!attached.join("Packs").exists());
        assert!(!attached.join(".cycletron-demos").exists());

        // Detaching removes it from workspace roots while keeping files on disk untouched.
        let (after_remove, removed) =
            remove_workspace_folder_inner(&state, attached.to_str().unwrap()).unwrap();
        assert!(removed);
        assert!(after_remove.folders.is_empty());
        assert!(attached.join("existing.strudel").is_file());
        assert!(sub.is_dir());
        assert!(!attached.join("Demos").exists());
        assert!(!attached.join("Packs").exists());
        assert!(!attached.join(".cycletron-demos").exists());

        // Even an unmounted / deleted folder can still be removed from the workspace list.
        let offline = tmp.path().join("unmounted_usb");
        std::fs::create_dir_all(&offline).unwrap();
        state.authorize_dir(&offline);
        add_workspace_folder_inner(&state, offline.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&offline).unwrap();
        let snap = build_workspace_roots(&state);
        assert_eq!(snap.folders.len(), 1);
        assert!(!snap.folders[0].available);
        let (cleared, was_removed) =
            remove_workspace_folder_inner(&state, offline.to_str().unwrap()).unwrap();
        assert!(was_removed);
        assert!(cleared.folders.is_empty());
    }

    #[test]
    fn set_library_root_without_seeding_and_pack_reads_create_zero_litter() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let custom_lib = tmp.path().join("clean_music_folder");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&custom_lib).unwrap();

        let state = AppState::new();
        *state.app_data_dir.lock() = Some(data_dir);
        state.authorize_dir(&custom_lib);

        // First attach it, then promote it to library_root with seed_demos = Some(false):
        // it must be removed from attached folders and receive zero Demos/ or Packs/.
        add_workspace_folder_inner(&state, custom_lib.to_str().unwrap()).unwrap();
        assert_eq!(state.attached_folders().len(), 1);

        set_library_root_inner(&state, custom_lib.to_str().unwrap(), Some(false)).unwrap();
        assert!(state.attached_folders().is_empty());
        assert!(!custom_lib.join("Demos").exists());
        assert!(!custom_lib.join(".cycletron-demos").exists());
        assert!(!custom_lib.join("Packs").exists());

        // Read-only pack queries must not create Packs/ on disk either.
        assert!(crate::packs::list_packs_inner(&state).unwrap().is_empty());
        assert!(
            crate::packs::load_enabled_packs_inner(&state)
                .unwrap()
                .is_empty()
        );
        assert!(!custom_lib.join("Packs").exists());
    }

    #[test]
    fn delete_and_rename_refuse_workspace_roots_and_block_escaping_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("lib");
        let ext_dir = tmp.path().join("ext");
        let other_in_lib = lib_dir.join("renamed_root");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();

        let state = AppState::new();
        state.library.lock().root = lib_dir.clone();
        state.authorize_dir(&ext_dir);
        add_workspace_folder_inner(&state, ext_dir.to_str().unwrap()).unwrap();

        // Deleting either library.root or an attached root is refused.
        let del_lib = delete_library_path_inner(&state, lib_dir.to_str().unwrap()).unwrap_err();
        assert_eq!(del_lib, ROOT_MUTATION_DENIED);
        let del_ext = delete_library_path_inner(&state, ext_dir.to_str().unwrap()).unwrap_err();
        assert_eq!(del_ext, ROOT_MUTATION_DENIED);
        assert!(lib_dir.is_dir());
        assert!(ext_dir.is_dir());

        // Renaming either library.root or an attached root is refused.
        let ren_lib = rename_library_path_inner(
            &state,
            lib_dir.to_str().unwrap(),
            other_in_lib.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(ren_lib, ROOT_MUTATION_DENIED);
        let ren_ext = rename_library_path_inner(
            &state,
            ext_dir.to_str().unwrap(),
            other_in_lib.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(ren_ext, ROOT_MUTATION_DENIED);

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("secret.strudel"), "s(\"bd\")").unwrap();
            let escape_link = ext_dir.join("escape");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();

            assert!(
                list_library_inner(&state, Some(escape_link.to_str().unwrap())).is_err(),
                "listing through an escaping symlink inside an attached folder must fail"
            );
            assert!(
                delete_library_path_inner(
                    &state,
                    escape_link.join("secret.strudel").to_str().unwrap()
                )
                .is_err(),
                "mutating through an escaping symlink inside an attached folder must fail"
            );
            assert!(outside.join("secret.strudel").is_file());
        }
    }

    #[test]
    fn classify_dropped_path_distinguishes_workspace_folders_packs_and_files() {
        let tmp = tempfile::tempdir().unwrap();
        let songs_dir = tmp.path().join("songs_folder");
        let show_dir = tmp.path().join("shows_folder");
        let pack_manifest_dir = tmp.path().join("manifest_pack");
        let raw_samples_dir = tmp.path().join("raw_samples");
        let single_file = tmp.path().join("beat.strudel");

        std::fs::create_dir_all(songs_dir.join("sub")).unwrap();
        std::fs::write(songs_dir.join("sub/groove.strudel"), "s(\"bd\")").unwrap();

        std::fs::create_dir_all(&show_dir).unwrap();
        std::fs::write(show_dir.join("set.show.toml"), "[show]\n").unwrap();

        std::fs::create_dir_all(pack_manifest_dir.join("songs")).unwrap();
        std::fs::write(pack_manifest_dir.join("pack.json"), "{}").unwrap();
        std::fs::write(pack_manifest_dir.join("songs/a.strudel"), "s(\"bd\")").unwrap();

        std::fs::create_dir_all(raw_samples_dir.join("kicks")).unwrap();
        std::fs::write(raw_samples_dir.join("kicks/01.wav"), b"RIFF").unwrap();

        std::fs::write(&single_file, "s(\"bd\")").unwrap();

        let state = AppState::new();
        // Unauthorized path is refused.
        assert!(classify_dropped_path_inner(&state, songs_dir.to_str().unwrap()).is_err());

        for p in [&songs_dir, &show_dir, &pack_manifest_dir, &raw_samples_dir] {
            state.authorize_dir(p);
        }
        state.authorize_read(&single_file);

        assert_eq!(
            classify_dropped_path_inner(&state, songs_dir.to_str().unwrap()).unwrap(),
            "workspace_folder"
        );
        assert_eq!(
            classify_dropped_path_inner(&state, show_dir.to_str().unwrap()).unwrap(),
            "workspace_folder"
        );
        assert_eq!(
            classify_dropped_path_inner(&state, pack_manifest_dir.to_str().unwrap()).unwrap(),
            "pack"
        );
        assert_eq!(
            classify_dropped_path_inner(&state, raw_samples_dir.to_str().unwrap()).unwrap(),
            "pack"
        );
        assert_eq!(
            classify_dropped_path_inner(&state, single_file.to_str().unwrap()).unwrap(),
            "other"
        );
    }
}
