//! NeMo-compatible log-mel feature extraction (`AudioToMelSpectrogramPreprocessor`).
//!
//! Reproduces the exact preprocessing of NVIDIA FastConformer models so the
//! exported ONNX encoder sees the same input it saw in training:
//!
//! ```text
//! sample_rate 16000 · pre-emphasis 0.97 · n_fft 512 · win 400 (25 ms) · hop 160 (10 ms)
//! periodic Hann · center=true (reflect pad) · power 2 · 80 slaney-normalized mel bins
//! log(x + 2^-24) · per-feature mean/std normalization (unbiased std, +1e-5)
//! ```
//!
//! Dependency-free: a radix-2 FFT is implemented here. Output layout is
//! `[n_mels][n_frames]` flattened row-major, i.e. exactly the `audio_signal`
//! tensor `[1, 80, T]` the encoder expects.
//!
//! The arithmetic of every output value is fixed (which numbers are added
//! and multiplied, and in which order): faster code here must give the same
//! bits, so the recognized text cannot depend on it. The tests hold it to a
//! plain reference implementation.

pub const SAMPLE_RATE: usize = 16_000;
pub const N_FFT: usize = 512;
pub const WIN_LENGTH: usize = 400;
pub const HOP_LENGTH: usize = 160;
pub const N_MELS: usize = 80;
pub const PREEMPH: f32 = 0.97;
const LOG_ZERO_GUARD: f32 = 5.960_464_5e-8; // 2^-24
const F_MIN: f64 = 0.0;
const F_MAX: f64 = 8_000.0;

const N_BINS: usize = N_FFT / 2 + 1;

/// Precomputed window + mel filterbank. Build once, reuse for every utterance.
pub struct MelExtractor {
    /// [`WIN_LENGTH`] long, zero-padded to [`N_FFT`] when applied.
    window: Vec<f32>,
    /// Per mel band: its first FFT bin and its weights from there on (a
    /// triangle; the other bins of the band weigh nothing).
    bands: Vec<(usize, Vec<f32>)>,
    /// FFT twiddle factors stage by stage: the stage with `half` butterflies
    /// per block reads `[half - 1..2 * half - 1]`.
    stage_re: Vec<f32>,
    stage_im: Vec<f32>,
    bit_rev: Vec<usize>,
}

impl Default for MelExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl MelExtractor {
    pub fn new() -> Self {
        // torch.hann_window(periodic=True): 0.5 - 0.5 cos(2πn/N)
        let window: Vec<f32> = (0..WIN_LENGTH)
            .map(|n| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / WIN_LENGTH as f64).cos())
            .map(|v| v as f32)
            .collect();

        let bands = slaney_mel_filterbank()
            .as_chunks::<N_BINS>()
            .0
            .iter()
            .map(|row| {
                let first = row.iter().position(|&w| w != 0.0).unwrap_or(0);
                let end = row.iter().rposition(|&w| w != 0.0).map_or(first, |last| last + 1);
                (first, row[first..end].to_vec())
            })
            .collect();

        let (mut stage_re, mut stage_im) = (Vec::with_capacity(N_FFT - 1), Vec::with_capacity(N_FFT - 1));
        let mut half = 1;
        while half < N_FFT {
            for k in 0..half {
                let a = -std::f64::consts::PI * k as f64 / half as f64;
                stage_re.push(a.cos() as f32);
                stage_im.push(a.sin() as f32);
            }
            half *= 2;
        }
        let bits = N_FFT.trailing_zeros();
        let bit_rev = (0..N_FFT).map(|i| i.reverse_bits() >> (usize::BITS - bits)).collect();

        Self { window, bands, stage_re, stage_im, bit_rev }
    }

    /// Number of frames NeMo/torch.stft produce for `n` samples with center=true.
    pub fn n_frames(n_samples: usize) -> usize {
        n_samples / HOP_LENGTH + 1
    }

    /// Compute normalized log-mel features. Returns `(features, n_frames)` with
    /// `features.len() == N_MELS * n_frames`, laid out `[mel][frame]`.
    pub fn compute(&self, audio: &[f32]) -> (Vec<f32>, usize) {
        let (mut mel, n_frames, valid) = self.log_mel(audio);
        normalize_per_feature(&mut mel, n_frames, valid);
        (mel, n_frames)
    }

    /// Un-normalized log-mel `[mel][frame]`, total frames, valid frames.
    fn log_mel(&self, audio: &[f32]) -> (Vec<f32>, usize, usize) {
        if audio.is_empty() {
            return (Vec::new(), 0, 0);
        }
        // 1. pre-emphasis
        let mut x = Vec::with_capacity(audio.len());
        x.push(audio[0]);
        for i in 1..audio.len() {
            x.push(audio[i] - PREEMPH * audio[i - 1]);
        }
        // 2. reflect pad by n_fft/2 on both sides (torch.stft center=True, pad_mode="reflect")
        let pad = N_FFT / 2;
        let padded = reflect_pad(&x, pad);
        let n_frames = Self::n_frames(x.len());

        // 3. STFT → power → mel → log
        let mut mel = vec![0.0f32; N_MELS * n_frames];
        let mut re = [0.0f32; N_FFT];
        let mut im = [0.0f32; N_FFT];
        let mut power = [0.0f32; N_BINS];
        // torch pads the 400-sample window to 512 centred: offset (512-400)/2 = 56
        let off = (N_FFT - WIN_LENGTH) / 2;
        for t in 0..n_frames {
            re.fill(0.0);
            im.fill(0.0);
            // Past the end of the signal (the last frame of a short one) is silence.
            let frame = padded.get(t * HOP_LENGTH + off..).unwrap_or(&[]);
            for ((out, s), w) in re[off..].iter_mut().zip(frame).zip(&self.window) {
                *out = s * w;
            }
            self.fft_in_place(&mut re, &mut im);
            for ((p, r), i) in power.iter_mut().zip(&re).zip(&im) {
                *p = r * r + i * i;
            }
            for (m, (first, weights)) in self.bands.iter().enumerate() {
                // One sum, in bin order: the weights outside the band are
                // zero and would add nothing.
                let acc = weights.iter().zip(&power[*first..]).fold(0.0f32, |acc, (w, p)| acc + w * p);
                mel[m * n_frames + t] = (acc + LOG_ZERO_GUARD).ln();
            }
        }

        let valid = Self::valid_frames(x.len()).min(n_frames);
        (mel, n_frames, valid)
    }

    /// Frames NeMo treats as valid (`get_seq_len`): `n_samples / hop`. The STFT
    /// tensor has one more frame; that last frame is masked to zero and the
    /// encoder receives `length = valid_frames`.
    pub fn valid_frames(n_samples: usize) -> usize {
        n_samples / HOP_LENGTH
    }

    /// Radix-2 FFT of [`N_FFT`] points. Each stage walks its blocks as six
    /// separate slices (the two halves of `re` and `im`, the stage's
    /// twiddles), so the compiler can do several butterflies per instruction.
    fn fft_in_place(&self, re: &mut [f32; N_FFT], im: &mut [f32; N_FFT]) {
        for (i, &j) in self.bit_rev.iter().enumerate() {
            if j > i {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut half = 1;
        while half < N_FFT {
            let (wr, wi) = (&self.stage_re[half - 1..2 * half - 1], &self.stage_im[half - 1..2 * half - 1]);
            for (re, im) in re.chunks_exact_mut(2 * half).zip(im.chunks_exact_mut(2 * half)) {
                let (ar, br) = re.split_at_mut(half);
                let (ai, bi) = im.split_at_mut(half);
                for (((ar, br), (ai, bi)), (wr, wi)) in ar.iter_mut().zip(br).zip(ai.iter_mut().zip(bi)).zip(wr.iter().zip(wi)) {
                    let tr = *br * wr - *bi * wi;
                    let ti = *br * wi + *bi * wr;
                    *br = *ar - tr;
                    *bi = *ai - ti;
                    *ar += tr;
                    *ai += ti;
                }
            }
            half *= 2;
        }
    }
}

/// NeMo `normalize_batch(per_feature)` over the valid frames (unbiased std,
/// +1e-5), then `masked_fill` the padding frames with 0.
fn normalize_per_feature(mel: &mut [f32], n_frames: usize, valid: usize) {
    for m in 0..N_MELS {
        let row = &mut mel[m * n_frames..(m + 1) * n_frames];
        let n = valid as f32;
        let mean = row[..valid].iter().sum::<f32>() / n.max(1.0);
        let var = if valid > 1 {
            row[..valid].iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / (n - 1.0)
        } else {
            0.0
        };
        let std = var.sqrt() + 1e-5;
        for v in row[..valid].iter_mut() {
            *v = (*v - mean) / std;
        }
        for v in row[valid..].iter_mut() {
            *v = 0.0;
        }
    }
}

fn reflect_pad(x: &[f32], pad: usize) -> Vec<f32> {
    let n = x.len();
    let mut out = Vec::with_capacity(n + 2 * pad);
    if n <= pad {
        // torch would raise here; the engine pads utterances to ≥ 1 s so this is
        // only reachable through direct calls. Zero-pad instead of panicking.
        out.resize(pad, 0.0);
        out.extend_from_slice(x);
        out.resize(pad + n + pad, 0.0);
        return out;
    }
    for i in 0..pad {
        out.push(x[pad - i]); // reflect without repeating the edge sample
    }
    out.extend_from_slice(x);
    for i in 0..pad {
        out.push(x[n - 2 - i]);
    }
    out
}

// ─── librosa-compatible slaney mel ───

fn hz_to_mel(f: f64) -> f64 {
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = min_log_hz / f_sp;
    let logstep = (6.4f64).ln() / 27.0;
    if f >= min_log_hz {
        min_log_mel + (f / min_log_hz).ln() / logstep
    } else {
        f / f_sp
    }
}

fn mel_to_hz(m: f64) -> f64 {
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = min_log_hz / f_sp;
    let logstep = (6.4f64).ln() / 27.0;
    if m >= min_log_mel {
        min_log_hz * (logstep * (m - min_log_mel)).exp()
    } else {
        f_sp * m
    }
}

/// `librosa.filters.mel(sr=16000, n_fft=512, n_mels=80, fmin=0, fmax=8000)` — htk=False, norm="slaney".
fn slaney_mel_filterbank() -> Vec<f32> {
    let n_bins = N_BINS;
    let fft_freqs: Vec<f64> = (0..n_bins).map(|k| k as f64 * SAMPLE_RATE as f64 / N_FFT as f64).collect();
    let m_min = hz_to_mel(F_MIN);
    let m_max = hz_to_mel(F_MAX);
    let mel_pts: Vec<f64> = (0..N_MELS + 2)
        .map(|i| mel_to_hz(m_min + (m_max - m_min) * i as f64 / (N_MELS + 1) as f64))
        .collect();
    let mut fb = vec![0.0f32; N_MELS * n_bins];
    for m in 0..N_MELS {
        let (f0, f1, f2) = (mel_pts[m], mel_pts[m + 1], mel_pts[m + 2]);
        let enorm = 2.0 / (f2 - f0);
        for (k, &f) in fft_freqs.iter().enumerate() {
            let lower = (f - f0) / (f1 - f0);
            let upper = (f2 - f) / (f2 - f1);
            let w = lower.min(upper).max(0.0);
            fb[m * n_bins + k] = (w * enorm) as f32;
        }
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_count_matches_torch_stft_center() {
        assert_eq!(MelExtractor::n_frames(16_000), 101);
        assert_eq!(MelExtractor::n_frames(16_000 - 1), 100);
        assert_eq!(MelExtractor::n_frames(160), 2);
    }

    #[test]
    fn mel_points_match_librosa_slaney() {
        // mel(8000) = 15 + ln(8)/(ln 6.4/27) ≈ 45.25; one of 81 steps ≈ 0.5587 mel ≈ 37.25 Hz
        // (= librosa.mel_frequencies(n_mels=82, fmin=0, fmax=8000)[1]).
        assert!((hz_to_mel(8000.0) - 45.2456).abs() < 1e-3);
        let m_min = hz_to_mel(0.0);
        let m_max = hz_to_mel(8000.0);
        let f1 = mel_to_hz(m_min + (m_max - m_min) / 81.0);
        assert!((f1 - 37.25).abs() < 0.1, "{f1}");
        // round trip
        for f in [100.0, 999.0, 1000.0, 3456.7, 8000.0] {
            assert!((mel_to_hz(hz_to_mel(f)) - f).abs() < 1e-6);
        }
    }

    #[test]
    fn filterbank_rows_are_triangles_summing_sanely() {
        let fb = slaney_mel_filterbank();
        let ex = MelExtractor::new();
        for m in 0..N_MELS {
            let row = &fb[m * N_BINS..(m + 1) * N_BINS];
            assert!(row.iter().all(|&v| v >= 0.0));
            assert!(row.iter().any(|&v| v > 0.0), "empty mel row {m}");
            // The band kept for this row is the row without its zeros at either end.
            let (first, weights) = &ex.bands[m];
            assert!(row[..*first].iter().chain(&row[first + weights.len()..]).all(|&v| v == 0.0));
            assert_eq!(&row[*first..first + weights.len()], weights.as_slice());
            assert!(weights.len() < 30, "band {m} spans {} bins", weights.len());
        }
    }

    /// The features as the module's header defines them, written plainly:
    /// every band summed over all 257 bins, the textbook FFT loop.
    fn reference_log_mel(audio: &[f32]) -> Vec<f32> {
        let window: Vec<f32> = (0..WIN_LENGTH).map(|n| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / WIN_LENGTH as f64).cos()) as f32).collect();
        let fb = slaney_mel_filterbank();
        let twiddle: Vec<(f32, f32)> = (0..N_FFT / 2).map(|k| -2.0 * std::f64::consts::PI * k as f64 / N_FFT as f64).map(|a| (a.cos() as f32, a.sin() as f32)).collect();
        let mut x = vec![audio[0]];
        x.extend(audio.windows(2).map(|w| w[1] - PREEMPH * w[0]));
        let padded = reflect_pad(&x, N_FFT / 2);
        let n_frames = x.len() / HOP_LENGTH + 1;
        let off = (N_FFT - WIN_LENGTH) / 2;
        let mut mel = vec![0.0f32; N_MELS * n_frames];
        for t in 0..n_frames {
            let (mut re, mut im) = (vec![0.0f32; N_FFT], vec![0.0f32; N_FFT]);
            for n in 0..WIN_LENGTH {
                re[off + n] = padded.get(t * HOP_LENGTH + off + n).copied().unwrap_or(0.0) * window[n];
            }
            for i in 0..N_FFT {
                let j = i.reverse_bits() >> (usize::BITS - N_FFT.trailing_zeros());
                if j > i {
                    re.swap(i, j);
                    im.swap(i, j);
                }
            }
            let mut len = 2;
            while len <= N_FFT {
                for i in (0..N_FFT).step_by(len) {
                    for k in 0..len / 2 {
                        let (wr, wi) = twiddle[k * (N_FFT / len)];
                        let (a, b) = (i + k, i + k + len / 2);
                        let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                        (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                        (re[a], im[a]) = (re[a] + tr, im[a] + ti);
                    }
                }
                len *= 2;
            }
            for m in 0..N_MELS {
                let mut acc = 0.0f32;
                for k in 0..N_BINS {
                    acc += fb[m * N_BINS + k] * (re[k] * re[k] + im[k] * im[k]);
                }
                mel[m * n_frames + t] = (acc + LOG_ZERO_GUARD).ln();
            }
        }
        mel
    }

    /// Speech-like test signal: a few moving tones and noise, repeatable.
    fn signal(n: usize, seed: u32) -> Vec<f32> {
        let mut state = seed;
        (0..n)
            .map(|i| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let t = i as f32 / 16_000.0;
                0.3 * (2.0 * std::f32::consts::PI * (180.0 + 40.0 * (3.0 * t).sin()) * t).sin()
                    + 0.1 * (2.0 * std::f32::consts::PI * 2_300.0 * t).sin()
                    + 0.02 * ((state >> 8) as f32 / (1u32 << 24) as f32 - 0.5)
            })
            .collect()
    }

    #[test]
    fn features_are_bit_for_bit_those_of_the_plain_implementation() {
        let ex = MelExtractor::new();
        for (n, seed) in [(16_000, 1), (16_000 * 7 + 123, 2), (4_800, 3), (300, 4), (160, 5), (1, 6)] {
            let audio = signal(n, seed);
            let (fast, frames, _) = ex.log_mel(&audio);
            let plain = reference_log_mel(&audio);
            assert_eq!(frames, n / HOP_LENGTH + 1);
            assert!(fast.iter().map(|v| v.to_bits()).eq(plain.iter().map(|v| v.to_bits())), "{n} samples: not the same bits");
        }
    }

    #[test]
    fn fft_matches_naive_dft() {
        let ex = MelExtractor::new();
        let mut re: [f32; N_FFT] = std::array::from_fn(|i| ((i * 7) % 13) as f32 / 13.0 - 0.5);
        let mut im = [0.0f32; N_FFT];
        let input = re;
        ex.fft_in_place(&mut re, &mut im);
        for k in [0usize, 1, 5, 100, 255, 256] {
            let mut sr = 0.0f64;
            let mut si = 0.0f64;
            for (n, &x) in input.iter().enumerate() {
                let a = -2.0 * std::f64::consts::PI * (k * n) as f64 / N_FFT as f64;
                sr += x as f64 * a.cos();
                si += x as f64 * a.sin();
            }
            assert!((re[k] as f64 - sr).abs() < 1e-3, "k={k} re {} vs {sr}", re[k]);
            assert!((im[k] as f64 - si).abs() < 1e-3, "k={k} im {} vs {si}", im[k]);
        }
    }

    #[test]
    fn tone_lights_up_the_right_mel_bin() {
        // In the un-normalized log-mel, a 1 kHz tone must peak at the slaney mel
        // bin for 1 kHz: mel(1000) = 15 → bin ≈ 15 / 45.25 · 81 − 1 ≈ 26.
        let ex = MelExtractor::new();
        let audio: Vec<f32> = (0..16_000)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 16_000.0).sin() * 0.5)
            .collect();
        let (raw, t, valid) = ex.log_mel(&audio);
        assert_eq!((t, valid), (101, 100));
        let mid = t / 2;
        let col: Vec<f32> = (0..N_MELS).map(|m| raw[m * t + mid]).collect();
        let argmax = col.iter().enumerate().fold((0, f32::MIN), |a, (i, &v)| if v > a.1 { (i, v) } else { a }).0;
        assert!((24..=28).contains(&argmax), "argmax bin {argmax}");

        // Normalized output: finite, padding frame masked.
        let (feat, t2) = ex.compute(&audio);
        assert_eq!(feat.len(), N_MELS * t2);
        assert!(feat.iter().all(|v| v.is_finite()));
        assert!((0..N_MELS).all(|m| feat[m * t2 + t2 - 1] == 0.0));
    }

    #[test]
    fn reflect_pad_is_symmetric() {
        let x = [1.0, 2.0, 3.0, 4.0, 5.0];
        let p = reflect_pad(&x, 2);
        assert_eq!(p, vec![3.0, 2.0, 1.0, 2.0, 3.0, 4.0, 5.0, 4.0, 3.0]);
    }
}
