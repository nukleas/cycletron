# Cycletron

**Live coding for music, built on Rust** — a fast native desktop instrument.

Website and downloads: [cycletron.naderlabs.io](https://cycletron.naderlabs.io) · A [NaderLabs](https://www.naderlabs.io/) project · by [@nukleas](https://github.com/nukleas)

[![CI](https://github.com/nukleas/cycletron/actions/workflows/ci.yml/badge.svg)](https://github.com/nukleas/cycletron/actions/workflows/ci.yml)
[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/nukleas/cycletron?include_prereleases)](https://github.com/nukleas/cycletron/releases)

> Patterns run on **strudel-rs** (Rust). The dialect is Strudel-compatible mini-notation. Cycletron is not affiliated with strudel.cc.

![Cycletron in action](docs/media/demo.gif)

▶ **[Watch the trailer](https://www.youtube.com/watch?v=lzR9lrk342Q)** — sound on · **[Try in your browser](https://cycletron.naderlabs.io/play)** · **[More recordings](https://cycletron.naderlabs.io/demos)**

---

## What it is

Cycletron is a Tauri v2 desktop app: a live-coding REPL on a pure-Rust audio
engine (compiled to WASM — no JS in the signal path), with pattern-driven
visualizers, `.show.toml` music-video direction, MIDI tools, Ableton Link & OSC,
and an optional AI co-pilot.

- **Play** — evaluate patterns in the editor (⌘↩ / Ctrl+Enter), launch
  quantization, transport, BPM, live dialect hints, and `Alt+↑↓` number
  scrubbing; while a pattern plays, edits apply as you type with no compile step
- **Visuals & Shows** — 20 built-in modes (plus installable visualizer packs),
  fullscreen Stage Mode (⌘⇧F), and `.show.toml` files that cut cameras,
  palettes, strobes, code overlays, and title cards per song section — live or
  rendered to 1080p60 MP4 via `cycletron render`
- **MIDI & Sync** — MIDI file import/export, MIDI Lab conversion, play-in
  capture with live synth/GM monitoring, CC mapping, learnable pads, Ableton
  Link tempo/bar sync, and UDP OSC output
- **Library & Recording** — save patterns, recents, snapshots, installable
  sample packs, lossless live WAV capture, and offline WAV / stems / MP3 / MIDI
  export
- **AI-friendly** (opt-in, off by default) — Claude / Grok / OpenAI / Codex /
  Gemini / OpenRouter, or any OpenAI-compatible endpoint (Ollama, LM Studio —
  local models without tool-calling can chat but can't drive the audio)

---

## Documentation

- **User guide:** [`docs/USER_GUIDE.md`](docs/USER_GUIDE.md) (also Help → User Guide in-app, and [cycletron.naderlabs.io/guide](https://cycletron.naderlabs.io/guide))
- **Show files & video rendering:** [`docs/SHOW_FILES.md`](docs/SHOW_FILES.md) ([cycletron.naderlabs.io/guide/shows](https://cycletron.naderlabs.io/guide/shows))
- **Dialect differences:** [`docs/DIALECT.md`](docs/DIALECT.md) (Help → Cycletron Dialect)
- **Supported DSL:** [`docs/STRUDEL_RS_SUPPORTED.md`](docs/STRUDEL_RS_SUPPORTED.md)

---

## Install

Grab the latest build from [**Releases**](https://github.com/nukleas/cycletron/releases):

| Platform | Artifact | Notes |
|----------|----------|-------|
| macOS (Intel + Apple Silicon) | `.dmg` | signed + notarized universal build |
| Linux | `.AppImage` / `.deb` / `.rpm` | `.rpm` included on stable releases |
| Windows | `.exe` (NSIS) | Authenticode-signed installer (Windows 10/11 x64) |

Or build from source (below).

### Driving the transport from outside

A running Cycletron answers to its own binary, so a hotkey, a status-bar
widget, or a script can steer it without stealing focus:

```bash
cycletron toggle          # play / pause
cycletron play            # play, if not already
cycletron pause
cycletron hush            # a.k.a. stop
cycletron tempo 128       # set BPM
cycletron take.strudel    # open a file (this one does raise the window)
```

While it runs, Cycletron reports what it is doing to a small JSON file —
`$XDG_RUNTIME_DIR/cycletron/state.json` on Linux, `state.json` in the app data
directory elsewhere — carrying transport state, tempo, cycle position, and the
open file. The file exists exactly as long as the session does, so watching it
is enough to put Cycletron in a status bar. On Linux the transport is also
announced over MPRIS, which is all the media keys and most desktop
now-playing widgets need.

---

## Requirements (dev)

- Rust stable, 1.98.1 or newer (`rust-toolchain.toml` selects stable)
- Node.js 22+ and npm (UI)
- Tauri CLI: `cargo install tauri-cli --version "^2"`
- Linux only: the system packages CI installs (webkit2gtk, gtk3, soup3,
  appindicator, librsvg, alsa, udev — see `.github/workflows/ci.yml`)
- Optional: AI provider — Preferences → AI (SuperGrok OAuth, Codex/ChatGPT OAuth, or API keys / env: `ANTHROPIC_API_KEY` / `XAI_API_KEY` / `OPENAI_API_KEY` / `GEMINI_API_KEY` / `OPENROUTER_API_KEY`)

The **strudel-rs** engine comes from crates.io at a pinned version, and the prebuilt
audio WASM is committed under `ui/pkg`, so a fresh clone builds with no sibling
checkout and no nightly toolchain:

```bash
# from this repo root — installs UI deps, starts Vite + app
cargo tauri dev
```

`beforeDevCommand` runs `npm install` then the Vite dev server under `ui/`.
You should not need a separate `cd ui && npm install` for a fresh clone.

```bash
cargo tauri build             # production bundle (npm install + vite build first)
```

### Bumping the engine

Only needed when moving to a newer strudel-rs. Bump the `=X.Y.Z` version of
every `strudel-*` / `midi-to-strudel` dependency in the workspace `Cargo.toml`,
then rebuild and re-commit the audio WASM (needs `wasm-pack`; the strudel-rs
checkout's own toolchain file supplies nightly). The `build:wasm` script expects
a strudel-rs checkout at that release's `vX.Y.Z` tag, by default the sibling
`../clean-strudel-rs/`; set `STRUDEL_RS` to use another:

```bash
cd ui && npm run build:wasm   # rebuild strudel-audio-wasm → ui/pkg, then commit ui/pkg
```

---

## License

**AGPL-3.0-or-later** — see [`LICENSE`](LICENSE), [`NOTICE`](NOTICE), and workspace `Cargo.toml`.

Cycletron builds on and adapts **Strudel** ([codeberg.org/uzu/strudel](https://codeberg.org/uzu/strudel))
and **strudel-rs** ([codeberg.org/nukleas/strudel-rs](https://codeberg.org/nukleas/strudel-rs)),
both AGPL-3.0-or-later — see [`NOTICE`](NOTICE). The prebuilt engine WASM in `ui/pkg/`
is an AGPL binary; its corresponding source (AGPL §6) is strudel-rs at the release tag
of the version pinned in the workspace `Cargo.toml`. Bundled third-party audio (samples,
drum machines, soundfonts) is credited in [`ATTRIBUTION.md`](ATTRIBUTION.md).

## Privacy

AI features are **off until you enable them** — Cycletron is a fully usable
live-coding instrument without any provider configured. When enabled, prompts
and pattern text go to the AI provider you choose. API keys stay in the
local secrets store (keychain in release builds). SuperGrok / Codex OAuth tokens
live in app data (`xai-oauth.json`, `codex-oauth.json`, owner-only file
permissions on macOS/Linux). Logs and agent stats remain on this machine.
Other network requests: the update check against GitHub Releases (at startup,
which Preferences → Updates turns off, and from Help → Check for Updates…);
sample-set downloads from GitHub when you choose one; and Ableton Link and OSC
traffic on your network, when you turn them on.

## Releasing

See [`docs/RELEASE.md`](docs/RELEASE.md) (updater keys, signing, CI, tags).

---

## Links

| | |
|--|--|
| Website | [cycletron.naderlabs.io](https://cycletron.naderlabs.io) |
| Studio | [naderlabs.io](https://www.naderlabs.io/) |
| GitHub | [github.com/nukleas/cycletron](https://github.com/nukleas/cycletron) |
| Engine | [strudel-rs](https://codeberg.org/nukleas/strudel-rs) (pinned crates.io version) |
