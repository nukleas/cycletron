use super::tools_doc::current_document;
use super::{ToolErr, ToolResult, opt_usize, req_str};
use crate::state::AppState;
use cycletron_agent::types::*;
use cycletron_analysis as strudel;
use cycletron_core::types::{CorpusQuery, ToolCategory, ToolOutcome};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

pub(super) fn tool_search_corpus(input: &serde_json::Value, state: &AppState) -> ToolResult {
    let query = CorpusQuery {
        tags: input["tags"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        tempo_min: input["tempo_min"].as_f64(),
        tempo_max: input["tempo_max"].as_f64(),
        complexity: input["complexity"].as_str().map(String::from),
        sounds: input["sounds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        keyword: input["keyword"].as_str().map(String::from),
        limit: input["limit"].as_u64().map(|n| n as usize),
    };

    let corpus = state.corpus.lock();
    match &*corpus {
        Some(index) => {
            let results = index.search(&query);
            let text = serde_json::to_string_pretty(&results).map_err(ToolErr::io)?;
            Ok(ToolOutcome::ok(
                format!("{} corpus match(es)", results.len()),
                text,
            ))
        }
        None => Ok(ToolOutcome::ok("corpus not loaded — no matches", "[]")),
    }
}

pub(super) fn tool_get_example(input: &serde_json::Value, state: &AppState) -> ToolResult {
    let id = req_str(input, "id")?;
    let corpus = state.corpus.lock();
    match &*corpus {
        Some(index) => index
            .get_source(id)
            .map(|src| ToolOutcome::ok(format!("example {id}"), src))
            .map_err(ToolErr::not_found),
        None => Err(ToolErr::precondition("corpus not loaded")),
    }
}

// --- Library awareness & active-folder scoping -------------------------------
// The agent always sees `state.library_root()`, plus at most ONE attached
// workspace folder (`state.active_attached_folder()`) when the currently open
// song or show lives inside that attached folder. Other attached folders stay
// invisible to the agent. Songs in the active attached folder carry a bracketed
// `[FolderName]/<rel_path>` handle (`@[FolderName]/<rel_path>`).

struct ActiveExtScope {
    root: PathBuf,
    label: String,
    song_is_open_here: bool,
}

struct AiLibraryScope {
    lib_root: PathBuf,
    ext: Option<ActiveExtScope>,
}

fn attached_folder_label(lib_root: &Path, ext_root: &Path) -> String {
    let raw = ext_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Folder".to_string());
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | '/' | '\\'))
        .collect();
    let base = match cleaned.trim() {
        "" => "Folder".to_string(),
        s => s.to_string(),
    };
    if !lib_root.join(format!("[{base}]")).exists() {
        return base;
    }
    let mut n = 2u32;
    loop {
        let candidate = format!("{base}-{n}");
        if !lib_root.join(format!("[{candidate}]")).exists() {
            return candidate;
        }
        n += 1;
    }
}

fn strip_ext_prefix<'a>(raw: &'a str, label: &str) -> Option<&'a str> {
    let trimmed = raw.trim().trim_start_matches('@');
    let tag = format!("[{label}]");
    if trimmed == tag {
        return Some("");
    }
    let rest = trimmed.strip_prefix(&tag)?;
    if rest.starts_with('/') || rest.starts_with('\\') {
        Some(rest.trim_start_matches(['/', '\\']))
    } else {
        None
    }
}

fn format_ext_rel(label: &str, rel: &str) -> String {
    if rel.is_empty() {
        format!("[{label}]")
    } else {
        format!("[{label}]/{rel}")
    }
}

impl AiLibraryScope {
    fn from_state(state: &AppState) -> Self {
        let lib_root = state.library_root();
        let ext = state.active_attached_folder().map(|ext_root| {
            let song_is_open_here = state.session.lock().file_path.as_deref().is_some_and(|fp| {
                (lib_root.as_os_str().is_empty() || !crate::library::within(&lib_root, fp))
                    && crate::library::within(&ext_root, fp)
            });
            let label = attached_folder_label(&lib_root, &ext_root);
            ActiveExtScope {
                root: ext_root,
                label,
                song_is_open_here,
            }
        });
        Self { lib_root, ext }
    }

    fn warnings(&self) -> String {
        let mut warns = Vec::new();
        if let Some(w) = crate::library_index::root_warning(&self.lib_root) {
            warns.push(w);
        }
        if let Some(ext) = &self.ext
            && let Some(w) = crate::library_index::root_warning(&ext.root)
            && !warns.contains(&w)
        {
            warns.push(w);
        }
        if warns.is_empty() {
            String::new()
        } else {
            format!("{}\n\n", warns.join("\n"))
        }
    }

    fn build_index(&self) -> crate::library_index::LibraryIndex {
        let mut idx = crate::library_index::LibraryIndex::build(&self.lib_root);
        if let Some(ext) = &self.ext {
            let mut seen: HashSet<PathBuf> = idx
                .songs
                .iter()
                .filter_map(|s| crate::library::normalize_path(&self.lib_root.join(&s.rel_path)))
                .collect();
            let ext_idx = crate::library_index::LibraryIndex::build(&ext.root);
            for mut song in ext_idx.songs {
                let full = ext.root.join(&song.rel_path);
                if let Some(norm) = crate::library::normalize_path(&full)
                    && !seen.insert(norm)
                {
                    continue;
                }
                song.rel_path = format_ext_rel(&ext.label, &song.rel_path);
                idx.songs.push(song);
            }
            idx.songs.sort_by_key(|s| std::cmp::Reverse(s.modified_ms));
        }
        idx
    }
}

/// One line per song for the agent: name, tempo, tags, sounds, path, preview.
fn format_song_line(s: &crate::library_index::LibrarySong) -> String {
    let bpm = s
        .bpm
        .map(|b| format!("{b:.0} BPM"))
        .unwrap_or_else(|| "—".into());
    let tags = if s.tags.is_empty() {
        String::new()
    } else {
        format!(" · #{}", s.tags.join(" #"))
    };
    let sounds = if s.sounds.is_empty() {
        String::new()
    } else {
        format!(
            " · sounds: {}",
            s.sounds
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    format!(
        "• {} [{bpm}]{tags}  @{}{sounds}\n    {}",
        s.name, s.rel_path, s.preview
    )
}

/// List the user's saved songs (newest first). Optional `limit` (default 30).
pub(super) fn tool_list_library(input: &serde_json::Value, state: &AppState) -> ToolResult {
    let scope = AiLibraryScope::from_state(state);
    let warn = scope.warnings();
    let idx = scope.build_index();
    if idx.songs.is_empty() {
        return Ok(ToolOutcome::ok(
            "library is empty",
            format!("{warn}Your library is empty — no saved songs yet."),
        ));
    }
    let limit = input["limit"].as_u64().map(|n| n as usize).unwrap_or(30);
    let shown = idx.songs.len().min(limit);
    let mut out = format!(
        "{warn}Your library: {} song(s){}\n",
        idx.songs.len(),
        if shown < idx.songs.len() {
            format!(" (showing newest {shown})")
        } else {
            String::new()
        }
    );
    for s in idx.songs.iter().take(limit) {
        out.push_str(&format_song_line(s));
        out.push('\n');
    }
    out.push_str("\nUse read_song with an @path to open one.");
    Ok(ToolOutcome::ok(
        format!("{} song(s) in the library", idx.songs.len()),
        out,
    ))
}

/// Search the user's saved songs by keyword / tag / sound / tempo range.
pub(super) fn tool_search_library(input: &serde_json::Value, state: &AppState) -> ToolResult {
    let q = crate::library_index::LibraryQuery {
        keyword: input["keyword"].as_str().map(String::from),
        tag: input["tag"].as_str().map(String::from),
        sound: input["sound"].as_str().map(String::from),
        bpm_min: input["bpm_min"].as_f64(),
        bpm_max: input["bpm_max"].as_f64(),
        limit: input["limit"].as_u64().map(|n| n as usize).or(Some(15)),
    };
    let scope = AiLibraryScope::from_state(state);
    let warn = scope.warnings();
    let idx = scope.build_index();
    let hits = idx.search(&q);
    if hits.is_empty() {
        return Ok(ToolOutcome::failed(
            ToolCategory::NotFound,
            format!(
                "{warn}No songs in your library match that. Try list_library to see everything."
            ),
        ));
    }
    let mut out = format!("{warn}{} matching song(s):\n", hits.len());
    let n = hits.len();
    for s in hits {
        out.push_str(&format_song_line(s));
        out.push('\n');
    }
    Ok(ToolOutcome::ok(format!("{n} matching song(s)"), out))
}

/// Open one of the user's saved songs (by its @rel_path) to remix or continue it.
pub(super) fn tool_read_song(input: &serde_json::Value, state: &AppState) -> ToolResult {
    let raw = input["path"]
        .as_str()
        .ok_or_else(|| {
            ToolErr::bad_argument("missing 'path' — use the @path from list_library/search_library")
        })?
        .trim()
        .trim_start_matches('@');
    let scope = AiLibraryScope::from_state(state);
    let (doc, handle) = if let Some(ext) = &scope.ext {
        if let Some(ext_rel) = strip_ext_prefix(raw, &ext.label) {
            if ext_rel.is_empty() {
                return Err(ToolErr::bad_argument(
                    "missing song path after attached folder prefix",
                ));
            }
            let doc = crate::library_index::read_song(&ext.root, ext_rel)?;
            (doc, format_ext_rel(&ext.label, ext_rel))
        } else if Path::new(raw).is_absolute()
            && crate::library::within(&ext.root, Path::new(raw))
            && !crate::library::within(&scope.lib_root, Path::new(raw))
        {
            let doc = crate::library_index::read_song(&ext.root, raw)?;
            let rel = doc
                .path
                .strip_prefix(&ext.root)
                .unwrap_or(&doc.path)
                .to_string_lossy()
                .into_owned();
            (doc, format_ext_rel(&ext.label, &rel))
        } else {
            match crate::library_index::read_song(&scope.lib_root, raw) {
                Ok(doc) => (doc, raw.to_string()),
                Err(crate::library_index::LibError::NotFound(nf))
                    if !Path::new(raw).is_absolute() =>
                {
                    match crate::library_index::read_song(&ext.root, raw) {
                        Ok(doc) => (doc, format_ext_rel(&ext.label, raw)),
                        Err(crate::library_index::LibError::NotFound(_)) => {
                            return Err(crate::library_index::LibError::NotFound(nf).into());
                        }
                        Err(other) => return Err(other.into()),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    } else {
        let doc = crate::library_index::read_song(&scope.lib_root, raw)?;
        (doc, raw.to_string())
    };
    // Charge this read against the per-turn egress budget; if it would exceed the
    // ceiling, refuse — the content is NOT returned, so nothing leaves the machine.
    state
        .account_read(doc.code.len())
        .map_err(ToolErr::budget)?;
    let fm = doc.frontmatter.unwrap_or_default();
    let header = format!(
        "// {} — {}{}\n",
        fm.name.unwrap_or_else(|| handle.clone()),
        fm.bpm
            .map(|b| format!("{b:.0} BPM"))
            .unwrap_or_else(|| "tempo unset".into()),
        if fm.tags.is_empty() {
            String::new()
        } else {
            format!(" · #{}", fm.tags.join(" #"))
        },
    );
    Ok(ToolOutcome::ok(
        format!("read @{handle}"),
        format!("{header}{}", doc.code),
    ))
}

// --- Library writes (Tier B) — optimistic + reversible, root-confined --------

/// Notify the frontend that the library changed: refresh the file tree + toast.
/// Mirrors the `__set_code_and_play` sentinel pattern (tools have no AppHandle).
fn emit_library_changed(event_tx: &mpsc::UnboundedSender<AgentEvent>, rel_path: &str) {
    let _ = event_tx.send(AgentEvent::UiAction {
        name: "__library_changed".to_string(),
        payload: rel_path.to_string(),
    });
}

fn save_scoped_song(
    scope: &AiLibraryScope,
    app_data_dir: Option<&Path>,
    name: &str,
    code: &str,
    folder: Option<&str>,
) -> Result<String, crate::library_index::LibError> {
    if let Some(ext) = &scope.ext {
        let folder_nonempty = folder.map(str::trim).filter(|f| !f.is_empty());
        let folder_ext = folder_nonempty.and_then(|f| strip_ext_prefix(f, &ext.label));
        let name_ext = strip_ext_prefix(name, &ext.label);
        if folder_ext.is_some()
            || name_ext.is_some()
            || (folder_nonempty.is_none() && ext.song_is_open_here)
        {
            let mut clean_name = name;
            let mut clean_folder: Option<String> =
                folder_ext.filter(|s| !s.is_empty()).map(str::to_string);
            if let Some(ne) = name_ext {
                if let Some((sub_dir, base_name)) = ne.rsplit_once(['/', '\\']) {
                    clean_name = base_name;
                    if !sub_dir.is_empty() {
                        clean_folder = Some(match clean_folder {
                            Some(cf) => format!("{cf}/{sub_dir}"),
                            None => sub_dir.to_string(),
                        });
                    }
                } else {
                    clean_name = ne;
                    if clean_folder.is_none()
                        && let Some(f) = folder_nonempty
                        && folder_ext.is_none()
                    {
                        clean_folder = Some(f.to_string());
                    }
                }
            }
            if clean_name.trim().is_empty() {
                return Err(crate::library_index::LibError::BadArgument(
                    "empty song name".to_string(),
                ));
            }
            let rel = crate::library_index::save_song(
                &ext.root,
                app_data_dir,
                clean_name,
                code,
                clean_folder.as_deref(),
            )?;
            return Ok(format_ext_rel(&ext.label, &rel));
        }
    }
    crate::library_index::save_song(&scope.lib_root, app_data_dir, name, code, folder)
}

/// Save agent-supplied code as a named song in the library.
pub(super) fn tool_save_song(
    input: &serde_json::Value,
    state: &AppState,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> ToolResult {
    let name = req_str(input, "name")?;
    let code = req_str(input, "code")?;
    let folder = input["folder"].as_str();
    let scope = AiLibraryScope::from_state(state);
    let rel = save_scoped_song(&scope, state.app_data_dir().as_deref(), name, code, folder)?;
    emit_library_changed(event_tx, &rel);
    Ok(ToolOutcome::ok(
        format!("saved @{rel}"),
        format!(
            "Saved '{name}' to your library at @{rel} (prior version snapshotted; undo from the file's history)."
        ),
    ))
}

/// Save the CURRENT editor buffer as a named song.
pub(super) fn tool_save_current_as(
    input: &serde_json::Value,
    state: &AppState,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> ToolResult {
    let name = req_str(input, "name")?;
    let folder = input["folder"].as_str();
    let code = current_document(state)?;
    let scope = AiLibraryScope::from_state(state);
    let rel = save_scoped_song(&scope, state.app_data_dir().as_deref(), name, &code, folder)?;
    emit_library_changed(event_tx, &rel);
    Ok(ToolOutcome::ok(
        format!("saved @{rel}"),
        format!("Saved the current song as '{name}' at @{rel}."),
    ))
}

pub(super) fn tool_rename_song(
    input: &serde_json::Value,
    state: &AppState,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> ToolResult {
    let path = req_str(input, "path")?;
    let new_name = req_str(input, "new_name")?;
    let scope = AiLibraryScope::from_state(state);
    let rel = if let Some(ext) = &scope.ext
        && let Some(ext_path) = strip_ext_prefix(path, &ext.label)
    {
        let clean_new = strip_ext_prefix(new_name, &ext.label).unwrap_or(new_name);
        let renamed = crate::library_index::rename_song(&ext.root, ext_path, clean_new)?;
        format_ext_rel(&ext.label, &renamed)
    } else {
        crate::library_index::rename_song(&scope.lib_root, path, new_name)?
    };
    emit_library_changed(event_tx, &rel);
    Ok(ToolOutcome::ok(
        format!("renamed to @{rel}"),
        format!("Renamed to '{new_name}' — now at @{rel}."),
    ))
}

pub(super) fn tool_move_song(
    input: &serde_json::Value,
    state: &AppState,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> ToolResult {
    let path = req_str(input, "path")?;
    let folder = req_str(input, "folder")?;
    let scope = AiLibraryScope::from_state(state);
    let rel = if let Some(ext) = &scope.ext {
        match (
            strip_ext_prefix(path, &ext.label),
            strip_ext_prefix(folder, &ext.label),
        ) {
            (Some(ext_from), Some(ext_dest)) => {
                let moved = crate::library_index::move_song_between(
                    &ext.root, ext_from, &ext.root, ext_dest,
                )?;
                format_ext_rel(&ext.label, &moved)
            }
            (Some(ext_from), None) => {
                let moved = crate::library_index::move_song_between(
                    &ext.root, ext_from, &ext.root, folder,
                )?;
                format_ext_rel(&ext.label, &moved)
            }
            (None, Some(ext_dest)) => {
                let moved = crate::library_index::move_song_between(
                    &scope.lib_root,
                    path,
                    &ext.root,
                    ext_dest,
                )?;
                format_ext_rel(&ext.label, &moved)
            }
            (None, None) => crate::library_index::move_song(&scope.lib_root, path, folder)?,
        }
    } else {
        crate::library_index::move_song(&scope.lib_root, path, folder)?
    };
    emit_library_changed(event_tx, &rel);
    Ok(ToolOutcome::ok(
        format!("moved to @{rel}"),
        format!("Moved to @{rel}."),
    ))
}

pub(super) fn tool_new_folder(
    input: &serde_json::Value,
    state: &AppState,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> ToolResult {
    let path = req_str(input, "path")?;
    let scope = AiLibraryScope::from_state(state);
    let rel = if let Some(ext) = &scope.ext
        && let Some(ext_rel) = strip_ext_prefix(path, &ext.label)
    {
        if ext_rel.is_empty() {
            return Err(ToolErr::bad_argument(
                "provide a subfolder name under the attached folder",
            ));
        }
        let created = crate::library_index::create_folder(&ext.root, ext_rel)?;
        format_ext_rel(&ext.label, &created)
    } else {
        crate::library_index::create_folder(&scope.lib_root, path)?
    };
    emit_library_changed(event_tx, &rel);
    Ok(ToolOutcome::ok(
        format!("created @{rel}"),
        format!("Created folder @{rel}."),
    ))
}

/// Report the sounds currently playable (synths, drums, GM instruments, and
/// any user-loaded sample banks) so the agent picks names that actually exist.
pub(super) fn tool_list_sounds(state: &AppState) -> ToolResult {
    let text =
        serde_json::to_string_pretty(&crate::sounds::sound_catalog(state)).map_err(ToolErr::io)?;
    Ok(ToolOutcome::ok("sound catalog", text))
}

/// Report the DSL method/function/keyword surface the validator accepts, so the
/// agent uses real names instead of guessing. Backed by the generated
/// `dsl-surface.json` (ground truth = `docs/STRUDEL_RS_SUPPORTED.md`).
pub(super) fn tool_list_methods(input: &serde_json::Value) -> ToolResult {
    let kind = input["kind"].as_str();
    let category = input["category"].as_str();
    Ok(ToolOutcome::ok(
        "method listing",
        strudel::methods_listing(kind, category),
    ))
}

/// Resolve which generator to run. Models (small local ones especially) fill the
/// specific param (`genre`, `hex`, `motif`, …) but often omit the `generator`
/// discriminator because it feels redundant — so infer it from what's present,
/// defaulting to `genre` (the overwhelmingly common request).
fn infer_generator(input: &serde_json::Value) -> &'static str {
    if let Some(g) = input["generator"].as_str() {
        return match g {
            "infinity" => "infinity",
            "hexbeat" => "hexbeat",
            "numerals" => "numerals",
            "palindrome" => "palindrome",
            "automaton" => "automaton",
            _ => "genre",
        };
    }
    let has = |k: &str| !input[k].is_null();
    if has("hex") {
        "hexbeat"
    } else if has("motif") {
        "palindrome"
    } else if has("numerals") {
        "numerals"
    } else if has("rule") || has("gens") {
        "automaton"
    } else if has("genre") {
        "genre"
    } else if has("count") || has("root") {
        "infinity"
    } else {
        "genre"
    }
}

/// Generate ready-to-play strudel code from an algorithmic-composition
/// primitive (`cycletron_gen`). Returns complete `.strudel` source the agent
/// can then validate / play / edit. Missing params fall back to the same
/// defaults as the `gen-pattern` CLI.
pub(super) fn tool_generate_pattern(input: &serde_json::Value) -> ToolResult {
    let generator = infer_generator(input);

    let code = match generator {
        "genre" => {
            let genre = input["genre"].as_str().unwrap_or("house");
            let seed = input["seed"].as_u64().unwrap_or(7);
            cycletron_gen::compose::by_name(genre, seed)
                .map_err(ToolErr::bad_argument)
                .map(|piece| {
                    let code = piece.to_strudel();
                    // Family names and aliases route to one flagship — say so, and
                    // name the siblings, so "trance" → uplifting-trance is a
                    // visible choice rather than a silent collapse.
                    let requested = genre.trim().to_ascii_lowercase().replace([' ', '_'], "-");
                    match cycletron_gen::spec::find(genre) {
                        Some(spec) if spec.name != requested => {
                            let siblings: Vec<String> = cycletron_gen::map::families()
                                .iter()
                                .find(|f| f.genres.iter().any(|g| g.name == spec.name))
                                .map(|f| {
                                    f.genres
                                        .iter()
                                        .filter(|g| g.name != spec.name)
                                        .map(|g| g.name.clone())
                                        .collect()
                                })
                                .unwrap_or_default();
                            let others = if siblings.is_empty() {
                                String::new()
                            } else {
                                format!("; the map also has: {}", siblings.join(", "))
                            };
                            format!("// routed '{requested}' → {}{others}\n{code}", spec.name)
                        }
                        _ => code,
                    }
                })?
        }
        "infinity" => {
            let count = opt_usize(input, "count", 16);
            let root = input["root"].as_i64().unwrap_or(60) as i32;
            cycletron_gen::infinity(count, root)
        }
        "hexbeat" => {
            let hex = input["hex"].as_str().unwrap_or("a4f2");
            cycletron_gen::hexbeat(hex).map_err(ToolErr::bad_argument)?
        }
        "numerals" => {
            let key = input["key"].as_str().unwrap_or("C");
            let numerals = input["numerals"].as_str().unwrap_or("ii V I vi");
            cycletron_gen::numerals(key, numerals).map_err(ToolErr::bad_argument)?
        }
        "palindrome" => {
            let motif = input["motif"].as_str().unwrap_or("c4 e4 g4 b4");
            cycletron_gen::palindrome(motif)
        }
        "automaton" => {
            let rule = input["rule"].as_u64().unwrap_or(90).min(255) as u8;
            let width = opt_usize(input, "width", 8);
            let gens = opt_usize(input, "gens", 4);
            cycletron_gen::automaton(rule, width, gens).map_err(ToolErr::bad_argument)?
        }
        other => {
            return Err(ToolErr::bad_argument(format!(
                "unknown generator '{other}'; supported: genre, infinity, hexbeat, numerals, palindrome, automaton"
            )));
        }
    };
    Ok(ToolOutcome::ok(format!("generated ({generator})"), code))
}

pub(super) fn tool_genre_recipe(input: &serde_json::Value, state: &AppState) -> ToolResult {
    let recipes = state.recipes.lock();
    if recipes.is_empty() {
        return Ok(ToolOutcome::failed(
            ToolCategory::NotFound,
            "No genre recipes are loaded yet (corpus/genres/ is empty).",
        ));
    }

    let query = input["genre"].as_str().unwrap_or("").trim();
    if query.is_empty() {
        // List mode.
        let mut s = String::from("Genre recipes available (call genre_recipe with one):\n");
        for r in recipes.iter() {
            let bpm = r
                .bpm
                .map(|(lo, hi)| format!(" [{lo:.0}–{hi:.0} BPM]"))
                .unwrap_or_default();
            let sig = r.signature.as_deref().unwrap_or("");
            s.push_str(&format!("- {}{bpm} — {sig}\n", r.genre));
        }
        return Ok(ToolOutcome::ok(
            format!("{} recipe(s) available", recipes.len()),
            s,
        ));
    }

    let matches: Vec<_> = recipes.iter().filter(|r| r.matches(query)).collect();
    if matches.is_empty() {
        let names: Vec<&str> = recipes.iter().map(|r| r.genre.as_str()).collect();
        return Ok(ToolOutcome::failed(
            ToolCategory::NotFound,
            format!(
                "No recipe matches '{query}'. Recipes exist for: {}. For a full piece in \
                 any other genre, call generate_pattern with genre='{query}'.",
                names.join(", ")
            ),
        ));
    }
    let names: Vec<&str> = matches.iter().map(|r| r.genre.as_str()).collect();
    Ok(ToolOutcome::ok(
        format!("recipe: {}", names.join(", ")),
        matches
            .iter()
            .map(|r| format_recipe(r))
            .collect::<Vec<_>>()
            .join("\n\n---\n\n"),
    ))
}

/// Render a recipe as agent-readable markdown-ish text: constraints header,
/// then each section's prose + playable fragments, then sources.
fn format_recipe(r: &cycletron_corpus::Recipe) -> String {
    use std::fmt::Write;
    let mut s = String::new();

    let aliases = if r.aliases.is_empty() {
        String::new()
    } else {
        format!(" ({})", r.aliases.join(", "))
    };
    let _ = writeln!(s, "# {}{aliases}", r.genre);
    if let Some(sig) = &r.signature {
        let _ = writeln!(s, "{sig}");
    }
    let mut facts: Vec<String> = Vec::new();
    if let Some((lo, hi)) = r.bpm {
        facts.push(format!("BPM {lo:.0}–{hi:.0}"));
    }
    if let Some(sw) = r.swing {
        facts.push(format!("swing {sw}"));
    }
    if !r.scales.is_empty() {
        facts.push(format!("scales: {}", r.scales.join(", ")));
    }
    if !r.key_sounds.is_empty() {
        facts.push(format!("sounds: {}", r.key_sounds.join(", ")));
    }
    if !facts.is_empty() {
        let _ = writeln!(s, "{}", facts.join(" · "));
    }
    if !r.artists.is_empty() {
        let _ = writeln!(s, "Artists: {}", r.artists.join(", "));
    }

    for sec in &r.sections {
        let _ = writeln!(s, "\n## {}", sec.title);
        if !sec.prose.is_empty() {
            let _ = writeln!(s, "{}", sec.prose);
        }
        for frag in &sec.fragments {
            let _ = writeln!(s, "```strudel\n{}\n```", frag.code);
        }
    }

    if !r.sources.is_empty() {
        let _ = writeln!(s, "\nSources: {}", r.sources.join(", "));
    }
    s
}

#[cfg(test)]
mod generator_inference_tests {
    use super::infer_generator;
    use serde_json::json;

    #[test]
    fn infers_generator_from_the_param_present() {
        // The failure the local-model eval caught: genre set, discriminator omitted.
        assert_eq!(infer_generator(&json!({"genre": "acid-house"})), "genre");
        assert_eq!(infer_generator(&json!({"hex": "a4f2"})), "hexbeat");
        assert_eq!(infer_generator(&json!({"motif": "c4 e4 g4"})), "palindrome");
        assert_eq!(infer_generator(&json!({"numerals": "ii V I"})), "numerals");
        assert_eq!(infer_generator(&json!({"rule": 90})), "automaton");
        assert_eq!(infer_generator(&json!({"count": 16})), "infinity");
        // explicit discriminator still wins; empty defaults to genre.
        assert_eq!(infer_generator(&json!({"generator": "hexbeat"})), "hexbeat");
        assert_eq!(infer_generator(&json!({})), "genre");
    }
}

#[cfg(test)]
mod active_folder_scoping_tests {
    use super::*;
    use serde_json::json;

    fn sink() -> mpsc::UnboundedSender<AgentEvent> {
        let (tx, _rx) = mpsc::unbounded_channel();
        tx
    }

    #[test]
    fn ai_tools_scope_to_library_root_and_active_attached_folder_only() {
        let tmp = tempfile::tempdir().unwrap();
        let lib_root = tmp.path().join("PrimaryLib");
        let active_ext = tmp.path().join("ClubSet");
        let other_ext = tmp.path().join("PrivateVault");

        std::fs::create_dir_all(lib_root.join("Packs/demo")).unwrap();
        std::fs::create_dir_all(active_ext.join("Packs/hidden")).unwrap();
        std::fs::create_dir_all(&other_ext).unwrap();

        std::fs::write(
            lib_root.join("home_groove.strudel"),
            "setbpm(120)\ns(\"bd*4\")",
        )
        .unwrap();
        std::fs::write(lib_root.join("Packs/demo/pack_song.strudel"), "s(\"hh*8\")").unwrap();
        std::fs::write(
            active_ext.join("opener.strudel"),
            "setbpm(132)\ns(\"bd*4 cp*2\")",
        )
        .unwrap();
        std::fs::write(
            active_ext.join("not_a_pattern.js"),
            "export const token = 'secret';",
        )
        .unwrap();
        std::fs::write(
            active_ext.join("Packs/hidden/ignored.strudel"),
            "s(\"sd*2\")",
        )
        .unwrap();
        std::fs::write(
            other_ext.join("unrelated_secret.strudel"),
            "setbpm(140)\ns(\"bd*8\")",
        )
        .unwrap();

        let state = AppState::new();
        {
            let mut lib = state.library.lock();
            lib.root = lib_root.clone();
            lib.folders = vec![active_ext.clone(), other_ext.clone()];
        }
        // Currently open song lives inside `ClubSet`.
        state.session.lock().load_code(
            "s(\"bd*4 cp*2\")".into(),
            Some(active_ext.join("opener.strudel")),
        );
        state.reset_read_budget();

        // 1. list_library includes PrimaryLib + ClubSet, excludes PrivateVault, Packs/, and non-pattern .js.
        let listed = tool_list_library(&json!({}), &state).unwrap();
        assert!(listed.ok);
        assert!(
            listed.text.contains("@home_groove.strudel"),
            "{}",
            listed.text
        );
        assert!(
            listed.text.contains("@[ClubSet]/opener.strudel"),
            "{}",
            listed.text
        );
        assert!(!listed.text.contains("unrelated_secret"), "{}", listed.text);
        assert!(!listed.text.contains("PrivateVault"), "{}", listed.text);
        assert!(!listed.text.contains("pack_song"), "{}", listed.text);
        assert!(!listed.text.contains("ignored.strudel"), "{}", listed.text);
        assert!(!listed.text.contains("not_a_pattern"), "{}", listed.text);

        // 2. search_library finds songs in ClubSet and excludes PrivateVault.
        let searched = tool_search_library(&json!({"bpm_min": 130.0}), &state).unwrap();
        assert!(searched.ok);
        assert!(searched.text.contains("@[ClubSet]/opener.strudel"));
        assert!(!searched.text.contains("unrelated_secret"));

        // 3. read_song resolves @[ClubSet]/opener.strudel and fallback opener.strudel,
        //    charges read budget, and refuses non-pattern .js, Packs/, and PrivateVault.
        let read_prefixed =
            tool_read_song(&json!({"path": "@[ClubSet]/opener.strudel"}), &state).unwrap();
        assert!(read_prefixed.ok);
        assert!(read_prefixed.text.contains("cp*2"));

        let read_fallback = tool_read_song(&json!({"path": "opener.strudel"}), &state).unwrap();
        assert!(read_fallback.ok);
        assert_eq!(state.read_budget.lock().0, 2);

        assert!(tool_read_song(&json!({"path": "@[ClubSet]/not_a_pattern.js"}), &state).is_err());
        assert!(
            tool_read_song(
                &json!({"path": "@[ClubSet]/Packs/hidden/ignored.strudel"}),
                &state
            )
            .is_err()
        );
        assert!(
            tool_read_song(
                &json!({"path": "@[PrivateVault]/unrelated_secret.strudel"}),
                &state
            )
            .is_err()
        );
        assert!(
            tool_read_song(
                &json!({"path": other_ext.join("unrelated_secret.strudel").to_str().unwrap()}),
                &state
            )
            .is_err()
        );

        // 4. save_song & save_current_as with omitted folder save into active `ClubSet`;
        //    explicit unprefixed folder saves into `PrimaryLib`.
        let tx = sink();
        let saved_ext = tool_save_song(
            &json!({"name": "Peak Time", "code": "s(\"bd*4 hh*8\")"}),
            &state,
            &tx,
        )
        .unwrap();
        assert!(saved_ext.ok);
        assert!(saved_ext.summary.contains("@[ClubSet]/peak-time.strudel"));
        assert!(active_ext.join("peak-time.strudel").is_file());

        let saved_cur = tool_save_current_as(&json!({"name": "Opener VIP"}), &state, &tx).unwrap();
        assert!(saved_cur.ok);
        assert!(saved_cur.summary.contains("@[ClubSet]/opener-vip.strudel"));
        assert!(active_ext.join("opener-vip.strudel").is_file());

        let saved_lib = tool_save_song(
            &json!({"name": "Home Sketch", "code": "s(\"sd*2\")", "folder": "ideas"}),
            &state,
            &tx,
        )
        .unwrap();
        assert!(saved_lib.ok);
        assert_eq!(saved_lib.summary, "saved @ideas/home-sketch.strudel");
        assert!(lib_root.join("ideas/home-sketch.strudel").is_file());

        // 5. new_folder, rename_song, and move_song under @[ClubSet].
        let mkdir_out =
            tool_new_folder(&json!({"path": "@[ClubSet]/encores"}), &state, &tx).unwrap();
        assert!(mkdir_out.ok);
        assert!(active_ext.join("encores").is_dir());

        let ren_out = tool_rename_song(
            &json!({"path": "@[ClubSet]/peak-time.strudel", "new_name": "Closing Track"}),
            &state,
            &tx,
        )
        .unwrap();
        assert!(ren_out.ok);
        assert!(active_ext.join("closing-track.strudel").is_file());

        let mov_out = tool_move_song(
            &json!({"path": "@[ClubSet]/closing-track.strudel", "folder": "@[ClubSet]/encores"}),
            &state,
            &tx,
        )
        .unwrap();
        assert!(mov_out.ok);
        assert!(active_ext.join("encores/closing-track.strudel").is_file());

        // 6. Switching the open file back to PrimaryLib hides ClubSet from the AI too.
        state.session.lock().load_code(
            "s(\"bd*4\")".into(),
            Some(lib_root.join("home_groove.strudel")),
        );
        let listed_home = tool_list_library(&json!({}), &state).unwrap();
        assert!(listed_home.text.contains("@home_groove.strudel"));
        assert!(!listed_home.text.contains("ClubSet"));
        assert!(!listed_home.text.contains("PrivateVault"));
    }
}
