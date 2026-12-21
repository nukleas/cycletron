//! Form critique: read a pattern's section structure (pickRestart labels /
//! density) and flag off-grid sections, weak energy arcs, and other
//! arrangement-shape problems. Shares the [`Critique`]/[`Finding`] vocabulary
//! with the mix critique.

use serde::Serialize;

use crate::arrangement::analyze;
use crate::critique::{Critique, Finding};
use crate::inspect::*;

/// Rough energy tier for a section name (`intro`, `drop`, `lift`, …). Used to
/// sanity-check that named sections have the density their name implies.
/// 1 = low (intro/break/outro), 3 = rising (lift/build), 5 = peak (drop/chorus),
/// 2 = mid/default (verse).
pub(crate) fn label_energy(name: &str) -> i32 {
    let n = name.to_lowercase();
    let has = |k: &str| n.contains(k);
    if has("drop") || has("chorus") || has("climax") || has("hook") || has("peak") || has("final") {
        5
    } else if has("lift") || has("build") || has("riser") || has("pre") || has("listen") {
        3
    } else if has("intro")
        || has("open")
        || has("break")
        || has("outro")
        || has("logo")
        || has("ambient")
        || has("bridge")
    {
        1
    } else {
        2
    }
}

/// Maximum total expanded selector slots in a `pickRestart` form before
/// label expansion aborts (`None`) to prevent unbounded allocation.
pub const MAX_FORM_SLOTS: usize = 4096;

/// Best-effort extraction of the ordered section labels from a `pickRestart`
/// selector like `"<intro verse drop break>"`. `label!N` (replicate: N slots,
/// section restarts each slot) and `label@N` (weight: one N-cycle continuous
/// slot) both expand to N copies — either way the label occupies N × slow(n)
/// cycles of the form. Other modifiers (`*`, `(`, `:`) are stripped. Returns
/// `None` unless it finds ≥2 name-like tokens (so numeric note selectors like
/// `<0 2 4>` don't get treated as form) or when cumulative expanded slots
/// exceed [`MAX_FORM_SLOTS`].
pub(crate) fn parse_pickrestart_labels(code: &str) -> Option<Vec<String>> {
    let pr = code.find(".pickRestart(")?;
    let before = &code[..pr];
    let open = before.rfind('<')?;
    let close_rel = before[open..].find('>')?;
    let inner = &before[open + 1..open + close_rel];
    let mut labels: Vec<String> = Vec::new();
    for t in inner.split_whitespace() {
        let base = t.split(|c| "@*!(:".contains(c)).next().unwrap_or(t).trim();
        let keep = !base.is_empty() && base.chars().any(|c| c.is_ascii_alphabetic());
        if !keep {
            continue;
        }
        // `label!3` → 3 restarting slots; `label@3` → one 3-cycle slot;
        // bare `label!` → mini-notation default 2.
        let reps = match t.find(['!', '@']) {
            Some(i) => {
                let digits: String = t[i + 1..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if digits.is_empty() {
                    if t.as_bytes()[i] == b'!' { 2 } else { 1 }
                } else {
                    match digits.parse::<usize>() {
                        Ok(n) if n <= MAX_FORM_SLOTS => n,
                        _ => return None,
                    }
                }
            }
            None => 1,
        };
        if labels.len().saturating_add(reps) > MAX_FORM_SLOTS {
            return None;
        }
        labels.extend(std::iter::repeat_n(base.to_string(), reps));
    }
    (labels.len() >= 2).then_some(labels)
}

/// The `.slow(n)` factor applied to the pickRestart selector, if present
/// between the selector's `<...>` and `.pickRestart(`. This is the per-token
/// section length in cycles.
pub(crate) fn parse_pickrestart_slow(code: &str) -> Option<u32> {
    let pr = code.find(".pickRestart(")?;
    let before = &code[..pr];
    let close = before.rfind('>')?;
    let tail = &before[close..];
    let s = tail.find(".slow(")?;
    let rest = &tail[s + ".slow(".len()..];
    let end = rest.find(')')?;
    let n = rest[..end].trim().parse::<f64>().ok()?;
    (n.is_finite() && (1.0..=MAX_FORM_SLOTS as f64).contains(&n)).then_some(n.round() as u32)
}

/// One named section of a `pickRestart` song form, in cycles.
#[derive(Debug, Clone, Serialize)]
pub struct LabeledSection {
    pub label: String,
    pub start_cycle: usize,
    pub cycles: usize,
}

impl LabeledSection {
    /// Inclusive last cycle.
    pub fn end_cycle(&self) -> usize {
        self.start_cycle + self.cycles - 1
    }
}

/// The song form a `pickRestart` selector declares: each label run lasts
/// `run × .slow(n)` cycles, one cycle per slot without `.slow`. `None` unless
/// the labels parse.
pub fn pickrestart_sections(code: &str) -> Option<Vec<LabeledSection>> {
    let labels = parse_pickrestart_labels(code)?;
    let n = parse_pickrestart_slow(code).unwrap_or(1);
    Some(merge_labels(&labels, n))
}

/// Merge consecutive repeats: `<a a b>` = section a × 2n, b × n.
fn merge_labels(labels: &[String], n: u32) -> Vec<LabeledSection> {
    let mut sections = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < labels.len() {
        let mut j = i + 1;
        while j < labels.len() && labels[j] == labels[i] {
            j += 1;
        }
        let cycles = (j - i) * n as usize;
        sections.push(LabeledSection {
            label: labels[i].clone(),
            start_cycle: start,
            cycles,
        });
        start += cycles;
        i = j;
    }
    sections
}

/// One section of the song form, from either pickRestart labels (ground
/// truth) or density segmentation (fallback).
struct FormSection {
    label: String,
    start_cycle: usize,
    end_cycle: usize,
    cycles: usize,
    /// Mean events/cycle over the part of the section inside the scanned
    /// window; `None` when the section lies entirely beyond it.
    density: Option<f64>,
}

/// Critique a pattern's FORM: whether it's arranged like a song rather than one
/// looping bar. When a `pickRestart` selector parses, its **labels are the
/// ground truth**: sections are `label run × .slow(n)` cycles (consecutive
/// repeats of a label merge into one section) and density segmentation is not
/// consulted — instrumentation flicker inside a section can no longer invent
/// phantom sections. Without `.slow(n)` each slot is one cycle, so `@n`
/// weights alone set the lengths.
/// Without pickRestart, falls back to density segmentation as before.
/// `cycles` clamps to 8..=64.
pub fn critique_form(ev: &crate::Evaluated) -> Critique {
    let code = ev.code();
    let d = ev.digest();
    let window = ev.window();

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

    let density_over = |start: usize, end: usize| -> Option<f64> {
        let last = end.min(d.cycles.len().saturating_sub(1));
        if start > last {
            return None;
        }
        let n = last - start + 1;
        let events: usize = d.cycles[start..=last].iter().map(|c| c.events.len()).sum();
        Some(events as f64 / n as f64)
    };

    let labels = parse_pickrestart_labels(code);
    let mut sections: Vec<FormSection> = Vec::new();
    let mut labels_known = false;

    if let Some(labels) = &labels {
        labels_known = true;
        sections = merge_labels(labels, parse_pickrestart_slow(code).unwrap_or(1))
            .into_iter()
            .map(|s| FormSection {
                density: density_over(s.start_cycle, s.end_cycle()),
                end_cycle: s.end_cycle(),
                label: s.label,
                start_cycle: s.start_cycle,
                cycles: s.cycles,
            })
            .collect();
        let off: Vec<String> = sections
            .iter()
            .filter(|s| s.cycles % 4 != 0)
            .map(|s| format!("{} ({})", s.label, s.cycles))
            .collect();
        if !off.is_empty() {
            findings.push(warn(
                "off-grid",
                format!(
                    "Section length in cycles is not a whole number of 4-bar phrases: {}. \
                     Set lengths with @n weights or .slow(n) on the selector.",
                    off.join(", ")
                ),
            ));
        }
        let start = sections.last().map_or(0, |s| s.end_cycle + 1);
        if start > window {
            findings.push(note(
                "window-short",
                format!(
                    "The form spans {start} cycles but only {window} were scanned — \
                     density checks skip the tail. Re-run with cycles={start} to cover \
                     the whole song.",
                ),
            ));
        }
    }

    if !labels_known {
        // Fallback: density segmentation (no pickRestart to trust).
        let a = analyze(ev);
        if a.sections.len() <= 1 && a.window_cycles >= 8 {
            let span = a.period_cycles.unwrap_or(a.window_cycles);
            findings.push(note(
                "no-form",
                format!(
                    "One continuous texture over {span} cycles — no sections. For a full song, \
                     plan a FORM and split it with a pickRestart selector."
                ),
            ));
        }
        if a.sections.len() >= 2 {
            for s in &a.sections {
                if s.cycles % 4 != 0 {
                    let nearest = ((s.cycles + 2) / 4).max(1) * 4;
                    findings.push(warn(
                        "off-grid",
                        format!(
                            "Section {} is {} cycle(s) — not a whole number of 4-bar phrases. \
                             Snap it to {} bars.",
                            s.label, s.cycles, nearest
                        ),
                    ));
                }
            }
        }
        sections = a
            .sections
            .iter()
            .map(|s| FormSection {
                label: s.label.clone(),
                start_cycle: s.start_cycle,
                end_cycle: s.end_cycle,
                cycles: s.cycles,
                density: Some(s.avg_events_per_cycle),
            })
            .collect();
    }

    // --- Energy contrast + front-loading (density-known sections) ---------
    let dens: Vec<(usize, f64)> = sections
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.density.map(|d| (i, d)))
        .collect();
    if dens.len() >= 3 {
        let maxd = dens.iter().map(|(_, d)| *d).fold(0.0_f64, f64::max);
        let mind = dens.iter().map(|(_, d)| *d).fold(f64::MAX, f64::min);
        if maxd > 0.0 && (maxd - mind) / maxd < 0.20 {
            findings.push(warn(
                "flat-energy",
                format!(
                    "All {} sections sit near {maxd:.1} events/cycle — no build or drop. \
                     Add/remove layers so the peak is clearly denser than the intro/break.",
                    dens.len()
                ),
            ));
        }
        let peak = dens
            .iter()
            .max_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, _)| *i)
            .unwrap_or(0);
        if peak == 0 {
            findings.push(note(
                "front-loaded",
                "The busiest section is the very first one — the arrangement thins out instead \
                 of building toward a peak (drop/climax)."
                    .to_string(),
            ));
        }
    }

    // --- Static upper-register melodic loop under a long section -----------
    // Bass/acid ostinatos below G3 (MIDI 55) and filter-swept lines are meant
    // to lock a groove while timbre moves. Flag (as an advisory note, never a
    // hard playback block) only when mid/upper melodic voices repeat ≥4× with
    // identical pitch, timing, AND filter/gain state across every bar.
    let cycle_haps = ev.cycle_haps();
    for s in &sections {
        if s.cycles < 4 || s.start_cycle >= d.cycles.len() {
            continue;
        }
        let last = s.end_cycle.min(d.cycles.len() - 1);
        let mut melodic_cycles = 0usize;
        let cycle_sigs: Vec<String> = (s.start_cycle..=last)
            .map(|c| {
                let lpf_sig = cycle_haps
                    .get(c)
                    .map(|hs| {
                        let mut cuts: Vec<i64> = hs
                            .iter()
                            .filter(|h| h.has_onset())
                            .filter_map(|h| {
                                h.context
                                    .get(&strudel_core::ContextKey::Cutoff)
                                    .and_then(crate::inspect::value_to_f64)
                                    .map(|hz| (hz / 50.0).round() as i64)
                            })
                            .collect();
                        cuts.sort_unstable();
                        cuts.dedup();
                        cuts.into_iter()
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .unwrap_or_default();
                let mut notes: Vec<String> = d.cycles[c]
                    .events
                    .iter()
                    .filter_map(|e| {
                        let m = e.midi?;
                        (m >= 55).then(|| {
                            let g = (e.effective_gain() * 20.0).round() as i32;
                            format!("{:.2}:{m}:{g}", e.begin)
                        })
                    })
                    .collect();
                if !notes.is_empty() {
                    melodic_cycles += 1;
                }
                notes.sort();
                format!("{}|{lpf_sig}", notes.join(","))
            })
            .collect();
        if melodic_cycles < 4 {
            continue;
        }
        if let Some(p) = smallest_period(&cycle_sigs) {
            let scanned = cycle_sigs.len();
            if p * 4 <= scanned {
                findings.push(note(
                    "robotic-loop",
                    format!(
                        "Upper melodic line in section '{}' repeats a {p}-bar cell {}× with no \
                         pitch or filter movement — fine for a hypnotic ostinato, or add a bar-4 \
                         turnaround / filter sweep if it should evolve.",
                        s.label,
                        scanned / p
                    ),
                ));
            }
        }
    }

    // --- Name-aware energy priors (labels are ground truth here) ----------
    if labels_known && sections.len() >= 2 {
        let sec_dens: Vec<Option<f64>> = sections.iter().map(|s| s.density).collect();
        let energies: Vec<i32> = sections.iter().map(|s| label_energy(&s.label)).collect();
        let drop_dens = energies
            .iter()
            .zip(&sec_dens)
            .filter_map(|(e, d)| (*e >= 5).then_some(*d).flatten())
            .fold(0.0_f64, f64::max);
        if drop_dens > 0.0 {
            for (s, e) in sections.iter().zip(&energies) {
                if let Some(dd) = s.density
                    && *e <= 1
                    && dd >= drop_dens
                {
                    findings.push(warn(
                        "energy-inversion",
                        format!(
                            "'{}' ({dd:.1} ev/cyc) is as busy as the drop ({drop_dens:.1}) — \
                                 a low-energy section should be sparser. Thin it out.",
                            s.label
                        ),
                    ));
                }
            }
        }
        for i in 1..sections.len() {
            if energies[i] < 5 {
                continue;
            }
            // Compare the drop against the nearest preceding non-riser section
            // (a snare roll / noise riser at tier 3 naturally spikes onset count
            // right before a heavier, cleaner drop).
            let ref_idx = (0..i).rev().find(|&j| energies[j] <= 2).unwrap_or(i - 1);
            if energies[ref_idx] <= 2
                && let (Some(cur), Some(prev)) = (sections[i].density, sections[ref_idx].density)
                && cur <= prev
            {
                findings.push(note(
                    "no-drop-lift",
                    format!(
                        "'{}' isn't denser than '{}' before it — the drop may not step up. \
                         Consider adding hats, percussion, or a hook layer in the drop.",
                        sections[i].label, sections[ref_idx].label
                    ),
                ));
            }
        }
    }

    // --- Dedupe: one unique problem = one line -----------------------------
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    findings.retain(|f| seen.insert((f.code.clone(), f.message.clone())));

    let ok = !findings.iter().any(|f| f.severity == "warn");
    Critique { ok, findings }
}

/// Render a form critique as a compact human/agent-readable report.
pub fn form_critique_to_text(c: &Critique) -> String {
    use std::fmt::Write;
    if c.findings.is_empty() {
        return "Form critique: nothing flagged — sections, lengths, and energy look coherent."
            .to_string();
    }
    let warns = c.findings.iter().filter(|f| f.severity == "warn").count();
    let notes = c.findings.len() - warns;
    let mut s = String::new();
    let _ = writeln!(s, "Form critique: {warns} warning(s), {notes} note(s).");
    for f in &c.findings {
        let mark = if f.severity == "warn" { "⚠" } else { "•" };
        let _ = writeln!(s, "  {mark} [{}] {}", f.code, f.message);
    }
    s
}

#[cfg(test)]
mod props {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Sections tile the form: they start at 0, follow each other with no
        /// gap, cover every slot × n, and no two neighbours share a label.
        #[test]
        fn merged_sections_tile_the_form(
            labels in prop::collection::vec("[abc]", 1..40),
            n in 1u32..16,
        ) {
            let sections = merge_labels(&labels, n);
            prop_assert_eq!(sections[0].start_cycle, 0);
            for w in sections.windows(2) {
                prop_assert_eq!(w[1].start_cycle, w[0].end_cycle() + 1);
                prop_assert_ne!(&w[0].label, &w[1].label);
            }
            for s in &sections {
                prop_assert!(s.cycles >= n as usize && s.cycles % n as usize == 0);
            }
            let total: usize = sections.iter().map(|s| s.cycles).sum();
            prop_assert_eq!(total, labels.len() * n as usize);
        }
    }
}
