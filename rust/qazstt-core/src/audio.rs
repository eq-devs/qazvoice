//! Audio input: WAV decoding, channel mixing, and resampling to 16 kHz mono.
//!
//! Dependency-free on purpose: this is the part of the engine that must compile
//! for every target (desktop, iOS, Android, WASM) without a native toolchain
//! surprise. Formats beyond PCM WAV (mp3, ogg, m4a) are the caller's job —
//! decode them with the platform decoder and hand PCM to [`crate::Engine::feed`].

use std::fmt;

/// The model's sample rate. Everything inside the engine runs at this rate.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

#[derive(Debug)]
pub enum AudioError {
    NotWav,
    UnsupportedFormat(String),
    Truncated,
    Io(std::io::Error),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::NotWav => write!(f, "not a RIFF/WAVE file"),
            AudioError::UnsupportedFormat(s) => write!(f, "unsupported WAV format: {s}"),
            AudioError::Truncated => write!(f, "WAV data truncated"),
            AudioError::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for AudioError {}

impl From<std::io::Error> for AudioError {
    fn from(e: std::io::Error) -> Self {
        AudioError::Io(e)
    }
}

/// Decoded PCM audio, interleaved, f32 in [-1, 1].
#[derive(Debug, Clone)]
pub struct PcmAudio {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

impl PcmAudio {
    /// Mix down to mono by averaging channels.
    pub fn to_mono(&self) -> Vec<f32> {
        if self.channels <= 1 {
            return self.samples.clone();
        }
        let ch = self.channels as usize;
        self.samples
            .chunks_exact(ch)
            .map(|frame| frame.iter().sum::<f32>() / ch as f32)
            .collect()
    }

    /// Mono, 16 kHz — what the engine wants.
    pub fn to_engine_format(&self) -> Vec<f32> {
        let mono = self.to_mono();
        resample(&mono, self.sample_rate, TARGET_SAMPLE_RATE)
    }

    pub fn duration_secs(&self) -> f32 {
        if self.channels == 0 || self.sample_rate == 0 {
            return 0.0;
        }
        self.samples.len() as f32 / self.channels as f32 / self.sample_rate as f32
    }
}

/// Sample rates and channel counts [`decode_wav`] and [`crate::Engine::feed`]
/// accept: what real recordings use.
pub const MIN_RATE: u32 = 4_000;
pub const MAX_RATE: u32 = 384_000;
pub const MAX_CHANNELS: u16 = 8;

/// Refuses a sample rate or channel count outside [`MIN_RATE`]..[`MAX_RATE`]
/// and 1..[`MAX_CHANNELS`]. Audio at 1 Hz would be resampled to 16 000 times
/// its length.
pub fn check_format(rate: u32, channels: u16) -> Result<(), AudioError> {
    if !(MIN_RATE..=MAX_RATE).contains(&rate) {
        return Err(AudioError::UnsupportedFormat(format!("sample rate {rate} Hz (supported: {MIN_RATE}..{MAX_RATE})")));
    }
    if !(1..=MAX_CHANNELS).contains(&channels) {
        return Err(AudioError::UnsupportedFormat(format!("{channels} channels (supported: 1..{MAX_CHANNELS})")));
    }
    Ok(())
}

/// Where the chunk after one of `size` bytes at `body_start` begins: chunks
/// are word-aligned.
fn after_chunk(body_start: usize, size: usize) -> usize {
    body_start.saturating_add(size).saturating_add(size & 1)
}

/// Parse a RIFF/WAVE byte buffer. Supports PCM 8/16/24/32-bit integer and
/// 32-bit IEEE float, 1–8 channels, 4–384 kHz. WAVE_FORMAT_EXTENSIBLE
/// is accepted when its sub-format is PCM or float. Rates outside
/// [`MIN_RATE`]..[`MAX_RATE`] and more than [`MAX_CHANNELS`] channels are refused.
pub fn decode_wav(bytes: &[u8]) -> Result<PcmAudio, AudioError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(AudioError::NotWav);
    }

    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // (format_tag, channels, rate, bits)
    let mut data: Option<&[u8]> = None;

    while pos.saturating_add(8) <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]])
            as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(size).min(bytes.len());
        let body = &bytes[body_start..body_end];

        match id {
            b"fmt " => {
                if body.len() < 16 {
                    return Err(AudioError::Truncated);
                }
                let mut tag = u16::from_le_bytes([body[0], body[1]]);
                let channels = u16::from_le_bytes([body[2], body[3]]);
                let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                let bits = u16::from_le_bytes([body[14], body[15]]);
                if tag == 0xFFFE && body.len() >= 26 {
                    // WAVE_FORMAT_EXTENSIBLE: sub-format GUID's first two bytes carry the real tag.
                    tag = u16::from_le_bytes([body[24], body[25]]);
                }
                fmt = Some((tag, channels, rate, bits));
            }
            b"data" => {
                data = Some(body);
            }
            _ => {}
        }
        pos = after_chunk(body_start, size);
    }

    let (tag, channels, rate, bits) = fmt.ok_or(AudioError::Truncated)?;
    let data = data.ok_or(AudioError::Truncated)?;
    // A header can claim anything.
    check_format(rate, channels)?;

    let samples: Vec<f32> = match (tag, bits) {
        (1, 8) => data.iter().map(|&b| (b as f32 - 128.0) / 128.0).collect(),
        (1, 16) => data
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
            .collect(),
        (1, 24) => data
            .chunks_exact(3)
            .map(|c| {
                let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8;
                v as f32 / 8_388_608.0
            })
            .collect(),
        (1, 32) => data
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2_147_483_648.0)
            .collect(),
        (3, 32) => data
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            // NaN or infinity would poison every feature frame they touch.
            .map(|v| if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 })
            .collect(),
        _ => {
            return Err(AudioError::UnsupportedFormat(format!(
                "format_tag={tag} bits={bits}"
            )))
        }
    };

    Ok(PcmAudio {
        sample_rate: rate,
        channels,
        samples,
    })
}

/// Read and decode a WAV file from disk.
pub fn read_wav(path: &std::path::Path) -> Result<PcmAudio, AudioError> {
    let bytes = std::fs::read(path)?;
    decode_wav(&bytes)
}

/// Encode mono f32 PCM as 16-bit WAV bytes (used by the CLI for segment dumps).
pub fn encode_wav_mono16(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Float samples as the engine can use them: what is not a number becomes
/// silence, the rest is held to [-1, 1] (as [`decode_wav`] does for float
/// files). Clean input, which is what a recorder gives, is borrowed.
pub fn sanitized(samples: &[f32]) -> std::borrow::Cow<'_, [f32]> {
    // NaN fails the comparison, so it counts as not clean.
    if samples.iter().all(|v| v.abs() <= 1.0) {
        return std::borrow::Cow::Borrowed(samples);
    }
    std::borrow::Cow::Owned(samples.iter().map(|&v| if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }).collect())
}

/// Convert interleaved i16 PCM to f32.
pub fn i16_to_f32(input: &[i16]) -> Vec<f32> {
    input.iter().map(|&s| s as f32 / 32768.0).collect()
}

const HALF_TAPS: isize = 16;
const TAPS: usize = 2 * HALF_TAPS as usize;

/// Rate pairs whose output samples fall on more places between two input
/// samples than this are filtered without a table. Every usual rate has far
/// fewer on the way to 16 kHz (48 kHz has 1, 44.1 kHz has 160, 11.025 kHz has
/// 640); only an odd one such as 44 099 Hz has more.
const MAX_PHASES: u64 = 1_024;

/// The weight of the input sample `d` samples from an output sample:
/// windowed sinc, Blackman window over the tap span.
fn tap_weight(d: f64, cutoff: f64) -> f64 {
    let x = d * cutoff;
    let sinc = if x.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
    let t = d / HALF_TAPS as f64; // -1..1
    sinc * (0.42 + 0.5 * (std::f64::consts::PI * t).cos() + 0.08 * (2.0 * std::f64::consts::PI * t).cos())
}

/// One output sample of the windowed-sinc filter, weight by weight: `center`
/// is its position in input samples, `at(k)` the input sample with absolute
/// index `k` (`None` past either end of the stream; those taps are left out
/// and the rest renormalized).
fn sinc_tap(center: f64, cutoff: f64, at: impl Fn(isize) -> Option<f32>) -> f32 {
    let base = center.floor() as isize;
    let mut acc = 0.0f64;
    let mut wsum = 0.0f64;
    for k in (base - HALF_TAPS + 1)..=(base + HALF_TAPS) {
        let Some(v) = at(k) else { continue };
        let coeff = tap_weight(k as f64 - center, cutoff);
        acc += v as f64 * coeff;
        wsum += coeff;
    }
    if wsum.abs() > 1e-12 {
        (acc / wsum) as f32
    } else {
        0.0
    }
}

/// Low-pass cutoff relative to the input rate: Nyquist of the lower rate.
fn sinc_cutoff(from_rate: u32, to_rate: u32) -> f64 {
    (if to_rate < from_rate { to_rate as f64 / from_rate as f64 } else { 1.0 }) * 0.95
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Windowed-sinc resampler (Blackman window, 16 taps per side) for a whole
/// buffer. Quality is more than enough for ASR; for extreme ratios it still
/// behaves because the low-pass cutoff tracks the lower of the two rates.
/// For audio that arrives in pieces use [`Resampler`]: calling this per piece
/// distorts every piece boundary.
pub fn resample(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    let mut r = Resampler::new(from_rate, to_rate);
    let mut out = r.process(input);
    out.extend(r.flush());
    out
}

/// Streaming version of [`resample`]: feed mono audio in pieces of any size and
/// get the same samples as one call over the whole stream (history is kept
/// across pieces, so there is nothing to hear at the seams).
///
/// Output sample `n` sits at `n * down / up` input samples, where `up / down`
/// is the two rates in lowest terms: it can only fall on `up` places between
/// two input samples, so the weights of each place are worked out once.
pub struct Resampler {
    from_rate: u32,
    to_rate: u32,
    ratio: f64,
    cutoff: f64,
    up: u64,
    down: u64,
    /// `up` rows of [`TAPS`] weights, each row summing to 1; empty when the
    /// rates give more than [`MAX_PHASES`] rows.
    table: Vec<f64>,
    /// Input still needed by future outputs; `buf[0]` has absolute index `offset`.
    buf: Vec<f32>,
    offset: usize,
    /// Input samples received so far.
    total_in: usize,
    /// Output samples produced so far.
    produced: usize,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self::with_table_limit(from_rate, to_rate, MAX_PHASES)
    }

    fn with_table_limit(from_rate: u32, to_rate: u32, max_phases: u64) -> Self {
        let from = from_rate.max(1);
        let g = gcd(from, to_rate).max(1);
        let (up, down) = ((to_rate / g) as u64, (from / g) as u64);
        let cutoff = sinc_cutoff(from, to_rate);
        let mut table = Vec::new();
        if from != to_rate && (1..=max_phases).contains(&up) {
            table.reserve_exact(up as usize * TAPS);
            for phase in 0..up {
                let frac = phase as f64 / up as f64;
                let row: [f64; TAPS] = std::array::from_fn(|i| tap_weight(i as f64 - (HALF_TAPS - 1) as f64 - frac, cutoff));
                let sum: f64 = row.iter().sum();
                table.extend(row.iter().map(|w| w / sum));
            }
        }
        Self { from_rate, to_rate, ratio: to_rate as f64 / from as f64, cutoff, up, down, table, buf: Vec::new(), offset: 0, total_in: 0, produced: 0 }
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
        self.total_in += input.len();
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

    /// Where output sample `n` sits: the input sample at or before it, and
    /// which of the `up` places after that sample.
    fn place(&self, n: usize) -> (isize, usize) {
        let pos = n as u64 * self.down;
        ((pos / self.up.max(1)) as isize, (pos % self.up.max(1)) as usize)
    }

    fn drain(&mut self, last: bool) -> Vec<f32> {
        let total_out = (self.total_in as f64 * self.ratio).round() as usize;
        let mut out = Vec::with_capacity(if last { total_out.saturating_sub(self.produced) } else { (self.buf.len() as f64 * self.ratio) as usize + 1 });
        let (buf, offset, total_in) = (&self.buf, self.offset as isize, self.total_in as isize);
        loop {
            let (base, phase) = self.place(self.produced);
            let ready = if last { self.produced < total_out } else { base + HALF_TAPS < total_in };
            if !ready {
                break;
            }
            let first = base - HALF_TAPS + 1;
            out.push(if !self.table.is_empty() && first >= offset && base + HALF_TAPS < total_in {
                let taps = &buf[(first - offset) as usize..][..TAPS];
                let weights = &self.table[phase * TAPS..][..TAPS];
                // Four sums side by side: the processor adds them in parallel.
                let mut acc = [0.0f64; 4];
                for (t, w) in taps.chunks_exact(4).zip(weights.chunks_exact(4)) {
                    for i in 0..4 {
                        acc[i] += t[i] as f64 * w[i];
                    }
                }
                ((acc[0] + acc[1]) + (acc[2] + acc[3])) as f32
            } else {
                // The ends of the stream, where some taps have no sample.
                let center = base as f64 + phase as f64 / self.up.max(1) as f64;
                sinc_tap(center, self.cutoff, |k| (k >= offset).then(|| buf.get((k - offset) as usize).copied()).flatten())
            });
            self.produced += 1;
        }
        // Drop input no future output can reach.
        let keep_from = (self.place(self.produced).0 - HALF_TAPS + 1).max(self.offset as isize) as usize;
        if keep_from > self.offset {
            self.buf.drain(..(keep_from - self.offset).min(self.buf.len()));
            self.offset = keep_from;
        }
        out
    }
}

/// Interleaved frames → mono by averaging channels (borrowing the input).
pub fn mix_to_mono(samples: &[f32], channels: u16) -> std::borrow::Cow<'_, [f32]> {
    if channels <= 1 {
        return std::borrow::Cow::Borrowed(samples);
    }
    let ch = channels as usize;
    std::borrow::Cow::Owned(samples.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5)
            .collect()
    }

    #[test]
    fn wav_roundtrip() {
        let s = sine(16_000, 440.0, 0.1);
        let bytes = encode_wav_mono16(&s, 16_000);
        let pcm = decode_wav(&bytes).unwrap();
        assert_eq!(pcm.sample_rate, 16_000);
        assert_eq!(pcm.channels, 1);
        assert_eq!(pcm.samples.len(), s.len());
        let max_err = pcm
            .samples
            .iter()
            .zip(&s)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_err < 1e-3, "max_err={max_err}");
    }

    #[test]
    fn resample_preserves_tone() {
        // 48k -> 16k on a 440 Hz tone should stay a 440 Hz tone with ~same amplitude.
        let s = sine(48_000, 440.0, 0.5);
        let r = resample(&s, 48_000, 16_000);
        assert!((r.len() as i64 - 8_000).abs() <= 1);
        // Compare against a directly generated 16k tone, skipping the edges.
        let ref16 = sine(16_000, 440.0, 0.5);
        let err: f32 = r[100..7_900]
            .iter()
            .zip(&ref16[100..7_900])
            .map(|(a, b)| (a - b).abs())
            .sum::<f32>()
            / 7_800.0;
        assert!(err < 0.01, "mean abs err {err}");
    }

    #[test]
    fn resample_upsamples() {
        let s = sine(8_000, 300.0, 0.25);
        let r = resample(&s, 8_000, 16_000);
        assert_eq!(r.len(), 4_000);
    }

    #[test]
    fn streaming_resampler_matches_whole_buffer() {
        for (from, to) in [(48_000, 16_000), (44_100, 16_000), (8_000, 16_000), (22_050, 24_000)] {
            let s = sine(from, 440.0, 0.37);
            let whole = resample(&s, from, to);
            for piece in [1usize, 7, 160, 4_096, s.len()] {
                let mut r = Resampler::new(from, to);
                let mut out = Vec::new();
                for c in s.chunks(piece) {
                    out.extend(r.process(c));
                }
                out.extend(r.flush());
                assert_eq!(out.len(), whole.len(), "{from}->{to} piece {piece}");
                let max = out.iter().zip(&whole).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
                assert!(max < 1e-6, "{from}->{to} piece {piece}: max diff {max}");
            }
        }
    }

    /// What the resampler gave before it kept a table of weights: every
    /// sample worked out weight by weight, three sines and cosines each.
    fn resample_by_the_book(input: &[f32], from: u32, to: u32) -> Vec<f32> {
        let ratio = to as f64 / from as f64;
        let cutoff = sinc_cutoff(from, to);
        (0..(input.len() as f64 * ratio).round() as usize)
            .map(|n| sinc_tap(n as f64 / ratio, cutoff, |k| (k >= 0).then(|| input.get(k as usize).copied()).flatten()))
            .collect()
    }

    #[test]
    fn the_table_gives_the_samples_of_the_sum_worked_out_weight_by_weight() {
        for from in [8_000, 11_025, 12_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000, 192_000, 44_099] {
            // A tone plus a rough ramp: nothing a filter could pass by luck.
            let s: Vec<f32> = sine(from, 1_234.5, 0.3).iter().enumerate().map(|(i, v)| v + ((i * 7_919) % 199) as f32 / 398.0 - 0.25).collect();
            let book = resample_by_the_book(&s, from, 16_000);
            let got = resample(&s, from, 16_000);
            assert_eq!(got.len(), book.len(), "{from} Hz");
            let max = got.iter().zip(&book).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(max <= 2.0 * f32::EPSILON, "{from} Hz: the table is {max} away from the sum");
        }
        // A rate with too many places for a table is still worked out by the book.
        assert!(Resampler::new(44_099, 16_000).table.is_empty());
        assert_eq!(Resampler::new(44_100, 16_000).table.len(), 160 * TAPS);
    }

    #[test]
    fn stereo_mixdown() {
        let pcm = PcmAudio {
            sample_rate: 16_000,
            channels: 2,
            samples: vec![1.0, 0.0, 0.5, 0.5, -1.0, 1.0],
        };
        assert_eq!(pcm.to_mono(), vec![0.5, 0.5, 0.0]);
    }

    /// A chunk can claim 4 GB. Where an address has 32 bits (older Android
    /// phones) the place after it wrapped round to the start of the file, and
    /// the reader went through the same chunks for ever.
    #[test]
    fn the_chunk_after_one_that_claims_too_much_is_past_the_end() {
        assert_eq!(after_chunk(20, 8), 28);
        assert_eq!(after_chunk(20, 7), 28); // chunks are word-aligned
        for size in [usize::MAX, usize::MAX - 1, usize::MAX - 20] {
            assert_eq!(after_chunk(20, size), usize::MAX, "a chunk of {size} bytes at 20");
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(decode_wav(b"hello"), Err(AudioError::NotWav)));
    }
}
