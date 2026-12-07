# UI smells

Adapted from "LLM UI Smells & How to Avoid Them" by birep:
https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb

Cycletron is a live-coding instrument: the Tauri app in `ui/`, the site in
`site/`, and the `cycletron` CLI in `src-tauri`. The chassis is already
chosen. Dark glass, cyan phosphor (`--accent` / `--neon`, `#47f6ff`), magenta
as edge light, monospace in the editor. Keep that. Do not repaint it as
default indigo, and do not sand it down into cream paper, a display serif,
or terracotta.

## Rule

A flourish stays only when it communicates state or hierarchy, or points at
the next action. If its only job is to show that the author could build it
(a timed glitch, a fake readout, a slogan), delete it.

Use this when changing layout, CSS, icons, motion, or any string a person
reads: `ui/index.html`, `ui/style.css`, `ui/src/`, Stage and visualizer
labels, `site/build.mjs`, `site/src/style.css`, CLI help and errors, the
README, and `docs/USER_GUIDE.md`. Dialect docs (`docs/DIALECT.md`,
`docs/STRUDEL_RS_SUPPORTED.md`) may name strudel-rs. A status line usually
should not.

## Check before adding

1. **Eyebrows.** Do not add a tiny uppercase tracked mono line above a
   heading, and do not prefix section titles with `//`. Monospace is for
   pattern code, mini-notation, paths, BPM, cycle position, and logs. Panel
   names can be short words at normal label size.

2. **Who is reading.** Write buttons, empty states, errors, and the default
   pattern for a musician. Do not explain Tauri, WASM, the worklet, "no JS
   in the signal path", bundle ids, or how the prompt is built, unless that
   person is choosing a dialect or opening About. One plain credit there is
   enough. An error should say what to do next ("Press Play, then try
   again"), not which layer threw.

3. **Badges and motion.** Show Live, Recording, Link, clip, or an unsaved
   dot when that state is exceptional and can change. Do not stamp
   `SYNC / LIVE`, `SYSTEM READY`, or `VERIFIED` on a view that is simply
   open. Animate while work is in flight (recording, rendering a show,
   loading samples, auditioning a sound). A steady Play state already has
   the transport. A pulse that never stops is decoration.

4. **Color.** New chrome uses the existing tokens in `ui/style.css` and
   `site/src/style.css`. One accent (cyan), flat fills, hairline borders.
   No indigo or violet defaults (`#6366f1`, `#8b5cf6`), no 135-degree page
   gradients, no blurred aurora orbs. Stage palettes may be saturated.
   They are the picture, not the chrome. Do not stack another glow on a
   control that is already labeled.

5. **Structure.** The pattern editor is the workspace. Give it the room.
   Separate the side panels with space, dividers, and type size. Do not
   nest cards, cut a tab notch into a panel, or lay the site out as a grid
   of identical tiles. Show files and the editor can share a row. They are
   not a dashboard.

6. **Icons.** No emoji in headings, nav, buttons, command-palette rows, or
   bullets. Reuse the SVG icons already in `ui/index.html`. Add an icon
   only when it distinguishes an action the text does not. Stage title
   cards are part of the song. They are not controls.

7. **Copy.** Name the action: Play, Stop, Enable AI, Import pack, Render.
   Skip Elevate, Supercharge, Unleash, Seamless, Empower, and "not just X,
   it's Y". The welcome tour and the AI consent dialog should state the
   fact (the assistant is off until enabled, and prompts plus the editor
   buffer go to the chosen provider). Do not sell it in the button. Hint
   text must not repeat the control. If a button is disabled, say what
   will enable it, in the tooltip, not as the label.

8. **Fit the instrument.** Terminal details are real when they are the
   instrument: editor font, cycle and voice numbers, MIDI in, Link, a
   record lamp while WAV capture is running. They are costume when the
   number is invented ("08 BARS" that is not this pattern), the heading is
   only a `//` comment, or a CRT glitch fires on a timer. The site's
   sentences are already plain. Keep new pages that plain. Do not add a
   second "quieter" theme. This product is not a journal.

## Quick pass

- Remove the new element. Did you lose state, hierarchy, or the next step? If no, leave it out.
- Could a player follow the string with no Rust, Tauri, or WASM vocabulary? If no, rewrite it.
- Does the animation stop when the job stops, and respect `prefers-reduced-motion` the way the site hero already does?
- Did you take color and spacing from the existing tokens instead of a new palette?
