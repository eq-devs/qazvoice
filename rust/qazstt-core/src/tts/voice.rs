//! VITS inference (Piper ONNX export): inputs `input` [1, n] i64, `input_lengths` [1],
//! `scales` [noise, length, noise_w] f32, optional `sid` [1]; output `output` f32 audio.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ort::session::{RunOptions, Session};
use ort::value::Tensor;

use super::{SynthOptions, VoiceConfig};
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
const HOP: usize = 256;
/// Frames of `z` the vocoder gets on each side of a run that does not reach
/// the end of the utterance, so that the run has the samples it would have
/// inside the whole utterance. A sample is made from 12.7 frames to each side
/// (3 in the first convolution, 7.5 in the 11-tap residual block of the first
/// stage, the rest in the upsamplers and the three later stages), so 13 are
/// enough. What remains is float rounding, which depends on the length of a
/// run and not on the context: none on x86-64 in runs of 100 frames and more,
/// 1e-4 of full scale between a short run and a long one on ARM.
const CONTEXT: usize = 13;
/// Longest run of the vocoder in frames, context included: 4.5 s of audio.
/// The vocoder's working memory grows with the run, a quarter of a megabyte
/// per frame, and its time per frame does not change, so a longer chunk is
/// made in several runs. Each cut costs the context on its two sides: a
/// sentence of 12 s peaks at 130–170 MB instead of 310 on x86-64 (210–300
/// instead of 450 on an Apple M4 Pro) for 7% more work, and one under 4.5 s
/// is made as before. `QAZVOICE_VOCODER_RUN=n` sets another limit, to compare
/// (0 = none).
const MAX_RUN: usize = 384;
/// Raw peak of an utterance, assumed for a speaker not heard yet (the voice's
/// speakers peak at 0.2–0.4). See [`Voice::stream_next`].
const TYPICAL_PEAK: f32 = 0.3;

pub struct Voice {
    model: Model,
    config: VoiceConfig,
    multi_speaker: bool,
    weights: crate::runtime::Weights,
    /// Vocoder cost in seconds per `z` frame, smoothed over recent runs.
    frame_cost: Option<f32>,
    /// Longest vocoder run in frames ([`MAX_RUN`]).
    max_run: usize,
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
        crate::runtime::ensure_runtime()?;
        let run = crate::runtime::new_run_options().map_err(|e| BackendError::ModelLoad(e.to_string()))?;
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
    pub fn is_done(&self) -> bool {
        self.whole.is_none() && self.next_chunk >= self.plan.len()
    }
}

/// In how many runs the vocoder makes a chunk of `n` frames that has
/// `context` frames of the utterance around it (0, 1 or 2 × [`CONTEXT`]).
fn runs(n: usize, context: usize, max_run: usize) -> usize {
    if n + context <= max_run {
        1
    } else {
        n.div_ceil(max_run.saturating_sub(2 * CONTEXT).max(1))
    }
}

/// Frames the vocoder works through for such a chunk: its own, its context,
/// and the context on both sides of every cut inside it.
fn work(n: usize, context: usize, max_run: usize) -> usize {
    n + context + 2 * CONTEXT * (runs(n, context, max_run) - 1)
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
fn plan_chunks(total: usize, ratio: f32, next: usize, max_run: usize) -> Vec<usize> {
    const MIN_FIRST: usize = 24; // 0.28 s: enough to fill the audio output's start buffer
    const MIN_CHUNK: usize = 16;
    const MAX_CHUNKS: usize = 3;
    const GAP: f32 = 12.0; // frames of extra silence tolerated before the next utterance
    if !(ratio > 0.0 && ratio < 0.95) || total < MIN_FIRST + MIN_CHUNK {
        return vec![total];
    }
    let (t, c) = (total as f32, CONTEXT as f32);
    let cost = |n: usize, context: usize| ratio * work(n, context, max_run) as f32;
    // All work (this utterance with its cuts, then the next one) must fit in
    // the time until this utterance has been heard: the least first chunk
    // that allows it with two cuts. The plan is checked against it below.
    let for_next = t + 3.0 * c + next as f32 - (t + GAP) / ratio;
    let mut first = MIN_FIRST.max(for_next.max(0.0).ceil() as usize);
    'first: while first + MIN_CHUNK <= total {
        let mut plan = vec![first];
        // Times in frames of audio. Playback starts when the first chunk is ready.
        let start = cost(first, CONTEXT);
        let (mut now, mut done) = (start, first);
        while done < total {
            let rest = total - done;
            let budget = start + done as f32 - now; // until playback reaches `done`
            if cost(rest, CONTEXT) <= budget {
                plan.push(rest);
                now += cost(rest, CONTEXT);
                break;
            }
            // The longest chunk that is ready in time.
            let mut take = ((budget / ratio).max(0.0) as usize).saturating_sub(2 * CONTEXT).min(rest.saturating_sub(MIN_CHUNK));
            while take >= MIN_CHUNK && cost(take, 2 * CONTEXT) > budget {
                take -= 1;
            }
            if plan.len() + 1 >= MAX_CHUNKS || take < MIN_CHUNK {
                first += 8;
                continue 'first;
            }
            plan.push(take);
            now += cost(take, 2 * CONTEXT);
            done += take;
        }
        if now + cost(next, 0) > start + t + GAP {
            first += 8;
            continue;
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
        Self::load_with(path, threads, crate::runtime::map_weights())
    }

    fn load_with(path: &Path, threads: usize, map: bool) -> Result<Self, BackendError> {
        let onnx = resolve(path)?;
        let json = PathBuf::from(format!("{}.json", onnx.display()));
        let src = std::fs::read_to_string(&json).map_err(|e| BackendError::ModelLoad(format!("{}: {e}", json.display())))?;
        let config = VoiceConfig::parse(&src).map_err(|e| BackendError::ModelLoad(format!("{}: {e}", json.display())))?;
        let open = |path: &Path| crate::runtime::open(path, threads, crate::runtime::Tuning::Speed, map);
        let (model, multi_speaker, weights) = match split_files(&onnx) {
            Some((enc, dec)) => {
                let (encoder, weights) = open(&enc)?;
                let (decoder, _) = open(&dec)?;
                let multi = encoder.inputs().iter().any(|i| i.name() == "sid");
                (Model::Split { encoder, decoder }, multi, weights)
            }
            None => {
                let (session, weights) = open(&onnx)?;
                let multi = session.inputs().iter().any(|i| i.name() == "sid");
                (Model::Whole(session), multi, weights)
            }
        };
        let max_run = match std::env::var("QAZVOICE_VOCODER_RUN").ok().and_then(|v| v.parse().ok()) {
            Some(0) => usize::MAX,
            Some(n) => usize::max(n, 4 * CONTEXT),
            None => MAX_RUN,
        };
        Ok(Self { model, config, multi_speaker, weights, frame_cost: None, max_run, peaks: Default::default(), stop: Stopper::new()? })
    }

    /// Stops this voice's runs from another thread (see [`Stopper`]).
    pub fn stopper(&self) -> Stopper {
        self.stop.clone()
    }

    /// Whether the voice's weights are mapped from its files instead of
    /// copied into memory.
    pub fn weights_mapped(&self) -> bool {
        self.weights == crate::runtime::Weights::Mapped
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

    /// One sentence of Piper phonemes → audio in [-1, 1].
    pub fn synthesize_phonemes(&mut self, phonemes: &str, opts: &SynthOptions) -> Result<Vec<f32>, BackendError> {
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
            Some(cost) => plan_chunks(frames, cost / frame_sec * 1.4, (frames as f32 * next_ratio.clamp(0.0, 4.0)) as usize, self.max_run),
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
    /// most `max_run` frames ([`MAX_RUN`]), each with its context.
    fn decode(&mut self, z: &[f32], channels: usize, from: usize, to: usize, g: &[f32]) -> Result<Vec<f32>, BackendError> {
        let frames = z.len().checked_div(channels).unwrap_or(0);
        let to = to.min(frames);
        if to <= from {
            return Ok(Vec::new());
        }
        let context = if from > 0 { CONTEXT } else { 0 } + if to < frames { CONTEXT } else { 0 };
        let per = (to - from).div_ceil(runs(to - from, context, self.max_run));
        let mut audio = Vec::with_capacity((to - from) * HOP);
        for at in (from..to).step_by(per) {
            let end = (at + per).min(to);
            let (lo, hi) = (at.saturating_sub(CONTEXT), (end + CONTEXT).min(frames));
            self.run_vocoder(z, channels, frames, lo, hi, at, end, g, &mut audio)?;
        }
        Ok(audio)
    }

    /// One vocoder run on frames `lo..hi` of `z`; adds the audio of frames
    /// `from..to` (`lo <= from <= to <= hi`; the rest is context) to `audio`.
    #[allow(clippy::too_many_arguments)]
    fn run_vocoder(&mut self, z: &[f32], channels: usize, frames: usize, lo: usize, hi: usize, from: usize, to: usize, g: &[f32], audio: &mut Vec<f32>) -> Result<(), BackendError> {
        let inf = |e: ort::Error| BackendError::Inference(e.to_string());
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
        {
            let outputs = run(decoder, ort::inputs!["z" => zt, "g" => gt], &stop).map_err(inf)?;
            let (_, samples) = outputs[0].try_extract_tensor::<f32>().map_err(inf)?;
            let (a, b) = ((from - lo) * HOP, ((to - lo) * HOP).min(samples.len()));
            audio.extend_from_slice(samples.get(a..b).unwrap_or(&[]));
        }
        // The first run of a voice also sets up ONNX Runtime's buffers, so it
        // reads a little slow: an estimate on the safe side.
        let cost = t0.elapsed().as_secs_f32() / n as f32;
        self.frame_cost = Some(self.frame_cost.map_or(cost, |old| 0.5 * old + 0.5 * cost));
        Ok(())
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
/// [`crate::runtime::run_options`], and terminable by [`Stopper`].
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

    /// Plays `plan` at `ratio` and returns (playback start, largest wait for
    /// audio, when the last chunk is ready), in frames.
    fn play(plan: &[usize], ratio: f32, max_run: usize) -> (f32, f32, f32) {
        let total: usize = plan.iter().sum();
        let (mut now, mut done, mut start, mut starved) = (0.0f32, 0usize, 0.0f32, 0.0f32);
        for (i, &n) in plan.iter().enumerate() {
            let ctx = if i > 0 { CONTEXT } else { 0 } + if done + n < total { CONTEXT } else { 0 };
            now += ratio * work(n, ctx, max_run) as f32;
            if i == 0 {
                start = now;
            } else {
                starved = starved.max(now - (start + done as f32));
            }
            done += n;
        }
        (start, starved, now)
    }

    #[test]
    fn chunk_plans_cover_the_utterance_and_never_starve_playback() {
        for max_run in [MAX_RUN, 128, usize::MAX] {
            for total in [10, 40, 80, 150, 260, 400, 900, 1400] {
                for ratio in [0.05, 0.2, 0.3, 0.5, 0.7, 0.9, 0.94] {
                    for next in [0, total / 2, total, total * 2] {
                        let plan = plan_chunks(total, ratio, next, max_run);
                        let case = format!("{max_run} {total} {ratio} {next}: {plan:?}");
                        assert_eq!(plan.iter().sum::<usize>(), total, "{case}");
                        assert!(plan.len() <= 3 && plan.iter().all(|&n| n > 0), "{case}");
                        let (start, starved, ready) = play(&plan, ratio, max_run);
                        assert!(starved <= 0.01, "{case} waits {starved} frames");
                        // Never later than synthesizing the whole utterance first.
                        assert!(start <= ratio * work(total, 0, max_run) as f32 + 0.01, "{case}");
                        if plan.len() > 1 {
                            // The next utterance is ready when this one has been heard (12 frames of grace).
                            let next_ready = ready + ratio * work(next, 0, max_run) as f32;
                            assert!(next_ready <= start + total as f32 + 12.5, "{case}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_long_chunk_is_made_in_runs_of_bounded_length() {
        // Up to the limit, one run; context counts.
        assert_eq!(runs(MAX_RUN, 0, MAX_RUN), 1);
        assert_eq!(runs(MAX_RUN + 1, 0, MAX_RUN), 2);
        assert_eq!(runs(MAX_RUN - CONTEXT, CONTEXT, MAX_RUN), 1);
        assert_eq!(runs(MAX_RUN - CONTEXT + 1, CONTEXT, MAX_RUN), 2);
        assert_eq!(runs(100_000, 0, usize::MAX), 1);
        // 13 s of audio: four runs, 7% more work.
        assert_eq!((runs(1120, 0, MAX_RUN), work(1120, 0, MAX_RUN)), (4, 1120 + 6 * CONTEXT));
        for max_run in [4 * CONTEXT, 100, MAX_RUN] {
            for n in 1..3000 {
                for context in [0, CONTEXT, 2 * CONTEXT] {
                    // As `Voice::decode` cuts it.
                    let k = runs(n, context, max_run);
                    let longest = if k == 1 { n + context } else { n.div_ceil(k) + 2 * CONTEXT };
                    assert!(longest <= max_run, "{n} frames, {context} of context, limit {max_run}: a run of {longest}");
                    assert!(k == 1 || n.div_ceil(k - 1) + 2 * CONTEXT > max_run || k == 2, "{n} {context} {max_run}: {k} runs");
                }
            }
        }
    }

    /// With the real voice (`QAZVOICE_MODELS`), its random variation turned
    /// off: mapped weights give the very samples that copied weights give,
    /// and a stream gives the samples of the whole utterance (to within
    /// float rounding: where it is cut depends on how fast the device is).
    #[test]
    fn mapped_weights_and_streams_give_the_same_audio() {
        let Some(dir) = std::env::var_os("QAZVOICE_MODELS") else { return eprintln!("QAZVOICE_MODELS not set; skipped") };
        let path = Path::new(&dir).join("tts-kk");
        let ph = crate::tts::text::phonemize("бүгін ауа райы жақсы, біз саябаққа барамыз.");
        let say = |map: bool| {
            let mut v = Voice::load_with(&path, 2, map).unwrap();
            assert_eq!(v.weights_mapped(), map);
            (v.config.noise_scale, v.config.noise_w) = (0.0, 0.0);
            let opts = SynthOptions { speaker: Some(3), speed: 1.0 };
            let whole = v.synthesize_phonemes(&ph, &opts).unwrap();
            let mut stream = v.stream(&ph, &opts, 0.0).unwrap();
            let mut streamed = Vec::new();
            while let Some(chunk) = v.stream_next(&mut stream).unwrap() {
                streamed.extend(chunk);
            }
            (whole, streamed)
        };
        let (mapped, copied) = (say(true), say(false));
        assert!(mapped.0.len() > 22050, "{} samples", mapped.0.len());
        assert!(mapped.0 == copied.0, "mapped and copied weights give different audio");
        for streamed in [&mapped.1, &copied.1] {
            assert_eq!(streamed.len(), mapped.0.len());
            let worst = streamed.iter().zip(&mapped.0).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
            assert!(worst < 1e-4, "a stream differs from the whole utterance by {worst}");
        }
    }

    /// With the real voice, its random variation turned off: an utterance
    /// made in several runs is the utterance made in one run. On x86-64 the
    /// samples are the very same. On ARM a long run rounds differently from
    /// a short one: nearly every sample differs, by 9e-5 at most, the same
    /// with 13 or 32 frames of context and wherever the cuts are. Too little
    /// context is another matter: 9e-4 at the cut with 10 frames, 2e-2 with 8.
    #[test]
    fn runs_give_the_audio_of_the_whole_utterance() {
        let Some(dir) = std::env::var_os("QAZVOICE_MODELS") else { return eprintln!("QAZVOICE_MODELS not set; skipped") };
        let mut v = Voice::load(&Path::new(&dir).join("tts-kk"), 2).unwrap();
        (v.config.noise_scale, v.config.noise_w) = (0.0, 0.0);
        let ph = crate::tts::text::phonemize("бүгін алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, сондықтан саябақта серуендеуге болады.");
        let opts = SynthOptions { speaker: Some(1), speed: 1.0 };
        let mut say = |max_run: usize| {
            v.max_run = max_run;
            v.synthesize_phonemes(&ph, &opts).unwrap()
        };
        let whole = say(usize::MAX);
        let frames = whole.len() / HOP;
        assert!(frames > MAX_RUN, "{frames} frames: one run");
        let allowed = if cfg!(target_arch = "x86_64") { 5e-6 } else { 5e-4 };
        for max_run in [MAX_RUN, 200, 100] {
            let cut = say(max_run);
            assert_eq!(cut.len(), whole.len());
            // The worst difference, and how far it is from where the runs were cut.
            let (mut worst, mut at, mut differ) = (0f32, 0, 0);
            for (i, (a, b)) in cut.iter().zip(&whole).enumerate() {
                let d = (a - b).abs();
                differ += usize::from(d > 0.0);
                if d > worst {
                    (worst, at) = (d, i / HOP);
                }
            }
            let per = frames.div_ceil(runs(frames, 0, max_run));
            let from_cut = (1..frames.div_ceil(per)).map(|k| at.abs_diff(k * per)).min().unwrap_or(0);
            let found = format!("runs of {max_run} frames, context {CONTEXT}: {differ} of {} samples differ, the worst by {worst:e} in frame {at} of {frames}, {from_cut} frames from a cut", cut.len());
            eprintln!("{found}");
            assert!(worst < allowed, "{found}");
        }
    }

    #[test]
    fn fast_devices_start_early_and_slow_ones_do_not_stream() {
        let plan = |total, ratio, next| plan_chunks(total, ratio, next, MAX_RUN);
        assert_eq!(plan(260, 1.2, 0), vec![260]);
        assert_eq!(plan(260, f32::NAN, 0), vec![260]);
        assert_eq!(plan(30, 0.2, 0), vec![30]);
        let fast = plan(260, 0.3, 260);
        assert!(fast[0] <= 40, "{fast:?}");
        // 1.4× real time, more text follows: most of the wait stays at the start.
        let slow = plan(260, 0.7, 260);
        assert!(slow.len() == 1 || slow[0] > 100, "{slow:?}");
        // The same device speaking a single sentence can start much sooner.
        let single = plan(260, 0.7, 0);
        assert!(single.len() > 1 && single[0] < 150, "{single:?}");
    }
}
