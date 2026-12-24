//! The engine: the one object every platform binds to.
//!
//! ```text
//! Engine::new(config)        load the ONNX encoder + tokens, build VAD + post-processor
//! engine.feed(pcm, rate, ch) push audio in any rate/channel layout; returns
//!                            utterances that became final
//! engine.finish()            flush the tail; returns the last utterances
//! ```
//!
//! Internally: resample → segment on silence → log-mel → FastConformer CTC →
//! Kazakh clean-up → (hotwords) → (numbers) → capitalization → (Latin).

use std::path::PathBuf;

use crate::audio::{self, MAX_CHANNELS, MAX_RATE, MIN_RATE, TARGET_SAMPLE_RATE};
use crate::backend::{Backend, BackendError, DecodeOptions};
use crate::kazakh::{self, HotwordCorrector};
use crate::vad::{Segment, Segmenter, SegmenterConfig};

/// Which script to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    Cyrillic,
    Latin,
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Directory containing `encoder.onnx` + `tokens.txt`, or the path to the .onnx itself.
    pub model_path: PathBuf,
    pub decode: DecodeOptions,
    /// How the stream is cut into utterances. The detector is Silero when
    /// `silero_vad.onnx` sits next to the acoustic model, else signal energy.
    pub segmenter: SegmenterConfig,
    /// Punctuation + true-casing model directory (`model.onnx`, `sp.model`,
    /// `config.yaml`); `None` = off. Replaces `capitalize` when set.
    pub punct_model: Option<PathBuf>,
    pub script: Script,
    pub numbers_to_digits: bool,
    /// The model emits lowercase; capitalize the first letter of each utterance.
    pub capitalize: bool,
    /// Names / terms to snap near-misses onto (also restores their casing).
    pub hotwords: Vec<String>,
    /// 0.0..1.0, edit budget as a fraction of hotword length.
    pub hotword_max_ratio: f32,
}

impl EngineConfig {
    pub fn new(model_path: impl Into<PathBuf>) -> Self {
        Self {
            model_path: model_path.into(),
            decode: DecodeOptions::default(),
            segmenter: SegmenterConfig::default(),
            punct_model: None,
            script: Script::Cyrillic,
            numbers_to_digits: false,
            capitalize: true,
            hotwords: Vec::new(),
            hotword_max_ratio: 0.25,
        }
    }
}

/// A final transcript piece with absolute stream timestamps.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug)]
pub enum EngineError {
    Backend(BackendError),
    /// Audio the engine does not take (see [`Engine::feed`]).
    Audio(String),
    Config(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Backend(e) => write!(f, "{e}"),
            EngineError::Audio(s) => write!(f, "unsupported audio: {s}"),
            EngineError::Config(s) => write!(f, "config error: {s}"),
        }
    }
}
impl std::error::Error for EngineError {}
impl From<BackendError> for EngineError {
    fn from(e: BackendError) -> Self {
        EngineError::Backend(e)
    }
}

pub struct Engine {
    backend: Box<dyn Backend>,
    decode: DecodeOptions,
    segmenter: Segmenter,
    hotwords: HotwordCorrector,
    script: Script,
    numbers_to_digits: bool,
    capitalize: bool,
    vad_name: &'static str,
    /// Keeps filter history between `feed` calls when the input is not 16 kHz.
    resampler: Option<audio::Resampler>,
    #[cfg(feature = "ort-backend")]
    punct: Option<crate::punct::Punctuator>,
}

impl Engine {
    /// Load the model and build the pipeline. Requires the `onnx` feature.
    #[cfg(feature = "ort-backend")]
    pub fn new(cfg: EngineConfig) -> Result<Self, EngineError> {
        if !cfg.model_path.exists() {
            return Err(EngineError::Config(format!("model not found: {}", cfg.model_path.display())));
        }
        use crate::backend::fastconformer::{FastConformerCtc, FastConformerTdt, GigaAmCtc};
        // A model directory with decoder_joint.onnx is the transducer (TDT) export;
        // model.json naming GigaAM selects the GigaAM char-CTC backend (own features).
        let backend: Box<dyn Backend> = if GigaAmCtc::is_gigaam_model(&cfg.model_path) {
            Box::new(GigaAmCtc::load(&cfg.model_path, cfg.decode.threads)?)
        } else if FastConformerTdt::is_tdt_model(&cfg.model_path) {
            Box::new(FastConformerTdt::load(&cfg.model_path, cfg.decode.threads)?)
        } else {
            Box::new(FastConformerCtc::load(&cfg.model_path, cfg.decode.threads)?)
        };
        let dir = if cfg.model_path.is_dir() { cfg.model_path.clone() } else { cfg.model_path.parent().map(PathBuf::from).unwrap_or_default() };
        let silero = dir.join("silero_vad.onnx");
        let mut engine = Self::with_backend(backend, cfg.clone());
        if silero.exists() {
            let vad = crate::vad::silero::SileroVad::load(&silero)?;
            engine.segmenter = Segmenter::with_detector(cfg.segmenter, Box::new(vad));
            engine.vad_name = "silero";
        }
        if let Some(dir) = &cfg.punct_model {
            engine.punct = Some(crate::punct::Punctuator::load(dir, cfg.decode.threads.min(4))?);
        }
        Ok(engine)
    }

    /// Build the pipeline around any backend (mock, custom, etc.).
    pub fn with_backend(backend: Box<dyn Backend>, cfg: EngineConfig) -> Self {
        Self {
            backend,
            decode: cfg.decode,
            segmenter: Segmenter::new(cfg.segmenter),
            hotwords: HotwordCorrector::new(cfg.hotwords.iter(), cfg.hotword_max_ratio, 4),
            script: cfg.script,
            numbers_to_digits: cfg.numbers_to_digits,
            capitalize: cfg.capitalize,
            vad_name: "energy",
            resampler: None,
            #[cfg(feature = "ort-backend")]
            punct: None,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    /// Whether the acoustic model's weights are mapped from its file instead
    /// of copied into memory.
    pub fn weights_mapped(&self) -> bool {
        self.backend.weights_mapped()
    }

    /// `"silero"` or `"energy"`.
    pub fn vad_name(&self) -> &'static str {
        self.vad_name
    }

    /// Feed interleaved f32 PCM; returns the utterances that became final
    /// during this call.
    ///
    /// `sample_rate` must be within [`MIN_RATE`]..=[`MAX_RATE`] and `channels`
    /// within 1..=[`MAX_CHANNELS`], else the call fails with
    /// [`EngineError::Audio`] and the stream is as it was: the values usually
    /// come from a file header, which can hold anything. Samples of an
    /// incomplete last frame are dropped. Samples that are not finite count
    /// as silence and magnitudes over [`audio::MAX_SAMPLE`] are clipped, so
    /// nothing in the audio can spoil the stream for what follows.
    pub fn feed(&mut self, samples: &[f32], sample_rate: u32, channels: u16) -> Result<Vec<Transcript>, EngineError> {
        if !(MIN_RATE..=MAX_RATE).contains(&sample_rate) {
            return Err(EngineError::Audio(format!("sample rate {sample_rate} Hz (supported: {MIN_RATE} to {MAX_RATE})")));
        }
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(EngineError::Audio(format!("{channels} channels (supported: 1 to {MAX_CHANNELS})")));
        }
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let mono = audio::mix_to_mono(samples, channels);
        if sample_rate == TARGET_SAMPLE_RATE {
            self.resampler = None;
            self.segmenter.push(&mono);
        } else {
            // One resampler for the whole stream: resampling each call on its own
            // would distort every chunk boundary of a live stream.
            if self.resampler.as_ref().map(|r| r.rates().0) != Some(sample_rate) {
                self.resampler = Some(audio::Resampler::new(sample_rate, TARGET_SAMPLE_RATE));
            }
            let mono16k = self.resampler.as_mut().expect("set above").process(&mono);
            self.segmenter.push(&mono16k);
        }
        let ready = self.segmenter.take_ready();
        self.run_segments(ready, false)
    }

    /// Feed i16 PCM (what most microphone APIs hand you).
    pub fn feed_i16(&mut self, samples: &[i16], sample_rate: u32, channels: u16) -> Result<Vec<Transcript>, EngineError> {
        let f: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
        self.feed(&f, sample_rate, channels)
    }

    /// End of stream: the open utterance becomes final, and the stream state
    /// is as new (time starts at 0, the speech detector has heard nothing).
    pub fn finish(&mut self) -> Result<Vec<Transcript>, EngineError> {
        if let Some(mut r) = self.resampler.take() {
            let rest = r.flush();
            self.segmenter.push(&rest);
        }
        let mut segs = self.segmenter.take_ready();
        segs.extend(self.segmenter.flush());
        self.segmenter.reset();
        self.run_segments(segs, false)
    }

    /// Interim text of the utterance being spoken, before the pause that finalizes
    /// it. Re-decodes the open utterance from its start (the encoder is not
    /// streaming), so call it on a timer (~0.5–1 s) while feeding a live stream,
    /// not per chunk. `None` while silent or for less than 0.3 s of speech.
    /// The final text from `feed`/`finish` may differ: it sees the whole utterance.
    pub fn partial(&mut self) -> Result<Option<Transcript>, EngineError> {
        let Some((start, audio)) = self.segmenter.open_utterance() else { return Ok(None) };
        if audio.len() < TARGET_SAMPLE_RATE as usize * 3 / 10 {
            return Ok(None);
        }
        let seg = Segment { start_sample: start, samples: audio.to_vec() };
        // Interim text skips the punctuation model: it is replaced within a second
        // or two, and that model would run again on every refresh.
        let items = self.run_segments(vec![seg], true)?;
        Ok(match (items.first(), items.last()) {
            (Some(a), Some(b)) => Some(Transcript {
                start_ms: a.start_ms,
                end_ms: b.end_ms,
                text: items.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join(" "),
            }),
            _ => None,
        })
    }

    /// Length of the utterance being spoken right now (speech started, no closing
    /// pause yet), in milliseconds; `None` while silent. Lets a caller space out
    /// [`Engine::partial`] calls as the utterance grows.
    pub fn open_utterance_ms(&self) -> Option<u64> {
        self.segmenter.open_utterance().map(|(_, a)| a.len() as u64 * 1000 / TARGET_SAMPLE_RATE as u64)
    }

    /// Replace the hotword list (names / terms to snap near-misses onto).
    pub fn set_hotwords(&mut self, hotwords: &[String], max_ratio: f32) {
        self.hotwords = HotwordCorrector::new(hotwords.iter(), max_ratio, 4);
    }

    /// Reset stream state (keeps the loaded model). Call between recordings.
    pub fn reset(&mut self) {
        self.segmenter.reset();
        self.resampler = None;
    }

    /// `interim`: the text is a preview that will be replaced (see [`Engine::partial`]).
    fn run_segments(&mut self, segs: Vec<Segment>, interim: bool) -> Result<Vec<Transcript>, EngineError> {
        let mut out = Vec::new();
        for seg in segs {
            let raws = self.backend.transcribe(&seg.samples, &self.decode)?;
            let base_ms = seg.start_sample * 1000 / TARGET_SAMPLE_RATE as u64;
            for r in raws {
                let text = self.postprocess(&r.text, interim);
                if text.is_empty() {
                    continue;
                }
                out.push(Transcript { start_ms: base_ms + r.start_ms as u64, end_ms: base_ms + r.end_ms as u64, text });
            }
        }
        Ok(out)
    }

    /// Whether punctuation restoration is active.
    pub fn has_punctuation(&self) -> bool {
        #[cfg(feature = "ort-backend")]
        return self.punct.is_some();
        #[cfg(not(feature = "ort-backend"))]
        false
    }

    fn postprocess(&mut self, raw: &str, interim: bool) -> String {
        let mut t = kazakh::clean(&kazakh::fix_tokenizer_artifacts(raw));
        if t.is_empty() {
            return t;
        }
        if !self.hotwords.is_empty() {
            t = self.hotwords.apply(&t);
        }
        if self.numbers_to_digits {
            t = kazakh::numbers_to_digits(&t);
        }
        #[cfg(feature = "ort-backend")]
        if let Some(p) = self.punct.as_mut().filter(|_| !interim) {
            // On failure keep the unpunctuated text rather than losing the utterance.
            match p.apply(&t) {
                Ok(pt) if !pt.is_empty() => t = pt,
                _ => t = kazakh::capitalize_sentences(&t),
            }
        } else if self.capitalize {
            t = kazakh::capitalize_sentences(&t);
        }
        #[cfg(not(feature = "ort-backend"))]
        let _ = interim;
        #[cfg(not(feature = "ort-backend"))]
        if self.capitalize {
            t = kazakh::capitalize_sentences(&t);
        }
        if self.script == Script::Latin {
            t = kazakh::to_latin(&t);
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MockBackend;

    fn tone(secs: f32) -> Vec<f32> {
        let n = (16_000.0 * secs) as usize;
        (0..n).map(|i| (2.0 * std::f32::consts::PI * 180.0 * i as f32 / 16_000.0).sin() * 0.3).collect()
    }

    fn engine(text: &str, cfg: EngineConfig) -> Engine {
        Engine::with_backend(Box::new(MockBackend { text: text.into() }), cfg)
    }

    #[test]
    fn end_to_end_with_mock() {
        let mut cfg = EngineConfig::new("unused");
        cfg.hotwords = vec!["Алматы".into()];
        cfg.numbers_to_digits = true;
        // FastConformer output style: lowercase, no punctuation.
        let mut e = engine("алмата қаласында жиырма бес адам бар", cfg);

        let mut audio = vec![0.0; 8_000];
        audio.extend(tone(1.0));
        audio.extend(vec![0.0; 16_000]);
        let mut out = e.feed(&audio, 16_000, 1).unwrap();
        out.extend(e.finish().unwrap());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "Алматы қаласында 25 адам бар");
        assert!(out[0].start_ms >= 250 && out[0].start_ms <= 500, "{}", out[0].start_ms);
    }

    #[test]
    fn latin_output_and_resampling() {
        let mut cfg = EngineConfig::new("unused");
        cfg.script = Script::Latin;
        let mut e = engine("қазақстан", cfg);
        let n = 44_100;
        let mut audio = Vec::with_capacity(n * 2 + 44_100);
        audio.extend(vec![0.0; 22_050]);
        for i in 0..n {
            let v = (2.0 * std::f32::consts::PI * 180.0 * i as f32 / 44_100.0).sin() * 0.3;
            audio.push(v);
            audio.push(v);
        }
        audio.extend(vec![0.0; 44_100]);
        let mut out = e.feed(&audio, 44_100, 2).unwrap();
        out.extend(e.finish().unwrap());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "Qazaqstan");
    }

    /// Samples whose square is infinite made the noise floor infinite:
    /// nothing after them was speech until the stream was reset.
    #[test]
    fn samples_that_are_not_audio_do_not_deafen_the_stream() {
        for junk in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 1e30, f32::MAX] {
            let mut e = engine("сәлем", EngineConfig::new("unused"));
            let mut out = e.feed(&vec![junk; 8_000], 16_000, 1).unwrap();
            out.extend(e.feed(&vec![0.0; 16_000], 16_000, 1).unwrap());
            out.extend(e.feed(&tone(1.0), 16_000, 1).unwrap());
            out.extend(e.feed(&vec![0.0; 16_000], 16_000, 1).unwrap());
            out.extend(e.finish().unwrap());
            assert_eq!(out.len(), 1, "after {junk}: {out:?}");
            assert_eq!(out[0].text, "Сәлем");
            assert!((1_250..=1_600).contains(&out[0].start_ms), "{junk}: {}", out[0].start_ms);
        }
    }

    /// A file header can claim any rate and channel count: outside the
    /// supported range nothing is resampled or buffered, and the stream goes on.
    #[test]
    fn refuses_rates_and_channel_counts_no_recorder_produces() {
        let mut e = engine("сәлем", EngineConfig::new("unused"));
        let mut audio = vec![0.0; 8_000];
        audio.extend(tone(1.0));
        assert!(e.feed(&audio, 16_000, 1).unwrap().is_empty());
        for rate in [0u32, 1, 100, 3_999, 384_001, 1_000_000, u32::MAX] {
            assert!(matches!(e.feed(&[0.0; 64], rate, 1), Err(EngineError::Audio(_))), "rate {rate} accepted");
            assert!(matches!(e.feed_i16(&[], rate, 1), Err(EngineError::Audio(_))), "rate {rate} accepted for no samples");
        }
        for channels in [0u16, 9, 255, u16::MAX] {
            assert!(matches!(e.feed(&[0.0; 64], 16_000, channels), Err(EngineError::Audio(_))), "{channels} channels accepted");
        }
        // The utterance fed before the refused calls is still there.
        let done = e.feed(&vec![0.0; 16_000], 16_000, 1).unwrap();
        assert_eq!(done.len(), 1);
        for (rate, channels) in [(4_000, 1), (384_000, 8), (22_050, 7)] {
            assert!(e.feed(&vec![0.0; 800], rate, channels).is_ok(), "{rate} Hz, {channels} channels refused");
        }
    }

    #[test]
    fn partial_shows_open_utterance_then_clears() {
        let mut e = engine("сәлем", EngineConfig::new("unused"));
        let mut audio = vec![0.0; 8_000];
        audio.extend(tone(1.0));
        assert!(e.feed(&audio, 16_000, 1).unwrap().is_empty());
        let p = e.partial().unwrap().expect("interim text while speaking");
        assert_eq!(p.text, "Сәлем");
        // A pause finalizes it; nothing is open any more.
        let done = e.feed(&vec![0.0; 16_000], 16_000, 1).unwrap();
        assert_eq!(done.len(), 1);
        assert!(e.partial().unwrap().is_none());
    }

    #[test]
    fn capitalization_can_be_disabled() {
        let mut cfg = EngineConfig::new("unused");
        cfg.capitalize = false;
        let mut e = engine("сәлем", cfg);
        let mut audio = tone(1.0);
        audio.extend(vec![0.0; 16_000]);
        assert_eq!(e.feed(&audio, 16_000, 1).unwrap()[0].text, "сәлем");
    }
}
