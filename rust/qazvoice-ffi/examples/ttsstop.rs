//! Stop latency through the C ABI: `ttsstop <voice.onnx> <threads>`.
//!
//! Synthesizes one long sentence whole, then again, stopping it with
//! `qv_tts_cancel` from another thread at several points. Prints how long the
//! stopped call still took (with the stop) and how long it would have run on
//! without it (what a stop waited for before 0.0.6), and checks that the next
//! request is not affected. With a two-file voice it does the same for a
//! stream chunk.
use std::ffi::{c_char, CStr, CString};
use std::time::{Duration, Instant};

use qazvoice::*;

fn s(p: *mut c_char) -> String {
    unsafe {
        let r = CStr::from_ptr(p).to_str().unwrap().to_string();
        qv_string_free(p);
        r
    }
}

struct Ptr<T>(T);
unsafe impl<T> Send for Ptr<T> {}

/// Runs `call` while another thread cancels `request` after `after`; returns
/// (seconds the call took, whether it failed as cancelled).
fn stopped(c: *const QvTtsCanceller, request: u64, after: Duration, call: impl FnOnce() -> Option<String>) -> (f64, bool) {
    let cc = Ptr(c);
    let t0 = Instant::now();
    let th = std::thread::spawn(move || {
        let cc = cc;
        std::thread::sleep(after);
        unsafe { qv_tts_cancel(cc.0, request) };
    });
    let err = call();
    let took = t0.elapsed().as_secs_f64();
    th.join().unwrap();
    (took, err.is_some_and(|e| e.contains("cancelled")))
}

/// The voice draws its durations at random: the same sentence is never
/// exactly as long twice.
fn similar(a: usize, b: usize) -> bool {
    a > 0 && (a as f64 / b as f64 - 1.0).abs() < 0.25
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let threads: u32 = a[2].parse().unwrap();
    let text = std::env::var("QV_TEXT").unwrap_or_else(|_| {
        "бүгін алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, сондықтан саябақта серуендеуге, \
         балалармен ойнауға, достармен кездесуге және таудың етегіндегі көлге дейін жаяу баруға болады, \
         ал кешке қарай салқындайды."
            .into()
    });
    let piece = CString::new(text).unwrap();
    let mut err: *mut c_char = std::ptr::null_mut();
    let path = CString::new(a[1].clone()).unwrap();
    let h = unsafe { qv_tts_new(path.as_ptr(), threads, &mut err) };
    assert!(!h.is_null(), "{}", s(err));
    let c = unsafe { qv_tts_canceller(h) };
    let mut req = 0u64;
    let synth = |req: u64| -> (usize, Option<String>) {
        let (mut n, mut err): (usize, *mut c_char) = (0, std::ptr::null_mut());
        let p = unsafe { qv_tts_synthesize(h, piece.as_ptr(), 0, 1.0, req, &mut n, &mut err) };
        if p.is_null() {
            return (0, (!err.is_null()).then(|| s(err)));
        }
        unsafe { qv_pcm_free(p, n) };
        (n, None)
    };
    // Warm-up, then the time of the whole sentence.
    synth(req);
    req += 1;
    let mut whole = f64::MAX;
    let mut samples = 0;
    for _ in 0..3 {
        let t0 = Instant::now();
        let (n, e) = synth(req);
        req += 1;
        assert!(e.is_none() && n > 0, "{e:?}");
        samples = n;
        whole = whole.min(t0.elapsed().as_secs_f64());
    }
    println!("sentence: {:.2} s of audio, synthesized in {:.3} s", samples as f64 / 22050.0, whole);
    println!("{:>8} {:>12} {:>14}", "stop at", "stop takes", "without stop");
    let mut worst: f64 = 0.0;
    for frac in [0.1, 0.3, 0.5, 0.7, 0.9] {
        let after = Duration::from_secs_f64(whole * frac);
        let r = req;
        req += 1;
        let (took, cancelled) = stopped(c, r, after, || synth(r).1);
        assert!(cancelled, "request {r} was not cancelled");
        let latency = took - after.as_secs_f64();
        worst = worst.max(latency);
        println!("{:>7.0}% {:>9.1} ms {:>11.1} ms", frac * 100.0, latency * 1e3, (whole - after.as_secs_f64()) * 1e3);
        // The next request is not affected, nor by a late stop of the old one.
        unsafe { qv_tts_cancel(c, r) };
        let (n, e) = synth(req);
        req += 1;
        assert!(e.is_none() && similar(n, samples), "after a stop: {e:?} {n}");
    }
    println!("worst stop latency {:.1} ms", worst * 1e3);
    // A request stopped before it begins fails at once.
    let r = req;
    req += 1;
    unsafe { qv_tts_cancel(c, r) };
    let t0 = Instant::now();
    let (_, e) = synth(r);
    assert!(e.is_some_and(|e| e.contains("cancelled")));
    println!("stopped before it began: {:.1} ms", t0.elapsed().as_secs_f64() * 1e3);

    let info = s(unsafe { qv_tts_info(h) });
    if info.contains("\"streaming\":true") {
        // A stream: stop during the first chunk.
        let mut first = f64::MAX;
        for _ in 0..3 {
            let mut err = std::ptr::null_mut();
            let st = unsafe { qv_tts_stream_begin(h, piece.as_ptr(), 0, 1.0, 0.0, req, &mut err) };
            req += 1;
            assert!(!st.is_null());
            let (mut n, mut last) = (0usize, 0i32);
            let t0 = Instant::now();
            let p = unsafe { qv_tts_stream_next(h, st, &mut n, &mut last, &mut err) };
            first = first.min(t0.elapsed().as_secs_f64());
            unsafe { qv_pcm_free(p, n) };
            unsafe { qv_tts_stream_free(st) };
        }
        let r = req;
        req += 1;
        let mut err = std::ptr::null_mut();
        let st = Ptr(unsafe { qv_tts_stream_begin(h, piece.as_ptr(), 0, 1.0, 0.0, r, &mut err) });
        let after = Duration::from_secs_f64(first * 0.3);
        let (took, cancelled) = stopped(c, r, after, || {
            let st = st;
            let (mut n, mut last, mut err) = (0usize, 0i32, std::ptr::null_mut());
            let p = unsafe { qv_tts_stream_next(h, st.0, &mut n, &mut last, &mut err) };
            unsafe { qv_tts_stream_free(st.0) };
            if p.is_null() {
                (!err.is_null()).then(|| s(err))
            } else {
                unsafe { qv_pcm_free(p, n) };
                None
            }
        });
        assert!(cancelled, "stream chunk was not cancelled");
        println!(
            "stream chunk: {:.0} ms; stopped at 30%: stop takes {:.1} ms, without stop {:.1} ms",
            first * 1e3,
            (took - after.as_secs_f64()) * 1e3,
            first * 0.7e3
        );
        let (n, e) = synth(req);
        assert!(e.is_none() && similar(n, samples));
    }
    unsafe { qv_tts_free(h) };
    // The canceller outlives the voice.
    unsafe { qv_tts_cancel(c, 999) };
    unsafe { qv_tts_canceller_free(c) };
    println!("ok");
}
