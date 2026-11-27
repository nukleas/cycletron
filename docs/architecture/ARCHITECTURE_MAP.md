# Cycletron Architecture Map & Governance Inventory

This document captures the ground-truth architecture, dependency graph, state ownership map, technical solutions inventory, and catalog of architectural deviations across Cycletron.

---

## 1. System Overview & Module Boundaries

Cycletron is an AI-native live-coding music application built as a Tauri v2 desktop app (plus a static browser build for `/play` on `cycletron.naderlabs.io`).

- **Live Audio Plane (Frontend + WASM)**: Runs entirely in the browser/WebView via `ui/pkg` (`strudel-audio-wasm`), `AudioWorklet`, and `SharedArrayBuffer`. The Tauri Rust process never touches real-time audio.
- **Offline Audio & Analysis Plane (Rust Domain Crates)**: Pattern parsing, evaluation, musical critique, spectral analysis, offline WAV/MP3/stem rendering, genre generation, surgical source editing, corpus search, and MIDI conversion live in pure Rust workspace crates (`crates/cycletron-*`) with zero Tauri/GUI dependencies.
- **Desktop Host & AI Agent Plane (`src-tauri`)**: Owns OS integration (files, library sandbox, keychain/OAuth, native menus, tray, shortcuts, MPRIS, Ableton Link, UDP OSC, streaming WAV recording, multi-window video rendering) and drives the multi-provider tool-calling LLM loop (`agent_loop.rs`).

---

## 2. Dependency Graph

### 2.1 Rust Workspace Crate DAG

```text
Level 0 (Leaf Domain Crates — zero internal crate deps):
  ├── cycletron-core      (shared types, frontmatter/tempo/slug text utils, session, config)
  ├── cycletron-doc       (span-preserving $: track, pickRestart section, and const-binding edits)
  ├── cycletron-midi      (MIDI inspection, cleanup, and strudel conversion via midi-to-strudel)
  └── cycletron-analysis  (pattern eval, digest, silence lint, mix/form critique, FFT spectrum)

Level 1 (Composite Domain Crates):
  ├── cycletron-agent     ──▶ cycletron-core
  ├── cycletron-corpus    ──▶ cycletron-core
  ├── cycletron-gen       ──▶ cycletron-analysis
  └── cycletron-render    ──▶ cycletron-analysis, cycletron-core

Level 2 (Application & CLI Binaries):
  ├── cycletron-app (src-tauri) ──▶ all 8 cycletron-* crates
  ├── corpus-check              ──▶ cycletron-core, cycletron-corpus, cycletron-analysis
  ├── midi-ingest               ──▶ cycletron-core, cycletron-midi, cycletron-analysis
  ├── gen-pattern / hap-ingest  ──▶ cycletron-gen
  ├── strudel-search            ──▶ cycletron-midi
  └── agent-stats / midi-inspect / dsl-eval / corpus-scan (standalone tools)
```

- **Status**: Zero circular dependencies among Rust crates (`cycletron-analysis` uses `cycletron-gen` in `[dev-dependencies]` only for test fixtures).

### 2.2 Frontend Module Layers (`ui/`)

```text
Worklet Scope (AudioWorkletGlobalScope — isolated via .oxlintrc.json):
  ├── worklet.ts          ──▶ polyfills.ts, pkg/*, src/types/*
  └── wav-tap-worklet.ts  ──▶ src/types/*

SDK Package (isolated via .oxlintrc.json — zero upward imports into ui/):
  └── packages/viz-sdk/src/*

Engine & Audio Primitives (ui/*.ts):
  ├── sample-tables.ts, soundfont-tables.ts, query-profiler.ts
  └── audio-manager.ts, scheduler.ts, sample-loader.ts

Platform Gateway & Shared Primitives (ui/src/):
  ├── tauri.ts, web-backend.ts, diagnostics.ts, dialog.ts, notifications.ts, paths.ts, bpm.ts, html.ts, markdown.ts, modal-utils.ts

Feature Modules & App Orchestration (ui/src/):
  ├── editor.ts, visualizer.ts, stage.ts, ambient-viz.ts, viz/**
  ├── file-manager.ts, file-explorer.ts, show/{show,director,locate,assist,show-pane,live,render-video}.ts
  ├── ai-bridge.ts, ai-consent.ts, ai-tool-row.ts, preferences.ts, providers.ts
  ├── samples-modal.ts, pack-import.ts, sound-catalog.ts, sound-browser.ts, sounds-panel.ts
  ├── midi-input.ts, midi-monitor.ts, midi-capture.ts, midi-pads.ts, midi-lab.ts
  └── app.ts (REPL runtime), boot.ts (desktop/web wiring entrypoint)
```

- **Discovered Circular Dependency**: `ui/src/file-manager.ts` ↔ `ui/src/show/live.ts` (remediated in Round 4).

---

## 3. State Ownership Map

| State Domain | Authoritative Owner | Persistence / Wire Mechanism | Mirror / Consumers |
| :--- | :--- | :--- | :--- |
| Editor buffer text | `StrudelEditor` (`ui/src/editor.ts`) | Saved to `.strudel`/`.js` via `save_current`/`save_as`; autosaved to `{app_data}/session.json` | `Session::current_pattern` (updated on `send_message`, file open/save, agent edits) |
| Open file & dirty bit | `Session` (`src-tauri`) + `FileManager` (`ui`) | `get_current_file` + `current-file-changed` event + `file:changed` DOM event | Title bar, `FileExplorer`, `LiveShow` |
| Undo/redo pattern stack | `Session` (`crates/cycletron-core/src/session.rs`) | In-memory per session | `session_undo` / `session_redo` commands |
| Saved file history | `src-tauri/src/snapshots.rs` | `{app_data}/snapshots/<sha256>/` | `history-modal.ts`, agent library writes |
| User preferences | `UserSettings` (`src-tauri/src/settings.rs`) | `{app_data}/settings.json` | `preferences.ts`, `welcome-modal.ts`, `boot.ts` |
| Provider API keys | `src-tauri/src/secrets.rs` | Release: OS keychain (`cycletron`); Debug: `{app_data}/provider-keys.json` (`0600`); Env override | `state.rs::resolve_provider_credential` |
| Subscription OAuth | `xai_oauth.rs`, `codex_oauth.rs` via `oauth_store.rs` | `{app_data}/{xai,codex}-oauth.json` (`0600`) | `oauth.rs`, `preferences.ts` |
| User song library | `LibrarySettings` (`src-tauri/src/library.rs`) | `{app_data}/library.json` → filesystem folder (`{app_data}/library` default) | `file-explorer.ts`, `library_index.rs` |
| Recent files | `Recents` (`src-tauri/src/files.rs`) | `{app_data}/recents.json` | `menu.rs`, `file-menu-button.ts`, `file-explorer.ts` |
| Sample sets & packs | `sample_sets.rs`, `packs.rs` | `{app_data}/samples/`, `<library>/Packs/enabled.json` | `AppState::{active_set_banks,sample_paths,loaded_sample_banks}`, `sample-loader.ts` |
| Live audio & transport | `StrudelApp` + WASM `SharedArrayBuffer` (`ui/src/app.ts`) | Shared memory atomics (`bpmView`, `gmBitsView`, `manifestBuf`) + `set_playback_state` | `playback.rs` (MPRIS, tray, `$XDG_RUNTIME_DIR/cycletron/state.json`) |
| UI layout preferences | `localStorage` (`ui/src/*`) | `editor-font-size`, `sidebar-width`, `visualizer-mode`, `file-explorer-*` | Individual UI panels |

---

## 4. Technical Solutions Inventory

1. **Audio Synthesis**: Rust `strudel-rs` compiled to WASM (`ui/pkg`), driven in `AudioWorklet` over `SharedArrayBuffer` (served via embedded `127.0.0.1` HTTP server with COOP/COEP/CORP headers in release builds).
2. **LLM Tool Loop**: Canonical `LlmProvider` trait (`cycletron-agent`) with shared SSE framing (`sse::drive_stream`) across 3 wire codecs: Anthropic Messages, OpenAI Chat Completions, and ChatGPT/Codex Responses.
3. **Surgical Code Editing**: Span-preserving source edits (`cycletron-doc`) for `$:` tracks, `pickRestart` sections, and `const` bindings, gated by `cycletron-analysis` before audio injection.
4. **Show & Video Rendering**: Declarative `.show.toml` cues (`ui/src/show/`) driving live Stage mode and parallel multi-webview ffmpeg video rendering (`src-tauri/src/render.rs`, `video.rs`).

---

## 5. Discovered Entropy, Duplicate Implementations & Deviations

1. **Dead Legacy Domain Types & IPC Shims**:
   - `cycletron-core`: Unused `TransportState`, `NamedSection`, `Session::named_sections`, `Session::transport_state`, `Session::set_pattern_from_user`, `PatternSource::Corpus`, and `Error::{PatternValidation,Audio,Agent}`; public `Session::pattern_history` leaking undo internals.
   - `src-tauri`: Ghost `is_dirty` permission in `build.rs` and `capabilities/default.json` (handler deleted earlier; `command_permission_tests` only checked one direction). Seven legacy IPC commands (`get_config`, `get_pattern_history`, `get_midi_input_status`, `validate_pattern`, `critique_pattern`, `critique_form`, `genre_recipe`) exposed over remote-origin WebView with zero UI/CLI callers.
   - `ui/src/types/tauri-commands.ts`: Deprecated `ExportWavResult` alias with zero callers.
2. **Duplicated Filesystem, Persistence, Home-Dir & Security Primitives (`src-tauri`)**:
   - `write_private` (`0600` file write) duplicated byte-for-byte in `secrets.rs` and `oauth_store.rs`.
   - Non-atomic JSON `save()` duplicated across `settings.rs`, `library.rs`, and `files.rs::Recents`, while `persistence.rs` and `files.rs::write_text` hand-roll separate atomic temp-file writes.
   - `HOME` directory lookup duplicated 4 ways across `oauth_store.rs`, `desktop_theme.rs`, `library_index.rs`, and `agent_loop.rs` (including an `unwrap()` on `HOME` in `agent_loop.rs`).
   - `codex_oauth.rs` implements a Unix-only `/dev/urandom` reader that falls back on Windows to predictable `timestamp * pid` hashing for PKCE & CSRF state, despite `uuid` v4 (OS CSPRNG) already being in the workspace.
3. **Missing Network Timeouts**:
   - `ClaudeClient`, `OpenAiClient`, and `CodexClient` build `reqwest::Client` instances with no `connect_timeout`.
   - `oauth_store.rs`, `xai_oauth.rs`, and `codex_oauth.rs` call `reqwest::Client::new()` with neither `connect_timeout` nor request `timeout`, risking indefinite hangs while `agent_running` is locked.
4. **Split Validation & Cross-Language Catalogs Without Contract Tests**:
   - `tools/corpus-check/main.rs` re-composes `Evaluated::new` + emptiness + `unvoiced-chord` + `unknown-sound` lints instead of calling a canonical `cycletron_analysis::validate_playable` function.
   - `crates/cycletron-analysis/src/sounds.rs` and `ui/sample-tables.ts` carry 5 `"must stay in sync"` comments with no automated sync test.
   - `src-tauri/src/settings.rs::builtin_profile` and `ui/src/providers.ts::PROVIDER_PRESETS` duplicate all 6 provider presets with no sync test.
   - `ui/src/web-backend.ts::songForm` ports `cycletron-analysis/src/form.rs::pickrestart_sections` with no parity unit tests.
5. **Frontend Coupling & Bypassed Gateways (`ui/`)**:
   - Runtime circular import: `ui/src/file-manager.ts` ↔ `ui/src/show/live.ts`.
   - Six UI modules (`ai-bridge.ts`, `boot.ts`, `diagnostics.ts`, `file-explorer.ts`, `file-menu-button.ts`, `midi-input.ts`) bypass `ui/src/tauri.ts` and access `window.__TAURI__` directly.
   - 24 files are exempted from `.oxlintrc.json`'s `no-restricted-properties` (`innerHTML`) rule, including `src/html.ts` (0 hits) and many files that only clear elements (`el.innerHTML = ''`) or build trivial text nodes.
6. **CI & Toolchain Enforcement Gaps**:
   - `.github/workflows/ci.yml` runs `tsc` and `oxlint` for `ui/`, but never runs the 65 Node unit tests (`scripts/*.test.mjs`), never typechecks `ui/packages/viz-sdk`, and has no generated-file freshness check (`gen:dsl`, `gen:manifest`) or import-cycle gate.
