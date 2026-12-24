//! How much memory the loaded recognizer holds, through the C ABI with the
//! real model. Skipped unless `QAZVOICE_MODELS` is set (see `models.rs`), and
//! on anything but Linux, where `/proc` says what is resident.
//!
//! One test per file on purpose: each file is its own process, so the figure
//! is this model's alone.

mod mem;

use std::ffi::{c_char, CStr, CString};

use qazvoice::*;

/// The weights are held once. ONNX Runtime packs most of them into its own
/// layout while loading and frees the originals; if those came from its arena,
/// the freed space stays resident and no run can use it (the pieces are too
/// small), which was a third of the recognizer's memory.
#[test]
fn a_loaded_recognizer_holds_its_weights_once() {
    let Some(dir) = std::env::var_os("QAZVOICE_MODELS").map(std::path::PathBuf::from) else {
        return eprintln!("QAZVOICE_MODELS not set; skipped");
    };
    let Some(before) = mem::resident_mb() else { return eprintln!("no /proc here; skipped") };
    let stt_dir = dir.join("stt-kk");
    let files_mb: f64 = ["encoder.onnx", "decoder_joint.onnx", "silero_vad.onnx"]
        .iter()
        .map(|f| std::fs::metadata(stt_dir.join(f)).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0))
        .sum();
    unsafe {
        let cfg = CString::new(serde_json::json!({"model_path": stt_dir.to_str().unwrap(), "threads": 2}).to_string()).unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let stt = qv_stt_new(cfg.as_ptr(), &mut err);
        assert!(!stt.is_null(), "{}", CStr::from_ptr(err).to_string_lossy());
        let loaded = mem::resident_mb().unwrap() - before;
        eprintln!("recognizer: {files_mb:.0} MB of files, {loaded:.0} MB resident");
        qv_stt_free(stt);
        assert!(loaded < files_mb * 1.3, "the loaded recognizer holds {loaded:.0} MB for {files_mb:.0} MB of model files");
    }
}
