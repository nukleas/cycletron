//! Performance export: a `.strudel` song → `mix.wav` + `performance.json`, the
//! handoff the video renderer (`cycletron render`) choreographs
//! against. The JSON carries the song's code, every onset on the audio's exact
//! clock, and its named sections, so visuals key to musical events. A song
//! without a `pickRestart` form is one section, `song`.

use std::path::{Path, PathBuf};

use cycletron_analysis::{Evaluated, LabeledSection, MAX_ANALYSIS_CYCLES, pickrestart_sections};
use cycletron_core::text::frontmatter;
use serde::Serialize;

use crate::{SampleSetPaths, mix_of, render_pcm, resolve_patterns, resolve_tempo};

const DEFAULT_CYCLES: usize = 32;
/// Live playback pins the engine's master gain at unity (`audio-manager.ts`),
/// and the visualizers are tuned against what that analyser hears.
const LIVE_MASTER_GAIN: f32 = 1.0;
const NANOS: f64 = 1e9;

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Times through the `pickRestart` form; the sections list the first pass.
    pub passes: usize,
    /// Window to render and digest. Default: `passes` times the form, else 32 cycles.
    pub seconds: Option<f64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            passes: 1,
            seconds: None,
        }
    }
}

/// What an export wrote.
#[derive(Debug, Clone)]
pub struct Summary {
    pub title: String,
    pub seconds: f64,
    pub bpm: f64,
    pub events: usize,
    pub sections: usize,
    pub clipped: u64,
    pub dir: PathBuf,
}

#[derive(Serialize)]
struct Performance {
    title: String,
    /// The song's code, frontmatter stripped: exactly what the mix renders.
    code: String,
    bpm: f64,
    cycle_ns: u64,
    duration_ns: u64,
    /// The mix, relative to this file.
    audio: String,
    sections: Vec<Section>,
    events: Vec<Event>,
}

#[derive(Serialize)]
struct Section {
    label: String,
    start_ns: u64,
    end_ns: u64,
}

#[derive(Serialize)]
struct Event {
    at_ns: u64,
    duration_ns: u64,
    cycle: usize,
    sound: Option<String>,
    note: Option<String>,
    midi: Option<i32>,
    gain: Option<f64>,
    pan: Option<f64>,
}

/// Render `song` and write `mix.wav` and `performance.json` into `out_dir`.
pub fn export(
    song: &Path,
    out_dir: &Path,
    opts: &Options,
    samples: &SampleSetPaths,
) -> Result<Summary, String> {
    if opts.passes == 0 {
        return Err("passes must be at least 1".into());
    }
    let text =
        std::fs::read_to_string(song).map_err(|e| format!("read {}: {e}", song.display()))?;
    let (yaml, code) = frontmatter::split(&text);
    let fm = yaml.map(frontmatter::parse);
    let title = fm
        .as_ref()
        .and_then(|fm| fm.scalar("name"))
        .unwrap_or_else(|| {
            song.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });

    let (patterns, tempo) = resolve_patterns(code, false)?;
    // As the app does: `setbpm` in the code, else the frontmatter's `bpm:`.
    let fm_bpm = fm
        .as_ref()
        .and_then(|fm| fm.scalar("bpm"))
        .and_then(|b| b.parse().ok());
    let bpm = resolve_tempo(tempo, fm_bpm);
    let cycle_secs = 240.0 / bpm;
    if let Some(s) = opts.seconds
        && !(s.is_finite() && s > 0.0)
    {
        return Err("seconds must be a finite positive number".into());
    }
    let form = pickrestart_sections(code);
    let seconds = match opts.seconds {
        Some(s) => s,
        None => {
            let cycles = form
                .as_ref()
                .and_then(|f| f.last())
                .map_or(Ok(DEFAULT_CYCLES), |s| {
                    s.end_cycle()
                        .checked_add(1)
                        .and_then(|c| c.checked_mul(opts.passes))
                        .ok_or_else(|| "arrangement cycle count overflowed".to_string())
                })?;
            cycles as f64 * cycle_secs
        }
    };
    if !(seconds.is_finite() && seconds > 0.0) {
        return Err("seconds must be a finite positive number".into());
    }
    let cycles_f = (seconds / cycle_secs).ceil();
    if !cycles_f.is_finite() || cycles_f > MAX_ANALYSIS_CYCLES as f64 {
        return Err(format!(
            "{seconds:.0}s exceeds the {MAX_ANALYSIS_CYCLES}-cycle export limit (use --seconds)"
        ));
    }
    let cycles = (cycles_f as usize).max(1);
    let duration_ns = (seconds * NANOS).round() as u64;
    let to_ns = |cycles: f64| (cycles * cycle_secs * NANOS).round() as u64;

    let events: Vec<Event> = Evaluated::new(code, cycles)?
        .into_digest()
        .cycles
        .into_iter()
        .flat_map(|c| {
            c.events.into_iter().map(move |e| Event {
                at_ns: to_ns(c.cycle as f64 + e.begin),
                duration_ns: to_ns(e.duration),
                cycle: c.cycle,
                sound: e.sound,
                note: e.note,
                midi: e.midi,
                gain: e.gain,
                pan: e.pan,
            })
        })
        .filter(|e| e.at_ns < duration_ns)
        .collect();

    let form = form.unwrap_or_else(|| {
        vec![LabeledSection {
            label: "song".into(),
            start_cycle: 0,
            cycles,
        }]
    });
    let sections: Vec<Section> = form
        .into_iter()
        .map(
            |LabeledSection {
                 label,
                 start_cycle,
                 cycles,
             }| Section {
                label,
                start_ns: to_ns(start_cycle as f64),
                end_ns: to_ns((start_cycle + cycles) as f64).min(duration_ns),
            },
        )
        .filter(|s| s.start_ns < duration_ns)
        .collect();

    let pcm = render_pcm(&mix_of(&patterns), bpm, LIVE_MASTER_GAIN, seconds, samples)?;

    std::fs::create_dir_all(out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    pcm.write_wav(&out_dir.join("mix.wav"))?;

    let performance = Performance {
        title,
        code: code.to_string(),
        bpm,
        cycle_ns: to_ns(1.0),
        duration_ns,
        audio: "mix.wav".into(),
        sections,
        events,
    };
    let json = serde_json::to_string_pretty(&performance).map_err(|e| e.to_string())?;
    let json_path = out_dir.join("performance.json");
    std::fs::write(&json_path, json).map_err(|e| format!("write {}: {e}", json_path.display()))?;

    Ok(Summary {
        title: performance.title,
        seconds,
        bpm,
        events: performance.events.len(),
        sections: performance.sections.len(),
        clipped: pcm.clipped,
        dir: out_dir.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::cycletron_set;

    #[test]
    fn export_rejects_non_finite_or_overflowing_options() {
        let tmp = std::env::temp_dir().join(format!("cycletron-perf-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let song = tmp.join("song.strudel");
        std::fs::write(
            &song,
            "\"<intro@4 drop@4>\".pickRestart({ intro: s(\"bd\"), drop: s(\"hh\") })\n",
        )
        .unwrap();
        let out = tmp.join("out");
        let set = cycletron_set();

        for bad_s in [0.0, -5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let opts = Options {
                passes: 1,
                seconds: Some(bad_s),
            };
            assert!(export(&song, &out, &opts, &set).is_err());
        }

        let overflow_opts = Options {
            passes: usize::MAX,
            seconds: None,
        };
        assert!(export(&song, &out, &overflow_opts, &set).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
