//! One evaluation, shared by every analysis. `Evaluated::new` parses+executes
//! the source once and sweeps the query window once; `critique`, `analyze`,
//! `critique_form`, and the spectral pass all read the same haps instead of
//! re-executing the pattern per analysis (the review pipeline used to pay up
//! to seven parse+execute passes and six query sweeps per call).

use strudel_core::{Hap, Value};

use crate::execute::execute;
use crate::inspect::{
    CycleDigest, EventDigest, NoteRef, PatternDigest, event_from_hap, smallest_period,
};

/// Hard ceiling on the analysis window, in cycles.
///
/// This used to be 64, which silently truncated any full song: `lockout.strudel`
/// is 108 cycles, so its last three sections were never looked at — while the
/// form critique cheerfully told you to "re-run with cycles=108", advice the
/// clamp made impossible to follow. 512 covers a long arrangement with room to
/// spare; cost is linear in the window and callers still pass small windows
/// (the in-app default is 8) for fragments.
pub const MAX_ANALYSIS_CYCLES: usize = 512;

/// Maximum literal argument accepted for `.chop(N)` or `.ply(N)` before
/// rejecting event amplification ahead of evaluation.
pub const MAX_CHOP_PLY: usize = 4096;

/// Cumulative hap ceiling across all queried cycles in [`Evaluated::new`] and
/// [`crate::length::detect_pattern_length`].
pub const MAX_EVALUATED_HAPS: usize = 250_000;

/// Fast source pre-check rejecting literal `.chop(N)` or `.ply(N)` arguments
/// above [`MAX_CHOP_PLY`], ignoring occurrences inside `//` or `/* */` comments
/// and unrelated string literals.
pub fn check_amplification_bounds(code: &str) -> Result<(), String> {
    let bytes = code.as_bytes();
    let mut i = 0usize;

    // Skip optional YAML frontmatter at top of file.
    if code.starts_with("---\n") || code.starts_with("---\r\n") {
        let mut pos = if code.starts_with("---\r\n") { 5 } else { 4 };
        while pos < bytes.len() {
            let line_end = code[pos..]
                .find('\n')
                .map_or(bytes.len(), |off| pos + off + 1);
            if code[pos..line_end].trim() == "---" {
                i = line_end;
                break;
            }
            pos = line_end;
        }
    }

    let mut prev_ident = "";
    let mut prev_was_dot = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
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
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_quoted(bytes, i);
            prev_ident = "";
            prev_was_dot = false;
            continue;
        }
        if b == b'.' {
            prev_was_dot = true;
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code[start..i];
            let is_decl_name =
                !prev_was_dot && matches!(prev_ident, "function" | "const" | "let" | "var");
            if !is_decl_name && matches!(ident, "chop" | "ply") {
                let p = skip_ws_and_comments(bytes, i);
                if bytes.get(p) == Some(&b'(') {
                    check_chop_ply_arg(code, ident, p + 1)?;
                }
            }
            prev_ident = ident;
            prev_was_dot = false;
            continue;
        }
        prev_ident = "";
        prev_was_dot = false;
        i += 1;
    }
    Ok(())
}

fn skip_quoted(bytes: &[u8], open_idx: usize) -> usize {
    let q = bytes[open_idx];
    let mut i = open_idx + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == q {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            break;
        }
    }
    i
}

fn check_chop_ply_arg(code: &str, method: &str, after_open: usize) -> Result<(), String> {
    let bytes = code.as_bytes();
    let arg_start = skip_ws_and_comments(bytes, after_open);
    if arg_start >= bytes.len() {
        return Ok(());
    }
    if matches!(bytes[arg_start], b'"' | b'\'' | b'`') {
        let str_end = skip_quoted(bytes, arg_start);
        if str_end > arg_start + 1 && bytes.get(str_end - 1) == Some(&bytes[arg_start]) {
            let inner = &code[arg_start + 1..str_end - 1];
            for tok in inner.split(|c: char| {
                c.is_whitespace() || matches!(c, '<' | '>' | '[' | ']' | '{' | '}' | ',' | '|')
            }) {
                let base = tok.split(['*', '!', '@', '/']).next().unwrap_or(tok).trim();
                if !base.is_empty()
                    && base.chars().all(|c| c.is_ascii_digit() || c == '.')
                    && let Ok(v) = base.parse::<f64>()
                    && (!v.is_finite() || v > MAX_CHOP_PLY as f64)
                {
                    return Err(format!(
                        ".{method}({base}) exceeds the {MAX_CHOP_PLY} slice limit; use {MAX_CHOP_PLY} or lower."
                    ));
                }
            }
        }
        return Ok(());
    }

    let mut j = arg_start;
    if matches!(bytes.get(j), Some(b'+' | b'-')) {
        j += 1;
    }
    let digits_start = j;
    let mut saw_digit = false;
    while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.' || bytes[j] == b'_') {
        saw_digit |= bytes[j].is_ascii_digit();
        j += 1;
    }
    if !saw_digit {
        return Ok(());
    }
    let after_num = skip_ws_and_comments(bytes, j);
    if !matches!(bytes.get(after_num), Some(b')' | b',')) {
        return Ok(());
    }
    let raw = code[arg_start..j].trim();
    let cleaned: String = code[digits_start..j]
        .chars()
        .filter(|&c| c != '_')
        .collect();
    let is_neg = bytes[arg_start] == b'-';
    if !is_neg {
        match cleaned.parse::<f64>() {
            Ok(v) if v.is_finite() && v <= MAX_CHOP_PLY as f64 => {}
            _ => {
                return Err(format!(
                    ".{method}({raw}) exceeds the {MAX_CHOP_PLY} slice limit; use {MAX_CHOP_PLY} or lower."
                ));
            }
        }
    }
    Ok(())
}

/// A pattern evaluated once over a fixed cycle window: the raw per-cycle haps
/// (unfiltered — sustained and continuous events included) plus the folded
/// [`PatternDigest`].
pub struct Evaluated {
    code: String,
    bpm: Option<f64>,
    seconds_per_cycle: Option<f64>,
    /// `haps[c]` = raw `query_arc(c, c+1)` output.
    haps: Vec<Vec<Hap<Value>>>,
    digest: PatternDigest,
}

impl Evaluated {
    /// Parse + execute once, query `cycles` cycles once (clamped to
    /// `1..=`[`MAX_ANALYSIS_CYCLES`]), and fold the digest.
    pub fn new(code: &str, cycles: usize) -> Result<Self, String> {
        check_amplification_bounds(code)?;
        let cycles = cycles.clamp(1, MAX_ANALYSIS_CYCLES);
        let out = execute(code)?;
        let tempo = out.tempo.filter(|t| t.cps.is_finite() && t.cps > 0.0);
        let bpm = tempo
            .map(|t| t.to_bpm())
            .filter(|b| b.is_finite() && *b > 0.0);
        let seconds_per_cycle = tempo
            .map(|t| 1.0 / t.cps)
            .filter(|s| s.is_finite() && *s > 0.0);
        let mut haps: Vec<Vec<Hap<Value>>> = Vec::with_capacity(cycles);
        let mut total_haps = 0usize;
        for c in 0..cycles {
            let cycle_haps = out.pattern.query_arc(c as i32, c as i32 + 1);
            total_haps = total_haps.saturating_add(cycle_haps.len());
            if total_haps > MAX_EVALUATED_HAPS {
                return Err(format!(
                    "Pattern generates more than {MAX_EVALUATED_HAPS} events across {} cycle(s); lower chop, ply, or fast multipliers.",
                    c + 1
                ));
            }
            haps.push(cycle_haps);
        }
        let digest = fold_digest(&haps, bpm, seconds_per_cycle);
        Ok(Self {
            code: code.to_string(),
            bpm,
            seconds_per_cycle,
            haps,
            digest,
        })
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    /// The number of cycles queried.
    pub fn window(&self) -> usize {
        self.haps.len()
    }

    pub fn bpm(&self) -> Option<f64> {
        self.bpm
    }

    pub fn seconds_per_cycle(&self) -> Option<f64> {
        self.seconds_per_cycle
    }

    pub fn digest(&self) -> &PatternDigest {
        &self.digest
    }

    /// Whether ANY hap (onset, sustained, or continuous) landed in the window.
    /// The emptiness gate corpus-check runs — weaker than "has onsets", so a
    /// pattern of pure continuous signals still counts as emitting.
    pub fn has_any_haps(&self) -> bool {
        self.haps.iter().any(|h| !h.is_empty())
    }

    /// Take the digest without cloning — for inspect-only callers.
    pub fn into_digest(self) -> PatternDigest {
        self.digest
    }

    pub(crate) fn cycle_haps(&self) -> &[Vec<Hap<Value>>] {
        &self.haps
    }
}

/// The emptiness gate shared by corpus tooling and the generators: the code
/// must evaluate AND emit at least one hap within `window` cycles. A pattern
/// that parses but stays silent across the window is a curation/generation
/// bug.
pub fn validate_emits(code: &str, window: usize) -> Result<(), String> {
    let ev = Evaluated::new(code, window)?;
    if ev.has_any_haps() {
        Ok(())
    } else {
        Err(format!(
            "pattern emits no events in {window} cycles — silent pattern"
        ))
    }
}

/// Strict playability gate: evaluates `code` across `window` cycles, requires
/// at least one emitted hap, and fails on dead-layer bugs (`unvoiced-chord` in
/// source or `unknown-sound` against `known`). Advisory mix/form findings do
/// not fail this check.
pub fn validate_playable(
    code: &str,
    window: usize,
    known: &crate::sounds::SoundSet,
) -> Result<(), String> {
    let ev = Evaluated::new(code, window)?;
    if !ev.has_any_haps() {
        return Err(format!(
            "pattern emits no events in {window} cycles — silent pattern"
        ));
    }
    let mut dead: Vec<String> = Vec::new();
    for f in crate::lint_source(code) {
        if f.code == "unvoiced-chord" {
            dead.push(format!("{}: {}", f.code, f.message));
        }
    }
    for f in crate::lint_digest(ev.digest(), known) {
        if f.code == "unknown-sound" {
            dead.push(format!("{}: {}", f.code, f.message));
        }
    }
    if dead.is_empty() {
        Ok(())
    } else {
        Err(dead.join("\n"))
    }
}

/// Fold raw per-cycle haps into the serializable digest (onset events only).
fn fold_digest(
    haps: &[Vec<Hap<Value>>],
    bpm: Option<f64>,
    seconds_per_cycle: Option<f64>,
) -> PatternDigest {
    let cycles = haps.len();
    let mut cycle_digests: Vec<CycleDigest> = Vec::with_capacity(cycles);
    let mut total_events = 0usize;
    let mut silent_cycles = Vec::new();
    // Latest absolute time (in cycles) any event so far is still sounding
    // until — a cycle with no onsets is NOT silent while a held note (e.g. a
    // drone under `.slow(4)`) sustains through it.
    let mut sounding_until = 0.0f64;
    let mut max_voices = 0usize;
    let mut sounds: Vec<String> = Vec::new();
    let mut note_low: Option<NoteRef> = None;
    let mut note_high: Option<NoteRef> = None;
    let mut uses_pan = false;

    for (c, cycle_haps) in haps.iter().enumerate() {
        let mut events: Vec<EventDigest> = Vec::new();

        for hap in cycle_haps {
            // Only count events whose onset falls in this cycle — clipped
            // fragments of events that began earlier have no onset here.
            if !hap.has_onset() {
                continue;
            }
            let whole = hap.whole_or_part();
            let begin = (whole.begin.to_f64() - c as f64).clamp(0.0, 1.0);
            let duration = (whole.end.to_f64() - whole.begin.to_f64()).max(0.0);
            sounding_until = sounding_until.max(whole.end.to_f64());

            let ev = event_from_hap(hap, begin, duration);

            if let Some(s) = &ev.sound
                && !sounds.iter().any(|x| x == s)
            {
                sounds.push(s.clone());
            }
            if let (Some(name), Some(midi)) = (&ev.note, ev.midi) {
                if note_low.as_ref().is_none_or(|n| midi < n.midi) {
                    note_low = Some(NoteRef {
                        name: name.clone(),
                        midi,
                    });
                }
                if note_high.as_ref().is_none_or(|n| midi > n.midi) {
                    note_high = Some(NoteRef {
                        name: name.clone(),
                        midi,
                    });
                }
            }
            if ev.pan.is_some_and(|p| (p - 0.5).abs() > 1e-6) {
                uses_pan = true;
            }
            events.push(ev);
        }

        events.sort_by(|a, b| {
            a.begin
                .partial_cmp(&b.begin)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        total_events += events.len();
        if events.is_empty() && sounding_until <= c as f64 + 1e-9 {
            silent_cycles.push(c);
        }
        max_voices = max_voices.max(simultaneity(&events));

        cycle_digests.push(CycleDigest { cycle: c, events });
    }

    sounds.sort();
    let period_cycles = detect_period(&cycle_digests);

    PatternDigest {
        cycles_queried: cycles,
        bpm,
        seconds_per_cycle,
        total_events,
        period_cycles,
        silent_cycles,
        max_voices,
        sounds,
        note_low,
        note_high,
        uses_pan,
        cycles: cycle_digests,
    }
}

/// Maximum number of events sharing the same onset instant (stack/chord depth).
fn simultaneity(events: &[EventDigest]) -> usize {
    let mut max = 0usize;
    let mut i = 0;
    while i < events.len() {
        let mut j = i + 1;
        while j < events.len() && (events[j].begin - events[i].begin).abs() < 1e-6 {
            j += 1;
        }
        max = max.max(j - i);
        i = j;
    }
    max
}

/// Find the smallest period `p` such that every cycle equals the cycle `p`
/// later, across the whole window. Returns None if no repeat is observed.
fn detect_period(cycles: &[CycleDigest]) -> Option<usize> {
    let sigs: Vec<String> = cycles.iter().map(cycle_signature).collect();
    smallest_period(&sigs)
}

/// A stable string fingerprint of a cycle's onsets, for period comparison.
fn cycle_signature(cd: &CycleDigest) -> String {
    let mut parts: Vec<String> = cd
        .events
        .iter()
        .map(|e| {
            format!(
                "{:.4}:{}:{}:{}",
                e.begin,
                e.sound.as_deref().unwrap_or(""),
                e.midi.map_or_else(String::new, |m| m.to_string()),
                e.value,
            )
        })
        .collect();
    parts.sort();
    parts.join("|")
}
