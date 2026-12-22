//! Streaming TTS through the C ABI: `ttsstream <voice.onnx> <threads> [slowdown]`.
//!
//! For each piece of the text, synthesizes it whole and as a stream and prints
//! when audio is first available either way, the chunk sizes, and whether a
//! player started on the first chunk would ever have run out of audio.
//! `slowdown` (default 1) stretches the measured synthesis times to imitate a
//! slower device: the chunk plan is made for the speed the voice measured, so
//! this also shows how much margin the plan has.
use std::ffi::{c_char, CStr, CString};
use std::time::Instant;

use qazvoice::*;
use serde_json::Value;

fn s(p: *mut c_char) -> String {
    unsafe { let r = CStr::from_ptr(p).to_str().unwrap().to_string(); qv_string_free(p); r }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let threads: u32 = a[2].parse().unwrap();
    let slow: f64 = a.get(3).map(|v| v.parse().unwrap()).unwrap_or(1.0);
    let text = std::env::var("QV_TEXT").unwrap_or_else(|_| "Бүгін Алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, сондықтан саябақта серуендеуге болады. Ертең жаңбыр жаууы мүмкін, сондықтан қолшатыр алып шығыңыз. 2024 жылы қалада 25 мың жаңа ағаш отырғызылды.".into());
    let mut err: *mut c_char = std::ptr::null_mut();
    let path = CString::new(a[1].clone()).unwrap();
    let t0 = Instant::now();
    let h = unsafe { qv_tts_new(path.as_ptr(), threads, &mut err) };
    assert!(!h.is_null(), "{}", s(err));
    println!("load {:.2}s  {}", t0.elapsed().as_secs_f64(), s(unsafe { qv_tts_info(h) }));
    // The plugin's warm-up.
    let warm = CString::new("сәлем.").unwrap();
    let mut n = 0usize;
    let t = Instant::now();
    let p = unsafe { qv_tts_synthesize(h, warm.as_ptr(), 0, 1.0, 0, &mut n, &mut err) };
    unsafe { qv_pcm_free(p, n) };
    println!("warm-up {:.2}s", t.elapsed().as_secs_f64());
    let plan: Value = serde_json::from_str(&s(unsafe { qv_tts_plan(CString::new(text).unwrap().as_ptr()) })).unwrap();
    let pieces: Vec<String> = plan.as_array().unwrap().iter().map(|i| i["piece"].as_str().unwrap().to_string()).collect();
    for speaker in 0..2u32 {
        for (i, piece) in pieces.iter().enumerate() {
            let c = CString::new(piece.as_str()).unwrap();
            let t = Instant::now();
            let p = unsafe { qv_tts_synthesize(h, c.as_ptr(), speaker, 1.0, 0, &mut n, &mut err) };
            let whole = t.elapsed().as_secs_f64() * slow;
            let whole_peak = unsafe { std::slice::from_raw_parts(p, n) }.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0);
            let whole_len = n;
            unsafe { qv_pcm_free(p, n) };
            let next_ratio = pieces.get(i + 1).map_or(0.0, |nx| nx.chars().count() as f32 / piece.chars().count() as f32);
            let t = Instant::now();
            let st = unsafe { qv_tts_stream_begin(h, c.as_ptr(), speaker, 1.0, next_ratio, 0, &mut err) };
            assert!(!st.is_null());
            let (mut first, mut heard, mut starved, mut chunks, mut peak, mut total) = (0.0f64, 0.0f64, 0.0f64, Vec::new(), 0u16, 0usize);
            loop {
                let mut last = 0i32;
                let p = unsafe { qv_tts_stream_next(h, st, &mut n, &mut last, &mut err) };
                if p.is_null() { break; }
                let now = t.elapsed().as_secs_f64() * slow;
                if chunks.is_empty() { first = now; } else { starved = f64::max(starved, now - (first + heard)); }
                heard += n as f64 / 22050.0;
                peak = peak.max(unsafe { std::slice::from_raw_parts(p, n) }.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0));
                chunks.push(n / 256);
                total += n;
                unsafe { qv_pcm_free(p, n) };
                if last != 0 { break; }
            }
            let done = t.elapsed().as_secs_f64() * slow;
            unsafe { qv_tts_stream_free(st) };
            println!(
                "spk{speaker} piece{i} {:.2}s audio: whole first_audio={whole:.2}s peak={whole_peak} | stream first_audio={first:.2}s done={done:.2}s chunks={chunks:?} peak={peak} {} (frames whole {} stream {})",
                heard,
                if starved > 0.0 { format!("UNDERRUN {starved:.2}s") } else { "no underrun".into() },
                whole_len / 256, total / 256,
            );
        }
    }
    unsafe { qv_tts_free(h) };
}
