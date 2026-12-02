# Cycletron — User Guide

Live coding for music on a native Rust engine. Patterns run on **strudel-rs**
with a Strudel-compatible mini-notation dialect. This guide is the product
manual; for where the engine differs from web Strudel see [DIALECT.md](./DIALECT.md).

---

## First 60 seconds

1. **Press Play** (toolbar transport or **⌘↩**) so the audio engine arms.
2. Open **Examples** (bottom of the right sidebar, View → Browse Examples,
   or **⌘⇧P** → Browse Examples…).
3. Load **Lesson 1 · First Steps** and you should hear a short melody.
4. Want the AI? It's **off by default** — click **Enable AI…** in the AI panel
   (left) or Preferences → AI, pick a provider, then describe a change:
   *"add a kick drum"* or *"make this darker at 120 bpm"*.

No API key is required to play examples. A key, an OAuth sign-in, or a local
model is only needed for the AI operator — and only after you enable it.

---

## The layout

| Area | What it does |
|------|----------------|
| **Editor** (center) | Pattern code. Empty state offers Open / New / Examples. |
| **AI Operator** (left) | Chat with the model; it writes and rewrites the editor. Off until enabled. |
| **File System** (left, under AI) | Your library root — patterns, MIDI imports, folders. |
| **Right sidebar** | **Sequence Grid** (Cycle / Piano Roll / Waveform), the **Mixer**, **Signal Scope**, runtime stats, the **Sounds** browser, and the Browse Examples button. |

The curated corpus is no longer a panel — the AI searches it directly
(`search_corpus`), and View → Reload Corpus & Recipes refreshes it in dev.

---

## Transport & editing

Shortcuts are written for macOS; on Windows and Linux, ⌘ is Ctrl.

| Action | Shortcut |
|--------|----------|
| Evaluate and play (in the editor); play / pause elsewhere | **⌘↩** |
| Evaluate current block only | **⇧↩** |
| Stop | **Esc** or **⌘.** |
| Command palette | **⌘⇧P** |
| New / Open / Save / Save As | **⌘N** / **⌘O** / **⌘S** / **⌘⇧S** |
| Preferences | **⌘,** |
| Find (panel includes Replace) | **⌘F** |
| Toggle AI panel | **⌘⇧A** |
| Immersive visualizer / next mode | **⌘⇧V** / **⌘⇧]** |
| Stage Mode (performance view) | **⌘⇧F** |
| Scrub number under cursor (hold **⇧** for fine steps) | **⌥↑** / **⌥↓** |
| Undo / Redo *pattern* (distinct from text undo) | **⌘⌥Z** / **⌘⌥⇧Z** |
| Tempo ±1 | Playback menu or command palette |

BPM and gain live in the top bar, along with a **metronome** toggle,
**skip ±5 cycles** buttons, and the **Q** launch-quantization button (see below). Three fixed global shortcuts work while another
app is focused: **⌘⇧Space** play/pause, **⌘⇧.** stop, **⌘⇧,** focus the
window.

The command palette is also a file finder — it searches your recents and
library files, not just commands.

---

## Working with patterns

- Files use the **`.strudel`** extension (`.js` files open too).
- Optional frontmatter at the top of a file can record `name`, `bpm`, tags,
  and creation date.
- **⌘↩** evaluates the whole buffer and starts (or updates) playback.
- While a pattern plays, each edit is evaluated about 100 ms after you stop typing and
  swapped in (on the next Q boundary, if launch quantization is set). There is no compile step.
- Inline dialect warnings highlight common `strudel-rs` silent pitfalls (such as
  out-of-range `.pan()`, bare `.scale()` modes, `.vowel()` letters, unvoiced
  `chord()`, and top-level commas inside `< >`) with one-click repair actions on hover.
- **File → Export Audio…** (`⌘⇧E`) offline-bakes WAV (and stems, when the
  pattern has multiple `$:` tracks) via the Rust DSP engine — faster than
  realtime. MP3 export requires `ffmpeg` on your PATH.
- **File → Export MIDI…** writes a Standard MIDI File from the current pattern.
- The **Record** button (editor header) captures the live performance in
  realtime to a lossless 32-bit float WAV, streamed straight to disk — a take is
  limited by free space, not memory. It records the mix at unity, so turning
  your monitors up or down never changes the file, and the metronome click
  stays out of it. Leave "bars" empty to stop by hand.
- Every save keeps a **snapshot** — the History button (editor header) lets
  you browse and restore up to 50 per file.

### Launch quantization

The **Q** button in the top bar decides *when* an evaluate takes effect. Each
click steps to the next grid:

| Setting | Behaviour |
|---------|-----------|
| **Q ·** (Now) | Classic live coding — the swap happens the instant you hit **⌘↩**. |
| **Q 1 / 2 / 4 / 8** | The new pattern is held and swapped in on the next boundary of that many bars. |

While a swap is parked the button pulses and its label becomes a countdown.
Evaluating again before it lands replaces what's waiting without pushing the
landing further out, so you can keep editing right up to the bar line. If you
evaluate just *before* a boundary — the most common moment in a set — it still
catches that boundary rather than slipping a whole bar.

The outgoing pattern is scheduled right up to the boundary and the incoming one
from the boundary onward, so the two meet exactly on the beat with no dropped or
doubled events. Tempo changes declared by the incoming code (`setbpm(…)`) are
held back until it lands too. Stop cancels a parked swap; pause and seek apply
it immediately.

**⌘⇧P → Launch Quantization: Next Grid** does the same as a click, for a
keyboard or a MIDI pad.

### Mixer

The **Mixer** panel (right sidebar) lists the `$:` tracks in the current buffer
with **M** (mute) and **S** (solo) per track. It appears only when the buffer
actually has `$:` tracks.

Track names come from the comment directly above each track, so this names them
"drums" and "bass":

```
setbpm(120);

// drums
$: s("bd*4, ~ sd")

// bass
$: note("c2 eb2").s("sawtooth")
```

Without a comment, a track is named after the first sound it plays. **Clear**
drops every mute and solo at once.

Mixer moves obey the Launch grid, so mutes land on the bar just like an
evaluate. Toggling while stopped stays stopped.

**Your file is never modified.** Mute/solo is an override applied on the way to
the audio engine; the buffer, the file on disk, and audio export all still
reflect exactly what you wrote. Mixer state is per-session and resets when the
track list changes.

There are deliberately no gain faders. On this engine `.gain()` *replaces*
rather than scales — `s("bd").gain(0.8).gain(0.5)` is 0.5 — so a fader
implemented this way would silently throw away whatever gain the pattern set
for itself. Real faders need per-orbit bus gain in the DSP engine; until that
exists the mixer only does what it can do exactly.

### Examples (in-app)

Open **View → Browse Examples** (or the empty-state Examples button). Sections:

1. **Lessons** — progressive ramp (start here).
2. **Patterns** — hand-picked techniques and textures.
3. **Showcase** — fuller groove sketches.
4. **Techniques** — curated corpus (rhythm, melody, harmony, form, timbre, motion).
5. **Songs & albums** — full original tracks, including the Agency OST.
6. **Genres** — generated skeletons plus concise, curated style examples.

Use the filter box to search by title, tag, or description. Always **Play
first**, then load an example so audio is already armed.

### Library & demos

Whenever your library folder is set up (first launch default, or when you choose a
root in the welcome wizard / Preferences), Cycletron seeds a **Demos/** folder:

| Folder | Contents |
|--------|----------|
| `Demos/Songs/` | Full tracks + `Agency/` album |
| `Demos/Shows/` | Show files that play the demo songs as music videos |
| `Demos/Techniques/` | Curated short patterns by category |
| `Demos/Genres/` | Generated skeletons + curated examples by genre |

Browse them in the File System panel, open any `.strudel`, and remix. Existing
files are never overwritten on upgrade — only missing demos are filled in.
Save your own work alongside them in the library root (Preferences → Library).

---

## AI operator

1. **Enable AI** — click **Enable AI…** in the AI panel or check the consent
   box in Preferences → AI. Until then the panel is inert and no provider is
   ever contacted, regardless of configured keys.
2. Choose a provider in Preferences: Claude, Grok, Codex (ChatGPT), OpenAI,
   Gemini, OpenRouter, a local endpoint (Ollama / LM Studio), or a custom
   OpenAI-compatible URL. Click **Test connection** to verify your credentials,
   round-trip latency, and whether the model supports tool-calling (local models
   without tool-calling can chat but can't drive the audio).
3. Sign in: paste an API key (or export the provider env var — e.g.
   `ANTHROPIC_API_KEY` — when developing), **or use OAuth** — Preferences → AI
   offers **Sign in with SuperGrok** and **Sign in with ChatGPT**, which bill
   to your existing subscription instead of an API key.
4. Describe musical intent in plain language. The model sees the current
   editor code automatically — you do not need to paste it.
5. Prefer asking for small, hearable changes over "rewrite the whole track"
   until you trust the loop. While a reply streams, click **Stop** to cancel the
   turn cleanly; whenever the assistant updates the pattern, a notice with a
   one-click **Undo** button lets you revert immediately.
6. To start fresh, use Edit → Clear Session (or the AI panel's **New** button).

**Privacy:** prompts and pattern text go to the provider you chose. Keys stay
on this machine. Local telemetry (agent stats) stays on disk under the app
data directory and is not uploaded.

---

## Samples & sounds

The app bundles a full default kit: essential drums, seven drum-machine kits
(TR-808 / TR-909 / TR-707 / TR-606 / TR-727 / LinnDrum / DR-55 — use `.bank("RolandTR808")`),
percussion and texture banks (`perc metal east hand industrial space arpy
tabla jvbass` …), melodic and speech banks (`flbass uke cpluck cbow speech` —
pick variants with `s("flbass:2")`), synth waveforms, wavetables, and GM
soundfonts loaded on demand.

The **Sounds** panel (right sidebar) filters everything currently loaded, with
groups collapsed until you want them. **Browse…** (or <kbd>⌘⇧O</kbd>) opens the
**Sound Browser**: search every bank, expand one to see its samples, click to
hear them, and press <kbd>↩</kbd> to insert at the cursor. Previews play on the
cue bus, so auditioning while recording never lands in the take.

For more sounds:

| Action | Where |
|--------|--------|
| Import a folder or `.zip` as a pack | Palette → **Import Sample Pack…**, or drop it on the window |
| Manage sets and packs | Palette → **Samples… (sets & packs)** |
| Find free sample sources | Samples manager → **Get more samples** |

Importing shows you the proposed banks before copying anything: rename them,
drop what you don't want, and audition first. Flat packs whose filenames carry a
type tag (`BD-…`, `SNARE-…`) are grouped into real banks rather than becoming
one bank per file. See [SAMPLE_PACKS.md](./SAMPLE_PACKS.md).

Packs live under `{library}/Packs/`. Format: [SAMPLE_PACKS.md](./SAMPLE_PACKS.md).

### Sample sets — sounding like strudel-rs (and beyond)

The **Samples** manager (⌘⇧P → "Samples…", or the Sounds panel's Manage
button) is the one place for sample sources: **sample sets** on top,
**packs** below. Built-in downloadable sets: **strudel-rs** (strudio's
defaults — Salamander piano, uzu drumkit, uzu wavetables, Dirt-Samples, ~300
MB), **strudel.cc** (the website's startup palette: piano, VCSL, 71 drum
machines, uzu, mridangam, Dirt), and the single packs those are built from —
**Drum machines**, **VCSL orchestral & world** (CC0), **Mridangam** — so you
can fetch just the drum boxes without all of Dirt. Downloads are shared
between sets. Activate a set and live playback *and* audio export resolve
from it, so what you hear and export match. The default **Cycletron** set
keeps the bundled offline kit. Whatever set is active, export uses the same samples as
live playback, and switching reloads the audio engine immediately (also via
the palette's "Sample Set: …" entries). Define additional sets (each an
ordered list of `strudel.json` manifest URLs) in `sample-sets.json` in the
app data folder — see [SAMPLE_PACKS.md](./SAMPLE_PACKS.md).

---

## MIDI

| Feature | Where |
|---------|--------|
| Import a `.mid` / `.midi` file | File → Import MIDI… or drag onto the window |
| MIDI Lab | conversion options, channel filter, drum banks |
| Play-in capture | play a phrase on your controller; commit it to a `$:` track |
| Live keyboard monitor | audition incoming notes live with built-in synths or `gm_*` soundfonts (Preferences → MIDI Input → Live keyboard monitor) |
| CC mapping | map two CCs to gain and BPM (Preferences → MIDI Input) |
| Pad bindings | map hardware pads/keys to actions — Play/Stop, Hush, Evaluate, Commit as loop, and more (Preferences → MIDI Input → Learn) |

Incoming notes always feed the MIDI monitor readout and the play-in capture
buffer; enable **Live keyboard monitor** in Preferences → MIDI Input whenever
you also want Cycletron to sound notes in realtime as you play your controller.
Imported patterns land as `.strudel` in your library after you save them.

---

## Ableton Link

Preferences → **Ableton Link** shares tempo and bar phase with Ableton Live,
Bitwig, Rekordbox and the long tail of Link-enabled apps and hardware. Tick
**Sync tempo and bar phase over Ableton Link** and save — discovery is automatic,
so there is no host, port or session to pick. The section reports how many peers
it can see and the tempo they agree on.

This is how you play alongside someone else's DAW. Link works over the local
network, so it also spans two machines on the same Wi-Fi with nothing configured
on either.

Two things change while Link is on:

- **Tempo is shared.** Cycletron is a full Link peer: changing the tempo here
  (the slider, a pattern's `setbpm`, the assistant) sets it for the whole
  session, and a tempo change in another app comes back to Cycletron. Joining
  a session that already has peers takes its tempo; joining alone starts one at
  yours. Re-evaluating a pattern doesn't re-send an unchanged `setbpm`, so it
  won't undo a change someone else just made; edit the number to send it.
- **Play waits for the bar line.** Pressing play mid-bar starts on the session's
  next downbeat instead, so you come in on the beat rather than wherever you
  happened to press. The status line says `Waiting for Link bar…` while it holds.
  Alone in a session there is no phase to wait for, so play starts immediately.

Link's start/stop sync is not used. The tempo range is 30–300 BPM; a session
outside it is clamped, and that clamped tempo is what Cycletron sends back.

On macOS, the first time Link starts, the system asks to let Cycletron use the
local network. Allow it, or Link finds no peers. You can change it later in
System Settings → Privacy & Security → Local Network. If Link can't start, the
status line and the Preferences section say why.

Once playing, the two apps free-run against different clocks — Cycletron's
transport is anchored to its audio device, Link's to the system clock — so they
drift apart by the difference between those two, slowly. Use **Ableton Link:
Re-sync to Bar** in the command palette (also in Preferences → Ableton Link or
bound to a MIDI pad) to snap Cycletron back onto the next shared downbeat
without stopping playback.

---

## OSC output

Preferences → **OSC Output** streams the transport and every note onset out over
UDP, so Cycletron can drive the rest of the live-coding ecosystem — Hydra,
Resolume, TouchDesigner, SuperCollider, or a DMX lighting rig — without either
side knowing about the other. Tick **Send OSC over UDP**, set a host and port
(default `127.0.0.1:57120`), and save; the section reports the resolved target
or the reason it failed.

| Address | Arguments |
|---------|-----------|
| `/cycletron/transport` | `state` (`playing` / `paused` / `stopped`), `bpm`, `cps` |
| `/cycletron/cycle` | `cycle` — absolute transport position, sent every frame while playing |
| `/cycletron/hap` | `track`, `note` (NaN when unpitched), `dur` in cycles, `index` |

`/cycletron/cycle` and the haps for a frame are sent together in one bundle. A
frame with too many haps for one UDP packet is split across several bundles
sent back to back; only the first carries `/cycletron/cycle`. `bpm` is the exact
tempo, so it can be fractional.

Track names are the sound names the engine reports (`bd`, `sd`, `sawtooth`), the
same ones the visualizers colour by.

Onsets are emitted on the animation frame that crosses them (~16 ms), which is
what visuals and lighting want. It is **not** sample-accurate, so this is not a
way to drive an external sampler or synth in time — that needs full per-hap
parameter maps the engine doesn't expose yet.

Known limits:

- Output follows the screen's frame loop, so it pauses while the window is
  hidden or minimised. Onsets missed while hidden are not sent later.
- A note held across a bar line is sent again at the start of the next bar.

If sending fails (the receiver's host is unreachable, or macOS hasn't been
given local network access), the status line says so once, and the OSC
section in Preferences shows the last error.

---

## Immersive visualizer

**⌘⇧V** (or Visuals ▾ → Immersive) takes the music-reactive visualization
fullscreen, in any built-in mode or a pack's, **⌘⇧]** or the on-screen HUD to switch, AUTO to cycle
them, HIDE to drop the HUD. The Visuals menu also has a **Readable mode**
toggle that calms the ambient background for readability.

---

## Stage Mode

**⌘⇧F** (or Visuals ▾ → Stage Mode) is the performance view: the visualizer
full-bleed with your code drawn on top of it, and nothing else — no header,
no panels, no status bar. Notes glow in the code as they fire. Press **⌘⇧F**
again to leave; the hint stays on screen for the first few seconds.

You keep typing normally the whole time. The editor is still there and still
focused, just hidden behind the stage — evaluate, undo, and every other
shortcut work as usual. **Escape** still stops playback rather than exiting.

Everything on stage is drawn into a single canvas at a fixed output size
(1080p by default; 1440p and 4K in the Visuals menu), letterboxed to fit the
window. That matters for capture: resizing the window changes only the black
bars, never the frame, so **a screen or window recording stays a clean, stable
16:9** — point OBS or Loom at it and you get the performance with none of the
app chrome. The higher presets are worth it if you capture the window
directly on a HiDPI display and want a 1:1 match.

---

## Command line

The app binary is also a command line tool. It is
`/Applications/Cycletron.app/Contents/MacOS/cycletron` on macOS; on Linux the
deb puts `cycletron` on your PATH, and the AppImage takes the same arguments; on
Windows `cycletron.exe` attaches to PowerShell or Command Prompt for terminal
output while preserving redirected stdout/stderr.

```sh
cycletron render show.toml               # render a show file to a music video (docs/SHOW_FILES.md)
cycletron check song.strudel             # the AI's full review: validity, silence, mix, and the form with its bars
cycletron export song.strudel [out-dir]  # mix.wav + performance.json, what a render makes of each song
cycletron help
```

`render` is what File → Render Video… runs on the open show. On macOS 14 and
later it renders out of sight; elsewhere it paints in a small preview window
per job, and those windows must stay on screen. It needs ffmpeg installed
(Homebrew's, one on the PATH, or `FFMPEG_PATH`). It takes `--out`, `--song n`,
`--section label`, `--from s`, `--to s`, `--size WxH`, `--fps n`,
`--quality standard|small|master`, `--jobs n`,
`--fresh`, `--preview` (show the windows anyway) and `--progress json`. `check` takes `--cycles N` and `--strict`;
`export` takes `--passes N`, `--seconds N` and `--samples manifest.json`. While
Cycletron is running, the
same binary drives it: `cycletron play`, `pause`, `toggle`, `stop` (or `hush`),
`tempo 128`, `tempo-nudge -2`, and any `.strudel` or `.show.toml` path opens
in the window.

---

## Updates

Cycletron checks GitHub Releases for updates on startup (toggle in
Preferences → Updates) and on demand via Help → Check for Updates…. Updates
download only after you confirm, then the app relaunches. Update packages
are signed; the app checks each download against its built-in public key
before installing it. A .deb or AUR install is updated through the system
package manager; the app tells you when a new version is out.

---

## Troubleshooting

| Problem | What to try |
|---------|-------------|
| No sound | Press **Play** once to arm audio; check OS mute / sample rate; try Lesson 1. |
| AI panel does nothing | Enable AI first (AI panel → Enable AI…, or Preferences → AI). |
| AI fails | Preferences → key status; for local, confirm base URL and that the server is running. |
| Pattern silent | See [DIALECT.md](./DIALECT.md) (pan range, scale root, vowel numbers, commas in `< >`). Use Help → Dialect. |
| Weird errors | Help → Show Logs → copy diagnostic dump into a bug report. |
| API key prompt every launch (dev) | Export the env var in the shell you use for `cargo tauri dev`. |

---

## Help menu map

| Item | Purpose |
|------|---------|
| Keyboard Shortcuts… | Full shortcut list |
| Cycletron Dialect… | What differs from web Strudel on this engine, and what fails silently |
| User Guide… | This guide (in-app summary) |
| Open Strudel Docs (web) | Upstream learning; nearly all of it applies, Dialect lists the exceptions |
| Check for Updates… | Manual update check |
| Show Logs… / Show Welcome… / About Cycletron | Support and setup |

Engine ground truth for what the parser accepts: [STRUDEL_RS_SUPPORTED.md](./STRUDEL_RS_SUPPORTED.md).
