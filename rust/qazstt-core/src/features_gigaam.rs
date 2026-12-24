//! GigaAM log-mel features (`modeling_gigaam.FeatureExtractor`).
//!
//! GigaAM Multilingual (ai-sage, MIT) was trained on plain torchaudio features, not NeMo's:
//!
//! ```text
//! torchaudio.transforms.MelSpectrogram(sample_rate=16000, n_fft=320, win_length=320,
//!     hop_length=160, n_mels=64, center=False)   # periodic Hann, power 2, HTK mel, no norm
//! log(clamp(x, 1e-9, 1e9))
//! ```
//!
//! No pre-emphasis, no padding, no per-feature normalization. `n_fft = 320` is not a power of
//! two, so each bin is a sum over the frame with a table of cosines and sines. The frame is
//! folded at its middle first: samples `n` and `320 - n` have the same cosine and opposite
//! sines, so a bin takes two sums of 161 terms, not of 320. Output layout
//! `[n_mels][n_frames]`, i.e. the `features [1, 64, T]` tensor of the exported ONNX graph.

use crate::audio::dot;
use crate::features::SAMPLE_RATE;

pub const N_FFT: usize = 320;
pub const HOP: usize = 160;
pub const N_MELS: usize = 64;
const N_BINS: usize = N_FFT / 2 + 1;
const HALF: usize = N_FFT / 2;
/// A folded frame is `HALF + 1` terms; rows end in zeros up to a multiple of 8 for [`dot`].
const ROW: usize = 168;

pub struct GigaMel {
    window: Vec<f32>,
    cos: Vec<f32>, // [N_BINS][ROW]
    sin: Vec<f32>,
    /// Each mel band's first bin and its weights from there to its last bin.
    bands: Vec<(usize, Vec<f32>)>,
}

impl Default for GigaMel {
    fn default() -> Self {
        Self::new()
    }
}

impl GigaMel {
    pub fn new() -> Self {
        let tau = 2.0 * std::f64::consts::PI;
        // torch.hann_window(320, periodic=True)
        let window = (0..N_FFT).map(|n| (0.5 - 0.5 * (tau * n as f64 / N_FFT as f64).cos()) as f32).collect();
        let mut cos = vec![0.0f32; N_BINS * ROW];
        let mut sin = vec![0.0f32; N_BINS * ROW];
        for k in 0..N_BINS {
            for n in 0..=HALF {
                let a = tau * ((k * n) % N_FFT) as f64 / N_FFT as f64;
                cos[k * ROW + n] = a.cos() as f32;
                sin[k * ROW + n] = a.sin() as f32;
            }
        }
        let bands = htk_filterbank()
            .as_chunks::<N_BINS>()
            .0
            .iter()
            .map(|row| {
                let first = row.iter().position(|&w| w != 0.0).unwrap_or(0);
                let end = row.iter().rposition(|&w| w != 0.0).map_or(first, |last| last + 1);
                (first, row[first..end].to_vec())
            })
            .collect();
        Self { window, cos, sin, bands }
    }

    /// Frames for `n` samples with center=False: `(n - n_fft) / hop + 1` (0 if shorter).
    /// The same formula gives the `lengths` input of the ONNX graph.
    pub fn n_frames(n_samples: usize) -> usize {
        if n_samples < N_FFT { 0 } else { (n_samples - N_FFT) / HOP + 1 }
    }

    /// Log-mel `[64][T]` and `T`.
    pub fn compute(&self, audio: &[f32]) -> (Vec<f32>, usize) {
        let t = Self::n_frames(audio.len());
        let mut out = vec![0.0f32; N_MELS * t];
        // The windowed frame folded: sums and differences of samples n and N_FFT - n.
        let mut sums = [0.0f32; ROW];
        let mut diffs = [0.0f32; ROW];
        let mut power = [0.0f32; N_BINS];
        let w = &self.window;
        for f in 0..t {
            let s = &audio[f * HOP..f * HOP + N_FFT];
            sums[0] = s[0] * w[0];
            sums[HALF] = s[HALF] * w[HALF];
            for n in 1..HALF {
                let (a, b) = (s[n] * w[n], s[N_FFT - n] * w[N_FFT - n]);
                sums[n] = a + b;
                diffs[n] = a - b;
            }
            for (k, p) in power.iter_mut().enumerate() {
                let re = dot(&sums, &self.cos[k * ROW..(k + 1) * ROW]);
                let im = dot(&diffs, &self.sin[k * ROW..(k + 1) * ROW]);
                *p = re * re + im * im;
            }
            for (m, (first, weights)) in self.bands.iter().enumerate() {
                let acc: f32 = weights.iter().zip(&power[*first..]).map(|(a, b)| a * b).sum();
                out[m * t + f] = acc.clamp(1e-9, 1e9).ln();
            }
        }
        (out, t)
    }
}

fn hz_to_mel(f: f64) -> f64 {
    2595.0 * (1.0 + f / 700.0).log10()
}

fn mel_to_hz(m: f64) -> f64 {
    700.0 * (10f64.powf(m / 2595.0) - 1.0)
}

/// `torchaudio.functional.melscale_fbanks(161, 0, 8000, 64, 16000, norm=None, mel_scale="htk")`,
/// transposed to `[mel][bin]`.
fn htk_filterbank() -> Vec<f32> {
    let f_max = SAMPLE_RATE as f64 / 2.0;
    let all: Vec<f64> = (0..N_BINS).map(|k| f_max * k as f64 / (N_BINS - 1) as f64).collect();
    let (m0, m1) = (hz_to_mel(0.0), hz_to_mel(f_max));
    let f_pts: Vec<f64> = (0..N_MELS + 2).map(|i| mel_to_hz(m0 + (m1 - m0) * i as f64 / (N_MELS + 1) as f64)).collect();
    let mut fb = vec![0.0f32; N_MELS * N_BINS];
    for m in 0..N_MELS {
        let (lo, c, hi) = (f_pts[m], f_pts[m + 1], f_pts[m + 2]);
        for (k, &f) in all.iter().enumerate() {
            let down = (f - lo) / (c - lo);
            let up = (hi - f) / (hi - c);
            fb[m * N_BINS + k] = down.min(up).max(0.0) as f32;
        }
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_match_center_false() {
        assert_eq!(GigaMel::n_frames(16_000), 99);
        assert_eq!(GigaMel::n_frames(320), 1);
        assert_eq!(GigaMel::n_frames(319), 0);
    }

    /// The definition, in double precision: every bin a sum over the whole frame.
    fn reference(audio: &[f32]) -> Vec<f64> {
        let t = GigaMel::n_frames(audio.len());
        let fb = htk_filterbank();
        let tau = 2.0 * std::f64::consts::PI;
        let mut out = vec![0.0f64; N_MELS * t];
        for f in 0..t {
            let power: Vec<f64> = (0..N_BINS)
                .map(|k| {
                    let (mut re, mut im) = (0.0f64, 0.0f64);
                    for n in 0..N_FFT {
                        let x = audio[f * HOP + n] as f64 * (0.5 - 0.5 * (tau * n as f64 / N_FFT as f64).cos());
                        let a = tau * (k * n) as f64 / N_FFT as f64;
                        re += x * a.cos();
                        im -= x * a.sin();
                    }
                    re * re + im * im
                })
                .collect();
            for m in 0..N_MELS {
                let acc: f64 = (0..N_BINS).map(|k| fb[m * N_BINS + k] as f64 * power[k]).sum();
                out[m * t + f] = acc.clamp(1e-9, 1e9).ln();
            }
        }
        out
    }

    #[test]
    fn features_are_those_of_the_definition() {
        // Speech-like: three tones that drift, and noise.
        let mut seed = 12345u32;
        let audio: Vec<f32> = (0..N_FFT + HOP * 40)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let t = i as f32 / 16_000.0;
                0.3 * (2.0 * std::f32::consts::PI * (180.0 + 400.0 * t) * t).sin()
                    + 0.1 * (2.0 * std::f32::consts::PI * 2_300.0 * t).sin()
                    + 0.05 * (2.0 * std::f32::consts::PI * 6_100.0 * t).sin()
                    + ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.02
            })
            .collect();
        let (got, t) = GigaMel::new().compute(&audio);
        assert_eq!(t, 41);
        let want = reference(&audio);
        let worst = got.iter().zip(&want).map(|(a, b)| (*a as f64 - b).abs()).fold(0.0, f64::max);
        assert!(worst < 2e-4, "worst difference {worst}");
    }

    #[test]
    fn silence_and_short_audio() {
        let g = GigaMel::new();
        assert_eq!(g.compute(&[0.1; N_FFT - 1]), (Vec::new(), 0));
        let (f, t) = g.compute(&[0.0; N_FFT + HOP]);
        assert_eq!(t, 2);
        assert!(f.iter().all(|&v| v == (1e-9f32).ln()));
    }

    #[test]
    fn tone_peaks_at_htk_bin() {
        // 1 kHz in HTK mel: 2595·log10(1+1000/700) ≈ 999.99; mel(8000) ≈ 2840.02; 65 steps →
        // centre index ≈ 999.99/2840.02·65 − 1 ≈ 21.9
        let g = GigaMel::new();
        let a: Vec<f32> = (0..16_000).map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 16_000.0).sin() * 0.5).collect();
        let (f, t) = g.compute(&a);
        assert_eq!(t, 99);
        let col: Vec<f32> = (0..N_MELS).map(|m| f[m * t + 50]).collect();
        let best = (0..N_MELS).max_by(|&i, &j| col[i].total_cmp(&col[j])).unwrap();
        assert!((21..=23).contains(&best), "peak {best}");
        assert!(f.iter().all(|v| v.is_finite() && *v >= (1e-9f32).ln() - 1e-3));
    }
}
