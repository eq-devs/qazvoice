//! Mapping a model's weights from its file changes nothing in what comes out:
//! the same audio through a recognizer with mapped weights and one with
//! copied weights gives the same text and times, and the punctuation model
//! the same sentence. (The voice has its own test in the core, with its
//! random variation turned off.)
//!
//! Needs the real models (`QAZVOICE_MODELS`, as `models.rs`). Alone in its
//! file, so in its own process: it switches an environment variable.

use std::ffi::{c_char, CStr, CString};

use qazvoice::*;
use serde_json::Value;

fn take(p: *mut c_char) -> Value {
    unsafe {
        let v = serde_json::from_str(CStr::from_ptr(p).to_str().unwrap()).unwrap();
        qv_string_free(p);
        v
    }
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

#[test]
fn mapped_and_copied_weights_recognize_the_same() {
    let Some(dir) = std::env::var_os("QAZVOICE_MODELS").map(std::path::PathBuf::from) else { return eprintln!("QAZVOICE_MODELS not set; skipped") };
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let mut err: *mut c_char = std::ptr::null_mut();
    unsafe {
        // Something to recognize: two sentences from the voice.
        let tts = qv_tts_new(c(&path("tts-kk/voice.onnx")).as_ptr(), 4, &mut err);
        assert!(!tts.is_null());
        let mut pcm = vec![0i16; 11025];
        for piece in take(qv_tts_plan(c("Бүгін ауа райы жақсы. Біз саябаққа барамыз, сосын үйге қайтамыз.").as_ptr())).as_array().unwrap() {
            let mut n = 0usize;
            let p = qv_tts_synthesize(tts, c(piece["piece"].as_str().unwrap()).as_ptr(), 0, 1.0, 0, &mut n, &mut err);
            assert!(!p.is_null());
            pcm.extend_from_slice(std::slice::from_raw_parts(p, n));
            qv_pcm_free(p, n);
            pcm.extend(std::iter::repeat_n(0i16, 22050));
        }
        qv_tts_free(tts);

        let punct = dir.join("punct-kk/model.onnx").exists();
        let run = |map: bool| -> (Value, Value) {
            std::env::set_var("QAZVOICE_MAP_WEIGHTS", if map { "1" } else { "0" });
            let mut err: *mut c_char = std::ptr::null_mut();
            let stt = qv_stt_new(c(&serde_json::json!({"model_path": path("stt-kk"), "threads": 2}).to_string()).as_ptr(), &mut err);
            assert!(!stt.is_null());
            assert_eq!(take(qv_stt_info(stt))["weights_mapped"], map);
            let mut finals = Vec::new();
            for chunk in pcm.chunks(2205) {
                finals.extend(take(qv_stt_feed_i16(stt, chunk.as_ptr(), chunk.len(), 22050, 1))["finals"].as_array().unwrap().clone());
            }
            finals.extend(take(qv_stt_finish(stt))["finals"].as_array().unwrap().clone());
            qv_stt_free(stt);
            let mut sentence = Value::Null;
            if punct {
                let p = qv_punct_new(c(&path("punct-kk")).as_ptr(), 2, &mut err);
                assert!(!p.is_null());
                sentence = take(qv_punct_apply(p, c("сәлем қалың қалай мен жақсымын бүгін ауа райы жақсы").as_ptr()));
                qv_punct_free(p);
            }
            (Value::Array(finals), sentence)
        };
        let (mapped, copied) = (run(cfg!(target_pointer_width = "64")), run(false));
        assert!(mapped.0.as_array().unwrap().len() >= 2, "{mapped:?}");
        assert_eq!(mapped, copied);
    }
}
