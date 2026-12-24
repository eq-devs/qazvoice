//! How much memory the voice needs for a long sentence, through the C ABI
//! with the real model. Skipped unless `QAZVOICE_MODELS` is set (see
//! `models.rs`), and on anything but Linux, where `/proc` says what is resident.
//!
//! One test per file on purpose: each file is its own process, so the figure
//! is this model's alone.

mod mem;

use std::ffi::{c_char, CStr, CString};

use qazvoice::*;

/// The vocoder's working memory grows with the audio it makes in one run.
/// A sentence as long as the plan allows (about 20 s of audio) took 480 MB on
/// top of the loaded voice when decoded at once.
#[test]
fn a_long_sentence_does_not_need_more_memory_than_a_short_one() {
    let Some(dir) = std::env::var_os("QAZVOICE_MODELS").map(std::path::PathBuf::from) else {
        return eprintln!("QAZVOICE_MODELS not set; skipped");
    };
    if mem::peak_mb().is_none() {
        return eprintln!("no /proc here; skipped");
    }
    unsafe {
        let mut err: *mut c_char = std::ptr::null_mut();
        let path = CString::new(dir.join("tts-kk/voice.onnx").to_str().unwrap()).unwrap();
        let tts = qv_tts_new(path.as_ptr(), 2, &mut err);
        assert!(!tts.is_null(), "{}", CStr::from_ptr(err).to_string_lossy());
        let say = |text: &str| {
            let piece = CString::new(text).unwrap();
            let mut n = 0usize;
            let mut err: *mut c_char = std::ptr::null_mut();
            let pcm = qv_tts_synthesize(tts, piece.as_ptr(), 0, 1.0, 0, &mut n, &mut err);
            assert!(!pcm.is_null(), "{}", CStr::from_ptr(err).to_string_lossy());
            qv_pcm_free(pcm, n);
            n as f64 / 22_050.0
        };
        // The first run also sets up the runtime's buffers.
        say("сәлем");
        let loaded = mem::resident_mb().unwrap();
        mem::reset_peak();
        let long: String = "бүгін алматыда ауа райы өте жақсы болады, күн ашық, жел әлсіз, ".chars().cycle().take(280).collect();
        let secs = say(&long);
        let extra = mem::peak_mb().unwrap() - loaded;
        eprintln!("voice: {loaded:.0} MB loaded, {extra:.0} MB more at the peak of {secs:.0} s of audio");
        qv_tts_free(tts);
        assert!(secs > 15.0, "the sentence is only {secs:.1} s long");
        assert!(extra < 250.0, "{secs:.0} s of audio took {extra:.0} MB on top of the loaded voice");
    }
}
