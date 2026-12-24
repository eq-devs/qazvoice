//! Input the app does not control (text to read aloud, audio from files and
//! microphones) must never panic or hang the engine. These tests push random
//! and extreme input through the entry points that see it. A tiny xorshift
//! keeps them dependency-free and repeatable.

use qazstt_core::tts::text;
use qazstt_core::{Engine, EngineConfig, EngineError, MockBackend};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Characters a request could plausibly (or maliciously) contain.
const POOL: &[&str] = &[
    "а", "ә", "Қ", "ң", "ө", "ұ", "ү", "һ", "і", "ё", "Ъ", "a", "Z", "q", "x", "w", "ç", "ş", "ğ", "ı", "0", "1", "5", "9",
    " ", "  ", "\t", "\n", "\r", ".", ",", "!", "?", ";", ":", "-", "—", "–", "…", "%", "$", "€", "₸", "№", "/", "+", "=",
    "(", ")", "\"", "'", "«", "»", "#", "@", "&", "*", "1.5", "3,14", "12:30", "2026-11-11", "1000000000000000000000",
    "18446744073709551616", "XIV", "км", "кг", "т.б.", "ж.", "млн", "\u{0301}", "\u{200b}", "\u{feff}", "😀", "👍🏽",
    "中", "ع", "\u{0}", "\u{7f}", "\u{10ffff}", "ﬁ", "Ⅻ", "²", "½", "٣",
];

fn random_text(r: &mut Rng, max_pieces: usize) -> String {
    (0..r.below(max_pieces) + 1).map(|_| POOL[r.below(POOL.len())]).collect()
}

#[test]
fn text_front_end_never_panics() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for i in 0..20_000 {
        let s = random_text(&mut r, if i % 100 == 0 { 2_000 } else { 40 });
        let n = text::normalize(&s);
        for piece in text::sentences(&n, 200).iter().chain(text::sentences_fast_start(&n, 80, 200).iter()) {
            assert!(piece.chars().count() <= 300, "piece too long: {} chars", piece.chars().count());
            let _ = text::phonemize(piece);
        }
    }
}

#[test]
fn huge_numbers_and_long_words_are_bounded() {
    for s in ["9".repeat(5_000), "а".repeat(5_000), "1,".repeat(2_500), "-".repeat(5_000), ".".repeat(5_000)] {
        let n = text::normalize(&s);
        for piece in text::sentences(&n, 200) {
            assert!(piece.chars().count() <= 300, "piece too long: {} chars", piece.chars().count());
            let _ = text::phonemize(&piece);
        }
    }
}

fn engine() -> Engine {
    Engine::with_backend(Box::new(MockBackend { text: "сәлем".into() }), EngineConfig::new("mock"))
}

/// Samples that are not numbers, or far outside [-1, 1], at odd rates and
/// channel counts, in pieces of awkward sizes: no panic, and a stream of
/// such input ends like any other.
#[test]
fn engine_survives_any_samples() {
    let mut r = Rng(7);
    let values = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, -1e30, 0.5, -0.5, 0.0, f32::MIN_POSITIVE];
    for (rate, channels) in [(16_000u32, 1u16), (8_000, 1), (44_100, 2), (22_050, 7), (4_000, 8), (384_000, 1), (47_999, 3)] {
        let mut e = engine();
        for _ in 0..40 {
            let n = r.below(rate as usize / 4 * channels as usize);
            let chunk: Vec<f32> = (0..n).map(|_| values[r.below(values.len())]).collect();
            e.feed(&chunk, rate, channels).unwrap();
            e.partial().unwrap();
        }
        e.finish().unwrap();
        // The engine is usable afterwards.
        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.07).sin() * 0.3).collect();
        e.feed(&tone, 16_000, 1).unwrap();
        assert_eq!(e.finish().unwrap().len(), 1, "{rate} Hz, {channels} channels");
    }
}

/// A file header can claim any sample rate and channel count. Values no
/// recorder produces are refused instead of resampled: from 1 Hz to 16 kHz
/// the audio would grow 16 000 times.
#[test]
fn absurd_rates_and_channel_counts_are_refused() {
    let mut e = engine();
    for rate in [0u32, 1, 100, 1_000, 3_999, 384_001, 1_000_000, u32::MAX] {
        assert!(matches!(e.feed(&[0.0; 1_000], rate, 1), Err(EngineError::Audio(_))), "rate {rate} accepted");
        assert!(matches!(e.feed_i16(&[0; 1_000], rate, 1), Err(EngineError::Audio(_))), "rate {rate} accepted");
    }
    for channels in [0u16, 9, 255, u16::MAX] {
        assert!(matches!(e.feed(&[0.0; 1_000], 16_000, channels), Err(EngineError::Audio(_))), "{channels} channels accepted");
    }
}
