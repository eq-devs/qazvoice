//! Voice activity detection + utterance segmentation.
//!
//! [`Segmenter`] decides speech per 20 ms frame and emits utterances bounded
//! by silence, with a hard length cap so memory and latency stay bounded. The
//! per-frame decision comes from a [`SpeechDetector`]: [`silero::SileroVad`]
//! (a neural detector) when its model is installed, else [`EnergyVad`], an
//! adaptive energy detector with no dependencies.

use crate::audio::TARGET_SAMPLE_RATE;

/// 20 ms frames at 16 kHz.
pub const FRAME_LEN: usize = (TARGET_SAMPLE_RATE / 50) as usize; // 320

/// Per-frame speech decision provider.
pub trait SpeechDetector: Send {
    /// Return true if this 20 ms frame contains speech.
    fn is_speech(&mut self, frame: &[f32]) -> bool;
    fn reset(&mut self);
}

/// Adaptive energy VAD.
///
/// Noise floor is tracked with an asymmetric exponential average (fast to drop,
/// slow to rise) so a sudden loud utterance does not get absorbed into "noise".
/// A frame is speech if its RMS exceeds `floor * snr_ratio` AND its zero-crossing
/// rate is in a plausible voiced/unvoiced band (rejects pure hiss / clicks).
pub struct EnergyVad {
    noise_floor: f32,
    snr_ratio: f32,
    min_rms: f32,
}

impl EnergyVad {
    /// `snr_ratio`: how far above the noise floor counts as speech (linear, ~3 = +9.5 dB).
    /// `min_rms`: absolute floor so digital silence never flips to speech.
    pub fn new(snr_ratio: f32, min_rms: f32) -> Self {
        Self { noise_floor: min_rms, snr_ratio, min_rms }
    }

    fn rms(frame: &[f32]) -> f32 {
        if frame.is_empty() {
            return 0.0;
        }
        (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt()
    }

    fn zero_crossing_rate(frame: &[f32]) -> f32 {
        if frame.len() < 2 {
            return 0.0;
        }
        let crossings = frame
            .windows(2)
            .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
            .count();
        crossings as f32 / (frame.len() - 1) as f32
    }
}

impl SpeechDetector for EnergyVad {
    fn is_speech(&mut self, frame: &[f32]) -> bool {
        let rms = Self::rms(frame);
        let zcr = Self::zero_crossing_rate(frame);

        // The floor starts at `min_rms` and adapts only on non-speech frames. (Seeding
        // it from the first frame would treat a recording that starts mid-speech as
        // "noise" and drop the whole utterance.)
        let threshold = (self.noise_floor * self.snr_ratio).max(self.min_rms);
        // Speech ZCR at 16 kHz is roughly 0.02..0.35; broadband noise sits higher.
        let speech = rms > threshold && (0.01..=0.45).contains(&zcr);

        // Update the floor only from non-speech frames (fast decay, slow attack).
        if !speech {
            let alpha = if rms < self.noise_floor { 0.3 } else { 0.02 };
            self.noise_floor = (1.0 - alpha) * self.noise_floor + alpha * rms;
            self.noise_floor = self.noise_floor.max(self.min_rms);
        }
        speech
    }

    fn reset(&mut self) {
        self.noise_floor = self.min_rms;
    }
}

/// Shortest and longest pause that can be set to end an utterance, and
/// shortest and longest cap on an utterance's length, in milliseconds. Values
/// outside are brought inside ([`SegmenterConfig::within_limits`]): a pause
/// under one frame would end every utterance at once, and the acoustic model's
/// memory grows with the square of the utterance's length.
pub const MIN_SILENCE_LIMITS: (u32, u32) = (100, 10_000);
pub const MAX_SEGMENT_LIMITS: (u32, u32) = (1_000, 60_000);

/// Segmentation tuning. All durations in milliseconds.
#[derive(Debug, Clone)]
pub struct SegmenterConfig {
    /// Silence needed to close an utterance; within [`MIN_SILENCE_LIMITS`].
    pub min_silence_ms: u32,
    /// Speech shorter than this is dropped as noise.
    pub min_speech_ms: u32,
    /// Hard cap; longer utterances are split at the quietest recent frame.
    /// Within [`MAX_SEGMENT_LIMITS`].
    pub max_segment_ms: u32,
    /// Audio kept before the first speech frame.
    pub pre_roll_ms: u32,
    /// Audio kept after the last speech frame.
    pub post_roll_ms: u32,
    /// Energy VAD: speech when frame RMS > noise_floor × this (linear; 3 ≈ +9.5 dB).
    pub vad_snr: f32,
    /// Energy VAD: absolute RMS floor (0.0003 ≈ −70 dBFS). Keep low — read-speech
    /// corpora like FLEURS have utterances peaking around −45 dBFS.
    pub vad_min_rms: f32,
}

impl Default for SegmenterConfig {
    fn default() -> Self {
        Self {
            min_silence_ms: 600,
            min_speech_ms: 250,
            max_segment_ms: 25_000,
            pre_roll_ms: 200,
            post_roll_ms: 200,
            vad_snr: 3.0,
            vad_min_rms: 0.0003,
        }
    }
}

impl SegmenterConfig {
    /// This configuration with its pause and its cap inside their limits.
    pub fn within_limits(mut self) -> Self {
        self.min_silence_ms = self.min_silence_ms.clamp(MIN_SILENCE_LIMITS.0, MIN_SILENCE_LIMITS.1);
        self.max_segment_ms = self.max_segment_ms.clamp(MAX_SEGMENT_LIMITS.0, MAX_SEGMENT_LIMITS.1);
        self
    }
}

/// A speech segment in engine-rate samples, with absolute offset in the stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Offset of `samples[0]` from stream start, in samples at 16 kHz.
    pub start_sample: u64,
    pub samples: Vec<f32>,
}

/// One 20 ms frame of the open utterance.
#[derive(Clone, Copy)]
struct Frame {
    /// Sum of squares: a forced cut goes where this is lowest.
    energy: f32,
    speech: bool,
}

/// Streaming utterance segmenter. Push 16 kHz mono samples in any chunk size;
/// collect complete utterances with [`Segmenter::take_ready`]; call
/// [`Segmenter::flush`] at end of stream.
pub struct Segmenter {
    cfg: SegmenterConfig,
    detector: Box<dyn SpeechDetector>,
    /// Samples of a frame not complete yet.
    frame_buf: Vec<f32>,
    pre_roll: std::collections::VecDeque<f32>,
    /// The open utterance: its audio, and one entry per frame of it.
    current: Vec<f32>,
    frames: Vec<Frame>,
    current_start: u64,
    in_speech: bool,
    /// Frames without speech at the end of `current`.
    silence_frames: u32,
    stream_pos: u64,
    ready: Vec<Segment>,
}

impl Segmenter {
    pub fn new(cfg: SegmenterConfig) -> Self {
        let vad = EnergyVad::new(cfg.vad_snr, cfg.vad_min_rms);
        Self::with_detector(cfg, Box::new(vad))
    }

    pub fn with_detector(cfg: SegmenterConfig, detector: Box<dyn SpeechDetector>) -> Self {
        Self {
            cfg: cfg.within_limits(),
            detector,
            frame_buf: Vec::with_capacity(FRAME_LEN),
            pre_roll: std::collections::VecDeque::new(),
            current: Vec::new(),
            frames: Vec::new(),
            current_start: 0,
            in_speech: false,
            silence_frames: 0,
            stream_pos: 0,
            ready: Vec::new(),
        }
    }

    fn ms_to_frames(ms: u32) -> u32 {
        ms / 20
    }

    fn pre_roll_samples(&self) -> usize {
        (self.cfg.pre_roll_ms as usize * TARGET_SAMPLE_RATE as usize) / 1000
    }

    /// Push samples (16 kHz mono f32).
    pub fn push(&mut self, mut samples: &[f32]) {
        // Complete the frame the last call left open, then take whole frames
        // straight from the input.
        if !self.frame_buf.is_empty() {
            let (head, rest) = samples.split_at((FRAME_LEN - self.frame_buf.len()).min(samples.len()));
            self.frame_buf.extend_from_slice(head);
            samples = rest;
            if self.frame_buf.len() < FRAME_LEN {
                return;
            }
            let mut frame = std::mem::take(&mut self.frame_buf);
            self.process_frame(&frame);
            frame.clear();
            self.frame_buf = frame;
        }
        let mut whole = samples.chunks_exact(FRAME_LEN);
        for frame in &mut whole {
            self.process_frame(frame);
        }
        self.frame_buf.extend_from_slice(whole.remainder());
    }

    fn process_frame(&mut self, frame: &[f32]) {
        let speech = self.detector.is_speech(frame);
        let frame_start = self.stream_pos;
        self.stream_pos += FRAME_LEN as u64;
        let energy = frame.iter().map(|x| x * x).sum::<f32>();

        if self.in_speech {
            self.frames.push(Frame { energy, speech });
            self.current.extend_from_slice(frame);
            self.silence_frames = if speech { 0 } else { self.silence_frames + 1 };
            if self.silence_frames >= Self::ms_to_frames(self.cfg.min_silence_ms) {
                self.close_segment();
            } else if self.frames.len() as u32 >= Self::ms_to_frames(self.cfg.max_segment_ms) {
                self.cut_segment();
            }
        } else if speech {
            self.in_speech = true;
            self.silence_frames = 0;
            // Seed with the pre-roll, whose frames count as quiet.
            self.current_start = frame_start - self.pre_roll.len() as u64;
            self.current.clear();
            self.current.extend(self.pre_roll.drain(..));
            self.frames.clear();
            self.frames.resize(self.current.len() / FRAME_LEN, Frame { energy: 0.0, speech: false });
            self.current.extend_from_slice(frame);
            self.frames.push(Frame { energy, speech });
        } else {
            let cap = self.pre_roll_samples();
            self.pre_roll.extend(frame);
            let extra = self.pre_roll.len().saturating_sub(cap);
            self.pre_roll.drain(..extra);
        }
    }

    fn enough_speech(&self, frames: &[Frame]) -> bool {
        frames.iter().filter(|f| f.speech).count() as u32 >= Self::ms_to_frames(self.cfg.min_speech_ms)
    }

    /// The utterance reached its length cap: emit it up to the quietest frame
    /// of its last 40 %, and go on with the rest as the start of the next one.
    /// The rest keeps its own count of speech and of closing silence: it is
    /// an utterance like any other, even if the speaker stops right after
    /// the cut.
    fn cut_segment(&mut self) {
        let n = self.frames.len();
        let search_from = ((n as f32 * 0.6) as usize).clamp(1, n - 1);
        let cut_frame = (search_from..n).min_by(|&a, &b| self.frames[a].energy.total_cmp(&self.frames[b].energy)).unwrap_or(search_from);
        let cut = (cut_frame * FRAME_LEN).min(self.current.len());
        let rest = self.current.split_off(cut);
        let rest_frames = self.frames.split_off(cut_frame);
        if self.enough_speech(&self.frames) {
            self.ready.push(Segment { start_sample: self.current_start, samples: std::mem::take(&mut self.current) });
        }
        self.current_start += cut as u64;
        self.current = rest;
        self.frames = rest_frames;
        self.silence_frames = self.silence_frames.min(self.frames.len() as u32);
    }

    /// A pause (or the end of the stream) ends the utterance: emit it without
    /// its trailing silence beyond the post-roll.
    fn close_segment(&mut self) {
        let silence_tail = self.silence_frames as usize * FRAME_LEN;
        let post_roll = (self.cfg.post_roll_ms as usize * TARGET_SAMPLE_RATE as usize) / 1000;
        let keep = self.current.len().saturating_sub(silence_tail.saturating_sub(post_roll));
        self.current.truncate(keep);
        let samples = std::mem::take(&mut self.current);
        if self.enough_speech(&self.frames) && !samples.is_empty() {
            self.ready.push(Segment { start_sample: self.current_start, samples });
        }
        self.frames.clear();
        self.in_speech = false;
        self.silence_frames = 0;
    }

    /// Drain completed utterances.
    pub fn take_ready(&mut self) -> Vec<Segment> {
        std::mem::take(&mut self.ready)
    }

    /// End of stream: close any open utterance.
    pub fn flush(&mut self) -> Vec<Segment> {
        if !self.frame_buf.is_empty() {
            let mut frame = std::mem::take(&mut self.frame_buf);
            frame.resize(FRAME_LEN, 0.0);
            self.process_frame(&frame);
        }
        if self.in_speech {
            self.close_segment();
        }
        self.take_ready()
    }

    pub fn reset(&mut self) {
        self.detector.reset();
        self.frame_buf.clear();
        self.pre_roll.clear();
        self.current.clear();
        self.frames.clear();
        self.in_speech = false;
        self.silence_frames = 0;
        self.stream_pos = 0;
        self.ready.clear();
    }

    /// The utterance still open (speech started, not yet closed by silence):
    /// absolute start sample and audio so far. For interim (partial) results.
    pub fn open_utterance(&self) -> Option<(u64, &[f32])> {
        self.in_speech.then_some((self.current_start, self.current.as_slice()))
    }
}

/// Silero VAD v5 (`silero_vad.onnx`, MIT, github.com/snakers4/silero-vad) as a
/// [`SpeechDetector`]. Far more robust to noise and music than [`EnergyVad`].
///
/// The model scores 512-sample (32 ms) windows with 64 samples of context and
/// carries a recurrent state; our 20 ms frames are buffered into those windows and
/// each frame gets the latest window's decision, with hysteresis (on at a
/// speech probability of [`silero::THRESHOLD`], off 0.15 below it), as
/// Silero's own iterator does.
#[cfg(feature = "ort-backend")]
pub mod silero {
    use super::SpeechDetector;
    use ort::session::Session;
    use ort::value::Tensor;
    use std::path::Path;

    const WINDOW: usize = 512;
    const CONTEXT: usize = 64;
    const STATE_LEN: usize = 2 * 128;
    /// Speech probability at which speech begins.
    pub const THRESHOLD: f32 = 0.5;

    pub struct SileroVad {
        session: Session,
        state: Vec<f32>,
        context: Vec<f32>,
        buf: Vec<f32>,
        speaking: bool,
    }

    impl SileroVad {
        pub fn load(path: &Path) -> Result<Self, crate::BackendError> {
            let (session, _) = crate::runtime::cpu_session(path, 1, crate::runtime::Tuning::Speed)?;
            Ok(Self { session, state: vec![0.0; STATE_LEN], context: vec![0.0; CONTEXT], buf: Vec::with_capacity(WINDOW * 2), speaking: false })
        }

        /// Speech probability of one 512-sample window.
        fn score(&mut self, window: &[f32]) -> Result<f32, ort::Error> {
            let mut x = Vec::with_capacity(CONTEXT + WINDOW);
            x.extend_from_slice(&self.context);
            x.extend_from_slice(window);
            self.context.copy_from_slice(&window[WINDOW - CONTEXT..]);
            let input = Tensor::from_array(([1usize, CONTEXT + WINDOW], x))?;
            let state = Tensor::from_array(([2usize, 1, 128], self.state.clone()))?;
            let sr = Tensor::from_array(((), vec![16_000i64]))?;
            let out = self.session.run(ort::inputs!["input" => input, "state" => state, "sr" => sr])?;
            let (_, p) = out[0].try_extract_tensor::<f32>()?;
            let (_, s) = out[1].try_extract_tensor::<f32>()?;
            self.state.copy_from_slice(&s[..STATE_LEN]);
            Ok(p[0])
        }
    }

    impl SpeechDetector for SileroVad {
        fn is_speech(&mut self, frame: &[f32]) -> bool {
            self.buf.extend_from_slice(frame);
            while self.buf.len() >= WINDOW {
                let w: Vec<f32> = self.buf.drain(..WINDOW).collect();
                // An inference error keeps the previous decision rather than dropping audio.
                if let Ok(p) = self.score(&w) {
                    if p >= THRESHOLD {
                        self.speaking = true;
                    } else if p < THRESHOLD - 0.15 {
                        self.speaking = false;
                    }
                }
            }
            self.speaking
        }

        fn reset(&mut self) {
            self.state.iter_mut().for_each(|v| *v = 0.0);
            self.context.iter_mut().for_each(|v| *v = 0.0);
            self.buf.clear();
            self.speaking = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f32, amp: f32) -> Vec<f32> {
        let n = (16_000.0 * secs) as usize;
        (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 200.0 * i as f32 / 16_000.0).sin() * amp)
            .collect()
    }
    fn silence(secs: f32) -> Vec<f32> {
        vec![0.0; (16_000.0 * secs) as usize]
    }
    fn start_secs(s: &Segment) -> f32 {
        s.start_sample as f32 / 16_000.0
    }
    fn end_secs(s: &Segment) -> f32 {
        (s.start_sample + s.samples.len() as u64) as f32 / 16_000.0
    }

    #[test]
    fn splits_on_silence() {
        let mut seg = Segmenter::new(SegmenterConfig::default());
        let mut audio = silence(0.5);
        audio.extend(tone(1.0, 0.3));
        audio.extend(silence(1.0));
        audio.extend(tone(1.5, 0.3));
        audio.extend(silence(0.5));
        seg.push(&audio);
        let mut segs = seg.take_ready();
        segs.extend(seg.flush());
        assert_eq!(segs.len(), 2, "got {:?}", segs.iter().map(|s| (start_secs(s), end_secs(s))).collect::<Vec<_>>());
        assert!((start_secs(&segs[0]) - 0.3).abs() < 0.1);
        assert!((end_secs(&segs[0]) - 1.7).abs() < 0.15);
        assert!((start_secs(&segs[1]) - 2.3).abs() < 0.1);
    }

    #[test]
    fn keeps_speech_that_starts_at_sample_zero() {
        // No leading silence: the very first frame is speech.
        let mut seg = Segmenter::new(SegmenterConfig::default());
        let mut audio = tone(1.5, 0.3);
        audio.extend(silence(1.0));
        seg.push(&audio);
        let segs = seg.flush();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].start_sample, 0);
        assert!(end_secs(&segs[0]) > 1.4);
    }

    #[test]
    fn quiet_speech_is_detected() {
        // −32 dBFS speech-level tone over −60 dBFS background.
        let mut seg = Segmenter::new(SegmenterConfig::default());
        let mut audio: Vec<f32> = silence(0.5).iter().enumerate().map(|(i, _)| ((i * 7919) % 97) as f32 / 97.0 * 0.002 - 0.001).collect();
        audio.extend(tone(1.0, 0.035));
        audio.extend(silence(1.0));
        seg.push(&audio);
        assert_eq!(seg.flush().len(), 1);
    }

    #[test]
    fn drops_short_blips() {
        let mut seg = Segmenter::new(SegmenterConfig::default());
        let mut audio = silence(0.5);
        audio.extend(tone(0.1, 0.3)); // 100 ms < min_speech 250 ms
        audio.extend(silence(1.0));
        seg.push(&audio);
        let segs = seg.flush();
        assert!(segs.is_empty());
    }

    #[test]
    fn hard_caps_long_speech() {
        let cfg = SegmenterConfig {
            max_segment_ms: 2_000,
            ..Default::default()
        };
        let mut seg = Segmenter::new(cfg);
        let mut audio = silence(0.2);
        audio.extend(tone(7.0, 0.3));
        audio.extend(silence(1.0));
        seg.push(&audio);
        let segs = seg.flush();
        assert!(segs.len() >= 3, "len={}", segs.len());
        for s in &segs {
            assert!(s.samples.len() <= 2_000 * 16 + FRAME_LEN);
        }
        // Contiguous coverage: each segment starts where the previous ended.
        for w in segs.windows(2) {
            assert_eq!(w[0].start_sample + w[0].samples.len() as u64, w[1].start_sample);
        }
    }

    #[test]
    fn streaming_chunking_matches_batch() {
        let mut audio = silence(0.3);
        audio.extend(tone(0.8, 0.3));
        audio.extend(silence(0.8));
        audio.extend(tone(0.6, 0.3));
        audio.extend(silence(0.8));

        let mut a = Segmenter::new(SegmenterConfig::default());
        a.push(&audio);
        let batch = a.flush();

        let mut b = Segmenter::new(SegmenterConfig::default());
        for chunk in audio.chunks(173) {
            b.push(chunk);
        }
        let mut streamed = b.take_ready();
        streamed.extend(b.flush());
        assert_eq!(batch, streamed);
    }

    /// Speech that ends just after a forced cut is kept: the audio after the
    /// cut point is up to 40 % of the cap long and belongs to the utterance.
    #[test]
    fn speech_that_stops_right_after_a_forced_cut_is_kept() {
        for extra_ms in [0u32, 20, 100, 240, 400] {
            let mut seg = Segmenter::new(SegmenterConfig { max_segment_ms: 2_000, ..Default::default() });
            // Quieter in the middle, so the cut lands well before the end.
            let mut audio = silence(0.2);
            audio.extend(tone(1.3, 0.3));
            audio.extend(tone(0.06, 0.02));
            audio.extend(tone(0.44 + extra_ms as f32 / 1000.0, 0.3));
            let spoken = audio.len();
            audio.extend(silence(1.0));
            seg.push(&audio);
            let segs = seg.flush();
            assert_eq!(segs.len(), 2, "{extra_ms} ms after the cap: {:?}", segs.iter().map(|s| (start_secs(s), end_secs(s))).collect::<Vec<_>>());
            assert_eq!(segs[0].start_sample + segs[0].samples.len() as u64, segs[1].start_sample);
            // Everything spoken is in one of the two.
            assert!(segs[1].start_sample as usize + segs[1].samples.len() >= spoken, "{extra_ms} ms after the cap");
            assert!(segs[1].samples.len() > 16_000 * 3 / 10, "{} samples after the cut", segs[1].samples.len());
        }
    }

    /// Silence that began before a forced cut still counts after it: the
    /// utterance ends when the pause is long enough, not that much later.
    #[test]
    fn a_pause_that_spans_a_forced_cut_ends_the_utterance_on_time() {
        let mut seg = Segmenter::new(SegmenterConfig { max_segment_ms: 2_000, ..Default::default() });
        let mut audio = silence(0.2);
        audio.extend(tone(1.4, 0.3));
        // The cap (2 s of utterance, pre-roll included) falls 0.4 s into this pause.
        audio.extend(silence(0.7));
        seg.push(&audio);
        let segs = seg.take_ready();
        assert!(!segs.is_empty() && seg.open_utterance().is_none(), "still open 0.7 s into the pause");
        assert!(end_secs(segs.last().unwrap()) < 1.9, "{:?}", segs.iter().map(|s| (start_secs(s), end_secs(s))).collect::<Vec<_>>());
    }

    #[test]
    fn pause_and_cap_are_kept_within_their_limits() {
        let cfg = |min_silence_ms, max_segment_ms| SegmenterConfig { min_silence_ms, max_segment_ms, ..Default::default() }.within_limits();
        assert_eq!((cfg(0, 0).min_silence_ms, cfg(0, 0).max_segment_ms), (100, 1_000));
        assert_eq!((cfg(u32::MAX, u32::MAX).min_silence_ms, cfg(u32::MAX, u32::MAX).max_segment_ms), (10_000, 60_000));
        assert_eq!((cfg(600, 25_000).min_silence_ms, cfg(600, 25_000).max_segment_ms), (600, 25_000));
        // A pause shorter than a frame used to end every utterance at once,
        // so that nothing was ever long enough to be speech.
        let mut seg = Segmenter::new(SegmenterConfig { min_silence_ms: 1, max_segment_ms: 1, ..Default::default() });
        let mut audio = tone(3.0, 0.3);
        audio.extend(silence(1.0));
        seg.push(&audio);
        let segs = seg.flush();
        // All 3 s of it, and the 100 ms pause that ended it.
        assert_eq!(segs.iter().map(|s| s.samples.len()).sum::<usize>(), 16_000 * 3 + 1_600, "{} segments", segs.len());
        assert!(segs.iter().all(|s| !s.samples.is_empty() && s.samples.len() <= 16_000 + FRAME_LEN));
    }

    /// With the real models (`QAZVOICE_MODELS`): Silero hears the voice's
    /// speech and not silence.
    #[cfg(feature = "ort-backend")]
    #[test]
    fn silero_finds_speech_not_silence() {
        let Some(dir) = std::env::var_os("QAZVOICE_MODELS").map(std::path::PathBuf::from) else { return eprintln!("QAZVOICE_MODELS not set; skipped") };
        let vad = silero::SileroVad::load(&dir.join("stt-kk/silero_vad.onnx")).unwrap();
        let mut seg = Segmenter::with_detector(SegmenterConfig::default(), Box::new(vad));
        seg.push(&silence(2.0));
        assert!(seg.flush().is_empty(), "silence must not be speech");

        let mut voice = crate::tts::Voice::load(&dir.join("tts-kk"), 2).unwrap();
        let speech = voice.synthesize_phonemes(&crate::tts::text::phonemize("бүгін ауа райы жақсы, біз саябаққа барамыз."), &Default::default()).unwrap();
        let mut to16k = crate::audio::Resampler::new(voice.sample_rate(), 16_000);
        let mut speech16k = to16k.process(&speech);
        speech16k.extend(to16k.flush());
        seg.reset();
        seg.push(&silence(0.5));
        seg.push(&speech16k);
        seg.push(&silence(1.0));
        let segs = seg.flush();
        let covered: f32 = segs.iter().map(|s| s.samples.len() as f32 / 16_000.0).sum();
        let spoken = speech16k.len() as f32 / 16_000.0;
        assert!(covered > 0.8 * spoken && covered < spoken + 0.8, "speech covered {covered} s of {spoken} s");
    }
}
