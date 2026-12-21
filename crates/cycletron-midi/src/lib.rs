//! MIDI → Strudel conversion. Wraps the sibling `midi-to-strudel` crate.
//!
//! The upstream crate is CLI-shaped: its `run()` function takes parsed
//! `ConversionArgs` and writes to disk. We mirror the conversion pipeline
//! directly so we can take a byte slice and return a `String`, no files.
//!
//! Before conversion we optionally run a **conservative cleanup** (re-trigger
//! merge, short ghost notes, exact/overlap duplicates, grid snap, velocity
//! clamp) so imports are smoother without mutating the source file on disk.

pub mod index;

use std::collections::{BTreeMap, VecDeque};

use midi_to_strudel::{
    InstrumentMode, MidiData, OutputFormatter, SectionNamingStrategy, TrackBuilder,
    drums::{DrumBank, is_drum_track_name},
    midi::{NoteEvent, TrackInfo, suggest_notes_per_bar},
    track::ChannelMask,
};
use midly::{Fps, MetaMessage, MidiMessage, Smf, Timing, TrackEventKind};
use serde::Serialize;

/// Upper bound on bars converted when `ImportOptions::bar_limit == 0`,
/// preventing pathological delta-ticks from exhausting memory.
pub const MAX_DEFAULT_BARS: usize = 2048;
const MAX_EXPLICIT_BARS: usize = 16_384;

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// How aggressively to clamp note velocities before conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VelocityMode {
    /// Leave velocities untouched.
    Off,
    /// Soft clamp into ~56–108 (default).
    #[default]
    Moderate,
    /// Tighter clamp into ~64–100.
    Strong,
}

impl VelocityMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "off" | "none" | "raw" => Some(Self::Off),
            "moderate" | "med" | "medium" => Some(Self::Moderate),
            "strong" | "tight" => Some(Self::Strong),
            _ => None,
        }
    }

    fn range(self) -> Option<(u8, u8)> {
        match self {
            Self::Off => None,
            Self::Moderate => Some((56, 108)),
            Self::Strong => Some((64, 100)),
        }
    }
}

/// Conservative note-level cleanup applied **in memory** before conversion.
/// The source `.mid` file is never rewritten.
///
/// Drums (channel 10, or a drum-named track when name detection is on) are
/// onsets: they are never dropped as short, merged, or velocity-clamped, and
/// de-duplication only removes exact same-onset copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupOptions {
    /// Drop notes shorter than `1/N` of a quarter note (by duration).
    /// `0` disables. Typical: 16 / 32 / 64. Default 32 (very short ghosts only).
    pub short_note_divisor: u32,
    /// Drop exact-onset duplicates and heavy same-pitch overlaps, keeping the
    /// longer / louder note.
    pub remove_duplicates: bool,
    /// Join same-pitch re-triggers into one held note: two notes merge when
    /// one of them is shorter than `1/N` of a quarter and the second starts
    /// within half that of the first's release (overlaps included). `0`
    /// disables — the default, and deliberately so. A sustain chopped into
    /// fast re-triggers (the "plays it very fast instead of holding it"
    /// import, audio transcriptions) is structurally identical to a real
    /// staccato riff (Darude, Sandstorm: 32nd notes with 32nd rests), so only
    /// the person listening can pick; the MIDI Lab preview reports the count.
    /// 8 = fragments under a 32nd, 4 = under a 16th (chiptune-style 64th
    /// pulses), 2 = under an 8th (basic-pitch output).
    pub merge_fragment_divisor: u32,
    /// Snap onsets and offsets to a grid of `N` steps per bar (16 = sixteenths
    /// in 4/4). `0` disables (default). Lossy for swing and triplets; useful for
    /// transcriptions whose timing jitter would otherwise force a 64th grid.
    pub snap_per_bar: usize,
    pub velocity_mode: VelocityMode,
}

impl Default for CleanupOptions {
    fn default() -> Self {
        Self {
            short_note_divisor: 32,
            remove_duplicates: true,
            merge_fragment_divisor: 0,
            snap_per_bar: 0,
            velocity_mode: VelocityMode::Moderate,
        }
    }
}

impl CleanupOptions {
    /// No cleanup at all — pass notes through as parsed.
    pub fn off() -> Self {
        Self {
            short_note_divisor: 0,
            remove_duplicates: false,
            merge_fragment_divisor: 0,
            snap_per_bar: 0,
            velocity_mode: VelocityMode::Off,
        }
    }

    pub fn is_active(&self) -> bool {
        self.short_note_divisor > 0
            || self.remove_duplicates
            || self.merge_fragment_divisor > 0
            || self.snap_per_bar > 0
            || self.velocity_mode != VelocityMode::Off
    }
}

pub struct ImportOptions {
    /// Resolution per bar (4, 8, 16, 32, 64…). When `auto_resolution`, ignored.
    pub notes_per_bar: usize,
    /// Let the converter pick the smallest faithful resolution. Recommended.
    pub auto_resolution: bool,
    /// 0 = no limit. Otherwise caps output length.
    pub bar_limit: usize,
    /// Tab width in the generated strudel code.
    pub tab_size: usize,
    /// Compact repeated bars with `!`. (In `compose` mode each section is
    /// always `!`-compressed upstream, so this flag only affects flat output.)
    pub compact: bool,
    /// Emit a section-based arrangement (`"<intro@4 …>".pickRestart({…})`)
    /// instead of flat `$:` tracks. Detects song sections and stacks each
    /// track's bars per section.
    pub compose: bool,
    /// How detected sections are named in `compose` mode (heuristic
    /// intro/verse/chorus vs generic a/b/c).
    pub section_naming: SectionNamingStrategy,
    /// GM vs waveforms vs hybrid.
    pub instrument_mode: InstrumentMode,
    /// Drum sample bank.
    pub drum_bank: DrumBank,
    /// Detect drum tracks by name (kick/snare/hat/…).
    pub detect_drum_names: bool,
    /// MIDI channels (0-15) to *include* in the output. `None` = all.
    /// Tracks with no channel are always kept.
    pub included_channels: Option<Vec<u8>>,
    /// Pre-conversion note cleanup. Defaults to conservative-on.
    pub cleanup: CleanupOptions,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            notes_per_bar: 64,
            auto_resolution: true,
            bar_limit: 0,
            tab_size: 2,
            compact: false,
            compose: false,
            section_naming: SectionNamingStrategy::Heuristic,
            instrument_mode: InstrumentMode::Hybrid,
            drum_bank: DrumBank::Simple,
            detect_drum_names: true,
            included_channels: None,
            cleanup: CleanupOptions::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Results / analysis
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanupReport {
    pub notes_before: usize,
    pub notes_after: usize,
    pub removed_short: usize,
    pub removed_duplicates: usize,
    /// Fragments folded into a held note (a chain of 4 counts as 3).
    pub merged: usize,
    /// Notes whose onset or offset moved to the snap grid.
    pub snapped: usize,
    pub velocity_adjusted: usize,
}

pub struct ImportResult {
    pub code: String,
    pub bpm: f64,
    pub cleanup: CleanupReport,
}

/// Per-track summary surfaced to the UI for the MIDI Lab. Independent of
/// the upstream `midi_to_strudel::midi::TrackInfo` (which is internal-ish
/// and not Serialize-friendly).
#[derive(Debug, Clone, Serialize)]
pub struct PublicTrackInfo {
    pub index: usize,
    pub channel: Option<u8>,
    pub program: Option<u8>,
    pub name: Option<String>,
    pub note_count: usize,
    pub is_drum: bool,
    /// Lowest MIDI note number on this track, if any pitched notes.
    pub pitch_min: Option<u8>,
    /// Highest MIDI note number on this track, if any pitched notes.
    pub pitch_max: Option<u8>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MidiMetadata {
    pub bpm: f64,
    pub cycle_len: f64,
    pub tracks: Vec<PublicTrackInfo>,
    /// End time of the last note-off (seconds).
    pub duration_secs: f64,
    /// Total note-on events across all tracks.
    pub note_count: usize,
    pub pitch_min: Option<u8>,
    pub pitch_max: Option<u8>,
    /// Human label like `C3–A5`, or empty when no pitched notes.
    pub pitch_range_label: String,
    /// Peak simultaneous note count (rough polyphony).
    pub max_polyphony: usize,
    /// Distinct MIDI channels that have notes.
    pub channel_count: usize,
    /// Distinct GM program numbers present (track-level).
    pub programs: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

/// Convert MIDI bytes into strudel code + detected tempo.
pub fn convert_bytes(data: &[u8], opts: &ImportOptions) -> anyhow::Result<ImportResult> {
    let mut midi = parse_validated_midi(data)?;
    let bpm = midi.bpm;

    let cleanup = if opts.cleanup.is_active() {
        apply_cleanup(&mut midi, &opts.cleanup, opts.detect_drum_names)
    } else {
        CleanupReport {
            notes_before: count_notes(&midi),
            notes_after: count_notes(&midi),
            ..CleanupReport::default()
        }
    };

    let notes_per_bar = if opts.auto_resolution {
        suggest_notes_per_bar(&midi.track_info, midi.cycle_ticks, midi.cycle_len)
            .unwrap_or(opts.notes_per_bar)
    } else {
        opts.notes_per_bar
    }
    .clamp(1, 512);

    // Optional channel filter — applied after splitting multi-channel MTrks.
    // An explicit empty list (`Some([])`) errors rather than keeping everything.
    let filtered_info: Box<[_]> = match opts.included_channels.as_deref() {
        Some([]) => anyhow::bail!("no channels selected"),
        Some(allowed) => midi
            .track_info
            .into_vec()
            .into_iter()
            .filter(|t| t.channel.is_none_or(|c| allowed.contains(&c)))
            .collect(),
        None => midi.track_info,
    };

    let bar_limit = if opts.bar_limit == 0 {
        MAX_DEFAULT_BARS
    } else {
        opts.bar_limit.min(MAX_EXPLICIT_BARS)
    };

    let builder = TrackBuilder::new(
        midi.cycle_len,
        midi.cycle_ticks,
        bar_limit,
        notes_per_bar,
        opts.detect_drum_names,
        ChannelMask::default(),
        opts.drum_bank,
    );

    let mut tracks: Vec<_> = builder.build_tracks(filtered_info).collect();
    if tracks.is_empty() {
        anyhow::bail!("MIDI file contains no convertible tracks (check channel filter)");
    }

    let formatter = OutputFormatter::new(opts.tab_size, opts.compact, opts.instrument_mode);
    let code = if opts.compose {
        // Section-based arrangement. Upstream prefixes a `setcpm(N)` line; we
        // drop it so the app's BPM pathway (`applyBpm` / frontmatter bpm) stays
        // the single source of truth, exactly as for flat output.
        strip_leading_setcpm(formatter.build_composed_output(
            &tracks,
            midi.cycle_len,
            opts.section_naming,
        ))
    } else {
        formatter.build_output(&mut tracks, midi.cycle_len)
    };

    Ok(ImportResult { code, bpm, cleanup })
}

/// Drop a leading `setcpm(...)` line (and the blank line after it) from
/// generated code. The composed-output path bakes tempo into the code; we
/// strip it so tempo is carried out-of-band via `ImportResult::bpm` like the
/// flat path. A no-op when the code doesn't start with `setcpm(`.
fn strip_leading_setcpm(code: String) -> String {
    let trimmed = code.trim_start();
    if !trimmed.starts_with("setcpm(") {
        return code;
    }
    // Drop everything up to and including the first newline, then any blank
    // lines that immediately follow.
    match trimmed.split_once('\n') {
        Some((_, rest)) => rest.trim_start_matches('\n').to_string(),
        None => String::new(),
    }
}

pub fn convert_file(path: &std::path::Path, opts: &ImportOptions) -> anyhow::Result<ImportResult> {
    let data = std::fs::read(path)?;
    convert_bytes(&data, opts)
}

// ---------------------------------------------------------------------------
// Inspect / analysis
// ---------------------------------------------------------------------------

/// Inspect a MIDI file without converting it. Surfaces enough metadata for
/// the MIDI Lab to render a track list, score brief, and decide what to include.
pub fn inspect_bytes(data: &[u8]) -> anyhow::Result<MidiMetadata> {
    let midi = parse_validated_midi(data)?;
    Ok(analyze_midi(&midi))
}

pub fn inspect_file(path: &std::path::Path) -> anyhow::Result<MidiMetadata> {
    let data = std::fs::read(path)?;
    inspect_bytes(&data)
}

#[derive(Debug, Clone, Copy)]
struct ClockPoint {
    tick: u64,
    sec: f64,
    micros_per_quarter: u32,
}

enum SmfClock {
    Metrical {
        tpq: f64,
        points: Vec<ClockPoint>,
        default_dur_ticks: u64,
    },
    Timecode {
        sec_per_tick: f64,
        default_dur_sec: f64,
    },
}

impl SmfClock {
    fn from_smf(timing: Timing, mut tempos: Vec<(u64, u32)>) -> Self {
        tempos.sort_by_key(|&(tick, _)| tick);
        let first_micros = tempos.first().map_or(500_000, |&(_, m)| m);
        match timing {
            Timing::Metrical(tpb) => {
                let tpq_u16 = tpb.as_int();
                let tpq = f64::from(tpq_u16);
                let mut dedup: Vec<(u64, u32)> = Vec::with_capacity(tempos.len().max(1));
                for (tick, micros) in tempos {
                    if let Some(last) = dedup.last_mut()
                        && last.0 == tick
                    {
                        *last = (tick, micros);
                    } else {
                        dedup.push((tick, micros));
                    }
                }
                if dedup.first().map_or(1, |&(t, _)| t) != 0 {
                    dedup.insert(0, (0, 500_000));
                }
                let mut points = Vec::with_capacity(dedup.len());
                let mut sec = 0.0f64;
                let (mut prev_tick, mut prev_micros) = dedup[0];
                points.push(ClockPoint {
                    tick: prev_tick,
                    sec,
                    micros_per_quarter: prev_micros,
                });
                for (tick, micros) in dedup.into_iter().skip(1) {
                    let dt = tick.saturating_sub(prev_tick);
                    sec += (dt as f64) * (f64::from(prev_micros) * 1e-6) / tpq;
                    points.push(ClockPoint {
                        tick,
                        sec,
                        micros_per_quarter: micros,
                    });
                    prev_tick = tick;
                    prev_micros = micros;
                }
                let default_dur_ticks = ((tpq * 0.1).round() as u64).max(1);
                Self::Metrical {
                    tpq,
                    points,
                    default_dur_ticks,
                }
            }
            Timing::Timecode(fps, subframe) => {
                let fps_val = match fps {
                    Fps::Fps24 => 24.0,
                    Fps::Fps25 => 25.0,
                    Fps::Fps29 => 30.0 / 1.001,
                    Fps::Fps30 => 30.0,
                };
                let sec_per_tick =
                    (f64::from(first_micros) / f64::from(subframe)) / (fps_val * 4_000_000.0);
                let default_dur_sec = f64::from(first_micros) * 1e-7;
                Self::Timecode {
                    sec_per_tick,
                    default_dur_sec,
                }
            }
        }
    }

    fn sec_at(&self, tick: u64) -> f64 {
        match self {
            Self::Metrical { tpq, points, .. } => {
                let idx = points.partition_point(|p| p.tick <= tick);
                let p = points[idx.saturating_sub(1)];
                p.sec
                    + (tick.saturating_sub(p.tick) as f64)
                        * (f64::from(p.micros_per_quarter) * 1e-6)
                        / tpq
            }
            Self::Timecode { sec_per_tick, .. } => tick as f64 * sec_per_tick,
        }
    }

    fn default_duration_at(&self, tick: u64) -> (u64, f64) {
        match self {
            Self::Metrical {
                points,
                default_dur_ticks,
                ..
            } => {
                let idx = points.partition_point(|p| p.tick <= tick);
                let p = points[idx.saturating_sub(1)];
                (*default_dur_ticks, f64::from(p.micros_per_quarter) * 1e-7)
            }
            Self::Timecode {
                default_dur_sec, ..
            } => (0, *default_dur_sec),
        }
    }
}

/// Pre-validate SMF header and timing meta-events, parse via `midi-to-strudel`,
/// repair overlapping same-pitch `NoteOn` durations, and split multi-channel
/// `MTrk`s into per-channel [`TrackInfo`] entries.
fn parse_validated_midi(data: &[u8]) -> anyhow::Result<MidiData> {
    let smf = Smf::parse(data).map_err(|e| anyhow::anyhow!("Failed to parse MIDI file: {e}"))?;

    let tpq = match smf.header.timing {
        Timing::Metrical(tpb) => {
            let v = tpb.as_int();
            if v == 0 {
                anyhow::bail!("invalid MIDI header: metrical division is 0 ticks per quarter note");
            }
            Some(v)
        }
        Timing::Timecode(_, subframe) => {
            if subframe == 0 {
                anyhow::bail!("invalid MIDI header: timecode subframe division is 0");
            }
            None
        }
    };

    let mut tempo_points: Vec<(u64, u32)> = Vec::new();
    for track in &smf.tracks {
        let mut abs_tick = 0u64;
        for ev in track {
            abs_tick = abs_tick.saturating_add(u64::from(ev.delta.as_int()));
            match ev.kind {
                TrackEventKind::Meta(MetaMessage::Tempo(tempo)) => {
                    let micros = tempo.as_int();
                    if micros == 0 {
                        anyhow::bail!(
                            "invalid MIDI tempo meta-event: 0 microseconds per quarter note"
                        );
                    }
                    tempo_points.push((abs_tick, micros));
                }
                TrackEventKind::Meta(MetaMessage::TimeSignature(num, denom_pow, _, _)) => {
                    if num == 0 {
                        anyhow::bail!("invalid MIDI time signature: numerator is 0");
                    }
                    if denom_pow > 6 {
                        anyhow::bail!(
                            "invalid MIDI time signature: denominator 2^{denom_pow} exceeds 64"
                        );
                    }
                    if let Some(ticks_per_quarter) = tpq {
                        let ticks_per_bar =
                            (u64::from(ticks_per_quarter) * 4 * u64::from(num)) >> denom_pow;
                        if ticks_per_bar == 0 {
                            anyhow::bail!(
                                "invalid MIDI time signature: 0 ticks per bar at {ticks_per_quarter} PPQ"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut midi = MidiData::from_bytes(data)?;
    if !midi.bpm.is_finite() || midi.bpm <= 0.0 {
        anyhow::bail!("invalid MIDI tempo: {}", midi.bpm);
    }
    if !midi.cycle_len.is_finite() || midi.cycle_len <= 0.0 {
        anyhow::bail!("invalid MIDI bar length: {}", midi.cycle_len);
    }
    if midi.cycle_ticks == Some(0) {
        anyhow::bail!("invalid MIDI bar tick resolution: 0 ticks per bar");
    }

    let clock = SmfClock::from_smf(smf.header.timing, tempo_points);
    repair_overlapping_note_ons(&smf, &clock, &mut midi.track_info);
    midi.track_info = split_tracks_by_channel(midi.track_info);
    Ok(midi)
}

fn repair_overlapping_note_ons(smf: &Smf<'_>, clock: &SmfClock, track_info: &mut [TrackInfo]) {
    let mut info_iter = track_info.iter_mut();
    for smf_track in &smf.tracks {
        let has_notes = smf_track.iter().any(|ev| {
            matches!(
                ev.kind,
                TrackEventKind::Midi {
                    message: MidiMessage::NoteOn { vel, .. },
                    ..
                } if vel.as_int() > 0
            )
        });
        if !has_notes {
            continue;
        }
        let Some(t_info) = info_iter.next() else {
            break;
        };

        let mut active: Vec<VecDeque<usize>> = vec![VecDeque::new(); 16 * 128];
        let mut had_overlap = false;
        let mut cursor = 0usize;
        for ev in smf_track {
            if let TrackEventKind::Midi { channel, message } = ev.kind {
                let ch = channel.as_int() as usize;
                match message {
                    MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => {
                        let slot = (ch << 7) | (key.as_int() as usize);
                        if !active[slot].is_empty() {
                            had_overlap = true;
                        }
                        active[slot].push_back(cursor);
                        cursor += 1;
                    }
                    MidiMessage::NoteOn { key, .. } | MidiMessage::NoteOff { key, .. } => {
                        let slot = (ch << 7) | (key.as_int() as usize);
                        let _ = active[slot].pop_front();
                    }
                    _ => {}
                }
            }
        }
        if !had_overlap || cursor != t_info.events.len() {
            continue;
        }

        for q in &mut active {
            q.clear();
        }
        let mut events = t_info.events.to_vec();
        let mut abs_tick = 0u64;
        let mut event_idx = 0usize;

        for ev in smf_track {
            abs_tick = abs_tick.saturating_add(u64::from(ev.delta.as_int()));
            if let TrackEventKind::Midi { channel, message } = ev.kind {
                let ch = channel.as_int() as usize;
                match message {
                    MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => {
                        let slot = (ch << 7) | (key.as_int() as usize);
                        active[slot].push_back(event_idx);
                        event_idx += 1;
                    }
                    MidiMessage::NoteOn { key, .. } | MidiMessage::NoteOff { key, .. } => {
                        let slot = (ch << 7) | (key.as_int() as usize);
                        if let Some(idx) = active[slot].pop_front() {
                            let start_tick = events[idx].time_tick;
                            let next_onset = active[slot].front().map(|&n| events[n].time_tick);
                            let mut end_tick = abs_tick.max(start_tick);
                            if let Some(nt) = next_onset
                                && nt > start_tick
                            {
                                end_tick = end_tick.min(nt);
                            }
                            events[idx].duration_ticks = end_tick - start_tick;
                            events[idx].duration_sec =
                                (clock.sec_at(end_tick) - events[idx].time_sec).max(0.0);
                        }
                    }
                    _ => {}
                }
            }
        }

        for mut queue in active {
            while let Some(idx) = queue.pop_front() {
                let start_tick = events[idx].time_tick;
                let next_onset = queue.front().map(|&n| events[n].time_tick);
                if let Some(nt) = next_onset
                    && nt > start_tick
                {
                    events[idx].duration_ticks = nt - start_tick;
                    events[idx].duration_sec = (clock.sec_at(nt) - events[idx].time_sec).max(0.0);
                } else if events[idx].duration_ticks == 0 && events[idx].duration_sec <= 0.0 {
                    if abs_tick > start_tick {
                        events[idx].duration_ticks = abs_tick - start_tick;
                        events[idx].duration_sec =
                            (clock.sec_at(abs_tick) - events[idx].time_sec).max(0.0);
                    } else {
                        let (dt, ds) = clock.default_duration_at(start_tick);
                        events[idx].duration_ticks = dt;
                        events[idx].duration_sec = ds;
                    }
                }
            }
        }

        t_info.events = events.into_boxed_slice();
    }
}

fn split_tracks_by_channel(tracks: Box<[TrackInfo]>) -> Box<[TrackInfo]> {
    let mut out = Vec::with_capacity(tracks.len());
    for mut t in tracks.into_vec() {
        let mut by_channel: BTreeMap<u8, Vec<NoteEvent>> = BTreeMap::new();
        for ev in t.events.iter() {
            by_channel.entry(ev.channel).or_default().push(ev.clone());
        }
        if by_channel.len() <= 1 {
            if let Some(&ch) = by_channel.keys().next() {
                t.channel = Some(ch);
            }
            out.push(t);
        } else {
            for (ch, ch_events) in by_channel {
                out.push(TrackInfo {
                    channel: Some(ch),
                    program: if ch == DRUM_CHANNEL { None } else { t.program },
                    name: t.name.clone(),
                    pan: t.pan,
                    events: ch_events.into_boxed_slice(),
                    cc_values: t.cc_values.clone(),
                });
            }
        }
    }
    out.into_boxed_slice()
}

fn analyze_midi(midi: &MidiData) -> MidiMetadata {
    let mut duration_secs = 0.0_f64;
    let mut note_count = 0usize;
    let mut pitch_min: Option<u8> = None;
    let mut pitch_max: Option<u8> = None;
    let mut channels = std::collections::BTreeSet::new();
    let mut programs = std::collections::BTreeSet::new();
    let mut sweep: Vec<(f64, i32)> = Vec::new();

    let tracks: Vec<PublicTrackInfo> = midi
        .track_info
        .iter()
        .enumerate()
        .map(|(index, t)| {
            let channel = t.channel;
            let name = t.name.clone();
            let is_drum = channel == Some(DRUM_CHANNEL)
                || name.as_deref().map(is_drum_track_name).unwrap_or(false);
            #[expect(
                clippy::redundant_closure_for_method_calls,
                reason = "MidiNoteNumber's path is not re-exported by midi-to-strudel"
            )]
            let program = t.program.map(|p| p.get());
            if let Some(p) = program
                && !is_drum
            {
                programs.insert(p);
            }

            let mut t_min: Option<u8> = None;
            let mut t_max: Option<u8> = None;
            for ev in t.events.iter() {
                note_count += 1;
                channels.insert(ev.channel);
                let end = ev.time_sec + ev.duration_sec;
                if end > duration_secs {
                    duration_secs = end;
                }
                if !is_drum
                    && ev.channel != DRUM_CHANNEL
                    && let Some(midi_n) = parse_note_name(&ev.note)
                {
                    t_min = Some(t_min.map_or(midi_n, |m| m.min(midi_n)));
                    t_max = Some(t_max.map_or(midi_n, |m| m.max(midi_n)));
                    pitch_min = Some(pitch_min.map_or(midi_n, |m| m.min(midi_n)));
                    pitch_max = Some(pitch_max.map_or(midi_n, |m| m.max(midi_n)));
                }
                // +1 at onset, -1 at offset for polyphony sweep.
                sweep.push((ev.time_sec, 1));
                sweep.push((ev.time_sec + ev.duration_sec.max(1e-6), -1));
            }

            PublicTrackInfo {
                index,
                channel,
                program,
                name,
                note_count: t.events.len(),
                is_drum,
                pitch_min: t_min,
                pitch_max: t_max,
            }
        })
        .collect();

    let max_polyphony = max_polyphony_from_sweep(&mut sweep);

    MidiMetadata {
        bpm: midi.bpm,
        cycle_len: midi.cycle_len,
        tracks,
        duration_secs,
        note_count,
        pitch_min,
        pitch_max,
        pitch_range_label: pitch_range_label(pitch_min, pitch_max),
        max_polyphony,
        channel_count: channels.len(),
        programs: programs.into_iter().collect(),
    }
}

fn max_polyphony_from_sweep(sweep: &mut [(f64, i32)]) -> usize {
    // Sort by time; at equal times process note-offs (-1) before note-ons (+1)
    // so instantaneous re-triggers don't inflate the peak.
    sweep.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut cur = 0i32;
    let mut max = 0i32;
    for &(_, delta) in sweep.iter() {
        cur += delta;
        if cur > max {
            max = cur;
        }
    }
    max.max(0) as usize
}

fn pitch_range_label(min: Option<u8>, max: Option<u8>) -> String {
    match (min, max) {
        (Some(a), Some(b)) if a == b => midi_to_label(a),
        (Some(a), Some(b)) => format!("{}–{}", midi_to_label(a), midi_to_label(b)),
        _ => String::new(),
    }
}

fn midi_to_label(midi: u8) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let octave = (midi as i32 / 12) - 1;
    format!("{}{}", NAMES[(midi % 12) as usize], octave)
}

/// Parse Western pitch labels produced by midi-to-strudel (`C4`, `Db3`, `F#5`).
fn parse_note_name(s: &str) -> Option<u8> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let letter = (bytes[0] as char).to_ascii_lowercase();
    let base = match letter {
        'c' => 0,
        'd' => 2,
        'e' => 4,
        'f' => 5,
        'g' => 7,
        'a' => 9,
        'b' => 11,
        _ => return None,
    };
    let mut semitone = base;
    let mut i = 1;
    // Accidentals after the letter. `b4` is note B (next char is digit);
    // `Bb4` / `bb4` is B-flat (extra `b` accidental).
    while i < bytes.len() {
        match bytes[i] {
            b'#' | b's' | b'S' => {
                semitone += 1;
                i += 1;
            }
            b'b' => {
                semitone -= 1;
                i += 1;
            }
            _ => break,
        }
    }
    let rest = &s[i..];
    let octave = if rest.is_empty() {
        4
    } else {
        rest.parse::<i32>().ok()?
    };
    let midi = (octave + 1) * 12 + semitone;
    (0..=127).contains(&midi).then_some(midi as u8)
}

fn count_notes(midi: &MidiData) -> usize {
    midi.track_info.iter().map(|t| t.events.len()).sum()
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

/// Apply cleanup options to every track's note list. Source file is untouched.
/// `detect_drum_names` must match the converter's setting so cleanup and
/// conversion agree on which tracks are drums.
pub fn apply_cleanup(
    midi: &mut MidiData,
    opts: &CleanupOptions,
    detect_drum_names: bool,
) -> CleanupReport {
    let mut report = CleanupReport {
        notes_before: count_notes(midi),
        ..CleanupReport::default()
    };
    if !opts.is_active() {
        report.notes_after = report.notes_before;
        return report;
    }

    let params = CleanupParams::from_options(opts, midi.bpm, midi.cycle_ticks, midi.cycle_len);

    // track_info is a Box<[TrackInfo]>; rebuild each events slice.
    for track in midi.track_info.iter_mut() {
        let drum_track = detect_drum_names && track.name.as_deref().is_some_and(is_drum_track_name);
        let mut events: Vec<NoteEvent> = track.events.to_vec();
        cleanup_event_list(&mut events, &params, drum_track, &mut report);
        track.events = events.into_boxed_slice();
    }

    report.notes_after = count_notes(midi);
    report
}

/// `CleanupOptions` resolved against one file's tempo and bar length.
#[derive(Debug, Clone, Default)]
struct CleanupParams {
    /// Seconds. Notes shorter than this are dropped.
    short_threshold: Option<f64>,
    remove_duplicates: bool,
    /// Seconds. Same-pitch notes re-triggering within this gap are joined
    /// (half of `fragment_max`).
    merge_gap: Option<f64>,
    /// Seconds. A pair is only joined when one note is shorter than this:
    /// anything longer re-struck on the same pitch is a real repeat.
    fragment_max: f64,
    snap: Option<SnapGrid>,
    vel_range: Option<(u8, u8)>,
}

/// One snap grid step, in whichever time base the converter reads.
///
/// midi-to-strudel quantizes by ticks when the file is metrical
/// (`cycle_ticks` known) and by seconds otherwise, so ticks are the source of
/// truth when present and seconds are kept consistent with a local linear
/// correction (exact under a constant tempo, a close approximation across a
/// tempo-map boundary).
#[derive(Debug, Clone, Copy)]
struct SnapGrid {
    step_ticks: Option<f64>,
    step_sec: f64,
    sec_per_tick: f64,
}

impl CleanupParams {
    fn from_options(
        opts: &CleanupOptions,
        bpm: f64,
        cycle_ticks: Option<u64>,
        cycle_len: f64,
    ) -> Self {
        let bpm = if bpm.is_finite() && bpm > 0.0 {
            bpm
        } else {
            120.0
        };
        let quarter_sec = 60.0 / bpm;
        let divisor = |n: u32| (n > 0).then(|| quarter_sec / f64::from(n));
        let snap = (opts.snap_per_bar > 0 && cycle_len > 0.0).then(|| {
            let steps = opts.snap_per_bar as f64;
            let ticks = cycle_ticks.filter(|&t| t > 0).map(|t| t as f64);
            SnapGrid {
                step_ticks: ticks.map(|t| t / steps),
                step_sec: cycle_len / steps,
                sec_per_tick: ticks.map_or(0.0, |t| cycle_len / t),
            }
        });
        Self {
            short_threshold: divisor(opts.short_note_divisor),
            remove_duplicates: opts.remove_duplicates,
            merge_gap: divisor(opts.merge_fragment_divisor).map(|f| f / 2.0),
            fragment_max: divisor(opts.merge_fragment_divisor).unwrap_or(0.0),
            snap,
            vel_range: opts.velocity_mode.range(),
        }
    }
}

/// Cleanup over one track's note list, in this order: merge re-triggers,
/// drop short notes, drop duplicates, snap to grid (then de-duplicate again,
/// since snapping can land two notes on one onset), clamp velocity. Merge runs
/// first so overlapping same-pitch fragments are joined rather than thrown
/// away by the duplicate pass. `drum_track` marks a drum-named track; see
/// [`is_drum`] for how drums are treated.
fn cleanup_event_list(
    events: &mut Vec<NoteEvent>,
    p: &CleanupParams,
    drum_track: bool,
    report: &mut CleanupReport,
) {
    if let Some(gap) = p.merge_gap.filter(|_| events.len() > 1) {
        let before = events.len();
        *events = merge_retriggers(std::mem::take(events), gap, p.fragment_max, drum_track);
        report.merged += before - events.len();
    }

    if let Some(thresh) = p.short_threshold {
        events.retain(|ev| {
            // Zero-duration / missing-off notes are almost always noise, except
            // on drums, where a hit is written as a 1-tick or 0-tick blip.
            let short = !is_drum(ev, drum_track)
                && (ev.duration_sec < thresh || (ev.duration_ticks == 0 && ev.duration_sec <= 0.0));
            if short {
                report.removed_short += 1;
            }
            !short
        });
    }

    let dedupe = |events: &mut Vec<NoteEvent>, report: &mut CleanupReport| {
        if events.len() > 1 {
            let before = events.len();
            *events = dedupe_notes(std::mem::take(events), drum_track);
            report.removed_duplicates += before - events.len();
        }
    };
    if p.remove_duplicates {
        dedupe(events, report);
    }

    if let Some(grid) = p.snap {
        report.snapped += snap_events(events, grid);
        if p.remove_duplicates {
            dedupe(events, report);
        }
    }

    if let Some((lo, hi)) = p.vel_range {
        for ev in events
            .iter_mut()
            .filter(|ev| ev.velocity != 0 && !is_drum(ev, drum_track))
        {
            let clamped = ev.velocity.clamp(lo, hi);
            if clamped != ev.velocity {
                report.velocity_adjusted += 1;
                ev.velocity = clamped;
            }
        }
    }
}

/// GM percussion channel (0-based).
const DRUM_CHANNEL: u8 = 9;

/// Same test midi-to-strudel uses: channel 10, or a drum-named track. Drum
/// hits are onsets, not sustains, so their length means nothing: a 1-tick
/// kick is a kick, a 32nd roll must not fold into one hit, and a hat held
/// past the next hat still sounds twice.
fn is_drum(ev: &NoteEvent, drum_track: bool) -> bool {
    drum_track || ev.channel == DRUM_CHANNEL
}

/// Join chains of same-channel, same-pitch notes into one note spanning first
/// onset to last release, at the chain's peak velocity. Two adjacent notes
/// link when the second starts less than `gap` seconds after the chain's
/// release (overlaps included) **and** at least one of the two is shorter
/// than `fragment_max`. Both comparisons are strict, so a 32nd note followed
/// by an exact 32nd rest never links under a 32nd setting.
/// Drums never link.
fn merge_retriggers(
    mut events: Vec<NoteEvent>,
    gap: f64,
    fragment_max: f64,
    drum_track: bool,
) -> Vec<NoteEvent> {
    events.sort_by(|a, b| {
        a.channel
            .cmp(&b.channel)
            .then_with(|| a.note.cmp(&b.note))
            .then_with(|| a.time_tick.cmp(&b.time_tick))
            .then_with(|| a.time_sec.total_cmp(&b.time_sec))
    });

    let mut out: Vec<NoteEvent> = Vec::with_capacity(events.len());
    let mut chain: Vec<NoteEvent> = Vec::new();
    let flush = |chain: &mut Vec<NoteEvent>, out: &mut Vec<NoteEvent>| {
        if chain.len() <= 1 {
            out.append(chain);
            return;
        }
        let first = &chain[0];
        let end_tick = chain
            .iter()
            .map(|ev| ev.time_tick.saturating_add(ev.duration_ticks))
            .max()
            .unwrap_or(first.time_tick);
        let end_sec = chain
            .iter()
            .map(|ev| ev.time_sec + ev.duration_sec)
            .fold(first.time_sec, f64::max);
        let velocity = chain
            .iter()
            .map(|ev| ev.velocity)
            .max()
            .unwrap_or(first.velocity);
        out.push(NoteEvent {
            duration_ticks: end_tick.saturating_sub(first.time_tick),
            duration_sec: end_sec - first.time_sec,
            velocity,
            ..first.clone()
        });
        chain.clear();
    };

    for ev in events {
        let continues = chain.last().is_some_and(|last| {
            let chain_end = chain
                .iter()
                .map(|c| c.time_sec + c.duration_sec)
                .fold(f64::MIN, f64::max);
            last.channel == ev.channel
                && !is_drum(last, drum_track)
                && last.note == ev.note
                && ev.time_sec - chain_end < gap
                && (last.duration_sec < fragment_max || ev.duration_sec < fragment_max)
        });
        if !continues {
            flush(&mut chain, &mut out);
        }
        chain.push(ev);
    }
    flush(&mut chain, &mut out);

    out.sort_by(|a, b| {
        a.time_tick
            .cmp(&b.time_tick)
            .then_with(|| a.time_sec.total_cmp(&b.time_sec))
            .then_with(|| a.channel.cmp(&b.channel))
            .then_with(|| a.note.cmp(&b.note))
    });
    out
}

/// Move every onset and release to the nearest grid line. A note that would
/// collapse to zero length keeps one grid step. Returns how many notes moved.
fn snap_events(events: &mut [NoteEvent], grid: SnapGrid) -> usize {
    let mut moved = 0usize;
    for ev in events.iter_mut() {
        match grid.step_ticks {
            Some(step) => {
                let on = (ev.time_tick as f64 / step).round() * step;
                let off = (((ev.time_tick + ev.duration_ticks) as f64) / step).round() * step;
                let off = if off <= on { on + step } else { off };
                let (on_t, off_t) = (on.round() as u64, off.round() as u64);
                if on_t != ev.time_tick || off_t - on_t != ev.duration_ticks {
                    moved += 1;
                }
                ev.time_sec += (on_t as f64 - ev.time_tick as f64) * grid.sec_per_tick;
                ev.duration_sec = (off_t - on_t) as f64 * grid.sec_per_tick;
                ev.time_tick = on_t;
                ev.duration_ticks = off_t - on_t;
            }
            None => {
                let step = grid.step_sec;
                let on = (ev.time_sec / step).round() * step;
                let off = ((ev.time_sec + ev.duration_sec) / step).round() * step;
                let off = if off <= on { on + step } else { off };
                if (on - ev.time_sec).abs() > 1e-9 || (off - on - ev.duration_sec).abs() > 1e-9 {
                    moved += 1;
                }
                ev.time_sec = on;
                ev.duration_sec = off - on;
            }
        }
    }
    moved
}

/// Drop duplicate notes per (channel, pitch). Pitched notes keep only
/// non-overlapping notes: when two overlap (or share an onset) the longer one
/// wins (tie-break: louder) and later partial overlaps are dropped. Drums only
/// lose exact same-onset copies. Returns notes in chronological order.
fn dedupe_notes(events: Vec<NoteEvent>, drum_track: bool) -> Vec<NoteEvent> {
    let (mut drums, mut pitched): (Vec<_>, Vec<_>) =
        events.into_iter().partition(|ev| is_drum(ev, drum_track));
    // Channel, note, time, longer first, louder first: the first note of each
    // run is the one to keep.
    let by_pitch_then_strength = |a: &NoteEvent, b: &NoteEvent| {
        a.channel
            .cmp(&b.channel)
            .then_with(|| a.note.cmp(&b.note))
            .then_with(|| a.time_tick.cmp(&b.time_tick))
            .then_with(|| b.duration_ticks.cmp(&a.duration_ticks))
            .then_with(|| b.velocity.cmp(&a.velocity))
    };
    pitched.sort_by(by_pitch_then_strength);
    // Drum length means nothing, so the louder copy wins.
    drums.sort_by(|a, b| {
        a.channel
            .cmp(&b.channel)
            .then_with(|| a.note.cmp(&b.note))
            .then_with(|| a.time_tick.cmp(&b.time_tick))
            .then_with(|| b.velocity.cmp(&a.velocity))
    });

    let mut kept: Vec<NoteEvent> = Vec::with_capacity(pitched.len() + drums.len());
    for ev in pitched {
        let start = ev.time_tick;
        let end = start.saturating_add(ev.duration_ticks.max(1));
        let conflicts = kept
            .iter()
            .rev()
            .take_while(|k| k.channel == ev.channel && k.note == ev.note)
            .any(|k| {
                let k_end = k.time_tick.saturating_add(k.duration_ticks.max(1));
                start < k_end && k.time_tick < end
            });
        if !conflicts {
            kept.push(ev);
        }
    }

    drums.dedup_by(|b, a| a.channel == b.channel && a.note == b.note && a.time_tick == b.time_tick);
    kept.append(&mut drums);

    // Restore chronological order for the converter.
    kept.sort_by(|a, b| {
        a.time_tick
            .cmp(&b.time_tick)
            .then_with(|| a.channel.cmp(&b.channel))
            .then_with(|| a.note.cmp(&b.note))
    });
    kept
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn note(tick: u64, dur: u64, name: &str, vel: u8, ch: u8) -> NoteEvent {
        NoteEvent {
            time_tick: tick,
            time_sec: tick as f64 / 480.0 * 0.5, // arbitrary
            note: name.to_string(),
            velocity: vel,
            duration_ticks: dur,
            duration_sec: dur as f64 / 480.0 * 0.5,
            channel: ch,
        }
    }

    #[test]
    fn parse_note_names() {
        assert_eq!(parse_note_name("C4"), Some(60));
        assert_eq!(parse_note_name("c4"), Some(60));
        assert_eq!(parse_note_name("C#4"), Some(61));
        assert_eq!(parse_note_name("Db4"), Some(61));
        assert_eq!(parse_note_name("Bb4"), Some(70));
        assert_eq!(parse_note_name("b4"), Some(71)); // note B, not flat
        assert_eq!(parse_note_name("A0"), Some(21));
        assert_eq!(parse_note_name("bd"), None);
    }

    /// Run one cleanup pass with everything off except what the test sets.
    fn run(events: &mut Vec<NoteEvent>, p: CleanupParams) -> CleanupReport {
        run_track(events, p, false)
    }

    fn run_track(events: &mut Vec<NoteEvent>, p: CleanupParams, drum_track: bool) -> CleanupReport {
        let mut report = CleanupReport::default();
        cleanup_event_list(events, &p, drum_track, &mut report);
        report
    }

    #[test]
    fn drops_short_notes() {
        let mut events = vec![
            note(0, 120, "C4", 80, 0), // long enough
            note(120, 1, "D4", 40, 0), // ghost
            note(240, 100, "E4", 70, 0),
        ];
        // threshold high enough to kill the 1-tick ghost
        let r = run(
            &mut events,
            CleanupParams {
                short_threshold: Some(0.01),
                ..Default::default()
            },
        );
        assert_eq!(r.removed_short, 1);
        assert_eq!(r.removed_duplicates, 0);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].note, "C4");
        assert_eq!(events[1].note, "E4");
    }

    #[test]
    fn drops_same_onset_duplicates() {
        let mut events = vec![
            note(0, 100, "C4", 80, 0),
            note(0, 40, "C4", 60, 0), // same onset, shorter
            note(200, 80, "D4", 70, 0),
        ];
        let r = run(
            &mut events,
            CleanupParams {
                remove_duplicates: true,
                ..Default::default()
            },
        );
        assert_eq!(r.removed_short, 0);
        assert_eq!(r.removed_duplicates, 1);
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .any(|e| e.note == "C4" && e.duration_ticks == 100)
        );
    }

    #[test]
    fn drops_overlapping_same_pitch() {
        let mut events = vec![
            note(0, 200, "C4", 80, 0),
            note(50, 50, "C4", 90, 0),   // fully inside the first
            note(300, 100, "C4", 70, 0), // after — keep
        ];
        let r = run(
            &mut events,
            CleanupParams {
                remove_duplicates: true,
                ..Default::default()
            },
        );
        assert_eq!(r.removed_duplicates, 1);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn clamps_velocity() {
        let mut events = vec![
            note(0, 100, "C4", 10, 0),
            note(100, 100, "D4", 120, 0),
            note(200, 100, "E4", 80, 0),
        ];
        let r = run(
            &mut events,
            CleanupParams {
                vel_range: Some((56, 108)),
                ..Default::default()
            },
        );
        assert_eq!(r.velocity_adjusted, 2);
        assert_eq!(events[0].velocity, 56);
        assert_eq!(events[1].velocity, 108);
        assert_eq!(events[2].velocity, 80);
    }

    /// The `note()` helper maps 480 ticks to 0.5 s (a quarter at 120 BPM), so
    /// a 16th is 120 ticks / 0.125 s. This is the "< 1/16" setting.
    fn merge_params() -> CleanupParams {
        CleanupParams {
            merge_gap: Some(0.125 / 2.0), // half the fragment limit: a 32nd
            fragment_max: 0.125,          // a 16th
            ..Default::default()
        }
    }

    #[test]
    fn merges_chopped_sustain_into_one_note() {
        // A held E4 that a transcription split into uneven touching fragments,
        // with an unrelated D4 in between on the timeline.
        let mut events = vec![
            note(0, 100, "E4", 70, 0),
            note(100, 60, "E4", 90, 0),
            note(150, 200, "E4", 80, 0), // overlaps the previous fragment
            note(350, 40, "E4", 60, 0),  // short splinter
            note(400, 290, "E4", 60, 0), // 10-tick gap after it
            note(200, 100, "D4", 75, 0),
        ];
        let r = run(&mut events, merge_params());
        assert_eq!(r.merged, 4);
        assert_eq!(events.len(), 2);
        let e4 = events.iter().find(|e| e.note == "E4").unwrap();
        assert_eq!(e4.time_tick, 0);
        assert_eq!(e4.duration_ticks, 690);
        assert!((e4.duration_sec - 690.0 / 480.0 * 0.5).abs() < 1e-9);
        assert_eq!(e4.velocity, 90);
        assert!(
            events
                .iter()
                .any(|e| e.note == "D4" && e.duration_ticks == 100)
        );
    }

    #[test]
    fn merge_keeps_legato_sixteenths() {
        // Four legato 16ths on E2 — a bassline, not a chopped note.
        let mut events = (0..4).map(|i| note(i * 120, 120, "E2", 100, 0)).collect();
        let r = run(&mut events, merge_params());
        assert_eq!(r.merged, 0);
        assert_eq!(events.len(), 4);
    }

    #[test]
    fn merge_keeps_uneven_resung_pitch() {
        // "Tom's Di-ner": an 8th then a quarter on the same pitch, legato.
        let mut events = vec![note(0, 240, "F#4", 90, 0), note(240, 480, "F#4", 90, 0)];
        let r = run(&mut events, merge_params());
        assert_eq!(r.merged, 0);
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn merge_keeps_staccato_riff_at_its_own_size() {
        // Sandstorm: 32nd notes with exact 32nd rests. Under the "< 1/32"
        // setting (gap limit a 64th) nothing links; a 16th setting would join.
        let p = CleanupParams {
            merge_gap: Some(0.0625 / 2.0),
            fragment_max: 0.0625,
            ..Default::default()
        };
        let mut events = (0..8).map(|i| note(i * 120, 58, "E3", 100, 0)).collect();
        let r = run(&mut events, p);
        assert_eq!(r.merged, 0);
        assert_eq!(events.len(), 8);
    }

    #[test]
    fn merge_skips_drum_channel() {
        // A 32nd-note snare roll on channel 10 stays a roll.
        let mut events = (0..8)
            .map(|i| note(i * 60, 60, "D2", 100, DRUM_CHANNEL))
            .collect();
        let r = run(&mut events, merge_params());
        assert_eq!(r.merged, 0);
        assert_eq!(events.len(), 8);
    }

    #[test]
    fn short_pass_keeps_drum_hits() {
        // Lakh-style drums: every hit a 1-tick or 0-tick blip on channel 10.
        let mut events = vec![
            note(0, 1, "C2", 100, DRUM_CHANNEL),
            note(240, 0, "D2", 100, DRUM_CHANNEL),
            note(480, 1, "C2", 100, DRUM_CHANNEL),
            note(480, 1, "E4", 40, 0), // pitched ghost: still dropped
        ];
        let p = CleanupParams {
            short_threshold: Some(0.01),
            ..Default::default()
        };
        let r = run(&mut events, p);
        assert_eq!(r.removed_short, 1);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|e| e.channel == DRUM_CHANNEL));
    }

    #[test]
    fn short_pass_keeps_named_drum_track() {
        // A drum kit on channel 1 whose track is named "Drums".
        let mut events = (0..4).map(|i| note(i * 120, 1, "C2", 100, 0)).collect();
        let p = CleanupParams {
            short_threshold: Some(0.01),
            ..Default::default()
        };
        let r = run_track(&mut events, p, true);
        assert_eq!(r.removed_short, 0);
        assert_eq!(events.len(), 4);
    }

    #[test]
    fn dedupe_keeps_overlapping_drum_hits() {
        // Closed hats on 8ths, each written a quarter long: every hit overlaps
        // the next. The exact same-onset copy is the only real duplicate.
        let mut events: Vec<NoteEvent> = (0..4)
            .map(|i| note(i * 240, 480, "F#2", 90, DRUM_CHANNEL))
            .collect();
        events.push(note(0, 1, "F#2", 110, DRUM_CHANNEL)); // louder blip copy
        let p = CleanupParams {
            remove_duplicates: true,
            ..Default::default()
        };
        let r = run(&mut events, p);
        assert_eq!(r.removed_duplicates, 1);
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0].velocity, 110,
            "keeps the louder copy, not the longer"
        );
        let onsets: Vec<u64> = events.iter().map(|e| e.time_tick).collect();
        assert_eq!(onsets, [0, 240, 480, 720]);
    }

    #[test]
    fn merge_skips_named_drum_track() {
        let mut events = (0..8).map(|i| note(i * 60, 60, "D2", 100, 0)).collect();
        let r = run_track(&mut events, merge_params(), true);
        assert_eq!(r.merged, 0);
        assert_eq!(events.len(), 8);
    }

    #[test]
    fn velocity_clamp_skips_drums() {
        let mut events = vec![
            note(0, 10, "D2", 20, DRUM_CHANNEL), // ghost snare keeps its dynamics
            note(0, 100, "C4", 10, 0),
        ];
        let p = CleanupParams {
            vel_range: Some((56, 108)),
            ..Default::default()
        };
        let r = run(&mut events, p);
        assert_eq!(r.velocity_adjusted, 1);
        let snare = events.iter().find(|e| e.channel == DRUM_CHANNEL).unwrap();
        assert_eq!(snare.velocity, 20);
    }

    /// Format-0 SMF, 480 PPQ at 120 BPM: two bars of 1-tick kicks on channel
    /// 10 over a held piano C4 on channel 1. The shape of the Lakh files whose
    /// whole drum track used to be cleaned away.
    fn blip_drums_smf() -> Vec<u8> {
        let mut trk: Vec<u8> = vec![0x00, 0xFF, 0x51, 0x03, 0x07, 0xA1, 0x20]; // 500000 us/qn
        trk.extend([0x00, 0x90, 60, 80]); // piano on
        // 479 ticks as a 2-byte VLQ: the rest of each quarter.
        const REST: [u8; 2] = [0x83, 0x5F];
        for i in 0..8 {
            if i > 0 {
                trk.extend(REST);
            } else {
                trk.push(0x00);
            }
            trk.extend([0x99, 36, 100]); // kick on
            trk.extend([0x01, 0x89, 36, 0]); // off one tick later
        }
        trk.extend(REST);
        trk.extend([0x80, 60, 0]); // piano off
        trk.extend([0x00, 0xFF, 0x2F, 0x00]);
        let mut smf = b"MThd".to_vec();
        smf.extend([0, 0, 0, 6, 0, 0, 0, 1, 0x01, 0xE0]);
        smf.extend(b"MTrk");
        smf.extend(u32::try_from(trk.len()).unwrap().to_be_bytes());
        smf.extend(trk);
        smf
    }

    #[test]
    fn default_cleanup_keeps_blip_drum_track() {
        let result =
            convert_bytes(&blip_drums_smf(), &ImportOptions::default()).expect("should convert");
        assert_eq!(result.cleanup.removed_short, 0, "{:?}", result.cleanup);
        assert_eq!(result.cleanup.notes_after, 9);
        assert!(
            result.code.contains("bd"),
            "drum track missing:\n{}",
            result.code
        );
    }

    #[test]
    fn merge_joins_machine_gun_retriggers() {
        // Equal but sub-16th fragments: a sustain exported as 64th re-triggers.
        let mut events = (0..16).map(|i| note(i * 30, 30, "G3", 100, 0)).collect();
        let r = run(&mut events, merge_params());
        assert_eq!(r.merged, 15);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].duration_ticks, 480);
    }

    #[test]
    fn merge_respects_gap_and_channel() {
        let mut events = vec![
            note(0, 100, "C4", 80, 0),
            note(200, 100, "C4", 80, 0), // 100-tick gap ≥ the 60-tick limit
            note(300, 100, "C4", 80, 1), // touching, but another channel
        ];
        let r = run(&mut events, merge_params());
        assert_eq!(r.merged, 0);
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn snaps_to_grid_and_keeps_notes_audible() {
        // 1920 ticks per bar, 16 steps → 120-tick grid.
        let grid = SnapGrid {
            step_ticks: Some(120.0),
            step_sec: 0.125,
            sec_per_tick: 0.5 / 480.0,
        };
        let mut events = vec![
            note(7, 110, "C4", 80, 0),   // → 0..120
            note(250, 20, "D4", 80, 0),  // would collapse → keeps one step 240..360
            note(480, 240, "E4", 80, 0), // already on grid
        ];
        let r = run(
            &mut events,
            CleanupParams {
                snap: Some(grid),
                ..Default::default()
            },
        );
        assert_eq!(r.snapped, 2);
        assert_eq!((events[0].time_tick, events[0].duration_ticks), (0, 120));
        assert!((events[0].time_sec - 0.0).abs() < 1e-9);
        assert!((events[0].duration_sec - 0.125).abs() < 1e-9);
        assert_eq!((events[1].time_tick, events[1].duration_ticks), (240, 120));
        assert_eq!((events[2].time_tick, events[2].duration_ticks), (480, 240));
    }

    #[test]
    fn snap_then_dedupe_collapses_colliding_onsets() {
        let grid = SnapGrid {
            step_ticks: Some(120.0),
            step_sec: 0.125,
            sec_per_tick: 0.5 / 480.0,
        };
        let mut events = vec![
            note(0, 100, "C4", 80, 0),
            note(50, 100, "C4", 80, 0), // snaps onto the first
        ];
        let p = CleanupParams {
            snap: Some(grid),
            remove_duplicates: true,
            ..Default::default()
        };
        let r = run(&mut events, p);
        assert_eq!(events.len(), 1);
        assert_eq!(r.removed_duplicates, 1);
    }

    #[test]
    fn polyphony_counts_overlap() {
        let mut sweep = vec![
            (0.0, 1),
            (0.0, 1),
            (1.0, -1),
            (1.0, -1),
            (2.0, 1),
            (3.0, -1),
        ];
        assert_eq!(max_polyphony_from_sweep(&mut sweep), 2);
    }

    /// Smoke test the pipeline with a real MIDI file from the corpus.
    /// Skipped when the fixture isn't present (so CI on a fresh checkout
    /// that doesn't include strudel-corpus still passes).
    #[test]
    fn converts_real_midi() {
        let candidate = std::path::Path::new(
            "../../../strudel-corpus/normalized/midi/toms-diner-suzanne-vega__d88c1f79.mid",
        );
        if !candidate.exists() {
            eprintln!("skipping MIDI smoke test: fixture not found");
            return;
        }
        let opts = ImportOptions::default();
        let result = convert_file(candidate, &opts).expect("should convert");
        assert!(result.code.len() > 20, "expected non-trivial strudel code");
        assert!(result.bpm > 0.0);
    }

    fn fixture() -> Option<&'static std::path::Path> {
        let p = std::path::Path::new(
            "../../../strudel-corpus/normalized/midi/toms-diner-suzanne-vega__d88c1f79.mid",
        );
        p.exists().then_some(p)
    }

    /// Composed output must use `pickRestart`, carry no embedded `setcpm`
    /// (tempo is out-of-band via `result.bpm`), and validate through the same
    /// engine the REPL uses.
    #[test]
    fn compose_emits_valid_pickrestart() {
        let Some(path) = fixture() else {
            eprintln!("skipping compose test: fixture not found");
            return;
        };
        let opts = ImportOptions {
            compose: true,
            ..Default::default()
        };
        let result = convert_file(path, &opts).expect("should convert");
        assert!(
            result.code.contains("pickRestart"),
            "composed output should use pickRestart, got:\n{}",
            result.code
        );
        assert!(
            !result.code.contains("setcpm"),
            "composed output should not embed setcpm, got:\n{}",
            result.code
        );
        cycletron_analysis::validate_code(&result.code)
            .unwrap_or_else(|e| panic!("composed output should validate: {e}\n{}", result.code));
    }

    /// compose + compact compose: still valid, and the `!` replication operator
    /// shows up in the per-section patterns.
    #[test]
    fn compose_with_compact_validates() {
        let Some(path) = fixture() else {
            eprintln!("skipping compose+compact test: fixture not found");
            return;
        };
        let opts = ImportOptions {
            compose: true,
            compact: true,
            ..Default::default()
        };
        let result = convert_file(path, &opts).expect("should convert");
        cycletron_analysis::validate_code(&result.code)
            .unwrap_or_else(|e| panic!("compose+compact should validate: {e}\n{}", result.code));
    }

    #[test]
    fn strip_leading_setcpm_drops_tempo_line() {
        let with = "setcpm(120)\n\n$: s(\"bd*4\")".to_string();
        assert_eq!(strip_leading_setcpm(with), "$: s(\"bd*4\")");
        // No-op when there's no leading setcpm.
        let without = "$: s(\"bd*4\")".to_string();
        assert_eq!(strip_leading_setcpm(without.clone()), without);
    }

    #[test]
    fn inspect_reports_analysis_fields() {
        let Some(path) = fixture() else {
            eprintln!("skipping inspect test: fixture not found");
            return;
        };
        let meta = inspect_file(path).expect("inspect");
        assert!(meta.note_count > 0);
        assert!(meta.duration_secs > 0.0);
        assert!(meta.max_polyphony >= 1);
        assert!(!meta.tracks.is_empty());
    }

    fn build_smf(division: [u8; 2], track_body: &[u8]) -> Vec<u8> {
        let mut trk = track_body.to_vec();
        trk.extend([0x00, 0xFF, 0x2F, 0x00]);
        let mut smf = b"MThd".to_vec();
        smf.extend([0, 0, 0, 6, 0, 0, 0, 1, division[0], division[1]]);
        smf.extend(b"MTrk");
        smf.extend(u32::try_from(trk.len()).unwrap().to_be_bytes());
        smf.extend(trk);
        smf
    }

    fn encode_vlq(mut n: u32) -> Vec<u8> {
        let mut rev = vec![(n & 0x7F) as u8];
        n >>= 7;
        while n > 0 {
            rev.push(((n & 0x7F) as u8) | 0x80);
            n >>= 7;
        }
        rev.reverse();
        rev
    }

    #[test]
    fn format0_splits_channels_filters_accurately_and_excludes_drum_pitches() {
        let smf = blip_drums_smf();
        let meta = inspect_bytes(&smf).expect("inspect format-0");
        assert_eq!(meta.tracks.len(), 2, "expected ch 0 + ch 9 split rows");
        assert_eq!(meta.tracks[0].channel, Some(0));
        assert!(!meta.tracks[0].is_drum);
        assert_eq!(meta.tracks[0].note_count, 1);
        assert_eq!(meta.tracks[0].pitch_min, Some(60));
        assert_eq!(meta.tracks[0].pitch_max, Some(60));

        assert_eq!(meta.tracks[1].channel, Some(9));
        assert!(meta.tracks[1].is_drum);
        assert_eq!(meta.tracks[1].note_count, 8);
        // Drum notes (GM kick 36 = C2) must not pollute pitched range stats.
        assert_eq!(meta.tracks[1].pitch_min, None);
        assert_eq!(meta.tracks[1].pitch_max, None);
        assert_eq!(meta.pitch_min, Some(60));
        assert_eq!(meta.pitch_max, Some(60));
        assert_eq!(meta.pitch_range_label, "C4");

        // Channel filter [9] keeps only drums.
        let drums_only = convert_bytes(
            &smf,
            &ImportOptions {
                included_channels: Some(vec![9]),
                ..Default::default()
            },
        )
        .expect("drums only");
        assert!(drums_only.code.contains("bd"), "{}", drums_only.code);
        assert!(!drums_only.code.to_ascii_lowercase().contains("c4"));

        // Channel filter [0] keeps only piano, excluding ch 9 drums.
        let piano_only = convert_bytes(
            &smf,
            &ImportOptions {
                included_channels: Some(vec![0]),
                ..Default::default()
            },
        )
        .expect("piano only");
        assert!(piano_only.code.to_ascii_lowercase().contains("c4"));
        assert!(!piano_only.code.contains("bd"), "{}", piano_only.code);

        // Empty channel list returns an explicit error instead of keeping all channels.
        let err = convert_bytes(
            &smf,
            &ImportOptions {
                included_channels: Some(Vec::new()),
                ..Default::default()
            },
        )
        .err()
        .expect("empty channel selection must fail")
        .to_string();
        assert!(err.contains("no channels selected"), "got: {err}");
    }

    #[test]
    fn smf_validation_rejects_zero_ppq_zero_tempo_and_invalid_time_signatures() {
        // 1. Timing::Metrical(0)
        let zero_ppq = build_smf([0x00, 0x00], &[0x00, 0x90, 60, 80, 0x60, 0x80, 60, 0]);
        assert!(inspect_bytes(&zero_ppq).is_err());
        assert!(convert_bytes(&zero_ppq, &ImportOptions::default()).is_err());

        // 2. 0 us/quarter tempo meta-event
        let zero_tempo = build_smf(
            [0x01, 0xE0],
            &[
                0x00, 0xFF, 0x51, 0x03, 0x00, 0x00, 0x00, // 0 us/qn
                0x00, 0x90, 60, 80, 0x60, 0x80, 60, 0,
            ],
        );
        assert!(inspect_bytes(&zero_tempo).is_err());
        assert!(convert_bytes(&zero_tempo, &ImportOptions::default()).is_err());

        // 3. 0/4 time signature (numerator = 0)
        let zero_num_ts = build_smf(
            [0x01, 0xE0],
            &[
                0x00, 0xFF, 0x58, 0x04, 0x00, 0x02, 0x18, 0x08, // 0/4
                0x00, 0x90, 60, 80, 0x60, 0x80, 60, 0,
            ],
        );
        assert!(inspect_bytes(&zero_num_ts).is_err());
        assert!(convert_bytes(&zero_num_ts, &ImportOptions::default()).is_err());

        // 4. Extreme denominator time signature (2^9 = 512)
        let extreme_denom_ts = build_smf(
            [0x01, 0xE0],
            &[
                0x00, 0xFF, 0x58, 0x04, 0x04, 0x09, 0x18, 0x08, // 4 / 2^9
                0x00, 0x90, 60, 80, 0x60, 0x80, 60, 0,
            ],
        );
        assert!(inspect_bytes(&extreme_denom_ts).is_err());
        assert!(convert_bytes(&extreme_denom_ts, &ImportOptions::default()).is_err());
    }

    #[test]
    fn overlapping_same_pitch_note_ons_keep_nonzero_durations() {
        // Tick 0: C4 NoteOn, Tick 240: C4 NoteOn (overlapping!), Tick 250: C4 NoteOff, Tick 480: C4 NoteOff.
        let mut trk = Vec::new();
        trk.extend([0x00, 0x90, 60, 80]);
        trk.extend(encode_vlq(240));
        trk.extend([0x90, 60, 90]);
        trk.extend(encode_vlq(10));
        trk.extend([0x80, 60, 0]);
        trk.extend(encode_vlq(230));
        trk.extend([0x80, 60, 0]);
        let smf = build_smf([0x01, 0xE0], &trk);

        let res = convert_bytes(&smf, &ImportOptions::default()).expect("overlapping C4");
        assert_eq!(res.cleanup.removed_short, 0, "{:?}", res.cleanup);
        assert_eq!(res.cleanup.notes_after, 2, "{:?}", res.cleanup);
    }

    #[test]
    fn pathological_delta_ticks_capped_by_max_default_bars() {
        // Single note at bar 0 followed by a note ~100,000 bars later with bar_limit == 0.
        let mut trk = vec![0x00, 0x90, 60, 80, 0x60, 0x80, 60, 0];
        trk.extend(encode_vlq(192_000_000));
        trk.extend([0x90, 64, 80, 0x60, 0x80, 64, 0]);
        let smf = build_smf([0x01, 0xE0], &trk);

        let res = convert_bytes(&smf, &ImportOptions::default()).expect("capped conversion");
        assert!(!res.code.is_empty());
    }
}
