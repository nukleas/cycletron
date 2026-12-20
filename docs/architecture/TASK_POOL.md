# Architectural Governance Task Pool

## Active / Planned Closed-Loop Rounds

- [x] **R1: Architecture Map, ADRs, Task Pool & Behavioral Baseline**
  - Survey all crates, `src-tauri`, `ui/`, `site/`, `tools/`, and CI workflows; establish isolated worktree and baseline verification.
- [x] **R2: Domain Model & Crate Boundary Consolidation (`cycletron-core`, `cycletron-agent`, `cycletron-analysis`, `corpus-check`)**
  - Delete dead legacy types/variants (`TransportState`, `NamedSection`, `Error::{PatternValidation,Audio,Agent}`, `PatternSource::Corpus`, unused `Session` methods) and encapsulate `Session` undo stack privately.
  - Extract canonical `cycletron_analysis::validate_playable` and migrate `tools/corpus-check`.
  - Unify `reqwest::Client` construction with `connect_timeout` + TCP keepalive across all 3 `cycletron-agent` providers.
- [x] **R3: Tauri Backend Deduplication, Persistence Safety & IPC Cleanup (`src-tauri`)**
  - Introduce `src-tauri/src/fs_util.rs` for atomic file writes, `0600` private writes, atomic JSON load/save, and cross-platform `home_dir()`; migrate `files.rs`, `settings.rs`, `library.rs`, `persistence.rs`, `secrets.rs`, `oauth_store.rs`, `desktop_theme.rs`, `library_index.rs`, and `agent_loop.rs`.
  - Add bounded HTTP timeouts to `oauth_store.rs`, `xai_oauth.rs`, and `codex_oauth.rs`; replace non-Unix predictable PKCE randomness in `codex_oauth.rs` with OS CSPRNG (`uuid::Uuid::new_v4`); deduplicate OAuth provider activation in `commands.rs`.
  - Remove ghost `is_dirty` permission and 7 zero-caller legacy IPC commands (`get_config`, `get_pattern_history`, `get_midi_input_status`, `validate_pattern`, `critique_pattern`, `critique_form`, `genre_recipe`), and enforce exact bidirectional command/capability equality in `command_permission_tests`.
- [x] **R4: Frontend Decoupling — Acyclic Graph & Canonical Tauri Gateway (`ui/`)**
  - Break runtime circular dependency `ui/src/file-manager.ts` ↔ `ui/src/show/live.ts`.
  - Route all 6 direct `window.__TAURI__` callers through `ui/src/tauri.ts` (`invoke`, `invokeSilent`, `listen`, `emit`), delete deprecated `ExportWavResult`, and enforce `__TAURI__` ban via `oxlint`.
- [x] **R5: UI HTML Sink Reduction (`ui/`)**
  - Migrate DOM-clearing and simple element builders off `innerHTML` (`boot.ts`, `file-menu-button.ts`, `ai-tool-row.ts`, `logs-modal.ts`, `preferences.ts`, `midi-lab.ts`, `history-modal.ts`, plus stale `html.ts` entry) and tighten `.oxlintrc.json`.
- [x] **R6: Machine-Enforceable Architecture Gates & CI (`ui/scripts/arch.test.mjs`, `.github/workflows/ci.yml`)**
  - Add automated tests for: zero TS runtime import cycles, `.oxlintrc.json` HTML-sink allowlist hygiene, Rust↔TS sound catalog parity, Rust↔TS LLM provider preset parity, `web-backend.ts::songForm` parity, generated DSL/manifest freshness, and Rust crate DAG layering.
  - Wire `npm test` and `packages/viz-sdk` typechecking into `.github/workflows/ci.yml`.
- [x] **R7: Single Configuration Model (`UserSettings`), Remaining Persistence/OAuth Unification & End-to-End IPC Gate**
  - Delete legacy `crates/cycletron-core/src/config.rs` (`AppConfig`), unused `Error::{Config,Io,Json}` variants, and unused `toml` workspace dependency; resolve `default_tempo()` directly from `UserSettings` and store corpus paths in `AppState::corpus_paths`.
  - Migrate remaining JSON/manifest writers (`packs.rs`, `sample_sets.rs`, `playback.rs`) to `fs_util::write_json_atomic` and `xai_oauth.rs::poll_device_login` to `oauth_store::http_client()`.
  - Add end-to-end TS ↔ Rust IPC command contract and `reqwest::Client::new()` ban tests to `ui/scripts/arch.test.mjs`.

---

## Pending Confirmation (Product Decisions / Potential External Contract Changes)

1. ~~**Crash-Recovery UI for Streaming Audio Recordings (`recording_orphans` / `recording_recover`)**~~ — **Resolved:** Wired in `ui/src/audio-recorder.ts` on startup and removed from the `arch.test.mjs` exemption list.
2. ~~**Legacy `UserSettings.anthropic` Migration Field (`settings.json` Compatibility)**~~ — **Resolved:** Removed `AnthropicOverrides` and `migrate_legacy_anthropic` ahead of `v1.0.0`.
3. ~~**Legacy `ToolTraceWire` Snapshot Deserializer (`session.json` Compatibility)**~~ — **Resolved:** Removed `ToolTraceWire` ahead of `v1.0.0`.
4. **Physical Relocation of Root `ui/*.ts` Engine Files into `ui/src/engine/`**
   - **Location**: `ui/{audio-manager,scheduler,sample-loader,sample-tables,soundfont-tables,query-profiler,worklet,wav-tap-worklet,polyfills}.ts`
   - **Observation**: Engine files sit at `ui/` root (inherited from upstream `strudel-rs/www/wasm-repl/`) while app chrome lives in `ui/src/`.
   - **Decision Needed**: External sibling repo `~/Code/cycletron-packs` (`cycpack`) and `vite.config.ts` entrypoints (`worklet.js`) reference `ui/` paths; relocating root files risks breaking sibling tooling for purely cosmetic directory symmetry. Skipped per constraint ("Do not relocate directories with no value") unless coordinated with `cycletron-packs`.
