# Architecture Decision Records (ADRs)

## ADR-001: Bidirectional Enforcement of Tauri Command Capabilities
- **Context**: Production builds serve the frontend from `http://127.0.0.1:<port>` for `SharedArrayBuffer` support, requiring every command to appear in `lib.rs` (or `render.rs`), `build.rs::COMMANDS`, and `capabilities/{default,render}.json`. Previously, `command_permission_tests` only asserted `lib.rs ⊆ build.rs ∩ default.json`, allowing deleted commands (`is_dirty`) and unused IPC wrappers to linger in capability manifests.
- **Decision**: Remove dead IPC commands with zero frontend/CLI callers and upgrade `command_permission_tests` to enforce exact bidirectional set equality across `lib.rs`, `render.rs`, `build.rs`, `capabilities/default.json`, and `capabilities/render.json`.
- **Consequences**: Minimal IPC attack surface; adding or removing a command fails `cargo test` immediately if any manifest is out of sync.

## ADR-002: Canonical Atomic Persistence & OS Environment Helpers in `src-tauri`
- **Context**: JSON configuration/state files (`settings.json`, `library.json`, `recents.json`, `session.json`), `0600` secret stores (`secrets.rs`, `oauth_store.rs`), and home-directory resolution were duplicated across 8 modules, with 3 JSON stores using non-atomic `fs::write`.
- **Decision**: Introduce an internal module `src-tauri/src/fs_util.rs` as the single implementation for `write_atomic` (sibling temp + `sync_all` + rename), `write_private` (`0600` atomic/synced write), `read_json` / `write_json_atomic`, and cross-platform `home_dir()`. Migrate all callers and delete the duplicated helpers.
- **Consequences**: Crash-safe persistence for all user settings/library/recents state, single security-critical `0600` implementation, and consistent `HOME`/`USERPROFILE` handling.

## ADR-003: Bounded Network Timeouts & OS CSPRNG Across Providers and OAuth
- **Context**: LLM streaming clients lacked `connect_timeout`, OAuth token endpoints lacked timeouts altogether, and `codex_oauth.rs` fell back to non-cryptographic `timestamp * pid` hashing on non-Unix platforms.
- **Decision**: Centralize HTTP client builders (`cycletron_agent::sse::build_http_client` with 15s connect timeout + TCP keepalive; `oauth_store::http_client` with 10s connect / 30s request timeout) and generate PKCE verifiers / OAuth state bytes from `uuid::Uuid::new_v4()` (OS CSPRNG on all platforms).
- **Consequences**: Eliminates indefinite `agent_running` lockups on unreachable endpoints and guarantees cryptographic randomness on Windows, macOS, and Linux without new dependencies.

## ADR-004: Strict Unidirectional Frontend Imports & Single Tauri Gateway
- **Context**: `file-manager.ts` and `show/live.ts` formed a runtime import cycle, and 6 UI modules bypassed `src/tauri.ts` to touch `window.__TAURI__` directly.
- **Decision**: Invert the show-file open hook (`fileManager.setShowOpener(...)` registered by `show/live.ts`), route all Tauri `invoke`, `invokeSilent`, `invokeRaw`, `listen`, and `emit` calls through `src/tauri.ts`, ban direct `__TAURI__` property access via `.oxlintrc.json`, and enforce zero runtime import cycles via an automated Tarjan SCC test in `ui/scripts/arch.test.mjs`.
- **Consequences**: Acyclic UI module graph and a single auditable IPC/event boundary for desktop vs. web mode.

## ADR-005: Minimize Raw HTML Sinks & Enforce Allowlist Hygiene
- **Context**: `.oxlintrc.json` exempted 24 files from `no-restricted-properties` (`innerHTML`/`outerHTML`/`insertAdjacentHTML`), including `src/html.ts` (zero uses) and modules using `innerHTML = ''` just to clear children.
- **Decision**: Migrate DOM-clearing and structured text/element rendering to standard DOM APIs (`replaceChildren()`, `createElement`, `new Option()`), remove migrated files from `.oxlintrc.json` overrides, and add an automated test verifying no file remains on the allowlist without an actual HTML sink.
- **Consequences**: Smaller XSS review surface and self-cleaning lint configuration.

## ADR-006: Cross-Language Contract Tests Instead of Fragile Code Generation
- **Context**: Built-in sound tables (`sounds.rs` vs `sample-tables.ts`), LLM provider presets (`settings.rs` vs `providers.ts`), and `songForm` (`form.rs` vs `web-backend.ts`) must work identically in pure Rust CLI/backend builds and browser-only web builds. Introducing cross-language build-time codegen would complicate both `cargo check` and standalone `vite` builds.
- **Decision**: Keep each side idiomatic and zero-build-step, and enforce 100% parity through automated contract tests run in CI (`ui/scripts/arch.test.mjs` + `npm test` in `.github/workflows/ci.yml`).
- **Consequences**: Preserves fast independent Rust and UI builds while making cross-language drift impossible to merge.

## ADR-007: Single Runtime Configuration Model via `UserSettings`
- **Context**: `crates/cycletron-core/src/config.rs` (`AppConfig`, `CorpusConfig`, `AudioConfig`, `UiConfig`) implemented an early TOML config loader/saver with zero callers, while `AppState` held both `Mutex<AppConfig>` and `Mutex<UserSettings>` and synced `default_tempo` across them via `UserSettings::apply_to` (leaving `config.audio.default_tempo` stale when an override was cleared back to `None`).
- **Decision**: Delete `crates/cycletron-core/src/config.rs` (and the unused `toml` workspace dependency), compute `UserSettings::default_tempo()` directly from `UserSettings`, and hold corpus paths directly in `AppState::corpus_paths`.
- **Consequences**: Eliminates dual-state synchronization bugs, shrinks `cycletron-core`'s dependency tree, and establishes `UserSettings` (`settings.json`) as the sole runtime configuration model.
