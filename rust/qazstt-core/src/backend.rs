//! Acoustic-model backends.
//!
//! The models run through ONNX Runtime (`ort` crate) in [`fastconformer`]:
//! NVIDIA FastConformer-Hybrid (kk-ru) as a transducer (TDT), and GigaAM
//! character CTC. Everything model-agnostic (greedy CTC and TDT decoding,
//! token handling, timestamps) lives here in plain Rust and is unit-tested
//! without a model.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::features::{MelExtractor, HOP_LENGTH, SAMPLE_RATE};

/// Encoder frame rate after FastConformer's 8× subsampling: 80 ms per output frame.
pub const SUBSAMPLING: usize = 8;
pub const FRAME_MS: u32 = (HOP_LENGTH * SUBSAMPLING * 1000 / SAMPLE_RATE) as u32; // 80

/// The text of one utterance, with the times of its first and last token
/// relative to the audio given to [`Backend::transcribe`].
#[derive(Debug, Clone, PartialEq)]
pub struct RawSegment {
    pub start_ms: u32,
    pub end_ms: u32,
    pub text: String,
}

#[derive(Debug)]
pub enum BackendError {
    ModelLoad(String),
    Inference(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendError::ModelLoad(s) => write!(f, "model load failed: {s}"),
            BackendError::Inference(s) => write!(f, "inference failed: {s}"),
        }
    }
}
impl std::error::Error for BackendError {}

pub trait Backend: Send {
    /// Transcribe one utterance of 16 kHz mono f32 audio. `None` when the
    /// model heard no words in it.
    fn transcribe(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError>;
    /// [`Backend::transcribe`] for a preview that a later call replaces: may
    /// trade accuracy for speed.
    fn transcribe_interim(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError> {
        self.transcribe(audio)
    }
    fn name(&self) -> &'static str;
    /// Whether the text already has punctuation and capitals.
    fn punctuates(&self) -> bool {
        false
    }
    /// Whether the model's weights are mapped from its file instead of copied
    /// into memory (see `runtime::Weights`).
    fn weights_mapped(&self) -> bool {
        false
    }
}

/// Returns a canned string for every utterance — for tests and UI scaffolding.
pub struct MockBackend {
    pub text: String,
}

impl Backend for MockBackend {
    fn transcribe(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError> {
        let end_ms = (audio.len() as f32 / 16.0) as u32;
        Ok(Some(RawSegment { start_ms: 0, end_ms, text: self.text.clone() }))
    }
    fn name(&self) -> &'static str {
        "mock"
    }
}

// ───────────────────────── model files ─────────────────────────

/// Locates `encoder.onnx` (or `*.onnx`) and `tokens.txt` given a directory or a file path.
#[derive(Debug, Clone)]
pub struct ModelFiles {
    pub encoder: PathBuf,
    pub tokens: PathBuf,
}

impl ModelFiles {
    pub fn locate(model_path: &Path) -> Result<Self, BackendError> {
        let (dir, encoder) = if model_path.is_dir() {
            let enc = ["encoder.onnx", "model.onnx", "encoder.int8.onnx"]
                .iter()
                .map(|n| model_path.join(n))
                .find(|p| p.exists())
                .or_else(|| {
                    std::fs::read_dir(model_path).ok()?.flatten().map(|e| e.path()).find(|p| {
                        p.extension().map(|e| e == "onnx").unwrap_or(false)
                    })
                })
                .ok_or_else(|| BackendError::ModelLoad(format!("no .onnx in {}", model_path.display())))?;
            (model_path.to_path_buf(), enc)
        } else {
            let dir = model_path.parent().unwrap_or(Path::new(".")).to_path_buf();
            (dir, model_path.to_path_buf())
        };
        let tokens = dir.join("tokens.txt");
        if !encoder.exists() {
            return Err(BackendError::ModelLoad(format!("encoder not found: {}", encoder.display())));
        }
        if !tokens.exists() {
            return Err(BackendError::ModelLoad(format!("tokens.txt not found next to encoder: {}", tokens.display())));
        }
        Ok(Self { encoder, tokens })
    }
}

// ───────────────────────── tokens + CTC decoding ─────────────────────────

/// SentencePiece vocabulary as exported to `tokens.txt` (one `piece id` per line,
/// sherpa-onnx style, or one piece per line). The blank is the last id.
#[derive(Debug, Clone)]
pub struct Vocab {
    pieces: Vec<String>,
    pub blank_id: usize,
}

impl Vocab {
    pub fn load(path: &Path) -> Result<Self, BackendError> {
        let text = std::fs::read_to_string(path).map_err(|e| BackendError::ModelLoad(format!("{}: {e}", path.display())))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, BackendError> {
        let mut pieces: Vec<(usize, String)> = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.is_empty() {
                continue;
            }
            // "piece id" or just "piece"
            let (piece, id) = match line.rsplit_once(' ') {
                Some((p, id)) if id.parse::<usize>().is_ok() => (p.to_string(), id.parse().unwrap()),
                _ => (line.to_string(), i),
            };
            pieces.push((id, piece));
        }
        if pieces.is_empty() {
            return Err(BackendError::ModelLoad("empty tokens.txt".into()));
        }
        pieces.sort_by_key(|(id, _)| *id);
        let max_id = pieces.last().unwrap().0;
        let mut table = vec![String::new(); max_id + 1];
        for (id, p) in pieces {
            table[id] = p;
        }
        // Blank: explicit <blk>/<blank> if present, else the last id.
        let blank_id = table
            .iter()
            .position(|p| matches!(p.as_str(), "<blk>" | "<blank>" | "<b>"))
            .unwrap_or(table.len() - 1);
        Ok(Self { pieces: table, blank_id })
    }

    pub(crate) fn len(&self) -> usize {
        self.pieces.len()
    }

    /// The single Latin letters and the apostrophe. GigaAM Multilingual writes
    /// Uzbek with them, and on short utterances takes Kazakh for Uzbek
    /// ("bir ko'rgan" for "бір көрген"); Kazakh and Russian never need them.
    fn latin_ids(&self) -> Vec<usize> {
        let latin = |p: &String| matches!(p.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z' | b'\'']);
        self.pieces.iter().enumerate().filter(|(_, p)| latin(p)).map(|(id, _)| id).collect()
    }

    pub fn piece(&self, id: usize) -> &str {
        self.pieces.get(id).map(String::as_str).unwrap_or("")
    }
}

/// Greedy CTC decoding over `[T][V]` log-probabilities of an encoder whose
/// output frame is `frame_ms` long: the most likely token of each frame,
/// repeats and blanks dropped.
pub fn ctc_greedy_decode(logprobs: &[f32], n_frames: usize, vocab: &Vocab, frame_ms: u32) -> Option<RawSegment> {
    let v = vocab.len();
    if logprobs.len() < n_frames * v {
        return None;
    }
    let mut text = String::new();
    let (mut first, mut last) = (None, 0);
    let mut prev = vocab.blank_id;
    for (t, row) in logprobs.chunks_exact(v).take(n_frames).enumerate() {
        let best = argmax(row);
        if best != vocab.blank_id {
            if best != prev {
                append_piece(&mut text, vocab.piece(best));
            }
            first.get_or_insert(t);
            last = t;
        }
        prev = best;
    }
    segment(&text, first?, last, frame_ms)
}

/// Makes the tokens `ids` impossible in every frame of `[T][vocab]` log-probabilities.
fn forbid(logprobs: &mut [f32], vocab: usize, ids: &[usize]) {
    for row in logprobs.chunks_exact_mut(vocab) {
        for &id in ids {
            row[id] = f32::NEG_INFINITY;
        }
    }
}

/// The decoded text between two encoder frames, `None` when it is empty.
fn segment(text: &str, first: usize, last: usize, frame_ms: u32) -> Option<RawSegment> {
    let text = text.trim();
    (!text.is_empty()).then(|| RawSegment { start_ms: first as u32 * frame_ms, end_ms: (last as u32 + 1) * frame_ms, text: text.to_string() })
}

fn append_piece(out: &mut String, piece: &str) {
    if let Some(rest) = piece.strip_prefix('▁') {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(rest);
    } else if piece.starts_with('<') && piece.ends_with('>') {
        // <unk> and friends — drop
    } else {
        out.push_str(piece);
    }
}

// ───────────────────────── TDT (transducer) decoding ─────────────────────────

/// One prediction-network + joint step of a Token-and-Duration Transducer.
/// Implemented by the ONNX `decoder_joint` graph; mocked in tests.
pub trait TdtStep {
    type State: Clone;
    fn initial_state(&self) -> Self::State;
    /// Joint logits (`V+1` token logits, then one per duration) for encoder
    /// frame `frame` given the last emitted token, and the state after it.
    fn step(&mut self, frame: &[f32], last_token: usize, state: &Self::State) -> Result<(Vec<f32>, Self::State), BackendError>;
}

/// Greedy TDT decoding, step for step as NeMo's `GreedyTDTInfer`: per frame, emit
/// tokens until a non-zero duration moves time forward; a token updates the
/// decoder state, a blank does not; after `max_symbols` steps on one frame, advance by one.
/// `frame` yields the encoder output for frame `t`.
pub fn tdt_greedy_decode<S: TdtStep>(
    n_frames: usize,
    frame: impl Fn(usize) -> Vec<f32>,
    step: &mut S,
    vocab: &Vocab,
    durations: &[usize],
    max_symbols: usize,
) -> Result<Option<RawSegment>, BackendError> {
    let nd = durations.len();
    let blank = vocab.blank_id;
    let mut state = step.initial_state();
    let mut last = blank;
    let mut text = String::new();
    // Frames of the first token that gave text and of the last token.
    let (mut first, mut end) = (0, 0);
    let mut t = 0usize;
    while t < n_frames {
        let f = frame(t);
        let mut symbols = 0;
        while symbols < max_symbols {
            let (logits, next) = step.step(&f, last, &state)?;
            if logits.len() < nd + 1 {
                return Err(BackendError::Inference(format!("joint output too small: {}", logits.len())));
            }
            let (tok_logits, dur_logits) = logits.split_at(logits.len() - nd);
            let k = argmax(tok_logits);
            let skip = durations[argmax(dur_logits)];
            if k != blank {
                if text.is_empty() {
                    first = t;
                }
                append_piece(&mut text, vocab.piece(k));
                end = t;
                last = k;
                state = next;
            }
            symbols += 1;
            t += skip;
            if skip != 0 {
                break;
            }
        }
        if symbols == max_symbols {
            t += 1;
        }
    }

    Ok(segment(&text, first, end, FRAME_MS))
}

/// Index of the first largest value; NaN is never the largest.
fn argmax(v: &[f32]) -> usize {
    let (mut best, mut max) = (0, f32::NEG_INFINITY);
    for (i, &x) in v.iter().enumerate() {
        if x > max {
            (best, max) = (i, x);
        }
    }
    best
}

/// Features for the FastConformer encoder: `[1, 80, T]` row-major, `T`, and
/// the valid length to feed as `length` (NeMo: `T - 1`, last frame masked).
fn encoder_features(mel: &MelExtractor, audio: &[f32]) -> (Vec<f32>, usize, usize) {
    // The encoder's 8× subsampling needs a minimum length; pad very short input to 0.5 s.
    let padded;
    let a: &[f32] = if audio.len() < SAMPLE_RATE / 2 {
        padded = { let mut p = audio.to_vec(); p.resize(SAMPLE_RATE / 2, 0.0); p };
        &padded
    } else {
        audio
    };
    let (f, t) = mel.compute(a);
    (f, t, MelExtractor::valid_frames(a.len()).min(t))
}

// ───────────────────────── ONNX Runtime backend ─────────────────────────

pub mod fastconformer {
    use super::*;
    use crate::runtime::{cpu_session, run_options, Tuning, Weights};
    use ort::session::Session;
    use ort::value::Tensor;

    /// FastConformer TDT (transducer) via ONNX Runtime: `encoder.onnx` (encoder
    /// only, `outputs [1, D, T']`) + `decoder_joint.onnx`, as exported by
    /// `pipeline/07b_export_rnnt.py`. Durations and decoder state size come from
    /// `model.json`.
    pub struct FastConformerTdt {
        encoder: Session,
        joint: JointSession,
        vocab: Vocab,
        mel: MelExtractor,
        durations: Vec<usize>,
        max_symbols: usize,
        weights: Weights,
    }

    struct JointSession {
        session: Session,
        state_shape: [usize; 3],
    }

    impl TdtStep for JointSession {
        type State = (Vec<f32>, Vec<f32>);
        fn initial_state(&self) -> Self::State {
            let n = self.state_shape.iter().product();
            (vec![0.0; n], vec![0.0; n])
        }
        fn step(&mut self, frame: &[f32], last: usize, st: &Self::State) -> Result<(Vec<f32>, Self::State), BackendError> {
            let inf = |e: ort::Error| BackendError::Inference(e.to_string());
            let enc = Tensor::from_array(([1usize, frame.len(), 1], frame.to_vec())).map_err(inf)?;
            let tgt = Tensor::from_array(([1usize, 1], vec![last as i32])).map_err(inf)?;
            let tlen = Tensor::from_array(([1usize], vec![1i32])).map_err(inf)?;
            let s1 = Tensor::from_array((self.state_shape, st.0.clone())).map_err(inf)?;
            let s2 = Tensor::from_array((self.state_shape, st.1.clone())).map_err(inf)?;
            let out = self
                .session
                .run(ort::inputs![
                    "encoder_outputs" => enc, "targets" => tgt, "target_length" => tlen,
                    "input_states_1" => s1, "input_states_2" => s2
                ])
                .map_err(inf)?;
            let (_, logits) = out["outputs"].try_extract_tensor::<f32>().map_err(inf)?;
            let (_, n1) = out["output_states_1"].try_extract_tensor::<f32>().map_err(inf)?;
            let (_, n2) = out["output_states_2"].try_extract_tensor::<f32>().map_err(inf)?;
            Ok((logits.to_vec(), (n1.to_vec(), n2.to_vec())))
        }
    }

    /// `"key": [a, b, …]` or `"key": n` from the flat `model.json` (no JSON dependency).
    fn json_numbers(src: &str, key: &str) -> Option<Vec<usize>> {
        let rest = &src[src.find(&format!("\"{key}\""))? + key.len() + 2..];
        let rest = rest[rest.find(':')? + 1..].trim_start();
        let body = if let Some(r) = rest.strip_prefix('[') { &r[..r.find(']')?] } else { &rest[..rest.find([',', '}', '\n']).unwrap_or(rest.len())] };
        body.split(',').map(|x| x.trim().parse().ok()).collect()
    }

    impl FastConformerTdt {
        pub fn load(model_path: &Path, threads: usize) -> Result<Self, BackendError> {
            let files = ModelFiles::locate(model_path)?;
            let dir = files.tokens.parent().unwrap_or(Path::new(".")).to_path_buf();
            let vocab = Vocab::load(&files.tokens)?;
            let meta = std::fs::read_to_string(dir.join("model.json")).unwrap_or_default();
            let durations = json_numbers(&meta, "tdt_durations").unwrap_or_else(|| vec![0, 1, 2, 3, 4]);
            let max_symbols = json_numbers(&meta, "max_symbols_per_step").and_then(|v| v.first().copied()).unwrap_or(10);
            let layers = json_numbers(&meta, "pred_rnn_layers").and_then(|v| v.first().copied()).unwrap_or(1);
            let hidden = json_numbers(&meta, "pred_hidden").and_then(|v| v.first().copied()).unwrap_or(640);
            let (encoder, weights) = cpu_session(&files.encoder, threads, Tuning::Memory)?;
            // The token decoder runs once per recognized token, between the
            // encoder's runs. One thread: with more, its threads and the
            // encoder's wait for the same cores and nothing is gained (measured).
            let joint = JointSession { session: cpu_session(&dir.join("decoder_joint.onnx"), 1, Tuning::Speed)?.0, state_shape: [layers, 1, hidden] };
            Ok(Self { encoder, joint, vocab, mel: MelExtractor::new(), durations, max_symbols, weights })
        }
    }

    impl Backend for FastConformerTdt {
        fn transcribe(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError> {
            let inf = |e: ort::Error| BackendError::Inference(e.to_string());
            let (feat, t, valid) = encoder_features(&self.mel, audio);
            let signal = Tensor::from_array(([1usize, crate::features::N_MELS, t], feat)).map_err(inf)?;
            let length = Tensor::from_array(([1usize], vec![valid as i64])).map_err(inf)?;
            let inputs = ort::inputs!["audio_signal" => signal, "length" => length];
            let out = self.encoder.run_with_options(inputs, run_options()).map_err(inf)?;
            let (shape, enc) = out[0].try_extract_tensor::<f32>().map_err(inf)?;
            if shape.len() != 3 {
                return Err(BackendError::Inference(format!("unexpected encoder shape {shape:?}")));
            }
            let (d, t_out) = (shape[1] as usize, shape[2] as usize);
            let n = match out[1].try_extract_tensor::<i64>() {
                Ok((_, l)) => (l.first().copied().unwrap_or(t_out as i64).max(0) as usize).min(t_out),
                Err(_) => t_out,
            };
            // [1, D, T'] row-major: frame t is the strided column.
            let enc = enc.to_vec();
            drop(out);
            tdt_greedy_decode(n, |ti| (0..d).map(|k| enc[k * t_out + ti]).collect(), &mut self.joint, &self.vocab, &self.durations, self.max_symbols)
        }

        fn name(&self) -> &'static str {
            "fastconformer-tdt/onnxruntime"
        }

        fn weights_mapped(&self) -> bool {
            self.weights == Weights::Mapped
        }
    }

    /// GigaAM Multilingual character-CTC (ai-sage, MIT) via ONNX Runtime, as exported by
    /// `pipeline/09_gigaam.py`: inputs `features` f32 `[B, 64, T]` (see
    /// [`crate::features_gigaam`]) + `lengths` i64 `[B]`; outputs `log_probs` `[B, T/4, C]`
    /// + `out_lengths`. `tokens.txt` holds single characters, space as `▁`, blank last.
    pub struct GigaAmCtc {
        session: Session,
        vocab: Vocab,
        mel: crate::features_gigaam::GigaMel,
        weights: Weights,
        /// Tokens the decoder may not choose, see [`Vocab::latin_ids`].
        latin: Vec<usize>,
    }

    /// GigaAM encoder frame: 10 ms hop × 4 subsampling.
    pub const GIGAAM_FRAME_MS: u32 = 40;

    impl GigaAmCtc {
        /// True if the model dir's `model.json` says it is a GigaAM / char-CTC export.
        pub fn is_gigaam_model(model_path: &Path) -> bool {
            let dir = if model_path.is_dir() { model_path } else { model_path.parent().unwrap_or(Path::new(".")) };
            std::fs::read_to_string(dir.join("model.json"))
                .map(|s| s.contains("GigaAM") || s.contains("\"ctc-char\""))
                .unwrap_or(false)
        }

        /// `model_path`: the directory (picks `model.onnx`, i.e. fp32) or a specific
        /// `.onnx` file such as `model.int8.onnx`.
        pub fn load(model_path: &Path, threads: usize) -> Result<Self, BackendError> {
            let files = ModelFiles::locate(model_path)?;
            let vocab = Vocab::load(&files.tokens)?;
            let (session, weights) = cpu_session(&files.encoder, threads, Tuning::Memory)?;
            let latin = vocab.latin_ids();
            Ok(Self { session, vocab, mel: crate::features_gigaam::GigaMel::new(), weights, latin })
        }
    }

    impl Backend for GigaAmCtc {
        fn transcribe(&mut self, audio: &[f32]) -> Result<Option<RawSegment>, BackendError> {
            let inf = |e: ort::Error| BackendError::Inference(e.to_string());
            // Subsampling needs a few frames; pad very short input to 0.5 s.
            let padded;
            let a: &[f32] = if audio.len() < SAMPLE_RATE / 2 {
                padded = { let mut p = audio.to_vec(); p.resize(SAMPLE_RATE / 2, 0.0); p };
                &padded
            } else {
                audio
            };
            let (feat, t) = self.mel.compute(a);
            let n_mels = crate::features_gigaam::N_MELS;
            let features = Tensor::from_array(([1usize, n_mels, t], feat)).map_err(inf)?;
            let lengths = Tensor::from_array(([1usize], vec![t as i64])).map_err(inf)?;
            let out = self.session.run_with_options(ort::inputs!["features" => features, "lengths" => lengths], run_options()).map_err(inf)?;
            let (shape, data) = out[0].try_extract_tensor::<f32>().map_err(inf)?;
            if shape.len() != 3 {
                return Err(BackendError::Inference(format!("unexpected log_probs shape {shape:?}")));
            }
            let (t_out, v) = (shape[1] as usize, shape[2] as usize);
            if v != self.vocab.len() {
                return Err(BackendError::Inference(format!("vocab size mismatch: model {v} vs tokens.txt {}", self.vocab.len())));
            }
            let n = match out.len() > 1 {
                true => out[1].try_extract_tensor::<i64>().ok().and_then(|(_, l)| l.first().copied()).map(|l| (l.max(0) as usize).min(t_out)).unwrap_or(t_out),
                false => t_out,
            };
            let mut logprobs = data[..n * v].to_vec();
            forbid(&mut logprobs, v, &self.latin);
            // Character tokens: a space is a token, and can repeat.
            Ok(ctc_greedy_decode(&logprobs, n, &self.vocab, GIGAAM_FRAME_MS).map(|mut s| {
                s.text = s.text.split_whitespace().collect::<Vec<_>>().join(" ");
                s
            }))
        }

        fn name(&self) -> &'static str {
            "gigaam-ctc/onnxruntime"
        }

        fn weights_mapped(&self) -> bool {
            self.weights == Weights::Mapped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocab() -> Vocab {
        // ids: 0 <unk>, 1 ▁сә, 2 лем, 3 ▁ә, 4 лем, 5 <blk>
        Vocab::parse("<unk> 0\n▁сә 1\nлем 2\n▁ә 3\nлем 4\n<blk> 5\n").unwrap()
    }

    fn logprobs_from_ids(ids: &[usize], v: usize) -> Vec<f32> {
        let mut out = vec![-10.0f32; ids.len() * v];
        for (t, &id) in ids.iter().enumerate() {
            out[t * v + id] = 0.0;
        }
        out
    }

    #[test]
    fn vocab_parses_sherpa_and_plain_formats() {
        let v = vocab();
        assert_eq!(v.len(), 6);
        assert_eq!(v.blank_id, 5);
        assert_eq!(v.piece(1), "▁сә");
        let plain = Vocab::parse("a\nb\nc\n").unwrap();
        assert_eq!(plain.blank_id, 2); // last id when no <blk>
    }

    #[test]
    fn latin_letters_are_never_chosen() {
        let v = Vocab::parse("▁ 0\n' 1\ni 2\nб 3\nі 4\n<blk> 5\n").unwrap();
        assert_eq!(v.latin_ids(), [1, 2]);
        // Latin i is the likeliest in the second frame, Kazakh і the runner-up.
        let mut lp = logprobs_from_ids(&[3, 2], v.len());
        lp[v.len() + 4] = -1.0;
        forbid(&mut lp, v.len(), &v.latin_ids());
        assert_eq!(ctc_greedy_decode(&lp, 2, &v, 40).unwrap().text, "бі");
    }

    #[test]
    fn greedy_ctc_collapses_repeats_and_blanks() {
        let v = vocab();
        let ids = [5, 5, 1, 1, 5, 2, 2, 5, 5, 5, 5, 5, 5, 3, 4, 5];
        let lp = logprobs_from_ids(&ids, v.len());
        let seg = ctc_greedy_decode(&lp, ids.len(), &v, FRAME_MS).unwrap();
        assert_eq!(seg.text, "сәлем әлем");
        assert_eq!(seg.start_ms, 2 * FRAME_MS);
        assert_eq!(seg.end_ms, 15 * FRAME_MS);
    }

    #[test]
    fn nothing_decoded_is_no_segment() {
        let v = vocab();
        // Only blanks, only a dropped token, no frames, fewer values than frames.
        for ids in [vec![5, 5, 5], vec![0, 5], vec![]] {
            let lp = logprobs_from_ids(&ids, v.len());
            assert_eq!(ctc_greedy_decode(&lp, ids.len(), &v, FRAME_MS), None, "{ids:?}");
        }
        assert_eq!(ctc_greedy_decode(&logprobs_from_ids(&[1, 2], v.len()), 3, &v, FRAME_MS), None);
    }

    #[test]
    fn char_ctc_with_space_piece_and_40ms_frames() {
        // GigaAM tokens.txt: "▁ 0", letters, blank last
        let v = Vocab::parse("▁ 0\nс 1\nә 2\nл 3\nе 4\nм 5\n<blk> 6\n").unwrap();
        assert_eq!(v.blank_id, 6);
        let ids = [6, 1, 2, 2, 6, 3, 4, 5, 0, 0, 6, 2, 3, 4, 5, 6];
        let lp = logprobs_from_ids(&ids, v.len());
        let seg = ctc_greedy_decode(&lp, ids.len(), &v, 40).unwrap();
        assert_eq!(seg.text, "сәлем әлем");
        assert_eq!((seg.start_ms, seg.end_ms), (40, 15 * 40));
    }

    #[test]
    fn encoder_features_have_encoder_shape() {
        let (f, t, valid) = encoder_features(&MelExtractor::new(), &vec![0.01f32; 16_000]);
        assert_eq!(t, 101);
        assert_eq!(valid, 100);
        assert_eq!(f.len(), 80 * 101);
        assert!((0..80).all(|m| f[m * 101 + 100] == 0.0), "last frame must be masked");
    }

    /// Replays scripted (token, duration index) joint decisions; records what it was fed.
    struct Script {
        steps: Vec<(usize, usize)>,
        i: usize,
        seen: Vec<(usize, usize, u32)>, // (frame id, last token, state)
    }

    impl TdtStep for Script {
        type State = u32;
        fn initial_state(&self) -> u32 {
            0
        }
        fn step(&mut self, frame: &[f32], last: usize, st: &u32) -> Result<(Vec<f32>, u32), BackendError> {
            self.seen.push((frame[0] as usize, last, *st));
            let (k, d) = self.steps.get(self.i).copied().unwrap_or((5, 1));
            self.i += 1;
            let mut l = vec![-9.0; 6 + 3];
            l[k] = 0.0;
            l[6 + d] = 0.0;
            Ok((l, *st + 1))
        }
    }

    #[test]
    fn tdt_greedy_follows_durations_and_keeps_state_on_blank() {
        let v = vocab();
        // durations [0, 1, 2]: frame 0: "▁сә" stay, "лем" +2 → frame 2: blank +1 → frame 3: "▁ә" +1 → end (4 frames)
        let mut s = Script { steps: vec![(1, 0), (2, 2), (5, 1), (3, 1)], i: 0, seen: vec![] };
        let seg = tdt_greedy_decode(4, |t| vec![t as f32], &mut s, &v, &[0, 1, 2], 10).unwrap().unwrap();
        assert_eq!(seg.text, "сәлем ә");
        assert_eq!(s.seen, vec![(0, 5, 0), (0, 1, 1), (2, 2, 2), (3, 2, 2)]);
        assert_eq!((seg.start_ms, seg.end_ms), (0, 4 * FRAME_MS));
    }

    #[test]
    fn tdt_max_symbols_advances_one_frame() {
        let v = vocab();
        // Always blank with duration 0: must not loop forever.
        let mut s = Script { steps: vec![(5, 0); 100], i: 0, seen: vec![] };
        let seg = tdt_greedy_decode(3, |t| vec![t as f32], &mut s, &v, &[0, 1, 2], 4).unwrap();
        assert_eq!(seg, None);
        assert_eq!(s.seen.len(), 12);
    }
}
