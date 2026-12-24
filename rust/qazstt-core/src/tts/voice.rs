//! VITS inference (Piper ONNX export): inputs `input` [1, n] i64, `input_lengths` [1],
//! `scales` [noise, length, noise_w] f32, optional `sid` [1]; output `output` f32 audio.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ort::session::{RunOptions, Session};
use ort::value::Tensor;

use super::{text, SynthOptions, VoiceConfig};
use crate::backend::BackendError;

/// The network: one graph (Piper's export), or the same graph cut in two at the
/// latent `z`, so the vocoder half can run on pieces of `z` (see [`PieceStream`]).
enum Model {
    Whole(Session),
    /// `encoder`: text → `z` [1, C, frames] and the speaker vector `g`;
    /// `decoder`: `z`, `g` → audio, [`HOP`] samples per frame.
    Split { encoder: Session, decoder: Session },
}

/// Audio samples per `z` frame (the vocoder's total upsampling).
pub const HOP: usize = 256;
/// Frames of `z` the vocoder needs on each side of a chunk to produce exactly
/// the samples it would produce inside the whole utterance (its receptive
/// field is under 12 frames a side; 16 gives bit-identical audio).
pub const CONTEXT: usize = 16;
/// Most frames of `z` the vocoder takes in one run (5.9 s of audio). Its
/// working memory grows with the run: 19 s of audio decoded at once needs
/// 480 MB on top of the loaded voice, in runs of this length 150 MB. The audio
/// is the same (each run sees [`CONTEXT`] frames either side); every run after
/// the first costs 2 × [`CONTEXT`] more frames to decode, 3–6 % of a long
/// sentence. Sentences shorter than this are one run, as before.
pub const MAX_RUN: usize = 512;
/// Raw peak of an utterance, assumed for a speaker not heard yet (the voice's
/// speakers peak at 0.2–0.4). See [`Voice::stream_next`].
const TYPICAL_PEAK: f32 = 0.3;

/// Lengths of the fewest equal runs of at most [`MAX_RUN`] frames that cover
/// `frames`.
fn runs(frames: usize) -> impl Iterator<Item = usize> {
    let n = frames.div_ceil(MAX_RUN).max(1);
    (0..n).map(move |i| frames / n + usize::from(i < frames % n)).filter(|&len| len > 0)
}

/// Frames of context the vocoder decodes again because a chunk of `frames`
/// is made in several runs (see [`MAX_RUN`]).
fn run_overlap(frames: usize) -> f32 {
    (2 * CONTEXT * (frames.div_ceil(MAX_RUN).max(1) - 1)) as f32
}

/// Most phonemes in one piece. The text half of the network grows faster than
/// the piece (3,000 letters in one call took 4 GB); the longest piece that
/// [`text::sentences`] cuts at [`text::PIECE_CHARS`] has about 600.
pub const MAX_PHONEMES: usize = 1_000;

/// Whether the voice takes this piece: at most [`MAX_PHONEMES`] phonemes.
fn check_piece(phonemes: &str) -> Result<(), BackendError> {
    let n = phonemes.chars().count();
    if n > MAX_PHONEMES {
        return Err(BackendError::Input(format!("a piece of {n} phonemes; the voice takes {MAX_PHONEMES} (cut the text into pieces first)")));
    }
    Ok(())
}

pub struct Voice {
    model: Model,
    config: VoiceConfig,
    multi_speaker: bool,
    device: &'static str,
    /// Vocoder cost in seconds per `z` frame, smoothed over recent runs.
    frame_cost: Option<f32>,
    /// Usual raw peak of an utterance, per speaker id (smoothed).
    peaks: std::collections::HashMap<i64, f32>,
    /// Run options of every run of this voice; [`Stopper`] terminates them.
    stop: Stopper,
}

/// Stops a [`Voice`]'s synthesis from another thread, inside a run instead of
/// after it: the running network call fails within one graph node
/// (milliseconds). Requests are numbered by the caller, which starts each one
/// with [`Stopper::begin`]; [`Stopper::cancel`] then only ever stops the
/// request it names.
#[derive(Clone)]
pub struct Stopper(Arc<StopShared>);

struct StopShared {
    run: RunOptions,
    state: Mutex<StopState>,
}

#[derive(Default)]
struct StopState {
    /// The request the voice works for now (the latest begun).
    running: Option<u64>,
    /// `running` was cancelled: its runs fail.
    stopped: bool,
    /// Requests cancelled before they began.
    early: Vec<u64>,
}

impl Stopper {
    fn new() -> Result<Self, BackendError> {
        let run = crate::backend::fastconformer::new_run_options().map_err(|e| BackendError::ModelLoad(e.to_string()))?;
        Ok(Self(Arc::new(StopShared { run, state: Mutex::new(StopState::default()) })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, StopState> {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Starts request `id` (ids grow): a stop aimed at an earlier request no
    /// longer applies. Returns false when `id` was cancelled before it began;
    /// its runs then fail at once.
    pub fn begin(&self, id: u64) -> bool {
        let mut s = self.state();
        s.early.retain(|&e| e >= id);
        let cancelled = match s.early.iter().position(|&e| e == id) {
            Some(i) => {
                s.early.swap_remove(i);
                true
            }
            None => false,
        };
        s.running = Some(id);
        s.stopped = cancelled;
        let _ = if cancelled { self.0.run.terminate() } else { self.0.run.unterminate() };
        !cancelled
    }

    /// Stops request `id`: its running and later runs fail at once. A request
    /// not begun yet is stopped when it begins; one that has finished, or any
    /// other request, is not affected.
    pub fn cancel(&self, id: u64) {
        let mut s = self.state();
        if s.running == Some(id) {
            s.stopped = true;
            let _ = self.0.run.terminate();
        } else if s.running.is_none_or(|r| id > r) && !s.early.contains(&id) {
            if s.early.len() >= 64 {
                s.early.remove(0);
            }
            s.early.push(id);
        }
    }

    /// Whether the request begun last was cancelled (so its failure is a stop,
    /// not an error).
    pub fn is_stopped(&self) -> bool {
        self.state().stopped
    }

    fn run_options(&self) -> &RunOptions {
        &self.0.run
    }
}

/// One utterance being synthesized chunk by chunk ([`Voice::stream`]).
pub struct PieceStream {
    z: Vec<f32>,
    channels: usize,
    frames: usize,
    g: Vec<f32>,
    /// Chunk lengths in frames, in order.
    plan: Vec<usize>,
    next_chunk: usize,
    done_frames: usize,
    /// Audio of a voice that cannot be decoded in chunks (one-file voices).
    whole: Option<Vec<f32>>,
    speaker: i64,
    /// Peak the gain is set for; largest raw peak heard.
    peak: f32,
    heard: f32,
}

impl PieceStream {
    /// Frames of audio per chunk, as planned.
    pub fn plan(&self) -> &[usize] {
        &self.plan
    }

    pub fn is_done(&self) -> bool {
        self.whole.is_none() && self.next_chunk >= self.plan.len()
    }
}

/// How to cut `total` frames into chunks so that playback can start after the
/// first chunk and never runs dry.
///
/// `ratio` is synthesis time over audio time (0.5 = twice as fast as real
/// time). `next` is the expected length of the utterance that follows: it has
/// to be ready when this one has been heard, or the listener gets a gap there
/// instead of the wait at the start. Each cut costs the vocoder 2 × [`CONTEXT`]
/// extra frames, so there are at most three chunks. A device that is too slow
/// gets one chunk (the whole utterance), which is what happens without streaming.
///
/// A chunk longer than [`MAX_RUN`] is decoded in several runs and handed over
/// whole; the frames those runs decode twice are counted here as work.
pub fn plan_chunks(total: usize, ratio: f32, next: usize) -> Vec<usize> {
    const MIN_FIRST: usize = 24; // 0.28 s: enough to fill the audio output's start buffer
    const MIN_CHUNK: usize = 16;
    const MAX_CHUNKS: usize = 3;
    const GAP: f32 = 12.0; // frames of extra silence tolerated before the next utterance
    if !(ratio > 0.0 && ratio < 0.95) || total < MIN_FIRST + MIN_CHUNK {
        return vec![total];
    }
    let (t, c) = (total as f32, CONTEXT as f32);
    // All work (this utterance with its cuts, then the next one) must fit in
    // the time until this utterance has been heard.
    // However the utterance is cut, its runs decode at most this much twice.
    let overlap = 2.0 * c * (total / MAX_RUN) as f32;
    let for_next = t + 3.0 * c + overlap + next as f32 - (t + GAP) / ratio;
    let mut first = MIN_FIRST.max(for_next.max(0.0).ceil() as usize);
    'first: while first + MIN_CHUNK <= total {
        let mut plan = vec![first];
        // Times in frames of audio. Playback starts when the first chunk is ready.
        let start = ratio * (first as f32 + c + run_overlap(first));
        let (mut now, mut done) = (start, first);
        while done < total {
            let rest = total - done;
            let budget = start + done as f32 - now; // until playback reaches `done`
            if ratio * (rest as f32 + c + run_overlap(rest)) <= budget {
                plan.push(rest);
                break;
            }
            let can = (budget / ratio - 2.0 * c).floor();
            if plan.len() + 1 >= MAX_CHUNKS || can < MIN_CHUNK as f32 {
                first += 8;
                continue 'first;
            }
            // A chunk of `can` frames in several runs would be late by their
            // overlap: take that much less (a shorter chunk has no more runs).
            let can = can - run_overlap(can as usize);
            let take = (can.max(0.0) as usize).min(rest - MIN_CHUNK);
            if take < MIN_CHUNK {
                first += 8;
                continue 'first;
            }
            plan.push(take);
            now += ratio * (take as f32 + 2.0 * c + run_overlap(take));
            done += take;
        }
        return plan;
    }
    vec![total]
}

impl Voice {
    /// `path` is the `.onnx` file (config next to it as `.onnx.json`) or a
    /// directory holding exactly one voice. A voice may also come as two files,
    /// `<name>.encoder.onnx` and `<name>.decoder.onnx` (config `<name>.onnx.json`,
    /// `path` = `<name>.onnx` or the directory); only such a voice streams.
    pub fn load(path: &Path, threads: usize) -> Result<Self, BackendError> {
        Self::load_on(path, threads, false)
    }

    /// As [`Voice::load`]; with `use_gpu` the voice runs on the build's
    /// accelerator (`cuda`, …) when that can be set up, else on the CPU.
    pub fn load_on(path: &Path, threads: usize, use_gpu: bool) -> Result<Self, BackendError> {
        crate::backend::fastconformer::ensure_runtime()?;
        let onnx = resolve(path)?;
        let json = PathBuf::from(format!("{}.json", onnx.display()));
        let src = std::fs::read_to_string(&json).map_err(|e| BackendError::ModelLoad(format!("{}: {e}", json.display())))?;
        let config = VoiceConfig::parse(&src).map_err(|e| BackendError::ModelLoad(format!("{}: {e}", json.display())))?;
        let open = crate::backend::fastconformer::open_session;
        let (model, multi_speaker, device) = match split_files(&onnx) {
            Some((enc, dec)) => {
                let (encoder, device) = open(&enc, threads, use_gpu)?;
                let (decoder, _) = open(&dec, threads, use_gpu)?;
                let multi = encoder.inputs().iter().any(|i| i.name() == "sid");
                (Model::Split { encoder, decoder }, multi, device)
            }
            None => {
                let (session, device) = open(&onnx, threads, use_gpu)?;
                let multi = session.inputs().iter().any(|i| i.name() == "sid");
                (Model::Whole(session), multi, device)
            }
        };
        Ok(Self { model, config, multi_speaker, device, frame_cost: None, peaks: Default::default(), stop: Stopper::new()? })
    }

    /// Stops this voice's runs from another thread (see [`Stopper`]).
    pub fn stopper(&self) -> Stopper {
        self.stop.clone()
    }

    /// Where the voice runs: `"cpu"`, or the accelerator (`"cuda"`, …).
    pub fn device(&self) -> &'static str {
        self.device
    }

    /// Whether [`Voice::stream`] yields audio before the utterance is finished
    /// (a two-file voice).
    pub fn can_stream(&self) -> bool {
        matches!(self.model, Model::Split { .. })
    }

    pub fn sample_rate(&self) -> u32 {
        self.config.sample_rate
    }

    /// Speaker names in id order (empty for single-speaker voices).
    pub fn speakers(&self) -> &[String] {
        if self.multi_speaker {
            &self.config.speakers
        } else {
            &[]
        }
    }

    pub fn config(&self) -> &VoiceConfig {
        &self.config
    }

    /// Whole text → audio, sentences joined with `sentence_pause_ms` of silence.
    pub fn synthesize(&mut self, text_in: &str, opts: &SynthOptions) -> Result<Vec<f32>, BackendError> {
        let mut out = Vec::new();
        for ph in text::text_to_phonemes(text_in) {
            out.extend(self.synthesize_phonemes(&ph, opts)?);
            out.extend(std::iter::repeat(0.0).take(self.pause_samples(opts)));
        }
        Ok(out)
    }

    pub fn pause_samples(&self, opts: &SynthOptions) -> usize {
        (self.config.sample_rate as u64 * opts.sentence_pause_ms as u64 / 1000) as usize
    }

    /// One sentence of Piper phonemes → audio in [-1, 1].
    pub fn synthesize_phonemes(&mut self, phonemes: &str, opts: &SynthOptions) -> Result<Vec<f32>, BackendError> {
        check_piece(phonemes)?;
        let audio = match &self.model {
            Model::Whole(_) => self.run_whole(phonemes, opts)?,
            Model::Split { .. } => {
                let (z, channels, frames, g) = self.encode(phonemes, opts)?;
                self.decode(&z, channels, 0, frames, &g)?
            }
        };
        // Piper normalizes each utterance to its peak; keep that, with headroom.
        let peak = audio.iter().fold(0.0f32, |m, &x| m.max(x.abs())).max(0.01);
        self.note_peak(self.inputs("", opts).2, peak);
        let gain = 0.95 / peak;
        Ok(audio.iter().map(|&x| x * gain).collect())
    }

    /// Starts one sentence of Piper phonemes as a stream of audio chunks; take
    /// them with [`Voice::stream_next`]. Playing each chunk as it arrives never
    /// runs out of audio: the chunk sizes follow this device's measured speed
    /// (see [`plan_chunks`]). `next_ratio` is the length of the utterance that
    /// will be synthesized right after this one, relative to this one (0 = none).
    ///
    /// The text half of the network runs here; a one-file voice runs entirely
    /// here and yields a single chunk.
    pub fn stream(&mut self, phonemes: &str, opts: &SynthOptions, next_ratio: f32) -> Result<PieceStream, BackendError> {
        check_piece(phonemes)?;
        if !self.can_stream() {
            let audio = self.synthesize_phonemes(phonemes, opts)?;
            return Ok(PieceStream { z: Vec::new(), channels: 0, frames: 0, g: Vec::new(), plan: Vec::new(), next_chunk: 0, done_frames: 0, whole: Some(audio), speaker: 0, peak: 0.0, heard: 0.0 });
        }
        let (z, channels, frames, g) = self.encode(phonemes, opts)?;
        let frame_sec = HOP as f32 / self.config.sample_rate as f32;
        // 40 % margin: a long chunk costs more per frame than the short ones
        // the estimate may come from, and phones slow down when hot or busy.
        // Nothing measured yet (no synthesis since the voice was loaded): the
        // whole utterance at once, which also measures.
        let plan = match self.frame_cost {
            Some(cost) => plan_chunks(frames, cost / frame_sec * 1.4, (frames as f32 * next_ratio.clamp(0.0, 4.0)) as usize),
            None => vec![frames],
        };
        let speaker = self.inputs("", opts).2;
        let peak = self.peaks.get(&speaker).copied().unwrap_or(TYPICAL_PEAK);
        Ok(PieceStream { z, channels, frames, g, plan, next_chunk: 0, done_frames: 0, whole: None, speaker, peak, heard: 0.0 })
    }

    /// The next chunk of audio in [-1, 1], or `None` when the stream is finished.
    ///
    /// Loudness: a whole utterance is scaled to its peak, which a stream does
    /// not know yet. It starts from the usual peak of this speaker's
    /// utterances and eases the gain down inside a chunk that is louder.
    pub fn stream_next(&mut self, s: &mut PieceStream) -> Result<Option<Vec<f32>>, BackendError> {
        if let Some(audio) = s.whole.take() {
            return Ok((!audio.is_empty()).then_some(audio));
        }
        let Some(&len) = s.plan.get(s.next_chunk) else { return Ok(None) };
        let (from, to) = (s.done_frames, (s.done_frames + len).min(s.frames));
        let mut audio = self.decode(&s.z, s.channels, from, to, &s.g)?;
        s.next_chunk += 1;
        s.done_frames = to;
        let old = 0.95 / s.peak;
        let peak = audio.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        s.heard = s.heard.max(peak);
        if s.next_chunk >= s.plan.len() {
            self.note_peak(s.speaker, s.heard.max(0.01));
        }
        if peak > s.peak {
            s.peak = peak;
            let new = 0.95 / peak;
            // Reach the lower gain by the first sample that would clip.
            let at = audio.iter().position(|&x| x.abs() * old > 0.95).unwrap_or(0).max(1);
            for (i, x) in audio.iter_mut().enumerate() {
                *x *= if i < at { old + (new - old) * (i as f32 / at as f32) } else { new };
            }
        } else {
            audio.iter_mut().for_each(|x| *x *= old);
        }
        Ok(Some(audio))
    }

    fn note_peak(&mut self, speaker: i64, peak: f32) {
        self.peaks.entry(speaker).and_modify(|p| *p = 0.5 * *p + 0.5 * peak).or_insert(peak);
    }

    fn inputs(&self, phonemes: &str, opts: &SynthOptions) -> (Vec<i64>, Vec<f32>, i64) {
        let ids = self.config.ids(phonemes);
        let speed = if opts.speed.is_finite() { opts.speed.clamp(0.5, 2.0) } else { 1.0 };
        let scales = vec![self.config.noise_scale, self.config.length_scale / speed, self.config.noise_w];
        let sid = opts.speaker.unwrap_or(0).min(self.config.speakers.len().saturating_sub(1)) as i64;
        (ids, scales, sid)
    }

    /// One-file voice: phonemes → raw audio.
    fn run_whole(&mut self, phonemes: &str, opts: &SynthOptions) -> Result<Vec<f32>, BackendError> {
        let inf = |e: ort::Error| BackendError::Inference(e.to_string());
        let (ids, scales, sid) = self.inputs(phonemes, opts);
        let n = ids.len();
        let multi = self.multi_speaker;
        let stop = self.stop.clone();
        let Model::Whole(session) = &mut self.model else { unreachable!("run_whole on a split voice") };
        let input = Tensor::from_array(([1usize, n], ids)).map_err(inf)?;
        let lengths = Tensor::from_array(([1usize], vec![n as i64])).map_err(inf)?;
        let scales = Tensor::from_array(([3usize], scales)).map_err(inf)?;
        let outputs = if multi {
            let sid = Tensor::from_array(([1usize], vec![sid])).map_err(inf)?;
            run(session, ort::inputs!["input" => input, "input_lengths" => lengths, "scales" => scales, "sid" => sid], &stop).map_err(inf)?
        } else {
            run(session, ort::inputs!["input" => input, "input_lengths" => lengths, "scales" => scales], &stop).map_err(inf)?
        };
        let (_, audio) = outputs[0].try_extract_tensor::<f32>().map_err(inf)?;
        Ok(audio.to_vec())
    }

    /// Text half: phonemes → (`z`, channels, frames, `g`).
    fn encode(&mut self, phonemes: &str, opts: &SynthOptions) -> Result<(Vec<f32>, usize, usize, Vec<f32>), BackendError> {
        let inf = |e: ort::Error| BackendError::Inference(e.to_string());
        let (ids, scales, sid) = self.inputs(phonemes, opts);
        let n = ids.len();
        let multi = self.multi_speaker;
        let stop = self.stop.clone();
        let Model::Split { encoder, .. } = &mut self.model else { unreachable!("encode on a one-file voice") };
        let input = Tensor::from_array(([1usize, n], ids)).map_err(inf)?;
        let lengths = Tensor::from_array(([1usize], vec![n as i64])).map_err(inf)?;
        let scales = Tensor::from_array(([3usize], scales)).map_err(inf)?;
        let outputs = if multi {
            let sid = Tensor::from_array(([1usize], vec![sid])).map_err(inf)?;
            run(encoder, ort::inputs!["input" => input, "input_lengths" => lengths, "scales" => scales, "sid" => sid], &stop).map_err(inf)?
        } else {
            run(encoder, ort::inputs!["input" => input, "input_lengths" => lengths, "scales" => scales], &stop).map_err(inf)?
        };
        let (shape, z) = outputs["z"].try_extract_tensor::<f32>().map_err(inf)?;
        let (_, g) = outputs["g"].try_extract_tensor::<f32>().map_err(inf)?;
        if shape.len() != 3 || shape[0] != 1 {
            return Err(BackendError::Inference(format!("voice encoder: unexpected z shape {shape:?}")));
        }
        Ok((z.to_vec(), shape[1] as usize, shape[2] as usize, g.to_vec()))
    }

    /// Vocoder half: the audio of frames `from..to` of `z`, made in runs of at
    /// most [`MAX_RUN`] frames, each with [`CONTEXT`] frames of `z` either side.
    fn decode(&mut self, z: &[f32], channels: usize, from: usize, to: usize, g: &[f32]) -> Result<Vec<f32>, BackendError> {
        let frames = z.len().checked_div(channels).unwrap_or(0);
        let to = to.min(frames);
        let mut audio = Vec::with_capacity(to.saturating_sub(from) * HOP);
        let mut at = from;
        for len in runs(to.saturating_sub(from)) {
            let end = at + len;
            audio.extend(self.decode_run(z, channels, at.saturating_sub(CONTEXT), (end + CONTEXT).min(frames), at, end, g)?);
            at = end;
        }
        Ok(audio)
    }

    /// One vocoder run on frames `lo..hi` of `z`; returns the audio of frames
    /// `from..to` (`lo <= from <= to <= hi`; the rest is context).
    #[allow(clippy::too_many_arguments)]
    fn decode_run(&mut self, z: &[f32], channels: usize, lo: usize, hi: usize, from: usize, to: usize, g: &[f32]) -> Result<Vec<f32>, BackendError> {
        let inf = |e: ort::Error| BackendError::Inference(e.to_string());
        let frames = z.len().checked_div(channels).unwrap_or(0);
        if hi <= lo || hi > frames {
            return Ok(Vec::new());
        }
        let n = hi - lo;
        let mut part = Vec::with_capacity(channels * n);
        for c in 0..channels {
            part.extend_from_slice(&z[c * frames + lo..c * frames + hi]);
        }
        let stop = self.stop.clone();
        let Model::Split { decoder, .. } = &mut self.model else { unreachable!("decode on a one-file voice") };
        let zt = Tensor::from_array(([1usize, channels, n], part)).map_err(inf)?;
        let gt = Tensor::from_array(([1usize, g.len(), 1usize], g.to_vec())).map_err(inf)?;
        let t0 = std::time::Instant::now();
        let audio = {
            let outputs = run(decoder, ort::inputs!["z" => zt, "g" => gt], &stop).map_err(inf)?;
            let (_, audio) = outputs[0].try_extract_tensor::<f32>().map_err(inf)?;
            let (a, b) = ((from - lo) * HOP, ((to - lo) * HOP).min(audio.len()));
            audio.get(a..b).unwrap_or(&[]).to_vec()
        };
        // The first run of a voice also sets up ONNX Runtime's buffers, so it
        // reads a little slow: an estimate on the safe side.
        let cost = t0.elapsed().as_secs_f32() / n as f32;
        self.frame_cost = Some(self.frame_cost.map_or(cost, |old| 0.5 * old + 0.5 * cost));
        Ok(audio)
    }
}

/// `<name>.onnx` → its two-file form, if both files are there.
fn split_files(onnx: &Path) -> Option<(PathBuf, PathBuf)> {
    let stem = onnx.to_str()?.strip_suffix(".onnx")?;
    let (enc, dec) = (PathBuf::from(format!("{stem}.encoder.onnx")), PathBuf::from(format!("{stem}.decoder.onnx")));
    (enc.is_file() && dec.is_file()).then_some((enc, dec))
}

fn resolve(path: &Path) -> Result<PathBuf, BackendError> {
    if !path.is_dir() {
        return Ok(path.to_path_buf());
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(path)
        .map_err(|e| BackendError::ModelLoad(format!("{}: {e}", path.display())))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "onnx"))
        // The two halves of a voice count as the voice `<name>.onnx`.
        .filter_map(|p| {
            let s = p.to_str()?;
            Some(match s.strip_suffix(".encoder.onnx").or_else(|| s.strip_suffix(".decoder.onnx")) {
                Some(stem) => PathBuf::from(format!("{stem}.onnx")),
                None => p,
            })
        })
        .collect();
    found.sort();
    found.dedup();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(BackendError::ModelLoad(format!("{}: no .onnx voice found", path.display()))),
        _ => Err(BackendError::ModelLoad(format!("{}: several .onnx files; pass one", path.display()))),
    }
}

/// Every run of a voice goes through its own run options: the arena setting of
/// [`crate::backend::fastconformer::run_options`], and terminable by [`Stopper`].
fn run<'s, const N: usize>(
    session: &'s mut ort::session::Session,
    inputs: impl Into<ort::session::SessionInputs<'s, 's, N>>,
    stop: &'s Stopper,
) -> ort::Result<ort::session::SessionOutputs<'s>> {
    session.run_with_options(inputs, stop.run_options())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_reaches_only_the_request_it_names() {
        crate::backend::fastconformer::ensure_runtime().unwrap();
        let s = Stopper::new().unwrap();
        assert!(s.begin(1));
        s.cancel(1);
        assert!(s.is_stopped());
        // A late stop of 1 does not carry over to 2.
        assert!(s.begin(2));
        assert!(!s.is_stopped());
        s.cancel(1);
        assert!(!s.is_stopped());
        // A request stopped while it waits is stopped when it begins.
        s.cancel(4);
        assert!(s.begin(3));
        assert!(!s.is_stopped());
        assert!(!s.begin(4));
        assert!(s.is_stopped());
        assert!(s.begin(5));
        assert!(!s.is_stopped());
    }

    /// Plays `plan` at `ratio` and returns (playback start, largest wait for audio), in frames.
    fn play(plan: &[usize], ratio: f32) -> (f32, f32) {
        let total: usize = plan.iter().sum();
        let (mut now, mut done, mut start, mut starved) = (0.0f32, 0usize, 0.0f32, 0.0f32);
        for (i, &n) in plan.iter().enumerate() {
            let ctx = if i > 0 { CONTEXT } else { 0 } + if done + n < total { CONTEXT } else { 0 };
            now += ratio * ((n + ctx) as f32 + run_overlap(n));
            if i == 0 {
                start = now;
            } else {
                starved = starved.max(now - (start + done as f32));
            }
            done += n;
        }
        (start, starved)
    }

    #[test]
    fn a_piece_is_taken_up_to_the_limit_and_the_plan_stays_well_inside_it() {
        assert!(check_piece(&"ɑ".repeat(MAX_PHONEMES)).is_ok());
        assert!(matches!(check_piece(&"ɑ".repeat(MAX_PHONEMES + 1)), Err(BackendError::Input(_))));

        // The densest text there is: two phonemes a letter, a stress mark a word.
        let mut longest = 0;
        for text in ["я ".repeat(3_000), "я, ".repeat(2_000), "щ".repeat(5_000), "яя ".repeat(2_000), "ющ ящ, ".repeat(1_000)] {
            for piece in text::sentences(&text::normalize(&text), text::PIECE_CHARS) {
                longest = longest.max(text::phonemize(&piece).chars().count());
            }
        }
        assert!((400..=MAX_PHONEMES * 2 / 3).contains(&longest), "the longest planned piece has {longest} phonemes");
    }

    #[test]
    fn runs_are_equal_cover_the_frames_and_stay_within_the_limit() {
        assert_eq!(runs(0).count(), 0);
        assert_eq!(runs(1).collect::<Vec<_>>(), [1]);
        assert_eq!(runs(MAX_RUN).collect::<Vec<_>>(), [MAX_RUN]);
        assert_eq!(runs(MAX_RUN + 1).collect::<Vec<_>>(), [MAX_RUN / 2 + 1, MAX_RUN / 2]);
        for frames in (0..5_000).step_by(7) {
            let r: Vec<usize> = runs(frames).collect();
            assert_eq!(r.iter().sum::<usize>(), frames);
            assert_eq!(r.len(), frames.div_ceil(MAX_RUN), "{frames}: {r:?}");
            assert!(r.iter().all(|&n| n <= MAX_RUN) && r.iter().max().unwrap_or(&0) - r.iter().min().unwrap_or(&0) <= 1, "{frames}: {r:?}");
            assert_eq!(run_overlap(frames), (2 * CONTEXT * r.len().saturating_sub(1)) as f32);
        }
    }

    /// With the real voice (`QAZVOICE_MODELS`, laid out as for
    /// `qazvoice-ffi/tests/models.rs`); skipped without it.
    #[test]
    fn runs_give_the_audio_of_one_run_over_the_whole_sentence() {
        let Some(dir) = std::env::var_os("QAZVOICE_MODELS") else { return eprintln!("QAZVOICE_MODELS not set; skipped") };
        let mut v = Voice::load(&Path::new(&dir).join("tts-kk/voice.onnx"), 2).unwrap();
        let ph = text::phonemize("бүгін алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, сондықтан саябақта серуендеуге болады, ал ертең жаңбыр жаууы мүмкін.");
        let (z, channels, frames, g) = v.encode(&ph, &SynthOptions::default()).unwrap();
        assert!(frames > MAX_RUN + 2 * CONTEXT, "{frames} frames: one run");
        let whole = v.decode_run(&z, channels, 0, frames, 0, frames, &g).unwrap();
        let in_runs = v.decode(&z, channels, 0, frames, &g).unwrap();
        assert_eq!(in_runs.len(), whole.len());
        let diff = in_runs.iter().zip(&whole).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1e-5, "runs differ from one run by {diff}");
        // A chunk in the middle, as a stream takes it.
        let (from, to) = (40, frames - 40);
        let part = v.decode(&z, channels, from, to, &g).unwrap();
        let diff = part.iter().zip(&whole[from * HOP..to * HOP]).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert_eq!(part.len(), (to - from) * HOP);
        assert!(diff < 1e-5, "a chunk in runs differs from one run by {diff}");
    }

    #[test]
    fn chunk_plans_cover_the_utterance_and_never_starve_playback() {
        for total in [10, 40, 80, 150, 260, 400, 900, 1_300, 1_900, 3_000] {
            for ratio in [0.05, 0.2, 0.3, 0.5, 0.7, 0.9, 0.94] {
                for next in [0, total / 2, total, total * 2] {
                    let plan = plan_chunks(total, ratio, next);
                    assert_eq!(plan.iter().sum::<usize>(), total, "{total} {ratio} {next}: {plan:?}");
                    assert!(plan.len() <= 3 && plan.iter().all(|&n| n > 0), "{plan:?}");
                    let (start, starved) = play(&plan, ratio);
                    assert!(starved <= 0.01, "{total} {ratio} {next}: {plan:?} waits {starved} frames");
                    // Never later than synthesizing the whole utterance first.
                    assert!(start <= ratio * (total as f32 + run_overlap(total)) + 0.01, "{plan:?}");
                    if plan.len() > 1 {
                        // The next utterance is ready when this one has been heard (12 frames of grace).
                        let overlap: f32 = plan.iter().map(|&n| run_overlap(n)).sum();
                        let work = ratio * ((total + next + 2 * CONTEXT * (plan.len() - 1)) as f32 + overlap);
                        assert!(work <= start + total as f32 + 12.5, "{total} {ratio} {next}: {plan:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn fast_devices_start_early_and_slow_ones_do_not_stream() {
        assert_eq!(plan_chunks(260, 1.2, 0), vec![260]);
        assert_eq!(plan_chunks(260, f32::NAN, 0), vec![260]);
        assert_eq!(plan_chunks(30, 0.2, 0), vec![30]);
        let fast = plan_chunks(260, 0.3, 260);
        assert!(fast[0] <= 40, "{fast:?}");
        // 1.4× real time, more text follows: most of the wait stays at the start.
        let slow = plan_chunks(260, 0.7, 260);
        assert!(slow.len() == 1 || slow[0] > 100, "{slow:?}");
        // The same device speaking a single sentence can start much sooner.
        let single = plan_chunks(260, 0.7, 0);
        assert!(single.len() > 1 && single[0] < 150, "{single:?}");
    }
}
