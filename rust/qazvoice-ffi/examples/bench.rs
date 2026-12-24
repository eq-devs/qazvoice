//! Speed, memory and accuracy of the engine, through the plugin's C ABI.
//!
//! ```text
//! bench tts <voice.onnx> [manifest]                   speed and memory of synthesis
//! bench stream <voice.onnx>                           first audio whole and streamed, underruns
//! bench stop <voice.onnx>                             how soon a stop takes effect
//! bench stt <stt-dir> <manifest>                      word error rate, speed and memory of recognition
//! bench roundtrip <voice.onnx> <stt-dir> <manifest>   synthesize, recognize back: the voice's error rate
//! bench unpack <in.zst> <out>                         speed of the model unpacker
//! ```
//!
//! Options follow as `key=value`: `threads` (4), `speaker` (0), `n` (sentences
//! of the manifest to use), `punct=<dir>`, `partial=<ms>` (ask for interim text
//! that often), `wav=<dir>` (keep the synthesized audio), `slow=<factor>`
//! (imitate a slower device), `text=<text>`, `cold=1` (drop the model files
//! from the system's file cache first; Linux and Android), `show=1` (print
//! each recognized utterance with its start and end in milliseconds).
//!
//! A manifest has one JSON object per line: `{"text"}` to synthesize,
//! `{"audio", "text"}` to recognize (`audio` a 16-bit WAV file).
//!
//! `took` is time on the clock, `cpu` the processor time of all threads
//! together (battery and heat). To compare, in the environment:
//! `QAZVOICE_MAP_WEIGHTS=0` copies the weights into memory (as 0.0.6 did),
//! `QAZVOICE_PREPACK=1` or `0` keeps or drops ONNX Runtime's second copy of
//! quantized weights in every model, `QAZVOICE_SPIN=0` makes idle threads
//! sleep instead of spin, `QAZVOICE_VOCODER_RUN=n` makes the voice's runs at
//! most `n` frames of 11.6 ms long instead of 384 (0 = whole sentences).
//!
//! `cargo run --release --example bench -- tts models/tts-kk/voice.onnx threads=2`

use std::collections::HashMap;
use std::ffi::{c_char, CStr, CString};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use qazvoice::*;
use serde_json::{json, Value};

const TEXT: &str = "Бүгін Алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, сондықтан саябақта серуендеуге болады. \
                    Ертең жаңбыр жаууы мүмкін, сондықтан қолшатыр алып шығыңыз. 2024 жылы қалада 25 мың жаңа ағаш отырғызылды.";
const LONG_PIECE: &str = "бүгін алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, сондықтан саябақта серуендеуге, \
                          балалармен ойнауға, достармен кездесуге және таудың етегіндегі көлге дейін жаяу баруға болады, \
                          ал кешке қарай салқындайды.";

fn main() {
    let args = Args::parse();
    match args.pos.first().map(String::as_str) {
        Some("tts") => tts(&args, &Memory::watch()),
        Some("stream") => stream(&args, &Memory::watch()),
        Some("stop") => stop(&args, &Memory::watch()),
        Some("stt") => stt(&args, &Memory::watch()),
        Some("roundtrip") => roundtrip(&args, &Memory::watch()),
        Some("unpack") => {
            let t = Instant::now();
            let (n, hash) = unpack::unzstd_file(args.at(1).as_ref(), args.at(2).as_ref(), 1 << 33).unwrap();
            println!("{n} bytes in {:.2}s sha256={hash}", secs(t));
        }
        _ => usage(),
    }
    leave();
}

/// On Android, ONNX Runtime 1.22 locks a mutex that is already destroyed when
/// it cleans up at the end of a process that used it, and the system aborts
/// the process after all its work ("Aborted", exit code 134). Leaving without
/// that clean-up gives the tool its true exit code.
fn leave() {
    #[cfg(target_os = "android")]
    {
        use std::io::Write;
        extern "C" {
            fn _exit(code: i32) -> !;
        }
        let _ = std::io::stdout().flush();
        unsafe { _exit(0) }
    }
}

fn usage() -> ! {
    let help: Vec<&str> = include_str!("bench.rs").lines().take_while(|l| l.starts_with("//!")).map(|l| l[3..].trim_start_matches(' ')).collect();
    eprintln!("{}", help.join("\n"));
    std::process::exit(2)
}

struct Args {
    pos: Vec<String>,
    opt: HashMap<String, String>,
}

impl Args {
    fn parse() -> Self {
        let (mut pos, mut opt) = (Vec::new(), HashMap::new());
        for a in std::env::args().skip(1) {
            match a.split_once('=') {
                Some((k, v)) if !k.contains(['/', '.']) => {
                    opt.insert(k.to_string(), v.to_string());
                }
                _ => pos.push(a),
            }
        }
        Self { pos, opt }
    }

    fn at(&self, i: usize) -> &str {
        self.pos.get(i).map(String::as_str).unwrap_or_else(|| usage())
    }

    fn get<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.opt.get(key).map_or(default, |v| v.parse().unwrap_or_else(|_| usage()))
    }

    /// The first `n` lines of the manifest at argument `i`.
    fn manifest(&self, i: usize) -> Vec<Value> {
        let src = std::fs::read_to_string(self.at(i)).unwrap_or_else(|e| panic!("{}: {e}", self.at(i)));
        src.lines().filter(|l| !l.trim().is_empty()).take(self.get("n", usize::MAX)).map(|l| serde_json::from_str(l).expect("manifest line")).collect()
    }

    /// With `cold=1`: drops the files of the model at `path` from the file cache.
    fn cold(&self, path: &str) {
        if self.get("cold", 0) == 1 {
            let path = Path::new(path);
            let dir = if path.is_dir() { path } else { path.parent().unwrap() };
            for f in std::fs::read_dir(dir).unwrap().flatten() {
                evict(&f.path());
            }
        }
    }
}

#[cfg(all(any(target_os = "linux", target_os = "android"), target_pointer_width = "64"))]
fn evict(path: &Path) {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    if let Ok(f) = std::fs::File::open(path) {
        // 4 = POSIX_FADV_DONTNEED
        unsafe { posix_fadvise(f.as_raw_fd(), 0, 0, 4) };
    }
}

#[cfg(not(all(any(target_os = "linux", target_os = "android"), target_pointer_width = "64")))]
fn evict(_: &Path) {
    eprintln!("cold=1 does nothing on this system");
}

fn secs(since: Instant) -> f64 {
    since.elapsed().as_secs_f64()
}

/// Processor time this process has used so far, all its threads together, in
/// seconds: what the work costs in battery and heat, whatever time it took.
#[cfg(unix)]
fn cpu() -> f64 {
    extern "C" {
        fn clock() -> std::ffi::c_long;
    }
    // POSIX: a million ticks per second.
    unsafe { clock() as f64 / 1e6 }
}

#[cfg(not(unix))]
fn cpu() -> f64 {
    0.0
}

/// Resident memory of this process in MB as (own, files): `own` is what only
/// this process holds (heap, ONNX Runtime's buffers), `files` what is mapped
/// from files (the library, mapped model weights) and can be dropped and read
/// back by the system. From `/proc`, so Linux and Android only.
fn memory() -> Option<(f64, f64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mb = |key: &str| -> Option<f64> {
        let line = status.lines().find(|l| l.starts_with(key))?;
        Some(line.split_whitespace().nth(1)?.parse::<f64>().ok()? / 1024.0)
    };
    Some((mb("RssAnon:")?, mb("RssFile:")? + mb("RssShmem:").unwrap_or(0.0)))
}

/// Samples the process's own memory while the benchmark runs.
struct Memory {
    /// The highest sample so far, in KB.
    peak: Arc<AtomicU64>,
}

impl Memory {
    fn watch() -> Self {
        let peak = Arc::new(AtomicU64::new(0));
        let seen = peak.clone();
        std::thread::spawn(move || loop {
            seen.fetch_max(memory().map_or(0, |m| (m.0 * 1024.0) as u64), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(5));
        });
        Self { peak }
    }

    /// Call while the models are still loaded.
    fn report(&self) {
        match memory() {
            Some((own, files)) => {
                let peak = (self.peak.load(Ordering::Relaxed) as f64 / 1024.0).max(own);
                println!("memory: own {own:.0} MB with the models loaded, {peak:.0} MB at its peak; mapped files {files:.0} MB");
            }
            None => println!("memory: not measured on this system"),
        }
    }
}

// ───────────────────────────── the C ABI, safely ─────────────────────────────

fn take(p: *mut c_char) -> String {
    assert!(!p.is_null());
    unsafe {
        let r = CStr::from_ptr(p).to_str().unwrap().to_string();
        qv_string_free(p);
        r
    }
}

fn parsed(p: *mut c_char) -> Value {
    serde_json::from_str(&take(p)).unwrap()
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn pcm(p: *mut i16, n: usize, err: *mut c_char) -> Result<Vec<i16>, String> {
    if p.is_null() {
        return if err.is_null() { Ok(Vec::new()) } else { Err(take(err)) };
    }
    unsafe {
        let v = std::slice::from_raw_parts(p, n).to_vec();
        qv_pcm_free(p, n);
        Ok(v)
    }
}

struct Tts {
    h: *mut QvTts,
    rate: f64,
    streaming: bool,
}

impl Tts {
    /// Loads the voice and does the plugin's warm-up; prints what both took.
    fn load(args: &Args, path: &str) -> Self {
        args.cold(path);
        let mut err = std::ptr::null_mut();
        let t = Instant::now();
        let h = unsafe { qv_tts_new(c(path).as_ptr(), args.get("threads", 4), &mut err) };
        assert!(!h.is_null(), "{}", take(err));
        let load = secs(t);
        let info = parsed(unsafe { qv_tts_info(h) });
        let tts = Self { h, rate: info["sample_rate"].as_f64().unwrap(), streaming: info["streaming"] == true };
        let t = Instant::now();
        tts.say("сәлем.", 0, 0).unwrap();
        println!("voice: load={load:.2}s warm_up={:.2}s threads={} {info}", secs(t), args.get("threads", 4));
        tts
    }

    fn pieces(text: &str) -> Vec<String> {
        let plan = parsed(unsafe { qv_tts_plan(c(text).as_ptr()) });
        plan.as_array().unwrap().iter().map(|p| p["piece"].as_str().unwrap().to_string()).collect()
    }

    fn say(&self, piece: &str, speaker: u32, request: u64) -> Result<Vec<i16>, String> {
        let (mut n, mut err) = (0usize, std::ptr::null_mut());
        let p = unsafe { qv_tts_synthesize(self.h, c(piece).as_ptr(), speaker, 1.0, request, &mut n, &mut err) };
        pcm(p, n, err)
    }

    fn stream(&self, piece: &str, speaker: u32, next_ratio: f32, request: u64) -> *mut QvTtsStream {
        let mut err = std::ptr::null_mut();
        let st = unsafe { qv_tts_stream_begin(self.h, c(piece).as_ptr(), speaker, 1.0, next_ratio, request, &mut err) };
        assert!(!st.is_null(), "{}", if err.is_null() { "nothing to say".into() } else { take(err) });
        st
    }

    /// The next chunk of `st` and whether it is the last; `Ok(None)` after the last.
    fn next(&self, st: *mut QvTtsStream) -> Result<Option<(Vec<i16>, bool)>, String> {
        let (mut n, mut last, mut err) = (0usize, 0i32, std::ptr::null_mut());
        let p = unsafe { qv_tts_stream_next(self.h, st, &mut n, &mut last, &mut err) };
        if p.is_null() && err.is_null() {
            return Ok(None);
        }
        pcm(p, n, err).map(|v| Some((v, last != 0)))
    }
}

impl Drop for Tts {
    fn drop(&mut self) {
        unsafe { qv_tts_free(self.h) }
    }
}

/// The recognizer, and whether to print each final text with its times.
struct Stt(*mut QvStt, bool);

impl Stt {
    fn load(args: &Args, dir: &str, mut config: Value) -> Self {
        args.cold(dir);
        config["model_path"] = dir.into();
        config["threads"] = args.get("threads", 4u32).into();
        if let Some(punct) = args.opt.get("punct") {
            args.cold(punct);
            config["punct_model_path"] = punct.as_str().into();
        }
        let mut err = std::ptr::null_mut();
        let t = Instant::now();
        let h = unsafe { qv_stt_new(c(&config.to_string()).as_ptr(), &mut err) };
        assert!(!h.is_null(), "{}", take(err));
        println!("recognizer: load={:.2}s threads={} {}", secs(t), config["threads"], take(unsafe { qv_stt_info(h) }));
        Self(h, args.get("show", 0) == 1)
    }

    fn finals(&self, v: Value, out: &mut String) {
        assert!(v.get("error").is_none(), "{v}");
        for f in v["finals"].as_array().unwrap() {
            if self.1 {
                println!("{:>7}..{:<7} {}", f["start_ms"], f["end_ms"], f["text"].as_str().unwrap());
            }
            out.push_str(f["text"].as_str().unwrap());
            out.push(' ');
        }
    }

    /// Feeds `pcm` in 100 ms steps, asking for interim text every `partial`
    /// ms of audio (0 = never); returns the text and the seconds spent on
    /// interim text.
    fn recognize(&self, pcm: &[i16], rate: u32, channels: u16, partial: u32) -> (String, f64) {
        let (mut out, mut interim, mut since) = (String::new(), 0f64, 0u32);
        for chunk in pcm.chunks(rate as usize / 10 * channels as usize) {
            self.finals(parsed(unsafe { qv_stt_feed_i16(self.0, chunk.as_ptr(), chunk.len(), rate, channels) }), &mut out);
            since += 100;
            if partial > 0 && since >= partial {
                since = 0;
                let t = Instant::now();
                take(unsafe { qv_stt_partial(self.0) });
                interim += secs(t);
            }
        }
        self.finals(parsed(unsafe { qv_stt_finish(self.0) }), &mut out);
        (out, interim)
    }
}

impl Drop for Stt {
    fn drop(&mut self) {
        unsafe { qv_stt_free(self.0) }
    }
}

// ───────────────────────────── audio files, scoring ─────────────────────────────

/// A 16-bit PCM WAV file → (interleaved samples, rate, channels).
fn read_wav(path: &str) -> (Vec<i16>, u32, u16) {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert!(b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WAVE", "{path}: not a WAV file");
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let (mut at, mut format) = (12, None);
    while at + 8 <= b.len() {
        let len = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = at + 8;
        let end = (body + len).min(b.len());
        match &b[at..at + 4] {
            b"fmt " => {
                assert!(len >= 16 && end - body >= 16 && u16_at(body + 14) == 16, "{path}: only 16-bit PCM");
                format = Some((u32::from_le_bytes(b[body + 4..body + 8].try_into().unwrap()), u16_at(body + 2)));
            }
            b"data" => {
                let (rate, channels) = format.unwrap_or_else(|| panic!("{path}: no format"));
                return (b[body..end].as_chunks::<2>().0.iter().map(|&s| i16::from_le_bytes(s)).collect(), rate, channels);
            }
            _ => {}
        }
        at = body + len + (len & 1);
    }
    panic!("{path}: no audio")
}

fn write_wav(path: &str, pcm: &[i16], rate: u32) {
    let data = pcm.len() as u32 * 2;
    let mut b = Vec::with_capacity(44 + data as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    // Chunk size 16; PCM, mono; rate; bytes per second; 2 bytes per frame, 16 bits.
    for v in [16u32, 1 | 1 << 16, rate, rate * 2, 2 | 16 << 16] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    b.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    std::fs::write(path, b).unwrap_or_else(|e| panic!("{path}: {e}"));
}

fn words(text: &str) -> Vec<String> {
    let plain: String = text.to_lowercase().chars().map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' }).collect();
    plain.split_whitespace().map(String::from).collect()
}

/// Word edits (substitutions, insertions, deletions) from `a` to `b`.
fn edits(a: &[String], b: &[String]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + (a[i - 1] != b[j - 1]) as usize);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Word error rate over many sentences.
#[derive(Default)]
struct Wer {
    edits: usize,
    words: usize,
}

impl Wer {
    fn add(&mut self, reference: &str, heard: &str) {
        let (r, h) = (words(reference), words(heard));
        self.edits += edits(&r, &h);
        self.words += r.len();
    }

    fn percent(&self) -> f64 {
        100.0 * self.edits as f64 / self.words.max(1) as f64
    }
}

// ───────────────────────────── commands ─────────────────────────────

fn tts(args: &Args, memory: &Memory) {
    let voice = Tts::load(args, args.at(1));
    let texts: Vec<String> = match args.pos.get(2) {
        Some(_) => args.manifest(2).iter().map(|v| v["text"].as_str().unwrap().to_string()).collect(),
        None => vec![args.get("text", TEXT.to_string())],
    };
    let speaker = args.get("speaker", 0);
    let (mut first, mut samples) = (None, 0usize);
    let (t, c) = (Instant::now(), cpu());
    for (k, text) in texts.iter().enumerate() {
        let mut all = Vec::new();
        for piece in Tts::pieces(text) {
            all.extend(voice.say(&piece, speaker, 0).unwrap());
            first.get_or_insert_with(|| secs(t));
        }
        samples += all.len();
        if let Some(dir) = args.opt.get("wav") {
            write_wav(&format!("{dir}/{k:02}.wav"), &all, voice.rate as u32);
        }
    }
    let (took, used, audio) = (secs(t), cpu() - c, samples as f64 / voice.rate);
    println!(
        "synthesis: first_audio={:.2}s audio={audio:.1}s took={took:.2}s cpu={used:.2}s speed={:.1}x real time",
        first.unwrap_or(0.0),
        audio / took
    );
    memory.report();
}

/// For each piece of the text, whole and as a stream: when audio is first
/// there, the chunk sizes, and whether a player started on the first chunk
/// would have run out of audio. `slow` stretches the measured times: the
/// chunks are planned for the speed the voice measured, so this shows the
/// plan's margin.
fn stream(args: &Args, memory: &Memory) {
    let voice = Tts::load(args, args.at(1));
    let slow: f64 = args.get("slow", 1.0);
    let pieces = Tts::pieces(&args.get("text", TEXT.to_string()));
    let peak = |pcm: &[i16]| pcm.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0);
    for speaker in 0..2u32 {
        for (i, piece) in pieces.iter().enumerate() {
            let t = Instant::now();
            let whole = voice.say(piece, speaker, 0).unwrap();
            let whole_at = secs(t) * slow;
            let next_ratio = pieces.get(i + 1).map_or(0.0, |next| next.chars().count() as f32 / piece.chars().count() as f32);
            let t = Instant::now();
            let st = voice.stream(piece, speaker, next_ratio, 0);
            let (mut first, mut heard, mut starved, mut chunks, mut loudest, mut total) = (0f64, 0f64, 0f64, Vec::new(), 0u16, 0usize);
            while let Some((pcm, last)) = voice.next(st).unwrap() {
                let now = secs(t) * slow;
                if chunks.is_empty() {
                    first = now;
                } else {
                    starved = starved.max(now - (first + heard));
                }
                heard += pcm.len() as f64 / voice.rate;
                loudest = loudest.max(peak(&pcm));
                chunks.push(pcm.len() / 256);
                total += pcm.len();
                if last {
                    break;
                }
            }
            let done = secs(t) * slow;
            unsafe { qv_tts_stream_free(st) };
            println!(
                "speaker {speaker} piece {i}: {heard:.2}s of audio; whole first_audio={whole_at:.2}s peak={}; stream first_audio={first:.2}s done={done:.2}s chunks={chunks:?} peak={loudest} {} (frames: whole {}, stream {})",
                peak(&whole),
                if starved > 0.0 { format!("UNDERRUN {starved:.2}s") } else { "no underrun".into() },
                whole.len() / 256,
                total / 256,
            );
        }
    }
    memory.report();
}

struct Shared<T>(T);
unsafe impl<T> Send for Shared<T> {}

/// Synthesizes one long sentence, then again while another thread stops it at
/// several points: how long the stopped call still took, against how long it
/// would have run on. Checks that the next request is not affected. With a
/// two-file voice, the same for a stream chunk.
fn stop(args: &Args, memory: &Memory) {
    let voice = Tts::load(args, args.at(1));
    let piece = args.get("text", LONG_PIECE.to_string());
    let canceller = unsafe { qv_tts_canceller(voice.h) };
    // Runs `call` while another thread stops `request` after `after`:
    // (seconds the call took, whether it failed as cancelled).
    let stopped = |request: u64, after: Duration, call: &dyn Fn() -> Result<usize, String>| -> (f64, bool) {
        let handle = Shared(canceller as *const QvTtsCanceller);
        let t = Instant::now();
        let stopper = std::thread::spawn(move || {
            let handle = handle;
            std::thread::sleep(after);
            unsafe { qv_tts_cancel(handle.0, request) };
        });
        let r = call();
        let took = secs(t);
        stopper.join().unwrap();
        (took, r.is_err_and(|e| e.contains("cancelled")))
    };
    // The voice draws its durations at random: no sentence is as long twice.
    let similar = |a: usize, b: usize| a > 0 && (a as f64 / b as f64 - 1.0).abs() < 0.25;
    let say = |request: u64| voice.say(&piece, 0, request).map(|pcm| pcm.len());

    let mut request = 1u64;
    let (mut whole, mut samples) = (f64::MAX, 0);
    for _ in 0..3 {
        let t = Instant::now();
        samples = say(request).unwrap();
        request += 1;
        whole = whole.min(secs(t));
    }
    println!("sentence: {:.2}s of audio, synthesized in {whole:.3}s", samples as f64 / voice.rate);
    println!("{:>8} {:>12} {:>14}", "stop at", "stop takes", "without stop");
    let mut worst = 0f64;
    for part in [0.1, 0.3, 0.5, 0.7, 0.9] {
        let after = Duration::from_secs_f64(whole * part);
        let (took, cancelled) = stopped(request, after, &|| say(request));
        assert!(cancelled, "request {request} was not cancelled");
        let latency = took - after.as_secs_f64();
        worst = worst.max(latency);
        println!("{:>7.0}% {:>9.1} ms {:>11.1} ms", part * 100.0, latency * 1e3, (whole - after.as_secs_f64()) * 1e3);
        // The next request is not affected, nor by a late stop of the old one.
        unsafe { qv_tts_cancel(canceller, request) };
        request += 1;
        assert!(similar(say(request).unwrap(), samples), "after a stop");
        request += 1;
    }
    println!("worst stop latency {:.1} ms", worst * 1e3);
    // A request stopped before it begins fails at once.
    unsafe { qv_tts_cancel(canceller, request) };
    let t = Instant::now();
    assert!(say(request).is_err_and(|e| e.contains("cancelled")));
    println!("stopped before it began: {:.1} ms", secs(t) * 1e3);
    request += 1;

    if voice.streaming {
        let first_chunk = |request: u64| -> Result<usize, String> {
            let st = voice.stream(&piece, 0, 0.0, request);
            let r = voice.next(st).map(|chunk| chunk.map_or(0, |(pcm, _)| pcm.len()));
            unsafe { qv_tts_stream_free(st) };
            r
        };
        let mut first = f64::MAX;
        for _ in 0..3 {
            let t = Instant::now();
            first_chunk(request).unwrap();
            request += 1;
            first = first.min(secs(t));
        }
        let after = Duration::from_secs_f64(first * 0.3);
        let (took, cancelled) = stopped(request, after, &|| first_chunk(request));
        assert!(cancelled, "stream chunk was not cancelled");
        println!("stream chunk: {:.0} ms; stopped at 30%: stop takes {:.1} ms, without stop {:.1} ms", first * 1e3, (took - after.as_secs_f64()) * 1e3, first * 0.7e3);
        request += 1;
        assert!(similar(say(request).unwrap(), samples));
    }
    memory.report();
    drop(voice);
    // The canceller outlives the voice.
    unsafe {
        qv_tts_cancel(canceller, 999);
        qv_tts_canceller_free(canceller);
    }
    println!("ok");
}

fn stt(args: &Args, memory: &Memory) {
    let engine = Stt::load(args, args.at(1), json!({}));
    let partial = args.get("partial", 0);
    let (mut wer, mut audio, mut busy, mut used, mut interim) = (Wer::default(), 0f64, 0f64, 0f64, 0f64);
    for line in args.manifest(2) {
        let (pcm, rate, channels) = read_wav(line["audio"].as_str().unwrap());
        audio += pcm.len() as f64 / (rate as f64 * channels as f64);
        let (t, c) = (Instant::now(), cpu());
        let (heard, spent) = engine.recognize(&pcm, rate, channels, partial);
        busy += secs(t);
        used += cpu() - c;
        interim += spent;
        wer.add(line["text"].as_str().unwrap(), &heard);
    }
    println!(
        "recognition: audio={audio:.1}s WER={:.2}% took={busy:.2}s cpu={used:.2}s speed={:.0}x real time interim_text={interim:.2}s",
        wer.percent(),
        audio / busy
    );
    memory.report();
}

/// Reference = what the voice was asked to say (numbers already spelled out).
fn roundtrip(args: &Args, memory: &Memory) {
    let voice = Tts::load(args, args.at(1));
    let engine = Stt::load(args, args.at(2), json!({"numbers_to_digits": false}));
    let (speaker, rate) = (args.get("speaker", 0), voice.rate as usize);
    let (mut wer, mut synth, mut audio) = (Wer::default(), 0f64, 0f64);
    for (k, line) in args.manifest(3).iter().enumerate() {
        let mut pcm = vec![0i16; rate / 2];
        let mut spoken = String::new();
        let t = Instant::now();
        for piece in Tts::pieces(line["text"].as_str().unwrap()) {
            pcm.extend(voice.say(&piece, speaker, 0).unwrap());
            pcm.extend(std::iter::repeat_n(0, rate / 4));
            spoken.push_str(&piece);
            spoken.push(' ');
        }
        synth += secs(t);
        pcm.extend(std::iter::repeat_n(0, rate));
        audio += pcm.len() as f64 / voice.rate;
        if let Some(dir) = args.opt.get("wav") {
            write_wav(&format!("{dir}/{k:02}.wav"), &pcm, rate as u32);
        }
        wer.add(&spoken, &engine.recognize(&pcm, rate as u32, 1, 0).0);
    }
    println!("round trip: audio={audio:.1}s synthesis took={synth:.1}s speed={:.1}x real time WER={:.2}%", audio / synth, wer.percent());
    memory.report();
}
