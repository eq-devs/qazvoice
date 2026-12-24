//! `QAZSTT_CPU_ARENA=0` (ONNX Runtime's CPU arena off) with the real voice,
//! through the C ABI. Skipped unless `QAZVOICE_MODELS` is set (see `models.rs`).
//!
//! Its own file, so its own process: the switch is read when the first session
//! is made, and must not reach the other tests.

use std::ffi::{c_char, CStr, CString};

use qazvoice::*;

/// Without the arena there is nothing to shrink after a run. Asking ONNX
/// Runtime to shrink it anyway made every run fail ("not an arena based
/// allocator"), so the switch turned the engine off instead of the arena.
#[test]
fn the_voice_speaks_with_the_arena_off() {
    let Some(dir) = std::env::var_os("QAZVOICE_MODELS").map(std::path::PathBuf::from) else {
        return eprintln!("QAZVOICE_MODELS not set; skipped");
    };
    std::env::set_var("QAZSTT_CPU_ARENA", "0");
    unsafe {
        let mut err: *mut c_char = std::ptr::null_mut();
        let path = CString::new(dir.join("tts-kk/voice.onnx").to_str().unwrap()).unwrap();
        let tts = qv_tts_new(path.as_ptr(), 2, &mut err);
        assert!(!tts.is_null(), "{}", CStr::from_ptr(err).to_string_lossy());
        let piece = CString::new("сәлем").unwrap();
        let mut n = 0usize;
        let mut err: *mut c_char = std::ptr::null_mut();
        let pcm = qv_tts_synthesize(tts, piece.as_ptr(), 0, 1.0, 0, &mut n, &mut err);
        assert!(!pcm.is_null(), "{}", CStr::from_ptr(err).to_string_lossy());
        assert!(n > 2_000, "{n} samples");
        qv_pcm_free(pcm, n);
        qv_tts_free(tts);
    }
}
