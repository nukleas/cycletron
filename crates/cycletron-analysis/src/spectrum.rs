//! Measured spectrum — the FFT counterpart of the symbolic model in
//! [`crate::spectral`]. Pure DSP over a mono `f32` buffer, no engine: energy
//! share per band (the same six [`BANDS`]), spectral centroid, and loudness
//! (rms / peak / crest). `hear_pattern` runs this over the offline render and
//! prints it next to [`crate::spectral::predicted_bands`].

use crate::spectral::{BANDS, NB, band_of, octaves};
use rustfft::{FftPlanner, num_complex::Complex};
use serde::Serialize;

/// Analysis frame (Hann window) and hop — 4096 / 50 % at 44.1 kHz gives ~10 Hz
/// bins, fine enough to place the sub/bass split at 60 Hz.
pub const FRAME: usize = 4096;
pub const HOP: usize = FRAME / 2;

/// Below this the buffer is treated as digital silence (no spectrum reported).
pub const SILENCE_DBFS: f64 = -70.0;

/// The floor for a band's relative level, dB — an empty band reads as this.
pub const LEVEL_FLOOR_DB: f64 = -60.0;

/// Ceiling on serialized dBFS values so overflow or `+Inf` never reaches JSON.
pub const MAX_DBFS: f64 = 120.0;
/// Floor on serialized dBFS values (digital silence).
pub const MIN_DBFS: f64 = -120.0;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Measured {
    /// Share of signal power per band (sums to 1; all zero when silent).
    /// Physical power is bass-heavy for any real mix — bass 50–70 %, air ~1 %
    /// is normal — so read this against itself across edits, not as a mix
    /// judgement.
    pub bands: [f64; NB],
    /// Pink-weighted share: power per octave, renormalised. Removes the
    /// bandwidth bias (air spans 1.7 octaves of Hz-flat noise, sub 1.6) — the
    /// view a spectrum analyser with a pink tilt shows.
    pub pink: [f64; NB],
    /// Pink-weighted level per band in dB relative to the loudest band
    /// (0 = loudest, floor [`LEVEL_FLOOR_DB`]). The unit mixers reason in.
    pub level_db: [f64; NB],
    /// Power-weighted mean frequency — brightness. 0 when silent.
    pub centroid_hz: f64,
    pub rms_db: f64,
    pub peak_db: f64,
    /// `peak_db - rms_db`: high for punchy/transient material, low for dense.
    pub crest_db: f64,
    /// rms below [`SILENCE_DBFS`] (and no non-finite samples occurred).
    pub silent: bool,
    /// Count of `NaN` or `±Inf` samples encountered in the buffer.
    #[serde(default)]
    pub non_finite_samples: usize,
}

fn clamp_finite(x: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if x.is_finite() {
        x.clamp(lo, hi)
    } else {
        fallback
    }
}

/// Measure `mono` at `sample_rate`. Empty input is silent. Non-finite samples
/// (`NaN` / `±Inf`) are counted in `non_finite_samples`, never report
/// `silent = true`, and every numeric field is clamped finite for JSON safety.
pub fn measure(mono: &[f32], sample_rate: u32) -> Measured {
    let (rms, peak, non_finite_samples) = loudness(mono);
    let rms_db = db(rms);
    let peak_db = db(peak);
    let crest_db = clamp_finite(peak_db - rms_db, 0.0, MAX_DBFS - MIN_DBFS, 0.0);
    let silent = non_finite_samples == 0 && rms_db < SILENCE_DBFS;
    if silent || sample_rate == 0 || (non_finite_samples == mono.len() && !mono.is_empty()) {
        return Measured {
            bands: [0.0; NB],
            pink: [0.0; NB],
            level_db: [LEVEL_FLOOR_DB; NB],
            centroid_hz: 0.0,
            rms_db,
            peak_db,
            crest_db,
            silent,
            non_finite_samples,
        };
    }

    static FFT_AND_WINDOW: std::sync::OnceLock<(std::sync::Arc<dyn rustfft::Fft<f32>>, Vec<f32>)> =
        std::sync::OnceLock::new();
    let (fft, window) = FFT_AND_WINDOW.get_or_init(|| {
        let plan = FftPlanner::<f32>::new().plan_fft_forward(FRAME);
        let hann = (0..FRAME)
            .map(|n| {
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * n as f32 / (FRAME as f32 - 1.0)).cos())
            })
            .collect();
        (plan, hann)
    });
    let bin_hz = f64::from(sample_rate) / FRAME as f64;

    let mut bands = [0.0f64; NB];
    let mut weighted_hz = 0.0f64;
    let mut power = 0.0f64;
    let mut buf = vec![Complex::new(0.0f32, 0.0); FRAME];
    let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];

    // A short buffer is zero-padded to one frame; longer ones slide by HOP.
    // Non-finite or extreme samples that could overflow f32 FFT butterflies are zeroed/clamped.
    let mut start = 0usize;
    loop {
        for (i, slot) in buf.iter_mut().enumerate() {
            let raw = mono.get(start + i).copied().unwrap_or(0.0);
            let s = if raw.is_finite() {
                raw.clamp(-1e15, 1e15)
            } else {
                0.0
            };
            *slot = Complex::new(s * window[i], 0.0);
        }
        fft.process_with_scratch(&mut buf, &mut scratch);
        // Bins 1..N/2: skip DC, ignore the mirrored half.
        for (k, x) in buf.iter().enumerate().take(FRAME / 2).skip(1) {
            let p = f64::from(x.norm_sqr());
            if !p.is_finite() || p <= 0.0 {
                continue;
            }
            let hz = k as f64 * bin_hz;
            bands[band_of(hz)] += p;
            weighted_hz += hz * p;
            power += p;
        }
        start += HOP;
        if start + HOP >= mono.len() {
            break;
        }
    }

    if power.is_finite() && power > 0.0 {
        for b in &mut bands {
            *b = clamp_finite(*b / power, 0.0, 1.0, 0.0);
        }
    } else {
        bands = [0.0; NB];
    }
    let mut pink = [0.0f64; NB];
    for i in 0..NB {
        pink[i] = bands[i] / octaves(i);
    }
    let pink_sum: f64 = pink.iter().sum();
    if pink_sum.is_finite() && pink_sum > 0.0 {
        for p in &mut pink {
            *p = clamp_finite(*p / pink_sum, 0.0, 1.0, 0.0);
        }
    } else {
        pink = [0.0; NB];
    }
    let loudest = pink.iter().copied().fold(0.0f64, f64::max);
    let mut level_db = [LEVEL_FLOOR_DB; NB];
    if loudest.is_finite() && loudest > 0.0 {
        for i in 0..NB {
            if pink[i] > 0.0 {
                let raw_db = 10.0 * (pink[i] / loudest).log10();
                level_db[i] = clamp_finite(raw_db, LEVEL_FLOOR_DB, 0.0, LEVEL_FLOOR_DB);
            }
        }
    }
    let centroid_hz = if power.is_finite() && power > 0.0 {
        clamp_finite(weighted_hz / power, 0.0, f64::from(sample_rate), 0.0)
    } else {
        0.0
    };
    Measured {
        bands,
        pink,
        level_db,
        centroid_hz,
        rms_db,
        peak_db,
        crest_db,
        silent,
        non_finite_samples,
    }
}

/// `(rms, peak, non_finite_samples)` with linear amplitudes over finite samples.
fn loudness(mono: &[f32]) -> (f64, f64, usize) {
    if mono.is_empty() {
        return (0.0, 0.0, 0);
    }
    let mut sq = 0.0f64;
    let mut peak = 0.0f64;
    let mut finite_count = 0usize;
    let mut non_finite = 0usize;
    for &raw in mono {
        if !raw.is_finite() {
            non_finite += 1;
            continue;
        }
        finite_count += 1;
        let s = f64::from(raw);
        sq += s * s;
        peak = peak.max(s.abs());
    }
    if finite_count == 0 {
        return (0.0, 0.0, non_finite);
    }
    let rms = (sq / finite_count as f64).sqrt();
    (rms, peak, non_finite)
}

/// Linear amplitude → finite dBFS in [`MIN_DBFS`]..=[`MAX_DBFS`].
pub fn db(amp: f64) -> f64 {
    if amp.is_nan() || amp <= 0.0 {
        MIN_DBFS
    } else if !amp.is_finite() {
        MAX_DBFS
    } else {
        clamp_finite(20.0 * amp.log10(), MIN_DBFS, MAX_DBFS, MIN_DBFS)
    }
}

/// The band name for a share vector's largest entry.
pub fn dominant_band(bands: &[f64; NB]) -> &'static str {
    let i = (0..NB)
        .max_by(|&a, &b| bands[a].total_cmp(&bands[b]))
        .unwrap_or(0);
    BANDS[i].0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 44_100;

    fn sine(hz: f32, secs: f32) -> Vec<f32> {
        let n = (secs * SR as f32) as usize;
        (0..n)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / SR as f32).sin())
            .collect()
    }

    #[test]
    fn a_100hz_sine_is_bass() {
        let m = measure(&sine(100.0, 1.0), SR);
        assert!(!m.silent);
        assert_eq!(dominant_band(&m.bands), "bass", "{:?}", m.bands);
        assert!(m.bands[1] > 0.9, "{:?}", m.bands);
        assert_eq!(m.level_db[1], 0.0, "loudest band is the 0 dB reference");
        assert!(m.level_db[5] < -30.0, "{:?}", m.level_db);
        assert!((m.centroid_hz - 100.0).abs() < 15.0, "{}", m.centroid_hz);
        // 0.5 amplitude sine: peak -6 dB, rms -9 dB, crest ~3 dB.
        assert!((m.peak_db + 6.0).abs() < 0.2, "{}", m.peak_db);
        assert!((m.crest_db - 3.0).abs() < 0.2, "{}", m.crest_db);
    }

    #[test]
    fn a_5khz_sine_is_presence() {
        let m = measure(&sine(5000.0, 0.5), SR);
        assert_eq!(dominant_band(&m.bands), "presence", "{:?}", m.bands);
    }

    #[test]
    fn white_noise_energy_follows_bandwidth() {
        // Flat power per Hz: the widest band (air, 6–20 kHz) carries the most.
        let mut x: u32 = 0x9E37_79B9;
        let noise: Vec<f32> = (0..SR as usize)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x as f32 / u32::MAX as f32) - 0.5
            })
            .collect();
        let m = measure(&noise, SR);
        assert_eq!(dominant_band(&m.bands), "air", "{:?}", m.bands);
        // Pink weighting divides by octave width, so white noise still rises
        // toward the top but each band is within an order of magnitude.
        assert!(m.pink[5] > m.pink[1], "{:?}", m.pink);
        assert!(m.level_db[1] > -25.0, "{:?}", m.level_db);
        assert!(
            m.bands[4] > m.bands[3] && m.bands[3] > m.bands[2],
            "{:?}",
            m.bands
        );
        assert!(m.centroid_hz > 8000.0, "{}", m.centroid_hz);
    }

    #[test]
    fn silence_is_silent_and_short_buffers_measure() {
        let m = measure(&vec![0.0; 10_000], SR);
        assert!(m.silent);
        assert_eq!(m.bands, [0.0; NB]);
        assert_eq!(m.level_db, [LEVEL_FLOOR_DB; NB]);
        assert!(measure(&[], SR).silent);
        // Shorter than one frame: zero-padded, still classified.
        let m = measure(&sine(200.0, 0.02), SR);
        assert!(!m.silent);
        assert_eq!(dominant_band(&m.bands), "bass");
    }

    #[test]
    fn measured_and_predicted_agree_on_a_pure_sine() {
        // The symbolic model says a sine at a2 (110 Hz) is all bass; the FFT of
        // the same sine must land in the same band — the two sides of
        // `hear_pattern` are comparable band for band.
        let pred = crate::spectral::predicted_bands(
            &crate::Evaluated::new(r#"note("a2").s("sine")"#, 1)
                .unwrap()
                .cycle_haps()
                .concat(),
        )
        .unwrap();
        let meas = measure(&sine(110.0, 0.5), SR);
        assert_eq!(dominant_band(&pred), "bass", "{pred:?}");
        assert_eq!(dominant_band(&meas.bands), "bass", "{:?}", meas.bands);
    }

    #[test]
    fn non_finite_samples_and_zero_sample_rate_stay_finite_and_not_silent() {
        for bad in [
            vec![f32::NAN; 512],
            vec![f32::INFINITY, f32::NEG_INFINITY, 0.5, -0.5],
            vec![0.0, f32::NAN, 0.0],
        ] {
            let m = measure(&bad, SR);
            assert!(
                !m.silent,
                "non-finite buffer must never be flagged silent: {m:?}"
            );
            assert!(m.non_finite_samples > 0);
            assert!(m.rms_db.is_finite());
            assert!(m.peak_db.is_finite());
            assert!(m.crest_db.is_finite());
            assert!(m.centroid_hz.is_finite());
            assert!(m.bands.iter().all(|x| x.is_finite()));
            assert!(m.pink.iter().all(|x| x.is_finite()));
            assert!(m.level_db.iter().all(|x| x.is_finite()));
            assert!(serde_json::to_value(&m).is_ok());
        }

        let zero_sr = measure(&sine(440.0, 0.1), 0);
        assert!(zero_sr.rms_db.is_finite());
        assert_eq!(zero_sr.centroid_hz, 0.0);
        assert!(serde_json::to_value(&zero_sr).is_ok());
    }
}
