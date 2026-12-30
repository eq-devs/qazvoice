//! TinyASR backend: an INT4 Zipformer transducer run by the `tinyasr` crate,
//! without ONNX Runtime (<https://github.com/dkaraush/tinyasr>, Apache-2.0).
//!
//! A model directory holds one `*.tzf` file and `silero_vad.onnx`. The text
//! comes with punctuation, capitals and digits, so the punctuation model is
//! not used with it.

use std::path::{Path, PathBuf};

use crate::backend::{Backend, BackendError, RawSegment};

/// Beam of the final text. Interim text is decoded greedily.
const BEAM: usize = tinyasr::DEFAULT_BEAM;
/// Silence put around an utterance the model heard nothing in, in samples.
const PAD: usize = 16_000;
const SAMPLES_PER_MS: u32 = 16;

pub struct TinyAsr {
    models: tinyasr::Models,
    lang: String,
}

impl TinyAsr {
    /// The `.tzf` file of a TinyASR model directory (or that file itself).
    pub fn locate(model_path: &Path) -> Option<PathBuf> {
        let is_tzf = |p: &Path| p.extension().is_some_and(|e| e == "tzf");
        if is_tzf(model_path) {
            return Some(model_path.to_path_buf());
        }
        std::fs::read_dir(model_path).ok()?.flatten().map(|e| e.path()).find(|p| is_tzf(p))
    }

    /// Loads the recognizer `tzf` and the `silero_vad.onnx` next to it.
    pub fn load(tzf: &Path, threads: usize) -> Result<Self, BackendError> {
        let vad = tzf.with_file_name("silero_vad.onnx");
        let mut models = tinyasr::Models::load_file(tzf, &vad).map_err(|e| BackendError::ModelLoad(format!("{}: {e}", tzf.display())))?;
        models.set_threads(threads);
        let langs = models.langs();
        let lang = langs.iter().find(|l| **l == "kk").or(langs.first()).map(|l| l.to_string());
        let lang = lang.ok_or_else(|| BackendError::ModelLoad(format!("{}: names no language", tzf.display())))?;
        Ok(Self { models, lang })
    }

    /// `pad`: samples of silence before and after `audio`.
    fn decode(&self, audio: &[f32], beam: usize, pad: usize) -> Result<Option<RawSegment>, BackendError> {
        let mut t = tinyasr::Transcription::new(&self.models, &self.lang, beam).map_err(BackendError::Inference)?;
        let silence = vec![0.0; pad];
        t.push(&silence);
        t.push(audio);
        t.push(&silence);
        t.finish();
        let words: Vec<tinyasr::Word> = t.by_ref().flatten().collect();
        let (Some(first), Some(last)) = (words.first(), words.last()) else { return Ok(None) };
        let mut text = String::new();
        for w in &words {
            if !text.is_empty() && !w.join {
                text.push(' ');
            }
            text.push_str(&w.text);
        }
        let len_ms = audio.len() as u32 / SAMPLES_PER_MS;
        let ms = |s: f32| ((s * 1000.0) as u32).saturating_sub(pad as u32 / SAMPLES_PER_MS).min(len_ms);
        Ok(Some(RawSegment { start_ms: ms(first.start), end_ms: ms(last.end), text }))
    }
}

impl Backend for TinyAsr {
    fn transcribe(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError> {
        // On some short utterances the beam search ends with no words at all.
        // The caller's detector heard speech, so ask again in the two ways that
        // find most of them.
        for (beam, pad) in [(BEAM, 0), (1, 0), (1, PAD)] {
            let found = self.decode(audio, beam, pad)?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    fn transcribe_interim(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError> {
        self.decode(audio, 1, 0)
    }

    fn punctuates(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "tinyasr"
    }
}
