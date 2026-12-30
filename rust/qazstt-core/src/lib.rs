//! Engine of the qazvoice plugin: Kazakh speech-to-text and text-to-speech
//! on ONNX Runtime, CPU only. The plugin reaches it through the C ABI of
//! `qazvoice-ffi`.
//!
//! Speech-to-text is one [`Engine`]: audio in with `feed`, final text out as
//! each utterance ends, `finish` at the end of the stream.
//!
//! | module            | role                                                             |
//! |-------------------|------------------------------------------------------------------|
//! | `engine`          | `Engine` / `EngineConfig` / `Transcript`: the recognizer         |
//! | `audio`           | mixdown, sample limits, resampling to 16 kHz                     |
//! | `vad`             | energy / Silero speech detector, cutting the stream to utterances |
//! | `features`        | NeMo-exact log-mel features (own FFT) for FastConformer          |
//! | `features_gigaam` | GigaAM's log-mel features                                        |
//! | `backend`         | `Backend` trait, tokens, greedy TDT and CTC decoding, the models |
//! | `punct`           | punctuation + true-casing (XLM-R, own SentencePiece)             |
//! | `kazakh`          | clean-up, capitalization, Latin transliteration, hotwords, numbers |
//! | `tts`             | text front end, G2P, Piper/VITS voice                            |
//! | `tiny`            | TinyASR backend (INT4 Zipformer, no ONNX Runtime)                |
//! | `runtime`         | ONNX Runtime sessions; model weights mapped from their files     |

pub mod audio;
pub mod backend;
pub mod engine;
pub mod features;
pub mod features_gigaam;
pub mod kazakh;
pub mod punct;
pub mod runtime;
pub mod tiny;
pub mod tts;
pub mod vad;

pub use backend::{Backend, BackendError, MockBackend, RawSegment};
pub use engine::{Engine, EngineConfig, EngineError, Script, Transcript};
pub use vad::SegmenterConfig;
