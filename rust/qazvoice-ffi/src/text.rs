//! Text helpers that need no model: Latin → Cyrillic for whole texts, digits →
//! words, sentence spans (with UTF-16 offsets for Dart) and the TTS plan.

use qazstt_core::tts::text as ttext;

/// Letters of the Latin script (ASCII + Latin-1 supplement + Latin Extended-A/B),
/// which covers the 2021 Kazakh alphabet (ä ğ ı i̇ ñ ö ş ū ü).
fn is_latin_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || (('\u{00C0}'..='\u{024F}').contains(&c) && c.is_alphabetic() && c != '×' && c != '÷')
}

/// Latin-script words → Kazakh Cyrillic; everything else is kept as is.
/// Capitalization of each word is restored (Title or ALL CAPS).
pub fn to_cyrillic(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word.is_empty() {
            return;
        }
        let cyr = ttext::latin_to_cyrillic(word);
        let letters: Vec<char> = word.chars().filter(|c| c.is_alphabetic()).collect();
        let all_caps = letters.len() > 1 && letters.iter().all(|c| c.is_uppercase());
        let title = letters.first().is_some_and(|c| c.is_uppercase());
        if all_caps {
            out.push_str(&cyr.to_uppercase());
        } else if title {
            let mut cs = cyr.chars();
            if let Some(f) = cs.next() {
                out.extend(f.to_uppercase());
                out.push_str(cs.as_str());
            }
        } else {
            out.push_str(&cyr);
        }
        word.clear();
    };
    for c in text.chars() {
        // U+0307 (combining dot, from "İ".to_lowercase()) stays inside the word.
        if is_latin_letter(c) || (c == '\u{0307}' && !word.is_empty()) {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Every run of digits → Kazakh number words ("25 адам" → "жиырма бес адам").
/// Runs too long for a number are read digit by digit.
pub fn spell_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if digits.is_empty() {
            return;
        }
        // Up to 15 digits is a number people say; longer is an id / phone number.
        let words = match digits.parse::<u64>() {
            Ok(n) if digits.len() <= 15 => ttext::cardinal(n),
            _ => digits.chars().map(|d| ttext::cardinal(d.to_digit(10).unwrap_or(0) as u64)).collect::<Vec<_>>().join(" "),
        };
        out.push_str(&words);
        digits.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

fn is_punct(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '…')
}

/// The punctuation model adds marks after tokens that already had one
/// ("т.б." → "т.. б..."). Runs of marks that do not occur in [input] are
/// cut to their first mark.
pub fn tidy_punctuation(input: &str, output: &str) -> String {
    let mut out = String::with_capacity(output.len());
    let chars: Vec<char> = output.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if is_punct(chars[i]) {
            let mut j = i;
            while j < chars.len() && is_punct(chars[j]) {
                j += 1;
            }
            let run: String = chars[i..j].iter().collect();
            if j - i > 1 && !input.contains(&run) {
                out.push(chars[i]);
            } else {
                out.push_str(&run);
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub byte_start: usize,
    pub byte_end: usize,
    pub u16_start: usize,
    pub u16_end: usize,
}

fn is_terminal(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…' | '。' | '！' | '？')
}

fn is_closing(c: char) -> bool {
    matches!(c, '"' | '\'' | '»' | '”' | '’' | ')' | ']')
}

/// Sentences of `text` with byte and UTF-16 offsets, whitespace trimmed.
///
/// A sentence ends at `.` `!` `?` `…` (plus closing quotes/brackets) followed by
/// whitespace and a character that can start a sentence (not a lowercase letter,
/// so "т.б. және" stays one sentence), or at a blank line.
pub fn sentence_spans(text: &str) -> Vec<Span> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut cuts: Vec<usize> = Vec::new(); // byte offsets where a sentence ends
    let mut i = 0;
    while i < chars.len() {
        let (_, c) = chars[i];
        if is_terminal(c) {
            let mut j = i + 1;
            while j < chars.len() && (is_terminal(chars[j].1) || is_closing(chars[j].1)) {
                j += 1;
            }
            let end = chars.get(j).map(|x| x.0).unwrap_or(text.len());
            let mut k = j;
            while k < chars.len() && chars[k].1.is_whitespace() {
                k += 1;
            }
            let ws = k > j;
            let next_ok = chars.get(k).is_none_or(|(_, n)| !n.is_lowercase());
            if j >= chars.len() || (ws && next_ok) {
                cuts.push(end);
            }
            i = j;
            continue;
        }
        if c == '\n' {
            // Blank line (paragraph break) ends a sentence even without punctuation.
            let mut k = i + 1;
            while k < chars.len() && chars[k].1 != '\n' && chars[k].1.is_whitespace() {
                k += 1;
            }
            if k < chars.len() && chars[k].1 == '\n' {
                cuts.push(chars[i].0);
            }
        }
        i += 1;
    }
    cuts.push(text.len());
    let mut spans = Vec::new();
    let mut start = 0;
    // The UTF-16 length of the text before byte `at`, carried from span to
    // span: counting each one from the start of the text takes the square of
    // its length.
    let (mut at, mut at_u16) = (0, 0);
    let mut u16_at = |byte: usize| {
        at_u16 += u16_len(&text[at..byte]);
        at = byte;
        at_u16
    };
    for cut in cuts {
        if cut <= start {
            continue;
        }
        let piece = &text[start..cut];
        let lead = piece.len() - piece.trim_start().len();
        let trail = piece.len() - piece.trim_end().len();
        let (bs, be) = (start + lead, cut - trail);
        if be > bs {
            let u16_start = u16_at(bs);
            spans.push(Span { byte_start: bs, byte_end: be, u16_start, u16_end: u16_at(be) });
        }
        start = cut;
    }
    spans
}

fn u16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Letters in one sentence of the plan. Every piece carries its sentence, so
/// a stretch with no sentence end in it (a list, a chat log in small letters)
/// is read as several sentences of at most this many letters.
pub const MAX_SENTENCE_CHARS: usize = 1_000;

/// `span` as it is when it has at most [`MAX_SENTENCE_CHARS`] letters. A
/// longer one is cut after every `.` `!` `?` `…` before a space, whatever
/// follows it; where there is none within the limit, after the last `,` `;`
/// `:` or line in the second half of the limit, else at the last space, else
/// where the limit falls.
fn within_limit(text: &str, span: Span) -> Vec<Span> {
    const MAX: usize = MAX_SENTENCE_CHARS;
    let s = &text[span.byte_start..span.byte_end];
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    if chars.len() <= MAX {
        return vec![span];
    }
    let byte = |i: usize| span.byte_start + chars.get(i).map_or(s.len(), |c| c.0);
    let mut out = Vec::new();
    let (mut from, mut u16_from) = (0, span.u16_start);
    while from < chars.len() {
        let rest = &chars[from..];
        // A stretch of `i` letters is followed by `rest[i]`, or by the end of the span.
        let space = |i: usize| rest.get(i).is_none_or(|c| c.1.is_whitespace());
        let mut sentence_end = None;
        let mut i = 0;
        while i < rest.len().min(MAX) && sentence_end.is_none() {
            // A stop and the stops, quotes and brackets right after it.
            let marks = if is_terminal(rest[i].1) { rest[i..].iter().take(MAX + 1 - i).take_while(|c| is_terminal(c.1) || is_closing(c.1)).count() } else { 0 };
            if marks > 0 && i + marks <= MAX && space(i + marks) {
                sentence_end = Some(i + marks);
            }
            i += marks.max(1);
        }
        let len = sentence_end.unwrap_or_else(|| {
            if rest.len() <= MAX {
                return rest.len();
            }
            let mark = |i: usize| matches!(rest[i - 1].1, ',' | ';' | ':') || rest[i].1 == '\n';
            (MAX / 2..=MAX).rev().find(|&i| space(i) && mark(i)).or_else(|| (1..=MAX).rev().find(|&i| space(i))).unwrap_or(MAX)
        });
        let end = from + len - rest[..len].iter().rev().take_while(|c| c.1.is_whitespace()).count();
        let next = from + len + rest[len..].iter().take_while(|c| c.1.is_whitespace()).count();
        let u16_end = u16_from + u16_len(&text[byte(from)..byte(end)]);
        if end > from {
            out.push(Span { byte_start: byte(from), byte_end: byte(end), u16_start: u16_from, u16_end });
        }
        u16_from = u16_end + u16_len(&text[byte(end)..byte(next)]);
        from = next;
    }
    out
}

#[derive(Debug, Clone)]
pub struct PlanItem {
    /// Speakable text for one synthesis call.
    pub piece: String,
    /// The source sentence as written.
    pub sentence: String,
    pub u16_start: usize,
    pub u16_end: usize,
    /// A sentence pause follows this piece.
    pub pause: bool,
}

/// Written text → synthesis pieces, each tied to the span of its source sentence.
/// The first sentence may be cut at a comma so playback starts sooner. A
/// sentence has at most [`MAX_SENTENCE_CHARS`] letters.
pub fn tts_plan(text: &str) -> Vec<PlanItem> {
    let mut plan = Vec::new();
    for sp in sentence_spans(text).into_iter().flat_map(|sp| within_limit(text, sp)) {
        let sentence = &text[sp.byte_start..sp.byte_end];
        let norm = ttext::normalize(sentence);
        let pieces = if plan.is_empty() { ttext::sentences_fast_start(&norm, 80, ttext::PIECE_CHARS) } else { ttext::sentences(&norm, ttext::PIECE_CHARS) };
        let pieces: Vec<String> = pieces.into_iter().filter(|p| !p.trim().is_empty()).collect();
        let n = pieces.len();
        for (k, piece) in pieces.into_iter().enumerate() {
            let pause = k + 1 == n || piece.trim_end().ends_with(['.', '!', '?', '…']);
            plan.push(PlanItem { piece, sentence: sentence.to_string(), u16_start: sp.u16_start, u16_end: sp.u16_end, pause });
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cyrillic_keeps_case_and_punctuation() {
        assert_eq!(to_cyrillic("Sälem, älem!"), "Сәлем, әлем!");
        assert_eq!(to_cyrillic("QAZAQSTAN 2024"), "ҚАЗАҚСТАН 2024");
        assert_eq!(to_cyrillic("Уже кириллица"), "Уже кириллица");
    }

    #[test]
    fn doubled_marks_are_tidied() {
        assert_eq!(tidy_punctuation("т.б.", "Т.. б..."), "Т. б.");
        assert_eq!(tidy_punctuation("күт...", "Күт..."), "Күт...");
        assert_eq!(tidy_punctuation("сәлем", "Сәлем, әлем."), "Сәлем, әлем.");
    }

    #[test]
    fn numbers_spelled() {
        assert_eq!(spell_numbers("25 адам"), "жиырма бес адам");
        assert_eq!(spell_numbers("жоқ"), "жоқ");
        assert!(spell_numbers("12345678901234567890").starts_with("бір екі"));
    }

    #[test]
    fn sentences_split_with_offsets() {
        let t = "Сәлем! Қалың қалай? т.б. және т.с.с. Бітті";
        let s = sentence_spans(t);
        let texts: Vec<&str> = s.iter().map(|x| &t[x.byte_start..x.byte_end]).collect();
        assert_eq!(texts, vec!["Сәлем!", "Қалың қалай? т.б. және т.с.с.", "Бітті"]);
        assert_eq!(s[1].u16_start, 7);
    }

    #[test]
    fn utf16_offsets_count_surrogates() {
        let t = "😀 Бір. Екі.";
        let s = sentence_spans(t);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].u16_start, 0);
        assert_eq!(s[1].u16_start, 8); // 😀 is 2 UTF-16 units
    }

    #[test]
    fn paragraphs_split() {
        let s = sentence_spans("Тақырып\n\nМәтін");
        assert_eq!(s.len(), 2);
    }

    /// The offset of every sentence was counted from the start of the text:
    /// a million letters took 45 s to plan.
    #[test]
    fn planning_time_grows_with_the_text_not_with_its_square() {
        let prose = |letters: usize| -> String { "Бүгін ауа райы жақсы. Біз саябаққа барамыз, достар! ".chars().cycle().take(letters).collect() };
        let time = |text: &str| {
            let run = || {
                let t = std::time::Instant::now();
                assert!(tts_plan(text).len() > 100);
                t.elapsed()
            };
            run().min(run()).min(run())
        };
        let (short, long) = (time(&prose(40_000)), time(&prose(320_000)));
        assert!(long < short * 24, "8 times the text took {:.0} times as long", long.as_secs_f64() / short.as_secs_f64());
    }

    /// Every piece carries its sentence. A stretch with no sentence end in it
    /// (a list, a chat log in small letters) was one sentence however long, so
    /// the plan held it once per piece: 300,000 such letters took 2 GB.
    #[test]
    fn a_stretch_with_no_sentence_end_is_read_as_several_sentences() {
        // The sentences of the plan, each once; they must be the text, in order, within the limit.
        let sentences = |text: &str| -> Vec<String> {
            let plan = tts_plan(text);
            let units: Vec<u16> = text.encode_utf16().collect();
            let mut out: Vec<(usize, String)> = Vec::new();
            for p in &plan {
                assert!(p.sentence.chars().count() <= MAX_SENTENCE_CHARS, "a sentence of {} letters", p.sentence.chars().count());
                assert_eq!(String::from_utf16(&units[p.u16_start..p.u16_end]).unwrap(), p.sentence);
                match out.last() {
                    Some(last) if last.0 == p.u16_start => {}
                    last => {
                        assert!(last.is_none_or(|l| l.0 + l.1.encode_utf16().count() <= p.u16_start), "sentences out of order at {}", p.u16_start);
                        out.push((p.u16_start, p.sentence.clone()));
                    }
                }
            }
            let held: usize = plan.iter().map(|p| p.sentence.len()).sum();
            assert!(held <= 8 * text.len(), "the plan of {} bytes of text holds {held} bytes of sentences", text.len());
            let out: Vec<String> = out.into_iter().map(|s| s.1).collect();
            let letters = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            assert!(letters(&out.concat()) == letters(text), "the sentences are not the text that starts {:?}", text.chars().take(20).collect::<String>());
            out
        };
        let cycle = |unit: &str, letters: usize| -> String { unit.chars().cycle().take(letters).collect() };

        // Small letters after every full stop: each stop ends a sentence.
        let chat = sentences(&cycle("бүгін ауа райы жақсы, біз саябаққа барамыз. сосын үйге қайтамыз ", 100_000));
        assert!(chat.len() > 1_500 && chat[..chat.len() - 1].iter().all(|s| s.ends_with('.')), "{} sentences", chat.len());
        // No full stop at all: cut after a comma, as far along as the limit lets it.
        let run = sentences(&cycle("бүгін ауа райы жақсы, біз саябаққа барамыз, сосын үйге қайтамыз, ", 50_000));
        assert!(run.len() < 60 && run[..run.len() - 1].iter().all(|s| s.ends_with(',')), "{} sentences", run.len());
        // A list: whole lines.
        let list = sentences(&cycle("нан 😀\nсүт (қаймақ).\nалма\n", 20_000));
        assert!(list[..list.len() - 1].iter().all(|s| s.lines().all(|l| ["нан 😀", "сүт (қаймақ).", "алма"].contains(&l))), "a line was cut");
        // Nothing to cut at: where the limit falls.
        assert_eq!(sentences(&"а".repeat(5_000)).len(), 5);
        // Nothing to say: nothing planned, and no long wait for it.
        assert!(tts_plan(&".".repeat(200_000)).iter().all(|p| p.sentence.chars().count() <= MAX_SENTENCE_CHARS));

        // A sentence of ordinary length is left as it is, small letter after a stop and all.
        let usual = "Бүгін ауа райы жақсы, т.б. жаңалық көп. Сосын үйге қайтамыз.";
        assert_eq!(sentences(usual), ["Бүгін ауа райы жақсы, т.б. жаңалық көп.", "Сосын үйге қайтамыз."]);
    }

    #[test]
    fn plan_ties_pieces_to_sentences() {
        let p = tts_plan("Бүгін ауа райы өте жақсы болады, сондықтан біз қалалық саябаққа барып, достарымызбен бірге серуендеп, кешке дейін демаламыз. Сау бол!");
        assert!(p.len() >= 3);
        assert!(!p[0].pause);
        assert_eq!(p[0].u16_start, p[1].u16_start);
        assert!(p.last().unwrap().pause);
        assert_eq!(p.last().unwrap().sentence, "Сау бол!");
        assert!(tts_plan("   ").is_empty());
    }
}
