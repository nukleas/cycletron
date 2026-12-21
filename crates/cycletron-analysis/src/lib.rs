//! Pattern analysis for Cycletron: validation, event inspection, mix critique,
//! and arrangement/form analysis. Extracted from the Tauri app
//! (`src-tauri/src/strudel.rs`, which now re-exports this crate) so the same
//! review pipeline the in-app agent uses can run from CLI tools like
//! `tools/song-check`. Plain Rust: code strings in, serializable digests out.
//!
//! The pipeline is split by concern: [`inspect`] (foundation — execute + digest
//! + note/value helpers), [`arrangement`], [`critique`] (mix), and [`form`].

pub mod arrangement;
pub mod critique;
pub mod engine_contract;
pub mod evaluated;
pub mod execute;
pub mod form;
pub mod inspect;
pub mod length;
pub mod methods;
pub mod repair;
pub mod review;
pub mod simplify;
pub mod sounds;
pub mod spectral;
pub mod spectrum;

pub use arrangement::*;
pub use critique::*;
pub use evaluated::{
    Evaluated, MAX_ANALYSIS_CYCLES, MAX_CHOP_PLY, MAX_EVALUATED_HAPS, check_amplification_bounds,
    validate_emits, validate_playable,
};
pub use execute::execute;
pub use form::*;
pub use inspect::*;
pub use length::{LengthKind, PatternLength, detect_pattern_length};
pub use methods::{DslSymbol, dsl_symbols, methods_listing};
pub use repair::{Sanitized, remap_sounds, sanitize_source, sanitize_source_with_catalog};
pub use review::{ReviewOutcome, review_report};
pub use simplify::{
    Simplification, SimplifyOptions, find_simplifications, haps_equivalent, simplify_mini,
    simplify_source, simplify_source_verified,
};

#[cfg(test)]
mod tests {
    use super::*;
    // Crate-private helpers the tests exercise directly (not part of the
    // re-exported public API).
    use crate::form::{label_energy, parse_pickrestart_labels};
    use crate::inspect::{midi_to_name, note_name_to_midi};

    fn known() -> sounds::SoundSet {
        sounds::SoundSet::builtin_only()
    }

    // Evaluate-then-analyze in one step, with each analysis's historical
    // window policy, so the assertions below stay focused on behavior.
    fn inspect_code(code: &str, cycles: usize) -> Result<PatternDigest, String> {
        Evaluated::new(code, cycles).map(Evaluated::into_digest)
    }

    fn critique_code(code: &str, cycles: usize) -> Result<Critique, String> {
        Evaluated::new(code, cycles.max(4)).map(|ev| critique(&ev))
    }

    fn analyze_code(code: &str, cycles: usize) -> Result<ArrangementAnalysis, String> {
        Evaluated::new(code, cycles).map(|ev| analyze(&ev))
    }

    fn critique_form_code(code: &str, cycles: usize) -> Result<Critique, String> {
        Evaluated::new(code, cycles.clamp(8, evaluated::MAX_ANALYSIS_CYCLES))
            .map(|ev| critique_form(&ev))
    }

    #[test]
    fn lint_flags_unknown_sound_as_silent_layer() {
        let d = inspect_code("s(\"bd kicck bd kicck\")", 2).unwrap();
        let f = lint_digest(&d, &known());
        assert!(
            f.iter()
                .any(|f| f.code == "unknown-sound" && f.severity == "warn"),
            "got: {f:?}"
        );
    }

    #[test]
    fn lint_hints_voicing_for_bare_chord_symbols() {
        // chord("Cm7") without .voicing() reaches the sampler as sound "Cm7".
        let d = inspect_code("s(\"Cm7 FM7\")", 2).unwrap();
        let f = lint_digest(&d, &known());
        assert!(f.iter().any(|f| f.code == "unvoiced-chord"), "got: {f:?}");
    }

    #[test]
    fn lint_flags_negative_pan() {
        let d = inspect_code("s(\"bd*4\").pan(-0.3)", 2).unwrap();
        let f = lint_digest(&d, &known());
        assert!(
            f.iter()
                .any(|f| f.code == "pan-range" && f.message.contains("NaN")),
            "got: {f:?}"
        );
    }

    #[test]
    fn lint_accepts_clean_patterns_and_gm_names() {
        let d = inspect_code(
            "stack(s(\"bd*4\"), note(\"c3\").s(\"gm_epiano1\")).pan(0.4)",
            2,
        )
        .unwrap();
        let f = lint_digest(&d, &known());
        assert!(
            f.iter().all(|f| f.severity != "warn"),
            "clean pattern warned: {f:?}"
        );
    }

    #[test]
    fn validate_playable_rejects_silent_and_dead_layers() {
        let k = known();
        assert!(validate_playable("s(\"bd*4\")", 8, &k).is_ok());
        assert!(validate_playable("silence()", 8, &k).is_err());
        assert!(validate_playable("s(\"bd nonexistent_synth\")", 8, &k).is_err());
        assert!(validate_playable("chord(\"Cm7 FM7\").s(\"supersaw\")", 8, &k).is_err());
    }

    #[test]
    fn note_name_parsing() {
        assert_eq!(note_name_to_midi("c4"), Some(60));
        assert_eq!(note_name_to_midi("c"), Some(60)); // default octave 4
        assert_eq!(note_name_to_midi("c#4"), Some(61));
        assert_eq!(note_name_to_midi("db4"), Some(61));
        assert_eq!(note_name_to_midi("a4"), Some(69));
        assert_eq!(note_name_to_midi("eb3"), Some(51));
        // Drum/sample names are not pitches.
        assert_eq!(note_name_to_midi("bd"), None);
        assert_eq!(note_name_to_midi("hh"), None);
        assert_eq!(midi_to_name(60), "c4");
    }

    #[test]
    fn drum_pattern_sounds() {
        let d = inspect_code(r#"s("bd ~ sd ~")"#, 1).unwrap();
        assert_eq!(d.total_events, 2);
        assert_eq!(d.sounds, vec!["bd".to_string(), "sd".to_string()]);
        assert!(d.note_low.is_none(), "drums are not pitched");
        assert!(d.silent_cycles.is_empty());
    }

    #[test]
    fn melody_pitch_range() {
        let d = inspect_code(r#"note("c4 e4 g4 c5")"#, 1).unwrap();
        assert_eq!(d.total_events, 4);
        assert_eq!(d.note_low.as_ref().unwrap().midi, 60);
        assert_eq!(d.note_high.as_ref().unwrap().midi, 72);
    }

    #[test]
    fn synth_voice_keeps_note_and_sound_distinct() {
        let d = inspect_code(r#"note("c3").s("sawtooth")"#, 1).unwrap();
        let ev = &d.cycles[0].events[0];
        assert_eq!(ev.sound.as_deref(), Some("sawtooth"));
        assert_eq!(ev.midi, Some(48));
    }

    #[test]
    fn slowcat_period_detection() {
        // Alternates each cycle → period of 2.
        let d = inspect_code(r#"s("<bd sd>")"#, 8).unwrap();
        assert_eq!(d.period_cycles, Some(2));
    }

    #[test]
    fn stable_pattern_has_period_one() {
        let d = inspect_code(r#"s("bd*4")"#, 4).unwrap();
        assert_eq!(d.period_cycles, Some(1));
        assert_eq!(d.max_voices, 1);
    }

    #[test]
    fn tempo_surfaces_seconds_per_cycle() {
        let d = inspect_code("setbpm(120);\ns(\"bd*4\")", 1).unwrap();
        assert_eq!(d.bpm, Some(120.0));
        // 120 bpm, 4 beats/cycle → 0.5 cps → 2s/cycle.
        assert!((d.seconds_per_cycle.unwrap() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn chord_symbol_not_misread_as_note() {
        // "C7" is a chord symbol here, not the note C octave 7.
        let d = inspect_code(r#"chord("<Gm7 C7 FM7>").s("triangle")"#, 3).unwrap();
        assert!(
            d.note_low.is_none(),
            "unvoiced chord symbols should not register as pitches, got {:?}",
            d.note_low
        );
        // The chord symbol is still surfaced as the event value.
        assert!(d.cycles[0].events.iter().any(|e| e.value == "Gm7"));
    }

    #[test]
    fn arrangement_constant_instrumentation_is_one_section() {
        let a = analyze_code(r#"stack(s("bd*4"), s("hh*8"))"#, 16).unwrap();
        assert_eq!(a.period_cycles, Some(1));
        assert_eq!(a.sections.len(), 1);
        assert_eq!(
            a.sections[0].instruments,
            vec!["bd".to_string(), "hh".to_string()]
        );
        assert_eq!(a.form, "A");
    }

    #[test]
    fn arrangement_detects_entering_instrument() {
        // hh only present on alternating cycles → two sections, ABAB… form,
        // period 2.
        let a = analyze_code(r#"stack(s("bd*4"), s("<hh*4 ~>"))"#, 16).unwrap();
        assert_eq!(a.period_cycles, Some(2));
        assert_eq!(a.form, "A B");
        assert_eq!(a.sections.len(), 2);
        assert!(a.sections[0].instruments.contains(&"hh".to_string()));
        assert!(!a.sections[1].instruments.contains(&"hh".to_string()));
    }

    #[test]
    fn arrangement_total_length_from_tempo() {
        let a = analyze_code("setbpm(120);\ns(\"<bd sd>\")", 8).unwrap();
        assert_eq!(a.period_cycles, Some(2));
        // 120bpm → 0.5cps → 2s/cycle → 2 cycles = 4s.
        assert!((a.total_seconds.unwrap() - 4.0).abs() < 1e-6);
    }

    fn has_code(c: &Critique, code: &str) -> bool {
        c.findings.iter().any(|f| f.code == code)
    }

    #[test]
    fn critique_flags_clipping() {
        // Four independent SUSTAINED full-level sources: 4.0 after grouping →
        // warn. (Drum transients are weighted 0.5×, so they need synths.)
        let c = critique_code(
            r#"stack(note("c2").s("sawtooth").gain(1), note("e3").s("sine").gain(1), note("g3").s("supersaw").gain(1), note("c4").s("triangle").gain(1))"#,
            8,
        )
        .unwrap();
        assert!(has_code(&c, "clipping"), "{:?}", c.findings);
        assert!(!c.ok);
    }

    #[test]
    fn critique_groups_chord_tones_as_one_source() {
        // A 4-note pad at 0.22 + a kick at 0.4: raw sum would be 1.28 → with
        // the OLD per-voice counting a bigger pad would false-positive. After
        // g·√n grouping this is ~0.84 — must be clean (the tool-test report's
        // exact complaint).
        let c = critique_code(
            r#"stack(s("bd*4").gain(0.4), note("[a3,c4,e4,g4]").s("supersaw").gain(0.22))"#,
            8,
        )
        .unwrap();
        assert!(
            !has_code(&c, "clipping") && !has_code(&c, "hot-mix"),
            "chord pad false-positived: {:?}",
            c.findings
        );
    }

    #[test]
    fn critique_hot_but_plausible_mix_is_a_note_not_warn() {
        // ~2.4 sustained after grouping: surfaced as hot-mix note, gate passes.
        let c = critique_code(
            r#"stack(note("c2").s("sawtooth").gain(0.8), note("e3").s("sine").gain(0.8), note("g3").s("supersaw").gain(0.8))"#,
            8,
        )
        .unwrap();
        assert!(has_code(&c, "hot-mix"), "{:?}", c.findings);
        assert!(!has_code(&c, "clipping"), "{:?}", c.findings);
    }

    #[test]
    fn critique_flags_silent_cycle() {
        let c = critique_code(r#"s("<bd*4 ~>")"#, 8).unwrap();
        assert!(has_code(&c, "silent-cycles"), "{:?}", c.findings);
    }

    #[test]
    fn critique_flags_static_pitch() {
        let c = critique_code(r#"note("c4 c4 c4 c4").s("triangle")"#, 4).unwrap();
        assert!(has_code(&c, "static-pitch"), "{:?}", c.findings);
    }

    #[test]
    fn critique_flags_no_low_end() {
        let c = critique_code(r#"note("c5 e5 g5 b5").s("triangle")"#, 4).unwrap();
        assert!(has_code(&c, "no-low-end"), "{:?}", c.findings);
    }

    #[test]
    fn critique_flags_semitone_clash() {
        let c = critique_code(r#"stack(note("c4").s("sine"), note("c#4").s("sine"))"#, 4).unwrap();
        assert!(has_code(&c, "semitone-clash"), "{:?}", c.findings);
    }

    #[test]
    fn critique_clean_pattern_has_no_warnings() {
        let c = critique_code(
            r#"stack(s("bd*4"), note("c2 e2 g2 a2").s("sawtooth").pan("0.2 0.8"))"#,
            8,
        )
        .unwrap();
        assert!(c.ok, "expected no warnings, got {:?}", c.findings);
    }

    #[test]
    fn invalid_code_errors() {
        assert!(inspect_code("s(\"bd\".gain(", 1).is_err());
    }

    #[test]
    fn lint_source_catches_the_unvoiced_chord_trap() {
        // Trap (b) from the tool-test report — sailed through as "safe".
        let f = lint_source(r#"chord("<Cm7 FM7>").s("supersaw").gain(0.6)"#);
        assert!(
            f.iter()
                .any(|f| f.code == "unvoiced-chord" && f.severity == "warn"),
            "got: {f:?}"
        );
        // Voiced chord: clean.
        assert!(lint_source(r#"chord("<Cm7 FM7>").voicing().s("supersaw")"#).is_empty());
    }

    #[test]
    fn lint_source_ignores_chord_mentioned_in_a_comment() {
        // A `chord(...)` in a `//` comment must not count toward the balance.
        let code = "// chord(...) expands to notes\nchord(\"<C F>\").voicing().s(\"sine\")";
        assert!(
            !lint_source(code).iter().any(|f| f.code == "unvoiced-chord"),
            "comment chord() falsely tripped the lint: {:?}",
            lint_source(code)
        );
    }

    #[test]
    fn lint_source_notes_a_melodic_layer_with_no_instrument() {
        let f = lint_source(r#"note("c4 e4 g4")"#);
        assert!(
            f.iter()
                .any(|f| f.code == "default-synth" && f.severity == "note"),
            "got: {f:?}"
        );
        // With an instrument assigned: no nudge.
        assert!(
            !lint_source(r#"note("c4 e4 g4").s("wt_lead")"#)
                .iter()
                .any(|f| f.code == "default-synth")
        );
    }

    #[test]
    fn critique_does_not_nag_mono_on_a_sparse_centre_mix() {
        // A 3-voice centred sketch must NOT trip the mono note (centre is the
        // default; the nudge is reserved for dense 5+ voice pitched mixes).
        let c = critique_code(
            r#"stack(s("bd*4"), note("c2 e2 g2 c3").s("sawtooth"), note("<c4 e4>").s("sine"))"#,
            4,
        )
        .unwrap();
        assert!(
            !c.findings.iter().any(|f| f.code == "mono"),
            "unexpected mono nag: {:?}",
            c.findings
        );
    }

    #[test]
    fn critique_flags_static_one_bar_loop_but_not_a_developed_phrase() {
        // Whole piece repeats every bar + pitched → loop-development nudge.
        let c = critique_code(r#"stack(s("bd*4"), note("c4 e4 g4 e4").s("sine"))"#, 8).unwrap();
        assert!(
            c.findings.iter().any(|f| f.code == "loop-development"),
            "static loop not flagged: {:?}",
            c.findings
        );
        // A multi-bar developing phrase (period > 1) must NOT trip it.
        let c2 = critique_code(r#"note("<[c4 e4 g4 e4] [g4 e4 c4 e4]>").s("sine")"#, 8).unwrap();
        assert!(
            !c2.findings.iter().any(|f| f.code == "loop-development"),
            "developed phrase wrongly flagged: {:?}",
            c2.findings
        );
    }

    /// The tool-test song shape: 8 labeled tokens × .slow(8). Labels are
    /// ground truth — density flicker inside a section must NOT produce
    /// off-grid warns (the report's bug 2: 18 spurious lines).
    #[test]
    fn form_critique_trusts_pickrestart_labels() {
        let code = r#"setbpm(130);
$: "<intro build drop drop break drop2 drop2 outro>".slow(8).pickRestart({
    intro: s("hh ~ ~ ~"),
    build: s("bd ~ hh ~, ~ ~ ~ hh"),
    drop: s("bd*4, hh*8, ~ cp ~ cp"),
    break: s("<[hh ~ ~ ~] [~ ~ hh ~]>"),
    drop2: s("bd*4, hh*8, cp*2, oh ~ oh ~"),
    outro: s("hh ~ ~ ~")
})"#;
        let c = critique_form_code(code, 64).unwrap();
        assert!(
            !has_code(&c, "off-grid"),
            "phantom sections: {:?}",
            c.findings
        );
        assert!(!has_code(&c, "missing-slow"), "{:?}", c.findings);
        assert!(c.ok, "expected clean form, got {:?}", c.findings);
    }

    /// `.slow(n)` is a convention: `@n` weights alone set section lengths.
    #[test]
    fn form_critique_reads_weights_without_slow() {
        let code = r#"setbpm(130);
$: "<intro@4 drop@8 outro@4>".pickRestart({
    intro: s("hh ~ ~ ~"),
    drop: s("bd*4, hh*8, ~ cp ~ cp"),
    outro: s("hh ~ ~ ~")
})"#;
        let c = critique_form_code(code, 16).unwrap();
        assert!(!has_code(&c, "off-grid"), "{:?}", c.findings);
        let form = pickrestart_sections(code).unwrap();
        let lens: Vec<_> = form.iter().map(|s| (s.label.as_str(), s.cycles)).collect();
        assert_eq!(lens, [("intro", 4), ("drop", 8), ("outro", 4)]);
    }

    /// Without `.slow` or weights each slot is one cycle: one grid warn naming
    /// the sections, not a refusal.
    #[test]
    fn form_critique_flags_one_cycle_sections_once() {
        let code = r#"setbpm(130);
$: "<intro drop outro>".pickRestart({
    intro: s("hh ~ ~ ~"),
    drop: s("bd*4, hh*8"),
    outro: s("hh ~ ~ ~")
})"#;
        let c = critique_form_code(code, 16).unwrap();
        let grid: Vec<_> = c.findings.iter().filter(|f| f.code == "off-grid").collect();
        assert_eq!(grid.len(), 1, "{:?}", c.findings);
        assert!(grid[0].message.contains("intro (1)"), "{}", grid[0].message);
        assert_eq!(pickrestart_sections(code).unwrap().len(), 3);
    }

    #[test]
    fn form_critique_flags_off_grid_slow_factor() {
        let code = r#"setbpm(130);
$: "<intro drop>".slow(3).pickRestart({
    intro: s("hh ~ ~ ~"),
    drop: s("bd*4, hh*8")
})"#;
        let c = critique_form_code(code, 16).unwrap();
        assert!(has_code(&c, "off-grid"), "{:?}", c.findings);
    }

    /// `.s(…)` applied BEFORE `.struct(…)` must survive into the digest: a
    /// struct'd chord keeps its sound rather than falling back to the default synth.
    ///
    /// Ignored while the sibling strudel-rs build does not preserve hap context
    /// through `with_structure` — re-enable when that engine fix is present.
    #[test]
    #[ignore = "depends on strudel-rs with_structure hap-context preservation"]
    fn struct_keeps_pre_applied_sound_in_digest() {
        let d = inspect_code(
            r#"note("[a3,c4,e4]").s("supersaw").struct("~ 1 ~ 1").gain(0.5)"#,
            1,
        )
        .unwrap();
        assert!(
            d.sounds.iter().any(|s| s == "supersaw"),
            "struct dropped the sound: {:?}",
            d.sounds
        );
        assert!(
            d.cycles[0]
                .events
                .iter()
                .all(|e| e.sound.as_deref() == Some("supersaw")),
            "chord events lost sound: {:?}",
            d.cycles[0].events
        );
    }

    /// Generator↔critic contract: pieces from the genre map must not trip the
    /// clipping gate on their own review (the tool-test report caught amapiano
    /// "7 voices ~3.2" and gabber "6 voices ~2.6" under the old per-voice
    /// counting).
    #[test]
    fn generated_pieces_pass_their_own_clipping_gate() {
        for genre in ["amapiano", "gabber", "uplifting-trance", "house"] {
            let code = cycletron_gen::compose::by_name(genre, 7)
                .unwrap()
                .to_strudel();
            let c = critique_code(&code, 8).unwrap();
            assert!(
                !has_code(&c, "clipping"),
                "{genre} trips its own gate: {:?}",
                c.findings
            );
        }
    }

    /// Round-3 report H1: analyze_arrangement must use pickRestart labels as
    /// section ground truth — an intentional 2-on/2-off pad inside one 8-cycle
    /// outro must NOT shred it into 2-cycle micro-sections.
    #[test]
    fn arrangement_reads_pickrestart_labels() {
        let code = r#"setbpm(130);
$: "<intro drop drop outro>".slow(8).pickRestart({
    intro: s("hh ~ ~ ~"),
    drop: s("bd*4, hh*8"),
    outro: stack(s("bd ~ ~ ~"), note("<[a3,c4,e4] [f3,a3,c4] ~ ~>").s("wt_pad"))
})"#;
        let a = analyze_code(code, 32).unwrap();
        assert_eq!(a.form, "intro drop outro", "form: {}", a.form);
        let outro = a.sections.last().unwrap();
        assert_eq!((outro.start_cycle, outro.end_cycle), (24, 31));
        assert_eq!(outro.cycles, 8, "outro shredded: {:?}", a.sections);
        // drop drop merges into one 16-cycle section.
        assert_eq!(a.sections[1].cycles, 16);
    }

    #[test]
    fn arrangement_length_from_pickrestart_selector() {
        // 4 selector tokens (intro drop drop outro) × .slow(8) = 32-cycle loop.
        // The onset fingerprint finds no clean repeat here, but the selector is
        // authoritative — this is the length export auto-detect relies on.
        let code = r#"setbpm(120);
$: "<intro drop drop outro>".slow(8).pickRestart({
    intro: s("hh ~ ~ ~"),
    drop: s("bd*4, hh*8"),
    outro: s("bd ~ ~ ~")
})"#;
        let a = analyze_code(code, 64).unwrap();
        assert_eq!(
            a.period_cycles,
            Some(32),
            "pickRestart total should drive length"
        );
        assert!(a.repeats);
        // 120 BPM → cps 0.5 → 2s/cycle → 32 × 2 = 64s.
        let secs = a.total_seconds.expect("total_seconds");
        assert!((secs - 64.0).abs() < 0.01, "total_seconds = {secs}");
    }

    #[test]
    fn arrangement_length_falls_back_to_fingerprint_without_selector() {
        // No pickRestart → onset-fingerprint period detection still applies.
        let a = analyze_code("setbpm(120);\ns(\"<bd sd>\")", 8).unwrap();
        assert_eq!(a.period_cycles, Some(2));
        assert!(a.repeats);
    }

    /// Report bug 4 repro attempt: a sound introduced by a LATER pickRestart
    /// section must appear in the digest's sound list.
    #[test]
    fn digest_sees_sounds_from_later_sections() {
        let code = r#"$: "<a b>".slow(2).pickRestart({
    a: s("bd*4"),
    b: note("c3 e3").s("sawtooth")
})"#;
        let d = inspect_code(code, 8).unwrap();
        assert!(
            d.sounds.iter().any(|s| s == "bd") && d.sounds.iter().any(|s| s == "sawtooth"),
            "sounds: {:?}",
            d.sounds
        );
    }

    #[test]
    fn pickrestart_labels_parse() {
        assert_eq!(
            parse_pickrestart_labels(r#""<intro verse drop>".slow(4).pickRestart({})"#),
            Some(vec!["intro".into(), "verse".into(), "drop".into()])
        );
        // `@N` (weight: one continuous N-cycle slot) and `!N` (replicate: N
        // restarting slots) both mean the label spans N selector cycles —
        // expand so section lengths come out right (engine-verified via
        // dsl-eval: `b@2` plays 4 bars through, `b!2` restarts at bar 3).
        assert_eq!(
            parse_pickrestart_labels(r#""<intro@2 drop!3>".pickRestart({})"#),
            Some(vec![
                "intro".into(),
                "intro".into(),
                "drop".into(),
                "drop".into(),
                "drop".into()
            ])
        );
        // Numeric note selectors are not section labels.
        assert_eq!(
            parse_pickrestart_labels(r#""<0 2 4>".pickRestart({})"#),
            None
        );
        // Not a pickRestart at all.
        assert_eq!(parse_pickrestart_labels(r#"note("c e g")"#), None);
    }

    #[test]
    fn label_energy_tiers() {
        assert_eq!(label_energy("drop"), 5);
        assert_eq!(label_energy("final-chorus"), 5);
        assert_eq!(label_energy("lift"), 3);
        assert_eq!(label_energy("intro"), 1);
        assert_eq!(label_energy("break"), 1);
        assert_eq!(label_energy("verse"), 2); // default/mid
    }

    // --- level model: gain × velocity × distortion trim ---------------------

    /// Pin the trim against `strudel-dsp`'s `Distortion::new`, which computes
    /// `output_gain = lerp(t=0.3, start=1.0, end=drive).recip()` where that
    /// lerp is `start + t·(end − start)` — i.e. `1/(1 + 0.3·(drive − 1))`.
    /// Getting the lerp argument order wrong yields `1/(0.3 + 0.7·drive)`,
    /// which is wrong in the same direction everywhere and quietly makes every
    /// driven voice look quieter than it is.
    #[test]
    fn distortion_trim_matches_the_engine_formula() {
        let ev = |shape: Option<f64>, distort: Option<f64>| EventDigest {
            begin: 0.0,
            duration: 1.0,
            value: String::new(),
            sound: Some("bd".into()),
            note: None,
            midi: None,
            gain: Some(1.0),
            pan: None,
            velocity: None,
            shape,
            distort,
            controls: vec![],
        };
        // Clean voice: no trim at all.
        assert!((ev(None, None).distortion_trim() - 1.0).abs() < 1e-9);
        // dist(x) -> drive = x+1. dist(1.0) -> drive 2 -> 1/(1+0.3) = 0.769…
        assert!((ev(None, Some(1.0)).distortion_trim() - 1.0 / 1.3).abs() < 1e-9);
        // shape(s) -> drive = (1+s)/(1-s). shape(0.5) -> drive 3 -> 1/(1+0.6).
        assert!((ev(Some(0.5), None).distortion_trim() - 1.0 / 1.6).abs() < 1e-9);
        // Both set: the engine applies dist and ignores shape, so must we.
        let both = ev(Some(0.9), Some(1.0));
        assert!((both.distortion_trim() - 1.0 / 1.3).abs() < 1e-9);
        assert!(both.has_dead_shape());
    }

    #[test]
    fn effective_gain_folds_in_velocity() {
        let d = inspect_code(r#"s("bd*4").gain(0.8).velocity(0.5)"#, 1).unwrap();
        let e = &d.cycles[0].events[0];
        assert_eq!(e.gain, Some(0.8));
        assert_eq!(e.velocity, Some(0.5));
        assert!((e.effective_gain() - 0.4).abs() < 1e-9);
    }

    #[test]
    fn critique_does_not_false_positive_on_a_driven_mix() {
        // Four sustained sources at gain 1.4 would sum to 5.6 on raw gain and
        // read as hard clipping. Each is shape(0.6) -> drive 4 -> trim 0.526,
        // so the real sum is ~2.9... still hot, but the point is the model is
        // applied at all: without the trim this is 5.6, with it 2.95.
        let c = critique_code(
            r#"stack(note("c2").s("sawtooth").gain(1.4).shape(0.6), note("e3").s("sine").gain(1.4).shape(0.6))"#,
            8,
        )
        .unwrap();
        // 2 sources × 1.4 × 0.526 = 1.47 -> under the 2.0 threshold, clean.
        assert!(
            !has_code(&c, "clipping") && !has_code(&c, "hot-mix"),
            "driven mix false-positived: {:?}",
            c.findings
        );
    }

    #[test]
    fn critique_counts_a_velocity_duck_as_quieter() {
        // The standard fake sidechain: static gain, velocity carries the duck.
        // Raw gain would read 0.9 per source; at the downbeat velocity is 0.3.
        let c = critique_code(
            r#"stack(note("c2").s("sawtooth").gain(0.9).velocity(0.3), note("e3").s("sawtooth").gain(0.9).velocity(0.3), note("g3").s("sawtooth").gain(0.9).velocity(0.3))"#,
            8,
        )
        .unwrap();
        assert!(
            !has_code(&c, "clipping") && !has_code(&c, "hot-mix"),
            "ducked mix false-positived: {:?}",
            c.findings
        );
    }

    #[test]
    fn critique_flags_dist_and_shape_on_one_voice() {
        // The engine applies dist and silently discards shape. Cycletron's own
        // corpus/genres/industrial-techno.md does this, so the lint has real work.
        let c = critique_code(r#"s("bd*4").dist(0.4).shape(0.3)"#, 4).unwrap();
        assert!(has_code(&c, "dist-shape-conflict"), "{:?}", c.findings);
        // One or the other alone is fine.
        let ok = critique_code(r#"s("bd*4").shape(0.3)"#, 4).unwrap();
        assert!(!has_code(&ok, "dist-shape-conflict"), "{:?}", ok.findings);
    }

    #[test]
    fn analysis_window_covers_a_whole_song() {
        // The old clamp capped every analysis at 64 cycles, so a 108-cycle song
        // had its last three sections silently skipped.
        let d = inspect_code(r#"s("bd*4")"#, 108).unwrap();
        assert_eq!(d.cycles_queried, 108);
        const { assert!(MAX_ANALYSIS_CYCLES >= 108) };
    }

    #[test]
    fn form_critique_flags_single_texture() {
        // One looping bar over the window → "no arrangement" note, no warnings.
        let c = critique_form_code(r#"s("bd sd")"#, 8).unwrap();
        assert!(c.ok, "single loop is a note, not a warning");
        assert!(
            c.findings.iter().any(|f| f.code == "no-form"),
            "expected a no-form note, got {:?}",
            c.findings
        );
    }

    #[test]
    fn filter_sweep_does_not_mask_itself() {
        let doc = r#"stack(
            s("bd*4").lpf("<500 900 1800 3000>").gain(0.85),
            note("f2 f2 f3 f2 ab2 f2 c3 f2").s("sawtooth").lpf(sine.range(400, 3500).slow(4)).gain(0.5),
            s("hh*16").hpf(7000).gain(0.35)
        )"#;
        let c = critique_code(doc, 8).unwrap();
        assert!(
            !c.findings
                .iter()
                .any(|f| f.code == "masking" && f.message.contains("bd, LPF")),
            "filter-swept kick masked itself: {:?}",
            c.findings
        );
        assert!(
            !has_code(&c, "dull"),
            "swept low-pass inflated low end into false dull: {:?}",
            c.findings
        );
    }

    #[test]
    fn wide_bass_under_melody_is_not_a_semitone_clash() {
        let wide = critique_code(
            r#"stack(note("f1").s("sine"), note("gb2").s("sawtooth"))"#,
            4,
        )
        .unwrap();
        assert!(
            !has_code(&wide, "semitone-clash"),
            "Phrygian bass+acid flagged as clash: {:?}",
            wide.findings
        );
    }

    #[test]
    fn filter_swept_ostinato_and_riser_pass_form_critique() {
        let code = r#"setbpm(140);
"<intro@1 build@1 riser@1 drop@2 logo@1>".slow(4).pickRestart({
  intro: s("hh*4").gain(0.3),
  build: stack(
    s("bd*4").gain(0.8),
    note("f2 f2 f3 f2 ab2 f2 c3 f2").s("sawtooth").lpf("<600 900 1400 2200>").gain(0.5)
  ),
  riser: stack(s("sd*16").gain(0.6), s("white*16").gain(0.2)),
  drop: stack(
    s("bd*4").gain(0.9),
    s("hh*16").gain(0.35),
    note("f2 f2 f3 f2 ab2 f2 c3 f2").s("superzow").lpf(sine.range(800, 4800).slow(4)).gain(0.55)
  ),
  logo: s("<[bd, cr] ~ ~ ~>").gain(0.8)
})"#;
        let fc = critique_form_code(code, 24).unwrap();
        assert!(
            fc.ok,
            "ostinato + riser form should pass: {:?}",
            fc.findings
        );
        assert!(!has_code(&fc, "robotic-loop"), "{:?}", fc.findings);
        assert!(!has_code(&fc, "no-drop-lift"), "{:?}", fc.findings);
        let mc = critique_code(code, 24).unwrap();
        assert!(
            mc.ok,
            "arranged ring-out tail should not warn silent-cycles: {:?}",
            mc.findings
        );
    }

    #[test]
    fn lint_source_suggests_repeat_shorthand_and_critique_flags_overcrowding() {
        let s1 = lint_source(r#"s("bd bd bd bd")"#);
        assert!(
            s1.iter()
                .any(|f| f.code == "simplify-syntax" && f.message.contains("bd*4")),
            "{s1:?}"
        );
        let s2 = lint_source(r#"note("c4 c4 c4 c4 g4").s("sine")"#);
        assert!(
            s2.iter()
                .any(|f| f.code == "simplify-syntax" && f.message.contains("c4!4")),
            "{s2:?}"
        );
        let busy = critique_code(
            r#"stack(
                note("c3").s("sawtooth"),
                note("e3").s("supersaw"),
                note("g3").s("square"),
                note("b3").s("wt_pad"),
                note("d4").s("wt_lead")
            )"#,
            4,
        )
        .unwrap();
        assert!(has_code(&busy, "overcrowded"), "{:?}", busy.findings);
    }

    #[test]
    fn pickrestart_bounds_huge_repeats_without_oom() {
        let huge = r#""<intro@9999999999 drop@4>".pickRestart({intro: s("bd")})"#;
        assert_eq!(parse_pickrestart_labels(huge), None);
        assert!(pickrestart_sections(huge).is_none());

        let overflow_u128 =
            r#""<intro@99999999999999999999999999999 drop@4>".pickRestart({intro: s("bd")})"#;
        assert_eq!(parse_pickrestart_labels(overflow_u128), None);
        assert!(pickrestart_sections(overflow_u128).is_none());

        let cumulative = format!(
            r#""<intro@{} drop@2>".pickRestart({{intro: s("bd")}})"#,
            MAX_FORM_SLOTS
        );
        assert!(pickrestart_sections(&cumulative).is_none());

        let at_cap = format!(
            r#""<intro@{} drop@1>".pickRestart({{intro: s("bd")}})"#,
            MAX_FORM_SLOTS - 1
        );
        let secs = pickrestart_sections(&at_cap).expect("at MAX_FORM_SLOTS should succeed");
        assert_eq!(secs.len(), 2);
        assert_eq!(secs[0].cycles + secs[1].cycles, MAX_FORM_SLOTS);
    }

    #[test]
    fn chop_ply_and_hap_budget_guard_event_amplification() {
        assert!(Evaluated::new(r#"s("bd").chop(999999)"#, 1).is_err());
        assert!(Evaluated::new(r#"s("bd").ply(10000)"#, 1).is_err());
        assert!(detect_pattern_length(r#"s("bd").chop(999999)"#, 16).is_err());

        // Commented-out occurrences must not trigger the pre-check.
        assert!(Evaluated::new("// s(\"bd\").chop(999999)\ns(\"bd*4\")", 1).is_ok());
        assert!(Evaluated::new("/* .ply(999999) */\ns(\"bd*4\")", 1).is_ok());

        // Compound amplification exceeding MAX_EVALUATED_HAPS aborts cleanly.
        assert!(Evaluated::new(r#"s("bd").chop(512).ply(512)"#, 4).is_err());
        assert!(
            detect_pattern_length(r#"s("bd").chop(512).ply(512)"#, 16)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn zero_or_negative_bpm_never_produces_infinite_or_negative_durations() {
        for bad_tempo in ["setbpm(0);", "setbpm(-120);", "setcpm(0);", "setcpm(-30);"] {
            let src = format!("{bad_tempo}\ns(\"bd*4\")");
            let ev = Evaluated::new(&src, 4).unwrap();
            assert_eq!(ev.bpm(), None);
            assert_eq!(ev.seconds_per_cycle(), None);
            assert_eq!(ev.digest().seconds_per_cycle, None);
            let arr = analyze(&ev);
            assert_eq!(arr.total_seconds, None);

            let len = detect_pattern_length(&src, 16).unwrap().unwrap();
            assert_eq!(len.bpm, None);
            assert_eq!(len.seconds, None);

            let lints = lint_source(&src);
            assert!(
                lints
                    .iter()
                    .any(|f| f.code == "invalid-tempo" && f.severity == "warn"),
                "missing invalid-tempo warning for {bad_tempo}: {lints:?}"
            );
        }
        // Comments mentioning setbpm(0) must not warn.
        assert!(
            !lint_source("// setbpm(0)\nsetbpm(120);\ns(\"bd*4\")")
                .iter()
                .any(|f| f.code == "invalid-tempo")
        );
    }
}
