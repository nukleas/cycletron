//! Per-genre composers — assemble a complete, verified `.strudel` piece from the
//! grid / scale / melody primitives.
//!
//! Every composer: builds an aligned drum [`Grid`], picks a [`Scale`], lays out
//! bass / chords / melody by scale degree, round-trip verifies each part, and
//! confirms the whole document plays ([`validate_doc`]). What comes out cannot
//! have the defects the scraped github "genre templates" had — no drum-grid
//! drift, no out-of-key notes — because those are unrepresentable in the types.

use crate::grid::Grid;
use crate::melody;
use crate::mini::Mini;
use crate::scale::Scale;
use crate::spec::{self, GenreSpec, HarmonySpec, MelodySpec, Voicing};
use crate::verify::{validate_doc, verify_grid, verify_notes};
use cycletron_analysis::sounds::MACHINE_KITS;

/// One voice in the stack: a source pattern (`s(...)` / `note(...)`) plus a
/// method-chain suffix.
struct Part {
    src: String,
    chain: String,
}

impl Part {
    fn render(&self) -> String {
        format!("{}{}", self.src, self.chain)
    }
}

/// A finished piece: a titled `setbpm(...); stack(...)` document.
pub struct Piece {
    title: String,
    bpm: u32,
    parts: Vec<Part>,
}

impl Piece {
    /// Render the complete `.strudel` document.
    pub fn to_strudel(&self) -> String {
        let body = self
            .parts
            .iter()
            .map(|p| format!("  {}", p.render()))
            .collect::<Vec<_>>()
            .join(",\n");
        format!(
            "// {}\nsetbpm({});\n\nstack(\n{}\n)\n",
            self.title, self.bpm, body
        )
    }
}

/// Build a chord progression as a slowcat of voiced note-stacks:
/// `<[c3, e3, g3, b3] …>`. Roots are scale degrees; quality follows the mode.
fn chord_prog(scale: &Scale, roots: &[i32], octave: i32, voicing: Voicing) -> Mini {
    Mini::Alt(
        roots
            .iter()
            .map(|&d| {
                let notes = match voicing {
                    Voicing::Triad => scale.triad(d, octave),
                    Voicing::Seventh => scale.seventh(d, octave),
                };
                Mini::Group(Box::new(Mini::Stack(
                    notes.into_iter().map(Mini::atom).collect(),
                )))
            })
            .collect(),
    )
}

fn value_f64(v: &strudel_core::Value) -> Option<f64> {
    match v {
        strudel_core::Value::Number(n) => Some(*n),
        strudel_core::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn value_sound(v: &strudel_core::Value) -> Option<String> {
    match v {
        strudel_core::Value::String(s) => Some(s.to_string()),
        _ => None,
    }
}

/// Percussion voice? (matches the mix critique's list.)
fn is_percussive(sound: &str) -> bool {
    const DRUMS: [&str; 12] = [
        "bd", "sd", "sn", "hh", "cp", "oh", "ht", "mt", "lt", "cr", "cb", "rs",
    ];
    DRUMS.contains(&sound.rsplit('_').next().unwrap_or(sound))
}

/// The loudest simultaneous instant of a rendered doc, using the SAME loudness
/// model as `cycletron_analysis`'s mix critique: at each onset instant, group by
/// (sound, gain); a chord (n notes from one source) sums in power `g·√n`; drum
/// transients weight ×0.5. Scans 4 cycles so the bar-4 fill is counted. This is
/// the real peak (from events), not a per-part estimate. 0 if it can't evaluate.
fn stack_peak(doc: &str) -> f64 {
    use std::collections::HashMap;
    use strudel_core::ContextKey;
    let Ok(out) = strudel_dsl::execute(doc) else {
        return 0.0;
    };
    let mut peak = 0.0f64;
    for cyc in 0..4i32 {
        let mut haps: Vec<_> = out
            .pattern
            .query_arc(cyc, cyc + 1)
            .into_iter()
            .filter(strudel_core::Hap::has_onset)
            .collect();
        haps.sort_by(|a, b| {
            a.whole_or_part()
                .begin
                .to_f64()
                .partial_cmp(&b.whole_or_part().begin.to_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut i = 0;
        while i < haps.len() {
            let bi = haps[i].whole_or_part().begin.to_f64();
            let mut j = i + 1;
            while j < haps.len() && (haps[j].whole_or_part().begin.to_f64() - bi).abs() < 1e-6 {
                j += 1;
            }
            // group this instant by (sound, gain)
            let mut sources: HashMap<(String, u64), usize> = HashMap::new();
            for h in &haps[i..j] {
                let sound = h
                    .context
                    .get(&ContextKey::Sound)
                    .and_then(value_sound)
                    .or_else(|| value_sound(&h.value))
                    .unwrap_or_default();
                let gain = h
                    .context
                    .get(&ContextKey::Gain)
                    .and_then(value_f64)
                    .unwrap_or(1.0);
                *sources.entry((sound, gain.to_bits())).or_insert(0) += 1;
            }
            let gsum: f64 = sources
                .iter()
                .map(|((sound, gbits), n)| {
                    let weight = if is_percussive(sound) { 0.5 } else { 1.0 };
                    f64::from_bits(*gbits) * (*n as f64).sqrt() * weight
                })
                .sum();
            peak = peak.max(gsum);
            i = j;
        }
    }
    peak
}

/// Multiply the `.gain(x)` value in a chain by `m` (2dp). A master `.gain()` on
/// the stack does NOT reliably compose through per-part control chains in
/// strudel-rs, so we scale each part's own gain at the source — which always
/// changes the emitted event gain. Chains with no `.gain(...)` get one appended.
fn scale_gain(chain: &str, m: f64) -> String {
    let scaled = |g: f64| (g * m * 100.0).round() / 100.0;
    if let Some(i) = chain.find(".gain(") {
        let start = i + ".gain(".len();
        if let Some(len) = chain[start..].find(')')
            && let Ok(g) = chain[start..start + len].trim().parse::<f64>()
        {
            return format!(
                "{}.gain({}){}",
                &chain[..i],
                scaled(g),
                &chain[start + len + 1..]
            );
        }
    }
    format!("{chain}.gain({})", scaled(1.0))
}

/// Assemble + verify a piece: every melodic part is round-trip checked; the
/// rendered mix's real peak is measured and, if it exceeds headroom, every
/// part's gain is scaled to bring the loudest instant under the critique's
/// hot-mix line; then the whole document is validated.
fn assemble(title: &str, bpm: u32, grid: &Grid, parts: Vec<Part>) -> Result<Piece, String> {
    const TARGET: f64 = 1.8;
    verify_grid(grid).map_err(|e| format!("{title}: {e}"))?;

    let piece0 = Piece {
        title: title.to_string(),
        bpm,
        parts,
    };
    let peak = stack_peak(&piece0.to_strudel());
    let parts = if peak > TARGET {
        let m = TARGET / peak;
        piece0
            .parts
            .into_iter()
            .map(|p| Part {
                chain: scale_gain(&p.chain, m),
                src: p.src,
            })
            .collect()
    } else {
        piece0.parts
    };

    let piece = Piece {
        title: title.to_string(),
        bpm,
        parts,
    };
    validate_doc(&piece.to_strudel()).map_err(|e| format!("{title}: {e}"))?;
    Ok(piece)
}

/// A 4-bar developing lead from a walk motif: state it, restate it, lift it a
/// diatonic third, then answer with its retrograde — so the lead EVOLVES across
/// the phrase instead of looping one robotic bar. The rhythm (density thinning)
/// stays constant; only the pitch content develops. Emits `<[bar] [bar] [bar]
/// [bar]>` (one bar per cycle), every note diatonic by construction.
#[expect(
    clippy::too_many_arguments,
    reason = "melodic-walk knobs; a params struct would obscure them"
)]
fn developed_phrase(
    scale: &Scale,
    seed: u64,
    len: usize,
    start: i32,
    max_step: i32,
    lo: i32,
    hi: i32,
    density: usize,
    octave: i32,
) -> Mini {
    let motif = melody::walk(seed, len, start, max_step, lo, hi);
    let bars = [
        motif.clone(),
        motif.clone(),
        melody::transpose(&motif, 2), // lift a diatonic third
        melody::retrograde(&motif),   // answer / resolve
    ];
    let d = density.max(1);
    let groups = bars
        .iter()
        .map(|deg| {
            let slots: Vec<Option<i32>> = deg
                .iter()
                .enumerate()
                .map(|(i, &v)| if i % d == 0 { Some(v) } else { None })
                .collect();
            Mini::Group(Box::new(scale.to_mini_slots(&slots, octave)))
        })
        .collect();
    Mini::Alt(groups)
}

/// Helper: a verified `note("…")` part from a slot line.
fn note_part(
    scale: &Scale,
    slots: &[Option<i32>],
    octave: i32,
    chain: &str,
) -> Result<Part, String> {
    let m = scale.to_mini_slots(slots, octave);
    verify_notes(&scale.slot_notes(slots, octave), &m.emit())?;
    Ok(Part {
        src: m.as_note(),
        chain: chain.to_string(),
    })
}

fn sound_part(pat: &str, chain: &str) -> Part {
    Part {
        src: format!("s(\"{pat}\")"),
        chain: chain.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Spec-driven composition — genres as data (docs/GENRE_MAP_PLAN.md, Phase 0)
// ---------------------------------------------------------------------------

/// Title-case the scale spec for the piece title: `"a minor"` → `"A minor"`.
fn scale_title(scale: &str) -> String {
    let mut chars = scale.chars();
    match chars.next() {
        Some(c) => c.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// The voices of the spec's drum-machine kit, or `None` for the default kit.
fn kit_voices(genre: &GenreSpec) -> Result<Option<&'static [&'static str]>, String> {
    let Some(kit) = genre.kit else {
        return Ok(None);
    };
    MACHINE_KITS
        .iter()
        .find(|(bank, _, _)| *bank == kit)
        .map(|(_, _, voices)| Some(*voices))
        .ok_or_else(|| format!("{}: unknown drum-machine kit '{kit}'", genre.name))
}

/// Compose a complete, verified piece from a [`GenreSpec`]. The one composer
/// behind every genre on the map: drum archetypes lower onto an aligned grid
/// (swung offbeats split into `.late()`-nudged parts), bass and melody are
/// laid out by scale degree, chords follow the mode — and the assembled
/// document must round-trip verify and validate before it is returned.
pub fn compose_from_spec(genre: &GenreSpec, seed: u64) -> Result<Piece, String> {
    let scale = Scale::parse(&genre.scale).map_err(|e| format!("{}: {e}", genre.name))?;
    let bpm = (genre.bpm.0 + genre.bpm.1) / 2;
    let title = format!(
        "{} in {} (generated) — {}",
        genre.display,
        scale_title(&genre.scale),
        genre.desc
    );

    // Drums: every archetype lane lands on ONE grid. When the spec swings,
    // hits on swung columns are pulled into their own verified one-lane part
    // and delayed with .late() — the straight columns stay on the main grid.
    let kit_voices = kit_voices(genre)?;
    let bank = genre
        .kit
        .map(|k| format!(".bank(\"{k}\")"))
        .unwrap_or_default();
    let mut grid = Grid::new(genre.steps);
    let mut swung_parts: Vec<Part> = Vec::new();
    let swing_delay = genre.swing_unit.delay(genre.swing, genre.steps);
    for archetype in &genre.drums {
        for lane in archetype.lanes() {
            if let Some(voices) = kit_voices
                && !voices.contains(&lane.sound)
            {
                return Err(format!(
                    "{title}: kit {} has no '{}' voice (.bank() would drop the lane)",
                    genre.kit.unwrap_or_default(),
                    lane.sound
                ));
            }
            let counts = lane
                .pat
                .counts(genre.steps)
                .map_err(|e| format!("{title}: {e}"))?;
            if genre.swing > 0.0 && lane.swings {
                let (mut straight, mut swung) = (counts.clone(), counts);
                for i in 0..genre.steps {
                    if genre.swing_unit.is_swung_step(i) {
                        straight[i] = 0;
                    } else {
                        swung[i] = 0;
                    }
                }
                if straight.iter().any(|&c| c > 0) {
                    grid = grid.lane(lane.sound, straight);
                }
                if swung.iter().any(|&c| c > 0) {
                    let late_grid = Grid::new(genre.steps).lane(lane.sound, swung);
                    verify_grid(&late_grid).map_err(|e| format!("{title}: {e}"))?;
                    swung_parts.push(sound_part(
                        &late_grid.to_string(),
                        &format!("{bank}.late({swing_delay:.4}){}", genre.drum_fx),
                    ));
                }
            } else {
                grid = grid.lane(lane.sound, counts);
            }
        }
    }

    let mut parts: Vec<Part> = Vec::new();
    if grid.has_onsets() {
        // Genres that fill get a double-time roll every 4th bar, aligned with
        // the 4-bar melodic phrase.
        let fill = if genre.fill {
            ".every(4, x => x.fast(2))"
        } else {
            ""
        };
        parts.push(sound_part(
            &grid.to_string(),
            &format!("{bank}{}{fill}", genre.drum_fx),
        ));
    }
    parts.extend(swung_parts);

    if let Some(bass) = &genre.bass {
        let slots = bass.style.slots(scale.len(), seed);
        parts.push(note_part(
            &scale,
            &slots,
            bass.octave,
            &format!(".s(\"{}\"){}", bass.sound, bass.fx),
        )?);
    }

    if let Some(HarmonySpec {
        degrees,
        octave,
        voicing,
        rhythm,
        sound,
        fx,
    }) = &genre.harmony
    {
        let struct_chain = if rhythm.is_empty() {
            String::new()
        } else {
            let mask = rhythm
                .iter()
                .map(|&on| if on { "1" } else { "~" })
                .collect::<Vec<_>>()
                .join(" ");
            format!(".struct(\"{mask}\")")
        };
        parts.push(Part {
            src: chord_prog(&scale, degrees, *octave, *voicing).as_note(),
            // `.struct()` drops every control set before it, `.s()` included,
            // so the mask must come first or the voice plays a generic tone.
            chain: format!("{struct_chain}.s(\"{sound}\"){fx}"),
        });
    }

    match &genre.melody {
        MelodySpec::None => {}
        MelodySpec::Walk {
            len,
            start,
            max_step,
            lo,
            hi,
            density,
            octave,
            sound,
            fx,
        } => {
            // A 4-bar developing phrase (not a 1-bar random loop). Diatonic by
            // construction, so we build the Part directly and let the whole-doc
            // validate in `assemble` confirm it plays.
            let phrase = developed_phrase(
                &scale, seed, *len, *start, *max_step, *lo, *hi, *density, *octave,
            );
            parts.push(Part {
                src: phrase.as_note(),
                chain: format!(".s(\"{sound}\"){fx}"),
            });
        }
        MelodySpec::Arpeggio {
            chord,
            octaves,
            dir,
            octave,
            sound,
            fx,
        } => {
            let degrees = melody::arpeggio(chord, *octaves, scale.len(), *dir);
            let slots: Vec<Option<i32>> = degrees.iter().map(|&d| Some(d)).collect();
            parts.push(note_part(
                &scale,
                &slots,
                *octave,
                &format!(".s(\"{sound}\"){fx}"),
            )?);
        }
    }

    assemble(&title, bpm, &grid, parts)
}

/// All genre composers keyed by the `corpus/genres/<folder>/` they belong in.
/// Reads the spec registry — adding a genre is adding a spec, not code here.
pub fn all(seed: u64) -> Vec<(String, Result<Piece, String>)> {
    spec::registry()
        .iter()
        .map(|s| (s.name.clone(), compose_from_spec(s, seed)))
        .collect()
}

/// Canonical genre names this module can compose.
pub fn genre_names() -> Vec<String> {
    spec::registry().into_iter().map(|s| s.name).collect()
}

/// Compose a genre by name (case/alias/lineage tolerant). `seed` varies the
/// generated melodic parts deterministically.
pub fn by_name(genre: &str, seed: u64) -> Result<Piece, String> {
    match spec::find(genre) {
        Some(s) => compose_from_spec(&s, seed),
        None => Err(format!(
            "unknown genre '{}'; supported: {}",
            genre.trim(),
            genre_names().join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_name_routes_aliases_and_validates() {
        // The path the agent's generate_pattern tool takes.
        for g in ["house", "dnb", "lo-fi", "Ambient", "TECHNO"] {
            let piece = by_name(g, 7).unwrap_or_else(|e| panic!("{g}: {e}"));
            validate_doc(&piece.to_strudel()).unwrap_or_else(|e| panic!("{g} doc: {e}"));
        }
        assert!(by_name("polka", 1).is_err());
    }

    #[test]
    fn every_genre_composes_and_validates() {
        for (name, res) in all(7) {
            let piece = res.unwrap_or_else(|e| panic!("{name} failed: {e}"));
            // to_strudel already passed validate_doc inside assemble(); re-check.
            validate_doc(&piece.to_strudel()).unwrap_or_else(|e| panic!("{name} doc invalid: {e}"));
        }
    }

    #[test]
    fn dense_genre_is_gain_budgeted_within_headroom() {
        // A dense genre (amapiano's raw mix peaked ~4.0) must be scaled so the
        // loudest instant lands under the critique's hot-mix line (~1.8 target;
        // critique-clean confirmed by the corpus-check/song-check sweep).
        let s = spec::find("amapiano").unwrap();
        let doc = compose_from_spec(&s, 1).unwrap().to_strudel();
        let peak = stack_peak(&doc);
        assert!(
            peak <= 1.85,
            "amapiano peak {peak:.2} exceeds headroom:\n{doc}"
        );
        // gains are reduced but the mix is not crushed to silence.
        assert!(peak > 1.0, "amapiano over-attenuated to {peak:.2}");
    }

    #[test]
    fn generated_lead_develops_across_bars() {
        // A genre with a walk melody (house) emits a multi-bar developing lead
        // (`<[ ] [ ] [ ] [ ]>`), not a one-bar loop.
        let s = spec::find("house").unwrap();
        let doc = compose_from_spec(&s, 1).unwrap().to_strudel();
        // The lead line is a 4-bar slowcat of bracketed bars.
        let note_line = doc
            .lines()
            .find(|l| l.contains("note(\"<[") && l.contains("] ["))
            .unwrap_or_else(|| panic!("no multi-bar developed lead in:\n{doc}"));
        // bars 1 and 2 restate the motif, bar 4 is its retrograde → not all
        // four bars identical.
        assert!(
            note_line.matches("] [").count() >= 2,
            "lead not 4 bars: {note_line}"
        );
    }

    #[test]
    fn struct_masks_come_before_the_voice_in_every_genre() {
        // `.struct()` drops every control set before it, `.s()` included — a
        // chord layer written `.s(x).struct(m)` plays a generic tone.
        for (name, piece) in all(7) {
            let doc = piece.unwrap().to_strudel();
            for line in doc.lines().filter(|l| l.contains(".struct(")) {
                let (st, voice) = (line.find(".struct("), line.find(".s(\""));
                assert!(
                    voice.is_none_or(|v| st.unwrap() < v),
                    "{name}: .s() before .struct() in {line}"
                );
            }
        }
    }

    /// The voices a spec plays: bass, chord and lead, as `sound + fx`.
    fn voicing(s: &GenreSpec) -> [Option<(String, String)>; 3] {
        let lead = match &s.melody {
            MelodySpec::None => None,
            MelodySpec::Walk { sound, fx, .. } | MelodySpec::Arpeggio { sound, fx, .. } => {
                Some((sound.clone(), fx.clone()))
            }
        };
        [
            s.bass.as_ref().map(|b| (b.sound.clone(), b.fx.clone())),
            s.harmony.as_ref().map(|h| (h.sound.clone(), h.fx.clone())),
            lead,
        ]
    }

    #[test]
    fn every_voice_resolves_in_the_builtin_catalog() {
        let known = cycletron_analysis::sounds::builtin_sound_set();
        for s in spec::registry() {
            for (sound, _) in voicing(&s).into_iter().flatten() {
                assert!(
                    known.contains(&sound),
                    "{}: unknown sound '{sound}'",
                    s.name
                );
            }
        }
    }

    #[test]
    fn no_two_genres_share_a_voicing() {
        let mut seen = std::collections::HashMap::new();
        for s in spec::registry() {
            let v = voicing(&s);
            if let Some(other) = seen.insert(format!("{v:?}"), s.name.clone()) {
                panic!(
                    "{} and {other} have the same bass, chord and lead voicing",
                    s.name
                );
            }
        }
    }

    #[test]
    fn no_genre_draws_a_critique_warning() {
        use cycletron_analysis::{ReviewOutcome, review_report, sounds::SoundSet};
        for (name, piece) in all(7) {
            let doc = piece.unwrap().to_strudel();
            match review_report(&doc, 8, &SoundSet::builtin_only()) {
                ReviewOutcome::Report { findings, .. } => {
                    let warns: Vec<_> = findings.iter().filter(|f| f.severity == "warn").collect();
                    assert!(warns.is_empty(), "{name}: {warns:?}");
                }
                ReviewOutcome::Invalid(e) => panic!("{name}: {e}"),
            }
        }
    }

    #[test]
    fn fill_is_opt_in() {
        let doc = |g: &str| {
            compose_from_spec(&spec::find(g).unwrap(), 1)
                .unwrap()
                .to_strudel()
        };
        assert!(doc("drum-and-bass").contains(".every(4, x => x.fast(2))"));
        assert!(!doc("house").contains(".every("), "house must not fill");
        assert!(!doc("dub-techno").contains(".every("));
    }

    #[test]
    fn kit_is_emitted_on_every_drum_part() {
        // Swung genres split drums into several parts; each must carry the bank.
        let mut s = spec::find("2-step-garage").unwrap();
        s.kit = Some("RolandTR909");
        let doc = compose_from_spec(&s, 1).unwrap().to_strudel();
        let (mut n, mut banked) = (0, 0);
        for l in doc.lines().filter(|l| l.trim_start().starts_with("s(\"")) {
            n += 1;
            banked += usize::from(l.contains(".bank(\"RolandTR909\")"));
        }
        assert!(
            n >= 2 && n == banked,
            "{banked}/{n} drum parts banked:\n{doc}"
        );
    }

    #[test]
    fn kit_missing_a_lane_voice_is_rejected() {
        // LinnDrum has no open hat: .bank() would silently drop the lane.
        let mut s = spec::find("house").unwrap();
        s.kit = Some("LinnDrum");
        let err = compose_from_spec(&s, 1)
            .err()
            .expect("kit mismatch must fail");
        assert!(err.contains("no 'oh' voice"), "{err}");
        s.kit = Some("NoSuchKit");
        assert!(
            compose_from_spec(&s, 1)
                .err()
                .is_some_and(|e| e.contains("unknown"))
        );
    }

    /// Every archetype in the library lowers to a grid the strudel-rs
    /// evaluator agrees with — the non-slop guarantee for the whole map.
    #[test]
    fn every_drum_archetype_round_trips() {
        for archetype in crate::spec::DrumArchetype::library() {
            let mut g = Grid::new(16);
            for lane in archetype.lanes() {
                g = g.lane(lane.sound, lane.pat.counts(16).unwrap());
            }
            verify_grid(&g).unwrap_or_else(|e| panic!("{archetype:?}: {e}"));
            assert!(g.has_onsets(), "{archetype:?} is silent");
        }
    }

    /// Every bass style lowers to an in-key, round-trip-verified line in both
    /// diatonic and pentatonic modes.
    #[test]
    fn every_bass_style_round_trips() {
        for scale_name in ["c minor", "e minor pentatonic"] {
            let scale = Scale::parse(scale_name).unwrap();
            for style in crate::spec::BassStyle::library() {
                let slots = style.slots(scale.len(), 7);
                note_part(&scale, &slots, 2, ".s(\"sawtooth\")")
                    .unwrap_or_else(|e| panic!("{style:?} on {scale_name}: {e}"));
            }
        }
    }

    /// Swing splits swung-column hits into a `.late()`-nudged part and the
    /// result still validates.
    #[test]
    fn swing_produces_late_nudged_offbeats() {
        let mut s = spec::find("house").unwrap();
        s.swing = 2.0 / 3.0; // triplet feel
        s.swing_unit = crate::spec::SwingUnit::Eighth;
        let doc = compose_from_spec(&s, 7).unwrap().to_strudel();
        assert!(doc.contains(".late("), "no swing part emitted:\n{doc}");
        validate_doc(&doc).unwrap();
        // Straight house (swing 0) must NOT grow extra parts.
        let straight = compose_from_spec(&spec::find("house").unwrap(), 7)
            .unwrap()
            .to_strudel();
        assert!(!straight.contains(".late("));
    }
}
