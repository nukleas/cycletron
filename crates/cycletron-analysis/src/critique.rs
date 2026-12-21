//! Mix critique: heuristic musical lint (clipping, silent cycles, mono image,
//! semitone clashes, missing low end, static pitch) over a pattern's digest and
//! source. Not correctness — whether it is likely to sound good.

use serde::Serialize;

use crate::inspect::*;

/// A musical lint result: heuristic findings about a pattern's balance, built
/// over the inspect digest. Not about correctness — `validate_pattern` covers
/// that — but about whether the pattern is likely to sound good.
#[derive(Debug, Clone, Serialize)]
pub struct Critique {
    /// True when nothing rose to a warning (info-only or empty).
    pub ok: bool,
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    /// "warn" (likely a problem) or "note" (stylistic observation).
    pub severity: String,
    /// Machine-stable id, e.g. "clipping", "silent-cycles".
    pub code: String,
    pub message: String,
}

/// Critique a pattern over its evaluated window: heuristic checks over the
/// first loop (or the whole window if it doesn't repeat).
pub fn critique(ev: &crate::Evaluated) -> Critique {
    let d = ev.digest();
    let mut findings: Vec<Finding> = Vec::new();
    let warn = |c: &str, m: String| Finding {
        severity: "warn".to_string(),
        code: c.to_string(),
        message: m,
    };
    let note = |c: &str, m: String| Finding {
        severity: "note".to_string(),
        code: c.to_string(),
        message: m,
    };

    // Critique over the loop period when known, else the whole window.
    let span = d
        .period_cycles
        .unwrap_or(d.cycles_queried)
        .min(d.cycles.len());

    // --- Fully silent ------------------------------------------------------
    if d.total_events == 0 {
        findings.push(warn(
            "silent",
            "Pattern emits no events — nothing will sound.".to_string(),
        ));
        return Critique {
            ok: false,
            findings,
        };
    }

    // --- Silent cycles within the loop ------------------------------------
    let is_arranged = ev.code().contains("pickRestart") || ev.code().contains("arrange");
    let silent: Vec<usize> = d
        .silent_cycles
        .iter()
        .copied()
        .filter(|c| *c < span)
        .collect();
    if !silent.is_empty() {
        let list = silent
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        // In an arranged song, a brief stop or decaying reverb/chord tail at the
        // end of a section is intentional phrasing, not a broken loop.
        if is_arranged && silent.len() <= 4 {
            findings.push(note(
                "silent-cycles",
                format!(
                    "Cycle(s) {list} emit no new onsets — fine for a stop or ring-out tail; \
                     check if a section dropped out unintentionally."
                ),
            ));
        } else {
            findings.push(warn(
                "silent-cycles",
                format!("Cycle(s) {list} are silent — intentional rest, or a gap in the loop?"),
            ));
        }
    }

    // --- Per-instant analysis: clipping risk + semitone clashes + clutter -
    let mut peak_gain = 0.0f64;
    let mut peak_at: Option<(usize, usize)> = None; // (cycle, voices)
    let mut clash_example: Option<(usize, String, String)> = None;
    let mut clash_count = 0usize;
    let mut crowded_cycles = 0usize;
    let mut max_pitched_layers = 0usize;

    for cd in &d.cycles[..span] {
        let mut cycle_pitched_sounds: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        let mut i = 0;
        while i < cd.events.len() {
            let mut j = i + 1;
            while j < cd.events.len() && (cd.events[j].begin - cd.events[i].begin).abs() < 1e-6 {
                j += 1;
            }
            let group = &cd.events[i..j];

            let (gsum, source_count) = instant_loudness(group);
            if gsum > peak_gain {
                peak_gain = gsum;
                peak_at = Some((cd.cycle, source_count));
            }

            for e in group {
                if e.midi.is_some()
                    && let Some(s) = e.sound.as_deref()
                    && !is_percussive(s)
                {
                    cycle_pitched_sounds.insert(s);
                }
            }

            // Close semitone clashes (minor 2nd, or exposed upper-register b9).
            // Wide bass-under-melody intervals (e.g. F1 sub under Gb2/Ab4) are
            // normal Phrygian/extended harmony, not critical-band roughness.
            let midis: Vec<(i32, &str)> = group
                .iter()
                .filter_map(|e| e.midi.map(|m| (m, e.note.as_deref().unwrap_or(""))))
                .collect();
            for a in 0..midis.len() {
                for b in (a + 1)..midis.len() {
                    let diff = (midis[a].0 - midis[b].0).abs();
                    let lo = midis[a].0.min(midis[b].0);
                    if diff == 1 || (diff == 13 && lo >= 48) {
                        clash_count += 1;
                        if clash_example.is_none() {
                            clash_example =
                                Some((cd.cycle, midis[a].1.to_string(), midis[b].1.to_string()));
                        }
                    }
                }
            }
            i = j;
        }
        if cycle_pitched_sounds.len() >= 5 {
            crowded_cycles += 1;
            max_pitched_layers = max_pitched_layers.max(cycle_pitched_sounds.len());
        }
    }

    // --- dist + shape on the same voice ------------------------------------
    // `strudel-dsp`'s voice setup is `if dist {…} else if shape {…}`, so
    // setting both silently discards `shape`. It is an easy mistake to make
    // (they read as complementary "more grit" knobs) and it is invisible:
    // the pattern validates, plays, and is simply less distorted than written.
    {
        let mut dead: Vec<String> = Vec::new();
        for cd in &d.cycles[..span] {
            for e in &cd.events {
                if e.has_dead_shape() {
                    let who = e.sound.clone().unwrap_or_else(|| e.value.clone());
                    if !dead.contains(&who) {
                        dead.push(who);
                    }
                }
            }
        }
        if !dead.is_empty() {
            let shown = dead.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            let more = if dead.len() > 3 {
                format!(" (+{} more)", dead.len() - 3)
            } else {
                String::new()
            };
            findings.push(warn(
                "dist-shape-conflict",
                format!(
                    "{} voice(s) set BOTH dist() and shape() — {shown}{more}. The engine \
                     applies dist and IGNORES shape, so the shape value is dead. Keep one \
                     per voice: dist(x) drives (x+1), shape(s) drives (1+s)/(1-s), so shape \
                     is far stronger per unit.",
                    dead.len()
                ),
            ));
        }
    }

    if peak_gain > 2.0 {
        let (cyc, srcs) = peak_at.unwrap_or((0, 0));
        let msg = format!(
            "Loudest instant: {srcs} independent source(s) at cycle {cyc} summing to \
             ~{peak_gain:.1} (1.0 = full; level = gain×velocity×distortion-trim; chords \
             count once at g·√notes, drum transients weighted 0.5×). The master bus \
             soft-clips at x/(1+x), so a summed 2.0 emerges at 0.67 and the transients \
             flatten. Lower gains or thin the stack.",
        );
        // Hard clipping territory is a warn (blocks the gate); a hot-but-
        // plausible club mix (~2.0..3.3 weighted) is a note so punchy drops
        // with real headroom don't trip the gate.
        findings.push(if peak_gain > 3.3 {
            warn("clipping", msg)
        } else {
            note("hot-mix", msg)
        });
    }

    if span > 0 && crowded_cycles >= span.min(2) {
        findings.push(note(
            "overcrowded",
            format!(
                "{max_pitched_layers} distinct pitched instruments play in the same bar across \
                 {crowded_cycles} cycle(s) — the arrangement may sound overly busy. Thin or \
                 alternate layers across sections so the main hook and groove have space."
            ),
        ));
    }

    if let Some((cyc, a, b)) = clash_example {
        findings.push(note(
            "semitone-clash",
            format!(
                "{clash_count} simultaneous minor-2nd clash(es) (e.g. {a} vs {b} at cycle {cyc}). \
                 Harsh unless intentional — check the voicing.",
            ),
        ));
    }

    // --- Mono image -------------------------------------------------------
    // Centre-pan is the DEFAULT, so don't nag every sketch: only nudge on a
    // dense (5+ simultaneous voices), pitched mix where stereo width genuinely
    // helps — not a 3-voice drum-and-bass seed.
    if !d.uses_pan && d.max_voices >= 5 && d.note_low.is_some() {
        findings.push(note(
            "mono",
            format!(
                "All {} voices are centre-panned — the mix is mono. Consider .pan() or .jux(rev) for width.",
                d.max_voices
            ),
        ));
    }

    // --- Static one-bar loop (develop it) ---------------------------------
    // A pitched piece whose ENTIRE content repeats every single cycle is a
    // robotic one-bar loop — the thing the form critique never caught because it
    // only runs on pickRestart/arrange. Nudge toward multi-bar development. (A
    // developed piece has a longer period, so it won't trip this.)
    if d.period_cycles == Some(1) && d.note_low.is_some() {
        findings.push(note(
            "loop-development",
            "The whole pattern repeats every bar — a robotic one-bar loop. Develop it across \
             several bars: a `<[bar] [bar] [bar] [bar]>` phrase (motif + variation), `every()`/`off()` \
             variation, or a section arrangement, so the music evolves."
                .to_string(),
        ));
    }

    // --- No low-end anchor ------------------------------------------------
    let has_pitched = d.note_low.is_some();
    let low_pitch = d.note_low.as_ref().is_some_and(|n| n.midi < 48); // below C3
    let low_drum = d.sounds.iter().any(|s| {
        let s = s.to_lowercase();
        s.contains("bd")
            || s.contains("sub")
            || s.contains("bass")
            || s == "sbd"
            || s.contains("808")
    });
    if has_pitched && !low_pitch && !low_drum {
        findings.push(note(
            "no-low-end",
            "No low-frequency anchor: no kick/sub and the lowest pitch sits above C3. \
             Add a bass or kick for foundation."
                .to_string(),
        ));
    }

    // --- Static single-pitch melody ---------------------------------------
    if let (Some(lo), Some(hi)) = (&d.note_low, &d.note_high)
        && lo.midi == hi.midi
        && d.total_events > 2
    {
        findings.push(note(
            "static-pitch",
            format!(
                "Every pitched note is {} — the line never moves melodically.",
                lo.name
            ),
        ));
    }

    // --- Spectral masking / balance ---------------------------------------
    // Loudness (above) catches clipping; this catches the *other* way a mix
    // fails — a voice buried in a band another voice owns (the vocal-under-
    // strings case). Estimated symbolically from each voice's sound, register,
    // and filters; advisory notes only, so the gate still passes.
    findings.extend(crate::spectral::spectral_findings(ev, span.max(1)));

    let ok = !findings.iter().any(|f| f.severity == "warn");
    Critique { ok, findings }
}

/// Loudness estimate at one simultaneous onset instant, plus the number of
/// distinct `(sound, effective_gain)` sources.
///
/// Three corrections over a raw gain-sum:
/// 1. Chord tones from ONE source (same sound + level) are uncorrelated voices
///    — they sum in power (`g·√n`), not amplitude (`g·n`).
/// 2. Drum hits are millisecond transients, not sustained energy — weight `0.5×`.
/// 3. Level uses `EventDigest::effective_gain()` (folding in `velocity` and
///    distortion output trim), not raw `gain`.
pub fn instant_loudness(group: &[crate::inspect::EventDigest]) -> (f64, usize) {
    let mut sources: std::collections::HashMap<(String, u64), usize> =
        std::collections::HashMap::new();
    for e in group {
        let key = (
            e.sound.clone().unwrap_or_default(),
            e.effective_gain().to_bits(),
        );
        *sources.entry(key).or_insert(0) += 1;
    }
    let gsum: f64 = sources
        .iter()
        .map(|((sound, gbits), n)| {
            let weight = if is_percussive(sound) { 0.5 } else { 1.0 };
            f64::from_bits(*gbits) * (*n as f64).sqrt() * weight
        })
        .sum();
    (gsum, sources.len())
}

/// Peak simultaneous loudness across the first `cycles` cycles of `ev`, using
/// the same model as [`critique`].
pub fn peak_loudness(ev: &crate::evaluated::Evaluated, cycles: usize) -> f64 {
    let d = ev.digest();
    let span = d.cycles.len().min(cycles);
    let mut peak = 0.0f64;
    for cd in &d.cycles[..span] {
        let mut i = 0;
        while i < cd.events.len() {
            let mut j = i + 1;
            while j < cd.events.len() && (cd.events[j].begin - cd.events[i].begin).abs() < 1e-6 {
                j += 1;
            }
            let (gsum, _) = instant_loudness(&cd.events[i..j]);
            peak = peak.max(gsum);
            i = j;
        }
    }
    peak
}

/// Is this sound a drum/percussion voice (a short transient, not sustained
/// energy)? Matches the default drum names and drum-machine voices like
/// `RolandTR808_bd` (the voice is the suffix after the last `_`).
pub fn is_percussive(sound: &str) -> bool {
    const DRUMS: [&str; 12] = [
        "bd", "sd", "sn", "hh", "cp", "oh", "ht", "mt", "lt", "cr", "cb", "rs",
    ];
    let voice = sound.rsplit('_').next().unwrap_or(sound);
    DRUMS.contains(&voice)
}

/// Does a string look like a chord symbol the author forgot to `.voicing()`
/// (e.g. `Cm7`, `FM7`, `G#dim`)? An unvoiced chord symbol reaches the sampler
/// as a sound name and plays nothing.
fn looks_like_chord_symbol(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !('A'..='G').contains(&first) {
        return false;
    }
    let rest: String = chars.collect();
    let tail = rest.trim_start_matches(['#', 'b']);
    tail.is_empty()
        || ["m", "M", "maj", "min", "dim", "aug", "sus"]
            .iter()
            .any(|q| tail.starts_with(q))
        || tail.chars().all(|c| c.is_ascii_digit())
}

/// Strip `//` line comments and `/* ... */` block comments (keeping line
/// structure and string literals intact) so source-level token counting
/// ignores prose and `// @track` markers.
fn strip_comments(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut out = String::with_capacity(code.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&code[start..i]);
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let ch = code[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn lint_tempo_directives(stripped: &str, findings: &mut Vec<Finding>) {
    let bytes = stripped.as_bytes();
    for directive in ["setbpm", "setcpm", "setcps"] {
        let mut from = 0usize;
        while let Some(rel) = stripped[from..].find(directive) {
            let at = from + rel;
            let after = at + directive.len();
            let before_ok =
                at == 0 || (!bytes[at - 1].is_ascii_alphanumeric() && bytes[at - 1] != b'_');
            let after_ok = after >= bytes.len()
                || (!bytes[after].is_ascii_alphanumeric() && bytes[after] != b'_');
            if before_ok && after_ok {
                let mut p = after;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if bytes.get(p) == Some(&b'(')
                    && let Some(close_rel) = stripped[p + 1..].find(')')
                {
                    let raw_arg = stripped[p + 1..p + 1 + close_rel].trim();
                    if !raw_arg.is_empty()
                        && let Ok(val) = raw_arg.parse::<f64>()
                        && !(val.is_finite() && val > 0.0)
                    {
                        findings.push(Finding {
                            severity: "warn".to_string(),
                            code: "invalid-tempo".to_string(),
                            message: format!(
                                "{directive}({raw_arg}) sets a non-positive tempo — use a positive number such as setbpm(120)."
                            ),
                        });
                    }
                }
            }
            from = after;
        }
    }
}

/// Source-level lints for silent failures the digest can't see. Today: a
/// `chord(...)` with no matching `.voicing()` — the chord symbol never
/// expands to pitches, so the layer is silent even though the sound name on
/// the chain is legal (the digest-level check only catches the
/// symbol-used-AS-sound case) — plus non-positive `setbpm`/`setcpm`/`setcps`.
pub fn lint_source(code: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    let stripped = strip_comments(code);
    lint_tempo_directives(&stripped, &mut findings);
    let chords = stripped.matches("chord(").count();
    let voicings = stripped.matches(".voicing(").count();
    if chords > voicings {
        findings.push(Finding {
            severity: "warn".to_string(),
            code: "unvoiced-chord".to_string(),
            message: format!(
                "{chords} chord(…) call(s) but only {voicings} .voicing() — an unvoiced chord \
                 symbol never expands to pitches, so that layer is SILENT. Write \
                 chord(\"<Cm7 FM7>\").voicing().s(…)."
            ),
        });
    }
    // Informational: a melodic pattern with no instrument assigned plays a bare
    // sine (the default). Audible, but usually not intended — nudge to pick a
    // sound. Coarse whole-document check (a `.s(...)` anywhere suppresses it), so
    // it never false-warns a piece that does assign sounds.
    let melodic = stripped.contains("note(") || stripped.contains(".n(");
    let has_instrument = stripped.contains(".s(")
        || stripped.contains(".sound(")
        || stripped.contains("s(\"")
        || stripped.contains("sound(");
    if melodic && !has_instrument {
        findings.push(Finding {
            severity: "note".to_string(),
            code: "default-synth".to_string(),
            message: "a note(…) layer has no .s()/.sound() — it plays a bare sine (the default). \
                      Add .s(\"…\") to pick an instrument."
                .to_string(),
        });
    }
    let sims =
        crate::simplify::find_simplifications(code, &crate::simplify::SimplifyOptions::default());
    if !sims.is_empty() {
        let preview = sims
            .iter()
            .take(3)
            .map(|s| s.summary.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        let more = if sims.len() > 3 {
            format!(" (+{} more)", sims.len() - 3)
        } else {
            String::new()
        };
        findings.push(Finding {
            severity: "note".to_string(),
            code: "simplify-syntax".to_string(),
            message: format!("Syntax can be simplified ({preview}{more})."),
        });
    }
    findings
}

/// Lint a digest for events that evaluate fine but will be SILENT (or broken)
/// at audio time — the failure class `validate` alone can't see: invented
/// sound names, unvoiced chord symbols, out-of-range pan (negative pan is NaN
/// in the panner), and gm_* streaming making cycle 0 empty. `known` is the
/// resolvable sound set (see `sounds::known_sound_set`); any `gm_*` name is
/// accepted since GM instruments stream on demand.
pub fn lint_digest(d: &PatternDigest, known: &crate::sounds::SoundSet) -> Vec<Finding> {
    let mut findings = Vec::new();
    let warn = |c: &str, m: String| Finding {
        severity: "warn".to_string(),
        code: c.to_string(),
        message: m,
    };
    let note = |c: &str, m: String| Finding {
        severity: "note".to_string(),
        code: c.to_string(),
        message: m,
    };

    // --- Unknown sound names → silent layers -------------------------------
    for s in &d.sounds {
        if known.contains(s) || s.starts_with("gm_") {
            continue;
        }
        if looks_like_chord_symbol(s) {
            findings.push(warn(
                "unvoiced-chord",
                format!(
                    "'{s}' reaches the sampler as a sound name — this layer is SILENT. \
                     It looks like a chord symbol: chord(\"…\") needs .voicing() before .s(…)."
                ),
            ));
            continue;
        }
        let prefix: String = s.chars().take(3).collect();
        let mut suggestions: Vec<&str> = known
            .iter()
            .filter(|k| k.starts_with(&prefix) || k.contains(s.as_str()) || s.contains(*k))
            .collect();
        suggestions.sort();
        suggestions.truncate(3);
        let hint = if suggestions.is_empty() {
            "Check list_sounds for what exists.".to_string()
        } else {
            format!(
                "Did you mean {}?",
                suggestions
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(" / ")
            )
        };
        findings.push(warn(
            "unknown-sound",
            format!("'{s}' is not a loaded sound — this layer is SILENT. {hint}"),
        ));
    }

    // --- Pan out of range → NaN / broken image ------------------------------
    let mut bad_pan: Option<f64> = None;
    for cd in &d.cycles {
        for e in &cd.events {
            if let Some(p) = e.pan
                && !(0.0..=1.0).contains(&p)
            {
                bad_pan = Some(p);
            }
        }
    }
    if let Some(p) = bad_pan {
        let detail = if p < 0.0 {
            "negative pan is sqrt(-x) = NaN in the panner — the event is completely silent"
        } else {
            "pan is 0..1 (0=left, 0.5=centre, 1=right)"
        };
        findings.push(warn(
            "pan-range",
            format!("pan {p:.2} is outside 0..1 — {detail}. Use e.g. .pan(sine.range(0.2, 0.8))."),
        ));
    }

    // --- GM streaming: cycle 0 silence is expected, not a bug ---------------
    if d.silent_cycles.contains(&0) && d.sounds.iter().any(|s| s.starts_with("gm_")) {
        findings.push(note(
            "gm-first-cycle",
            "Cycle 0 is silent and the pattern uses gm_* instruments — soundfonts stream in \
             on first use, so an empty first cycle is expected. Judge from cycle 1 onward."
                .to_string(),
        ));
    }

    findings
}

/// Render a critique as a compact human/agent-readable report.
pub fn critique_to_text(c: &Critique) -> String {
    use std::fmt::Write;
    if c.findings.is_empty() {
        return "Critique: nothing flagged — the pattern looks balanced.".to_string();
    }
    let warns = c.findings.iter().filter(|f| f.severity == "warn").count();
    let notes = c.findings.len() - warns;
    let mut s = String::new();
    let _ = writeln!(s, "Critique: {warns} warning(s), {notes} note(s).");
    for f in &c.findings {
        let mark = if f.severity == "warn" { "⚠" } else { "•" };
        let _ = writeln!(s, "  {mark} [{}] {}", f.code, f.message);
    }
    s
}

// ---------------------------------------------------------------------------
// Form critique
