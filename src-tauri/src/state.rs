use crate::files::Recents;
use crate::library::{self, LibrarySettings};
use crate::settings::{DEFAULT_TEMPO, UserSettings};
use cycletron_agent::{ClaudeClient, CodexClient, LlmProvider, OpenAiClient};
use cycletron_core::session::Session;
use cycletron_corpus::{InMemoryCorpusIndex, Recipe};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// On-disk locations for the bulk and curated Strudel corpora.
#[derive(Debug, Clone)]
pub struct CorpusPaths {
    pub bulk: PathBuf,
    pub curated: Option<PathBuf>,
}

impl Default for CorpusPaths {
    fn default() -> Self {
        Self {
            bulk: PathBuf::from("../strudel-corpus"),
            curated: Some(PathBuf::from("corpus")),
        }
    }
}

/// Shared application state managed by Tauri.
/// Audio is handled by the WASM REPL in the frontend — the backend
/// only manages AI, corpus, and session state.
pub struct AppState {
    pub corpus_paths: Mutex<CorpusPaths>,
    pub session: Mutex<Session>,
    pub corpus: Mutex<Option<InMemoryCorpusIndex>>,
    /// Active LLM backend. Boxed behind the [`LlmProvider`] trait so the
    /// selected provider (Claude, Grok, OpenAI-compatible, local) is swappable
    /// without the rest of the app knowing which one is live.
    pub agent_client: Mutex<Option<Arc<dyn LlmProvider>>>,
    pub recents: Mutex<Recents>,
    /// User library settings (root path for the in-app file explorer).
    pub library: Mutex<LibrarySettings>,
    /// User-editable preferences overlay (settings.json).
    pub user_settings: Mutex<UserSettings>,
    /// App data directory (for recents.json + session.json).
    /// Populated during `initialize_with_dir` after Tauri hands us the resolved path.
    pub app_data_dir: Mutex<Option<PathBuf>>,
    /// Timestamp of the last successful autosave. Populated/read by persistence.
    pub last_autosave: Mutex<Option<std::time::Instant>>,
    /// Sample bank names the frontend has loaded from the user's disk (so the
    /// agent's `list_sounds` tool can report which custom sounds are playable).
    pub loaded_sample_banks: Mutex<Vec<String>>,
    /// Banks of the active downloadable sample set, split pitched vs
    /// one-shots (empty when the bundled set is active or the active set
    /// isn't downloaded). Layered into the agent's sound catalog. Populated
    /// at startup and kept fresh by the `sample_sets` download/remove
    /// commands + settings changes.
    pub active_set_banks: Mutex<crate::sample_sets::ActiveSetBanks>,
    /// The active sample set's manifests for offline renders (`export_audio`,
    /// the agent's `hear_pattern`). Resolved alongside `active_set_banks` by
    /// `sample_sets::refresh_bank_names`; None until the first refresh or
    /// when the active set is not downloaded.
    pub sample_paths: Mutex<Option<cycletron_render::SampleSetPaths>>,
    /// Genre recipes loaded from `<corpus>/genres/*.md` — the knowledge base
    /// behind the `genre_recipe` tool.
    pub recipes: Mutex<Vec<Recipe>>,
    /// Per-turn library read budget `(files, bytes)` — bounds how much of the
    /// user's own files `read_song` can send to the model in one turn, so a
    /// broad library root can't be dumped to a cloud provider. Reset each turn.
    pub read_budget: Mutex<(usize, usize)>,
    /// Per-user-message write-path bookkeeping: review budget, review cache,
    /// and the last successfully reviewed code so `play_pattern` can omit
    /// re-emitting a full document after a gate.
    pub agent_write: Mutex<AgentWriteState>,
    /// Rewrite cap and note framing; see [`AgentPolicy`].
    pub agent_policy: Mutex<AgentPolicy>,
    /// True while `send_message` is running the agent loop. A second send is
    /// refused, and so is clearing the session under the run.
    pub agent_running: std::sync::atomic::AtomicBool,
    /// Cancellation channel for the active `send_message` turn.
    pub agent_cancel: tokio::sync::watch::Sender<bool>,
    /// Files explicitly authorized for reading outside `library_root` via OS
    /// dialogs, CLI arguments, file associations, drag-drop, recents, or session restore.
    pub authorized_reads: Mutex<HashSet<PathBuf>>,
    /// Files explicitly authorized for writing outside `library_root` via OS
    /// save dialogs or opened show files.
    pub authorized_writes: Mutex<HashSet<PathBuf>>,
    /// Directories explicitly authorized via OS folder dialogs or folder drag-drop.
    pub authorized_dirs: Mutex<HashSet<PathBuf>>,
    /// Enclosing directories of authorized `.show.toml` files where sibling
    /// `.strudel` / `.js` songs may be read during live show playback.
    pub authorized_song_dirs: Mutex<HashSet<PathBuf>>,
    /// Interrupted `.wav.part` files discovered by `recording_orphans`.
    pub authorized_orphan_parts: Mutex<HashSet<PathBuf>>,
    /// Cold-start / early `RunEvent::Opened` file paths queued until `boot.ts`
    /// drains them via `take_launch_files`.
    pub launch_files: Mutex<LaunchFilesState>,
    /// Currently open `.show.toml` path, tracked from session restore, autosave,
    /// and Show Pane reads/writes so AI library tools can scope to its folder
    /// when no song file is open in the main editor.
    pub active_show_path: Mutex<Option<PathBuf>>,
}

#[derive(Debug, Default)]
pub struct LaunchFilesState {
    pub pending: Vec<String>,
    pub taken: bool,
}

/// Agent write-path state that survives across tool calls within (and between)
/// user messages. `review_calls` is reset every agent run; the last-reviewed
/// buffer is kept so a later "play that" doesn't force a full rewrite.
#[derive(Debug, Default, Clone)]
pub struct AgentWriteState {
    /// How many non-cached `review_pattern` calls have run this user message.
    pub review_calls: usize,
    /// How many `hear_pattern` renders have run this user message.
    pub hear_calls: usize,
    /// Applied rewrites per section / track / binding id this user message
    /// (lower-cased, without `@`). The rewrite cap in [`AgentPolicy`] reads it.
    pub rewrites: std::collections::HashMap<String, usize>,
    /// The most recent review, served again for identical code. Its buffer is
    /// playable via `play_pattern` with no `code` argument only when it passed.
    pub last_review: Option<LastReview>,
    /// One-shot write-kind stamp for telemetry (set by a tool, taken by the
    /// agent loop when recording the event).
    pub pending_write_kind: Option<String>,
    /// True if this user message already called list_sections / list_parts.
    /// Full `play_pattern({code})` after structure listing is the #1 latency
    /// footgun (telemetry: list_sections → 34k-char play ×2 ≈ 9 min).
    pub listed_structure: bool,
}

/// One review: the code it looked at, keyed by hash, and what it said.
#[derive(Debug, Clone)]
pub struct LastReview {
    pub hash: u64,
    pub code: String,
    pub result: cycletron_core::types::ToolOutcome,
}

impl LastReview {
    pub fn new(code: String, result: cycletron_core::types::ToolOutcome) -> Self {
        Self {
            hash: crate::agent_loop::code_hash(&code),
            code,
            result,
        }
    }
}

/// Hard cap on real (non-cached) `review_pattern` calls per user message.
/// Prompt says gate once + re-gate once after fixes; thrash beyond that is pure
/// latency (telemetry: one run paid for 7 full-song reviews).
pub const MAX_REVIEWS_PER_RUN: usize = 2;

/// Hard cap on `hear_pattern` renders per user message: each one renders the
/// mix and every stem (seconds of CPU), and a second listen after a fix is
/// all a mix decision needs.
pub const MAX_HEARS_PER_RUN: usize = 2;

/// Applied rewrites of the same section / track / binding allowed per user
/// message. The thrash signature in telemetry was one request rewriting
/// `drop2` three times and `drop` twice (~15k chars streamed) with no warning
/// driving it — after two takes the model should play what it has and let the
/// user judge.
pub const MAX_REWRITES_PER_TARGET: usize = 2;

/// The agent's write policy. Production runs the defaults; the headless eval
/// flips them to compare guardrails against leeway on the same prompts.
#[derive(Debug, Clone, Copy)]
pub struct AgentPolicy {
    /// Applied rewrites of one target allowed per request; `usize::MAX` = none.
    pub rewrite_cap: usize,
    /// Tell the model (prompt + review text) that `[note]` findings are
    /// observations to report, not defects to rewrite for.
    pub advisory_notes: bool,
}

impl Default for AgentPolicy {
    fn default() -> Self {
        Self {
            rewrite_cap: MAX_REWRITES_PER_TARGET,
            advisory_notes: true,
        }
    }
}

#[cfg(test)]
impl AgentPolicy {
    /// No cap, no advisory framing — the pre-guardrail behaviour, for the eval.
    pub const LEEWAY: Self = Self {
        rewrite_cap: usize::MAX,
        advisory_notes: false,
    };
}

/// Full `play_pattern` rewrites above this size, after list_sections/list_parts
/// in the same request, are blocked unless `force: true`.
pub const FULL_REWRITE_GUARD_CHARS: usize = 4_000;

impl AppState {
    pub fn new() -> Self {
        let session = Session::new(DEFAULT_TEMPO);

        Self {
            corpus_paths: Mutex::new(CorpusPaths::default()),
            session: Mutex::new(session),
            corpus: Mutex::new(None),
            agent_client: Mutex::new(None),
            recents: Mutex::new(Recents::new()),
            library: Mutex::new(LibrarySettings {
                schema_version: crate::library::LIBRARY_SCHEMA_VERSION,
                root: PathBuf::new(),
                folders: Vec::new(),
            }),
            user_settings: Mutex::new(UserSettings::default()),
            app_data_dir: Mutex::new(None),
            last_autosave: Mutex::new(None),
            loaded_sample_banks: Mutex::new(Vec::new()),
            active_set_banks: Mutex::new(crate::sample_sets::ActiveSetBanks::default()),
            sample_paths: Mutex::new(None),
            recipes: Mutex::new(Vec::new()),
            read_budget: Mutex::new((0, 0)),
            agent_write: Mutex::new(AgentWriteState::default()),
            agent_policy: Mutex::new(AgentPolicy::default()),
            agent_running: std::sync::atomic::AtomicBool::new(false),
            agent_cancel: tokio::sync::watch::channel(false).0,
            authorized_reads: Mutex::new(HashSet::new()),
            authorized_writes: Mutex::new(HashSet::new()),
            authorized_dirs: Mutex::new(HashSet::new()),
            authorized_song_dirs: Mutex::new(HashSet::new()),
            authorized_orphan_parts: Mutex::new(HashSet::new()),
            launch_files: Mutex::new(LaunchFilesState::default()),
            active_show_path: Mutex::new(None),
        }
    }

    /// Clear any previous cancellation flag at the start of a new turn.
    pub fn reset_agent_cancel(&self) {
        let _ = self.agent_cancel.send_replace(false);
    }

    /// Subscribe to cancellation for the current agent turn.
    pub fn subscribe_agent_cancel(&self) -> tokio::sync::watch::Receiver<bool> {
        self.agent_cancel.subscribe()
    }

    /// Signal the running agent turn to stop. Returns `true` if a turn was running.
    pub fn cancel_agent(&self) -> bool {
        if self.agent_running.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = self.agent_cancel.send_replace(true);
            true
        } else {
            false
        }
    }

    /// Start a fresh per-turn library read budget.
    pub fn reset_read_budget(&self) {
        *self.read_budget.lock() = (0, 0);
    }

    /// Start a fresh per-user-message review budget. Keeps the last-reviewed
    /// buffer so a clean review can be played without re-emitting code.
    pub fn reset_agent_write_run(&self) {
        let mut w = self.agent_write.lock();
        w.review_calls = 0;
        w.hear_calls = 0;
        w.rewrites.clear();
        w.listed_structure = false;
    }

    /// Forget the last review. Called when the document changed under it.
    pub fn forget_review(&self) {
        self.agent_write.lock().last_review = None;
    }

    pub fn mark_listed_structure(&self) {
        self.agent_write.lock().listed_structure = true;
    }

    pub fn listed_structure(&self) -> bool {
        self.agent_write.lock().listed_structure
    }

    /// The last reviewed code, if that review passed.
    pub fn last_reviewed_code(&self) -> Option<String> {
        self.agent_write
            .lock()
            .last_review
            .as_ref()
            .filter(|r| r.result.ok)
            .map(|r| r.code.clone())
    }

    /// Stamp a write-kind label the agent loop will attach to the next telemetry
    /// event for this tool call (e.g. `review_cache`, `reuse`).
    pub fn stamp_write_kind(&self, kind: &str) {
        self.agent_write.lock().pending_write_kind = Some(kind.to_string());
    }

    /// Take and clear any pending write-kind stamp.
    pub fn take_write_kind(&self) -> Option<String> {
        self.agent_write.lock().pending_write_kind.take()
    }

    /// Account one `read_song` against this turn's egress budget. Returns an
    /// error (and does NOT charge the budget) when the read would exceed the
    /// per-turn file-count or byte ceiling — the caller then refuses the read so
    /// the content never leaves the machine.
    pub fn account_read(&self, bytes: usize) -> Result<(), String> {
        let mut b = self.read_budget.lock();
        if b.0 >= crate::library_index::MAX_READ_FILES_PER_TURN {
            return Err(format!(
                "Read limit reached: {} songs already opened this turn. Be selective about which \
                 song you open, or ask the user to narrow it down.",
                crate::library_index::MAX_READ_FILES_PER_TURN
            ));
        }
        if b.1 + bytes > crate::library_index::MAX_READ_BYTES_PER_TURN {
            return Err(format!(
                "Read size budget reached (~{} KB of library content this turn). Open fewer or \
                 smaller songs.",
                crate::library_index::MAX_READ_BYTES_PER_TURN / 1024
            ));
        }
        b.0 += 1;
        b.1 += bytes;
        Ok(())
    }

    /// Initialize corpus, Claude client, and load persisted state from disk.
    /// `data_dir` is the Tauri-resolved per-app data directory.
    pub fn initialize(&self, data_dir: PathBuf) -> anyhow::Result<()> {
        *self.app_data_dir.lock() = Some(data_dir.clone());
        // Debug: keys go to `{data_dir}/provider-keys.json` (no keychain prompts).
        // Release: OS keychain. Must run before any get_key/set_key.
        crate::secrets::init(&data_dir);
        crate::xai_oauth::init(&data_dir);
        crate::codex_oauth::init(&data_dir);

        // User settings overlay first so the rest of init sees the merged config.
        let user = UserSettings::load(&data_dir);

        self.session.lock().tempo = user.default_tempo();
        *self.user_settings.lock() = user;

        // Corpus + genre recipes — the agent's knowledge base. A broken corpus
        // shouldn't stop the app; the AI just searches less.
        if let Err(e) = self.load_knowledge() {
            tracing::warn!("corpus failed to load: {e}");
        }

        // AI backend, built from the active provider profile + its keychain key.
        let client = self.build_agent_client();
        if client.is_none() {
            tracing::warn!("no AI provider configured — AI features disabled");
        }
        *self.agent_client.lock() = client;

        // Recents
        let mut recents = Recents::load(&data_dir);
        recents.prune_missing();
        for entry in &recents.entries {
            self.authorize_read(entry);
        }
        *self.recents.lock() = recents;

        // Seed previously open song / show paths from persisted session snapshot.
        if let Some(snap) = crate::persistence::load_snapshot(&data_dir) {
            if let Some(fp) = &snap.file_path {
                self.authorize_read(fp);
            }
            if let Some(sp) = snap.show_path.as_deref().filter(|s| !s.is_empty()) {
                let sp_pb = PathBuf::from(sp);
                self.authorize_read(&sp_pb);
                *self.active_show_path.lock() = Some(sp_pb);
            }
        }

        // Library: load settings or fall back to {app_data_dir}/library.
        // Only seed Demos/ when using the default app-data library or when the
        // folder already carries `.cycletron-demos`. Attached folders are left
        // untouched on startup.
        let settings = LibrarySettings::load_or_default(&data_dir);
        let def_root = library::default_root(&data_dir);
        let is_default_root = settings.root == def_root
            || (library::normalize_path(&settings.root).is_some()
                && library::normalize_path(&settings.root) == library::normalize_path(&def_root));
        let should_seed = is_default_root || settings.root.join(".cycletron-demos").is_file();
        if let Err(e) = library::prepare_root_with_options(&settings.root, should_seed) {
            tracing::warn!(
                "could not initialize library at {}: {e}",
                settings.root.display()
            );
        }
        *self.library.lock() = settings;

        Ok(())
    }

    /// (Re)load the corpus index and genre recipes from disk into state. Safe to
    /// call again at runtime — the `reload_corpus` command uses it so regenerated
    /// recipes / edited corpus entries are picked up without restarting the app
    /// (recipes are otherwise read exactly once at startup). Returns the recipe
    /// count for the caller to report. Recipes always reload; a corpus that
    /// fails to load keeps the previous index and returns the error.
    pub fn load_knowledge(&self) -> anyhow::Result<usize> {
        let paths = self.corpus_paths.lock();
        // Relative corpus paths are anchored against the workspace root
        // (one level up from this crate's manifest dir) so `cargo tauri dev` works
        // regardless of the process cwd.
        let corpus_path = resolve_corpus_path(&paths.bulk);
        let curated_path = paths.curated.as_ref().map(|p| resolve_corpus_path(p));
        drop(paths);

        // In a packaged build the compile-time `corpus/` dir isn't on the
        // user's disk. Fall back to the corpus embedded in the binary,
        // materialized once into the app data dir so the on-disk loader (and
        // the agent's search_corpus) still have the curated knowledge base.
        let curated_path = curated_path.and_then(|p| {
            if p.exists() {
                return Some(p);
            }
            let dest = self.app_data_dir()?.join("corpus");
            match crate::demos::export_corpus_assets(&dest) {
                Ok(()) => Some(dest),
                Err(e) => {
                    tracing::warn!("could not export embedded corpus: {e}");
                    None
                }
            }
        });

        let corpus = InMemoryCorpusIndex::load_with_curated(&corpus_path, curated_path.as_deref());

        // Genre recipes live under `<corpus>/genres/` — prefer the curated dir
        // (the repo's hand-gated corpus), falling back to the bulk corpus path.
        let genres_dir = curated_path
            .unwrap_or_else(|| corpus_path.clone())
            .join("genres");
        let recipes = cycletron_corpus::recipes::load_recipes(&genres_dir);
        let n = recipes.len();
        tracing::info!("loaded {n} genre recipe(s) from {}", genres_dir.display());
        *self.recipes.lock() = recipes;
        *self.corpus.lock() = Some(corpus?);
        Ok(n)
    }

    pub fn library_root(&self) -> PathBuf {
        self.library.lock().root.clone()
    }

    pub fn attached_folders(&self) -> Vec<PathBuf> {
        self.library.lock().folders.clone()
    }

    /// Primary library root followed by all attached workspace folders.
    pub fn workspace_roots(&self) -> Vec<PathBuf> {
        let lib = self.library.lock();
        let mut roots = Vec::with_capacity(1 + lib.folders.len());
        if !lib.root.as_os_str().is_empty() {
            roots.push(lib.root.clone());
        }
        roots.extend(lib.folders.iter().cloned());
        roots
    }

    pub fn is_within_workspace(&self, candidate: &Path) -> bool {
        let roots = self.workspace_roots();
        library::within_any(&roots, candidate).is_some()
    }

    pub fn is_workspace_root(&self, candidate: &Path) -> bool {
        let Some(cand_norm) = library::normalize_path(candidate) else {
            return false;
        };
        self.workspace_roots()
            .iter()
            .any(|r| library::normalize_path(r).as_ref() == Some(&cand_norm))
    }

    /// Return the attached workspace folder containing the currently open song
    /// (or active show when no song file is open), if that file lies outside
    /// `library.root` and inside one of `library.folders`.
    pub fn active_attached_folder(&self) -> Option<PathBuf> {
        let active_path = self
            .session
            .lock()
            .file_path
            .clone()
            .or_else(|| self.active_show_path.lock().clone())?;
        let (lib_root, folders) = {
            let lib = self.library.lock();
            (lib.root.clone(), lib.folders.clone())
        };
        if !lib_root.as_os_str().is_empty() && library::within(&lib_root, &active_path) {
            return None;
        }
        folders
            .into_iter()
            .find(|f| f.is_dir() && library::within(f, &active_path))
    }

    /// Rebuild the AI client from the active provider profile + keychain key.
    /// Called after the user changes provider / model / key via Preferences.
    pub fn rebuild_agent_client(&self) {
        let new_client = self.build_agent_client();
        *self.agent_client.lock() = new_client;
    }

    /// Construct the client for the active provider, pulling its key from the
    /// keychain (env fallback) or xAI OAuth for Grok. Returns `None` when the
    /// provider can't run — Anthropic with no key, or an OpenAI-compatible
    /// provider with no base URL.
    fn build_agent_client(&self) -> Option<Arc<dyn LlmProvider>> {
        let (active, profile) = {
            let us = self.user_settings.lock();
            // AI is opt-in: without explicit consent the client is never built,
            // so no provider is contacted regardless of configured keys.
            if !us.ai_consent {
                return None;
            }
            (us.llm.active.clone(), us.llm.active_profile())
        };
        match Self::build_provider_for(&active, &profile, None) {
            Ok(client) => Some(client),
            Err(reason) => {
                tracing::warn!("{reason} — AI disabled");
                None
            }
        }
    }

    /// Build a concrete [`LlmProvider`] for `provider_id` + `profile`, using
    /// `key_override` when supplied (e.g. testing an unsaved key in Preferences)
    /// and falling back to stored OAuth/keychain/env credentials otherwise.
    pub fn build_provider_for(
        provider_id: &str,
        profile: &crate::settings::ProviderProfile,
        key_override: Option<&str>,
    ) -> Result<Arc<dyn LlmProvider>, String> {
        if profile.model.trim().is_empty() {
            return Err(format!("provider '{provider_id}' has no model configured"));
        }
        let key = key_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(std::string::ToString::to_string)
            .or_else(|| resolve_provider_credential(provider_id));

        match profile.codec.as_str() {
            "anthropic" => {
                let key = key.ok_or_else(|| "no API key set for Claude (Anthropic)".to_string())?;
                Ok(Arc::new(ClaudeClient::new(
                    &key,
                    &profile.model,
                    profile.max_tokens,
                )))
            }
            "codex" => {
                let (access, account_id) = crate::codex_oauth::peek_credential()
                    .ok_or_else(|| "not signed in with ChatGPT / Codex OAuth".to_string())?;
                let base = profile.base_url.as_deref();
                Ok(Arc::new(CodexClient::new(
                    &access,
                    &account_id,
                    &profile.model,
                    profile.max_tokens,
                    base,
                )))
            }
            "openai" => {
                let base = profile.base_url.clone().unwrap_or_default();
                if base.trim().is_empty() {
                    return Err(format!(
                        "provider '{provider_id}' has no base URL configured"
                    ));
                }
                Ok(Arc::new(OpenAiClient::new(
                    key.as_deref().unwrap_or(""),
                    &base,
                    &profile.model,
                    profile.max_tokens,
                )))
            }
            other => Err(format!("unknown provider codec '{other}'")),
        }
    }

    pub fn app_data_dir(&self) -> Option<PathBuf> {
        self.app_data_dir.lock().clone()
    }

    /// Grant read (and OS reveal) permission on `path`. If `path` is a
    /// `.show.toml` file, also authorize saving edits back to that `.show.toml`
    /// and reading sibling `.strudel` / `.js` songs in its folder (or bounded pack).
    pub fn authorize_read(&self, path: &Path) {
        let Some(norm) = library::normalize_path(path) else {
            return;
        };
        let is_show = norm
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".show.toml"));
        self.authorized_reads.lock().insert(norm.clone());
        if is_show {
            self.authorized_writes.lock().insert(norm.clone());
            if let Some(parent) = norm.parent().filter(|p| p.parent().is_some()) {
                self.authorized_song_dirs
                    .lock()
                    .insert(parent.to_path_buf());
            }
            if let Ok(Some((pack_dir, _))) = crate::packs::find_show_pack(&norm)
                && let Some(norm_pack) = library::normalize_path(&pack_dir)
            {
                self.authorized_song_dirs.lock().insert(norm_pack);
            }
        }
    }

    /// Grant write and read/reveal permission on `path` (even before `path` exists).
    pub fn authorize_write(&self, path: &Path) {
        let Some(norm) = library::normalize_path(path) else {
            return;
        };
        self.authorized_writes.lock().insert(norm.clone());
        self.authorized_reads.lock().insert(norm);
    }

    /// Grant directory read/write/reveal containment permission on `dir`.
    pub fn authorize_dir(&self, dir: &Path) {
        let Some(norm) = library::normalize_path(dir) else {
            return;
        };
        self.authorized_dirs.lock().insert(norm);
    }

    /// Record an interrupted `.wav.part` file discovered by `recording_orphans`.
    pub fn authorize_orphan_part(&self, part: &Path) {
        if let Some(norm) = library::normalize_path(part) {
            self.authorized_orphan_parts.lock().insert(norm);
        }
    }

    pub fn is_read_authorized(&self, path: &Path) -> bool {
        let Some(norm) = library::normalize_path(path) else {
            return false;
        };
        if self.authorized_reads.lock().contains(&norm)
            || self.authorized_writes.lock().contains(&norm)
        {
            return true;
        }
        self.authorized_dirs
            .lock()
            .iter()
            .any(|d| library::within(d, path))
    }

    pub fn is_song_read_authorized(&self, path: &Path) -> bool {
        if self.is_read_authorized(path) {
            return true;
        }
        let is_song = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("strudel") || e.eq_ignore_ascii_case("js"));
        if !is_song {
            return false;
        }
        self.authorized_song_dirs
            .lock()
            .iter()
            .any(|d| library::within(d, path))
    }

    pub fn is_write_authorized(&self, path: &Path) -> bool {
        let Some(norm) = library::normalize_path(path) else {
            return false;
        };
        if self.authorized_writes.lock().contains(&norm) {
            return true;
        }
        self.authorized_dirs
            .lock()
            .iter()
            .any(|d| library::within(d, path))
    }

    pub fn is_read_or_write_authorized(&self, path: &Path) -> bool {
        self.is_read_authorized(path)
            || self.is_write_authorized(path)
            || self.is_song_read_authorized(path)
    }

    pub fn is_orphan_part_authorized(&self, part: &Path) -> bool {
        let Some(norm) = library::normalize_path(part) else {
            return false;
        };
        self.authorized_orphan_parts.lock().contains(&norm) || self.is_write_authorized(part)
    }

    /// Queue launch file paths if `take_launch_files` has not yet been called.
    /// Returns `true` when the frontend has already booted and taken launch
    /// files, signaling the caller to emit `"open-files"` live instead.
    pub fn enqueue_or_ready_launch_files(&self, paths: &[String]) -> bool {
        let mut lf = self.launch_files.lock();
        if lf.taken {
            return true;
        }
        for p in paths {
            if !lf.pending.contains(p) {
                lf.pending.push(p.clone());
            }
        }
        false
    }

    pub fn take_pending_launch_files(&self) -> Vec<String> {
        let mut lf = self.launch_files.lock();
        lf.taken = true;
        std::mem::take(&mut lf.pending)
    }
}

/// Resolve a bearer/API credential for `provider_id`: an OAuth access token if
/// the provider uses subscription OAuth and is signed in (see [`crate::oauth`]),
/// otherwise the stored/env API key. Codex additionally needs an account id, so
/// `build_agent_client` reads its full credential directly — this returns only
/// the bearer, used for generic key resolution.
pub(crate) fn resolve_provider_credential(provider_id: &str) -> Option<String> {
    crate::oauth::peek_access_token(provider_id).or_else(|| crate::secrets::get_key(provider_id))
}

/// Turn a relative corpus path into an absolute one, anchored at the
/// workspace root (parent of this crate's Cargo manifest dir). Absolute
/// paths are returned as-is. `cargo tauri dev` runs the binary with cwd
/// at `src-tauri/` so we can't rely on process cwd.
fn resolve_corpus_path(path: &std::path::Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or(manifest_dir);
    workspace_root.join(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library_index::{MAX_READ_BYTES_PER_TURN, MAX_READ_FILES_PER_TURN};

    #[test]
    fn read_budget_bounds_files_and_bytes_per_turn() {
        let s = AppState::new();
        s.reset_read_budget();
        // up to the file limit is fine…
        for _ in 0..MAX_READ_FILES_PER_TURN {
            assert!(s.account_read(1_000).is_ok());
        }
        // …the next read is refused (file-count ceiling).
        assert!(s.account_read(1_000).is_err());

        // A fresh turn resets, and the BYTE ceiling also bites.
        s.reset_read_budget();
        assert!(s.account_read(MAX_READ_BYTES_PER_TURN).is_ok());
        assert!(s.account_read(1).is_err());
    }

    /// A corpus that can't be read is an error for `reload_corpus`, recipes
    /// still reload, and the last good index stays.
    #[test]
    fn load_knowledge_reports_a_broken_corpus() {
        let dir = tempfile::tempdir().unwrap();
        let genres = dir.path().join("genres");
        std::fs::create_dir_all(&genres).unwrap();
        std::fs::write(genres.join("dub.md"), "# Dub\n\n## Tempo\n\n70\n").unwrap();

        let s = AppState::new();
        {
            let mut paths = s.corpus_paths.lock();
            paths.bulk = dir.path().to_path_buf();
            paths.curated = None;
        }
        assert!(s.load_knowledge().is_ok());
        assert!(s.corpus.lock().is_some());

        // The metadata index is a directory, so reading it fails.
        std::fs::create_dir_all(dir.path().join("inventory/normalized-metadata.jsonl")).unwrap();
        let err = s.load_knowledge().unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(s.recipes.lock().len(), 1);
        assert!(s.corpus.lock().is_some());
    }

    #[test]
    fn path_authorization_handles_nonexistent_save_targets_and_show_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let s = AppState::new();

        // Save target does not exist yet when picked, then exists when revealed.
        let save_target = dir.path().join("renders").join("out.mp4");
        std::fs::create_dir_all(save_target.parent().unwrap()).unwrap();
        assert!(!s.is_write_authorized(&save_target));
        s.authorize_write(&save_target);
        assert!(s.is_write_authorized(&save_target));
        assert!(s.is_read_or_write_authorized(&save_target));
        std::fs::write(&save_target, b"mp4").unwrap();
        assert!(s.is_read_or_write_authorized(&save_target));

        // Authorizing a .show.toml allows reading sibling .strudel/.js songs, not unrelated files.
        let show_dir = dir.path().join("setlist");
        std::fs::create_dir_all(&show_dir).unwrap();
        let show_path = show_dir.join("night.show.toml");
        let song_path = show_dir.join("opener.strudel");
        let secret_path = show_dir.join("secret.key");
        std::fs::write(&show_path, "[show]\n").unwrap();
        std::fs::write(&song_path, "s(\"bd\")").unwrap();
        std::fs::write(&secret_path, "nope").unwrap();

        s.authorize_read(&show_path);
        assert!(s.is_read_authorized(&show_path));
        assert!(s.is_write_authorized(&show_path));
        assert!(s.is_song_read_authorized(&song_path));
        assert!(!s.is_song_read_authorized(&secret_path));
        assert!(!s.is_read_authorized(&secret_path));
    }

    #[test]
    fn launch_files_queue_until_taken_then_switch_to_live_emit() {
        let s = AppState::new();
        assert!(!s.enqueue_or_ready_launch_files(&["/a.strudel".into(), "/b.mid".into()]));
        assert!(!s.enqueue_or_ready_launch_files(&["/a.strudel".into(), "/c.show.toml".into()]));
        assert_eq!(
            s.take_pending_launch_files(),
            vec!["/a.strudel", "/b.mid", "/c.show.toml"]
        );
        // Subsequent take is empty, and new arrivals report `true` (already booted).
        assert!(s.take_pending_launch_files().is_empty());
        assert!(s.enqueue_or_ready_launch_files(&["/d.strudel".into()]));
    }

    #[test]
    fn active_attached_folder_tracks_open_song_and_show_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        let ext_a = tmp.path().join("ext_a");
        let ext_b = tmp.path().join("ext_b");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&ext_a).unwrap();
        std::fs::create_dir_all(&ext_b).unwrap();

        let s = AppState::new();
        {
            let mut settings = s.library.lock();
            settings.root = lib.clone();
            settings.folders = vec![ext_a.clone(), ext_b.clone()];
        }

        assert!(s.active_attached_folder().is_none());

        // Song open inside library.root -> None.
        s.session.lock().file_path = Some(lib.join("home.strudel"));
        assert!(s.active_attached_folder().is_none());

        // Song open inside ext_a -> Some(ext_a).
        s.session.lock().file_path = Some(ext_a.join("sub/live.strudel"));
        assert_eq!(s.active_attached_folder(), Some(ext_a.clone()));

        // When no song file is open, active_show_path in ext_b activates ext_b.
        s.session.lock().file_path = None;
        *s.active_show_path.lock() = Some(ext_b.join("night.show.toml"));
        assert_eq!(s.active_attached_folder(), Some(ext_b));
    }
}
