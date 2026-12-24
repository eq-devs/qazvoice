//! Audio input: channel mixing and resampling to 16 kHz mono.
//!
//! Dependency-free. The engine takes raw PCM; decoding files (WAV, mp3, m4a)
//! is the caller's job (the plugin uses the platform's decoders).

/// The model's sample rate. Everything inside the engine runs at this rate.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Sample rates the engine accepts, in Hz. Below, speech is not intelligible;
/// above, no recorder produces it, and a made-up rate (a damaged file header)
/// must not size any buffer.
pub const MIN_RATE: u32 = 4_000;
pub const MAX_RATE: u32 = 384_000;
/// Most channels of interleaved audio the engine accepts.
pub const MAX_CHANNELS: u16 = 8;

/// Filter taps on each side of an output sample.
const HALF_TAPS: usize = 16;
const TAPS: usize = 2 * HALF_TAPS;

/// Resamples mono audio that arrives in pieces of any size: the output is the
/// same whatever the pieces are (history is kept across them, so there is
/// nothing to hear at the seams).
///
/// A windowed-sinc filter (Blackman, [`HALF_TAPS`] taps a side) whose cutoff
/// follows the lower of the two rates. Its coefficients depend only on where
/// an output sample falls between two input samples, and for rates `from` and
/// `to` there are `to / gcd(from, to)` such places (1 for 48 → 16 kHz, 160 for
/// 44.1 → 16 kHz, at most `to`): they are computed once, and an output sample
/// is then a 32-term dot product.
pub struct Resampler {
    from_rate: u32,
    to_rate: u32,
    /// Output sample `n` is at input position `n * step / phases`.
    step: u64,
    phases: u64,
    /// [`TAPS`] coefficients per phase, each row summing to 1.
    table: Vec<f32>,
    /// Input still needed by future outputs; `buf[0]` has absolute index `offset`.
    buf: Vec<f32>,
    offset: u64,
    /// Input samples received so far.
    total_in: u64,
    /// Output samples produced so far.
    produced: u64,
}

impl Resampler {
    /// Both rates must be positive (the engine checks its input against
    /// [`MIN_RATE`]..=[`MAX_RATE`] first).
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        let (from, to) = (from_rate.max(1) as u64, to_rate.max(1) as u64);
        let g = gcd(from, to);
        let (step, phases) = (from / g, to / g);
        // Low-pass at the Nyquist frequency of the lower rate, relative to the input rate.
        let cutoff = (if to < from { to as f64 / from as f64 } else { 1.0 }) * 0.95;
        let mut table = Vec::new();
        if from != to {
            table.reserve(phases as usize * TAPS);
            for phase in 0..phases {
                let frac = phase as f64 / phases as f64;
                let row: Vec<f64> = (0..TAPS)
                    .map(|j| {
                        // Distance from the output sample to tap `j`, in input samples.
                        let d = j as f64 - (HALF_TAPS - 1) as f64 - frac;
                        let x = std::f64::consts::PI * d * cutoff;
                        let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                        let t = std::f64::consts::PI * d / HALF_TAPS as f64;
                        sinc * (0.42 + 0.5 * t.cos() + 0.08 * (2.0 * t).cos())
                    })
                    .collect();
                let sum: f64 = row.iter().sum();
                table.extend(row.iter().map(|c| (c / sum) as f32));
            }
        }
        Self { from_rate, to_rate, step, phases, table, buf: Vec::new(), offset: 0, total_in: 0, produced: 0 }
    }

    pub fn rates(&self) -> (u32, u32) {
        (self.from_rate, self.to_rate)
    }

    /// Feed a piece; returns the output samples that are now final.
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.from_rate == self.to_rate {
            return input.to_vec();
        }
        self.buf.extend_from_slice(input);
        self.total_in += input.len() as u64;
        self.drain(false)
    }

    /// End of stream: the last few samples, which were waiting for input that will not come.
    pub fn flush(&mut self) -> Vec<f32> {
        if self.from_rate == self.to_rate {
            return Vec::new();
        }
        let out = self.drain(true);
        self.buf.clear();
        self.offset = self.total_in;
        out
    }

    fn drain(&mut self, last: bool) -> Vec<f32> {
        // At the end of the stream: as many samples as the input's duration, rounded.
        let total_out = (2 * self.total_in * self.phases + self.step) / (2 * self.step);
        let mut out = Vec::new();
        loop {
            let at = self.produced * self.step;
            let (base, phase) = (at / self.phases, (at % self.phases) as usize);
            // Taps cover input samples `base - 15 ..= base + 16`.
            let ready = if last { self.produced < total_out } else { base + (HALF_TAPS as u64) < self.total_in };
            if !ready {
                break;
            }
            let row = &self.table[phase * TAPS..(phase + 1) * TAPS];
            let first = base as i64 - (HALF_TAPS as i64 - 1) - self.offset as i64;
            out.push(match usize::try_from(first).ok().and_then(|i| self.buf.get(i..i + TAPS)) {
                Some(window) => dot(row, window),
                // At either end of the stream: the taps that exist, renormalized.
                None => {
                    let (mut acc, mut weight) = (0.0f32, 0.0f32);
                    for (j, c) in row.iter().enumerate() {
                        if let Some(v) = usize::try_from(first + j as i64).ok().and_then(|i| self.buf.get(i)) {
                            acc += v * c;
                            weight += c;
                        }
                    }
                    if weight.abs() > 1e-6 { acc / weight } else { 0.0 }
                }
            });
            self.produced += 1;
        }
        // Drop input no future output can reach.
        let next_base = self.produced * self.step / self.phases;
        let keep_from = next_base.saturating_sub(HALF_TAPS as u64 - 1).max(self.offset);
        if keep_from > self.offset {
            self.buf.drain(..((keep_from - self.offset) as usize).min(self.buf.len()));
            self.offset = keep_from;
        }
        out
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Dot product of two slices of one length, a multiple of 8, in eight running
/// sums so the compiler can use vector instructions (a single sum must be
/// added in order).
pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert!(a.len() == b.len() && a.len().is_multiple_of(8));
    let mut sums = [0.0f32; 8];
    for (x, y) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for i in 0..8 {
            sums[i] += x[i] * y[i];
        }
    }
    sums.iter().sum()
}

/// Largest magnitude that is a sample of something: speech is within ±1,
/// and PCM passed as float without scaling reaches 2^15 (16-bit) or 2^31
/// (32-bit); such audio is still recognized, because the features are
/// normalized.
pub const MAX_SAMPLE: f32 = 2_147_483_648.0;

/// A sample as the engine takes it: a value beyond ±[`MAX_SAMPLE`], or one
/// that is not a number, is not audio and counts as silence. Every sum and
/// square after this point is then finite. The energy detector keeps a
/// running noise floor: samples whose square is infinite made it infinite,
/// and nothing after them was speech.
fn usable(x: f32) -> f32 {
    // False for NaN and infinity too.
    if x.abs() <= MAX_SAMPLE {
        x
    } else {
        0.0
    }
}

/// Interleaved frames → mono by averaging channels, every sample made
/// [`usable`]. Borrows the input when it is mono and nothing has to change.
pub fn mix_to_mono(samples: &[f32], channels: u16) -> std::borrow::Cow<'_, [f32]> {
    use std::borrow::Cow;
    if channels <= 1 {
        if samples.iter().all(|x| x.abs() <= MAX_SAMPLE) {
            return Cow::Borrowed(samples);
        }
        return Cow::Owned(samples.iter().map(|&x| usable(x)).collect());
    }
    let ch = channels as usize;
    Cow::Owned(samples.chunks_exact(ch).map(|f| f.iter().map(|&x| usable(x)).sum::<f32>() / ch as f32).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n).map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5).collect()
    }

    fn resample(input: &[f32], from: u32, to: u32, piece: usize) -> Vec<f32> {
        let mut r = Resampler::new(from, to);
        let mut out = Vec::new();
        for c in input.chunks(piece) {
            out.extend(r.process(c));
        }
        out.extend(r.flush());
        out
    }

    /// The filter as its definition reads, in double precision, one output
    /// sample at a time: what [`Resampler`] must compute.
    fn by_definition(input: &[f32], from: u32, to: u32) -> Vec<f32> {
        let ratio = to as f64 / from as f64;
        let cutoff = (if to < from { ratio } else { 1.0 }) * 0.95;
        let pi = std::f64::consts::PI;
        (0..(input.len() as f64 * ratio).round() as usize)
            .map(|n| {
                let center = n as f64 / ratio;
                let base = center.floor() as isize;
                let (mut acc, mut weight) = (0.0f64, 0.0f64);
                for k in base - 15..=base + 16 {
                    let Some(&v) = usize::try_from(k).ok().and_then(|k| input.get(k)) else { continue };
                    let x = (k as f64 - center) * cutoff;
                    let sinc = if x.abs() < 1e-9 { 1.0 } else { (pi * x).sin() / (pi * x) };
                    let t = (k as f64 - center) / 16.0;
                    let c = sinc * (0.42 + 0.5 * (pi * t).cos() + 0.08 * (2.0 * pi * t).cos());
                    acc += v as f64 * c;
                    weight += c;
                }
                (acc / weight) as f32
            })
            .collect()
    }

    #[test]
    fn computes_the_filter_of_its_definition() {
        // 1 phase, 160, 2, 320, and rates with no common divisor (16 000 phases).
        for (from, to) in [(48_000, 16_000), (44_100, 16_000), (8_000, 16_000), (22_050, 16_000), (44_099, 16_000), (16_001, 16_000)] {
            let s = sine(from, 440.0, 0.37);
            let (got, want) = (resample(&s, from, to, s.len()), by_definition(&s, from, to));
            assert_eq!(got.len(), want.len(), "{from} -> {to}");
            let worst = got.iter().zip(&want).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(worst < 2e-6, "{from} -> {to}: differs by {worst}");
        }
    }

    #[test]
    fn pieces_of_any_size_give_the_same_samples() {
        for (from, to) in [(48_000, 16_000), (44_100, 16_000), (8_000, 16_000), (22_050, 24_000)] {
            let s = sine(from, 440.0, 0.37);
            let whole = resample(&s, from, to, s.len());
            for piece in [1usize, 7, 160, 4_096] {
                assert!(resample(&s, from, to, piece) == whole, "{from} -> {to} in pieces of {piece}");
            }
        }
    }

    #[test]
    fn preserves_a_tone() {
        // 48k -> 16k on a 440 Hz tone stays a 440 Hz tone of the same amplitude.
        let r = resample(&sine(48_000, 440.0, 0.5), 48_000, 16_000, 4_800);
        assert_eq!(r.len(), 8_000);
        let ref16 = sine(16_000, 440.0, 0.5);
        let err: f32 = r[100..7_900].iter().zip(&ref16[100..7_900]).map(|(a, b)| (a - b).abs()).sum::<f32>() / 7_800.0;
        assert!(err < 0.01, "mean abs err {err}");
    }

    #[test]
    fn output_length_follows_the_rates() {
        assert_eq!(resample(&sine(8_000, 300.0, 0.25), 8_000, 16_000, 100).len(), 4_000);
        assert_eq!(resample(&sine(44_100, 300.0, 1.0), 44_100, 16_000, 441).len(), 16_000);
        assert_eq!(resample(&[0.5; 100], 16_000, 16_000, 10), vec![0.5; 100]);
        assert!(resample(&[], 48_000, 16_000, 10).is_empty());
    }

    #[test]
    fn a_long_stream_keeps_only_the_history_it_needs() {
        let mut r = Resampler::new(44_100, 16_000);
        let piece = sine(44_100, 200.0, 0.1);
        let mut out = 0;
        for _ in 0..600 {
            out += r.process(&piece).len();
            assert!(r.buf.len() < piece.len() + 2 * TAPS, "{} samples kept", r.buf.len());
        }
        out += r.flush().len();
        assert_eq!(out, 16_000 * 60);
    }

    #[test]
    fn samples_that_are_not_audio_are_silence() {
        let clean = [0.5, -1.0, 32_768.0, -MAX_SAMPLE];
        assert!(matches!(mix_to_mono(&clean, 1), std::borrow::Cow::Borrowed(_)));
        let odd = [0.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -3e9, -0.25];
        assert_eq!(*mix_to_mono(&odd, 1), [0.5, 0.0, 0.0, 0.0, 0.0, 0.0, -0.25]);
        // One bad channel does not take the other with it.
        assert_eq!(*mix_to_mono(&[0.5, f32::NAN, 0.25, f32::INFINITY], 2), [0.25, 0.125]);
    }

    #[test]
    fn stereo_mixdown() {
        assert_eq!(mix_to_mono(&[1.0, 0.0, 0.5, 0.5, -1.0, 1.0], 2).as_ref(), &[0.5, 0.5, 0.0]);
        assert_eq!(mix_to_mono(&[0.25, -0.25], 1).as_ref(), &[0.25, -0.25]);
    }
}
