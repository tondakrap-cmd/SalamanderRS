//! Looking for a text in files of any encoding the program knows, without decoding them.

use crate::names::{self, Typed};
use crate::text::Encoding;

/// The text in one encoding: for each character the forms that match it.
struct Pattern {
    encoding: Encoding,
    letters: Vec<Vec<Vec<u8>>>,
    /// Which byte of a character tells the most: the first one of UTF-16 BE is mostly zero.
    telling: usize,
    /// The telling bytes the text may begin with.
    first: [bool; 256],
}

impl Pattern {
    fn matches(&self, mut data: &[u8]) -> bool {
        self.letters.iter().all(|forms| match forms.iter().find(|form| data.starts_with(form)) {
            Some(form) => {
                data = &data[form.len()..];
                true
            }
            None => false,
        })
    }
}

pub struct Needle {
    patterns: Vec<Pattern>,
    /// How many bytes before the new ones [`Search::is_in`] needs.
    pub overlap: usize,
}

impl Needle {
    /// Unless `exact`, the case does not matter, and neither do diacritics when `text` has none.
    pub fn new(text: &str, exact: bool) -> Needle {
        let typed = Typed::new(text);
        let forms = |ch: char| -> Vec<char> {
            if exact {
                return vec![ch];
            }
            let mut lower: Vec<char> = ch.to_lowercase().collect();
            // A letter whose other case is more letters has only one form.
            if lower.len() > 1 {
                return vec![ch];
            }
            if typed.without_marks() {
                lower.extend(names::accented(lower[0]));
            }
            let upper = lower.iter().filter_map(|ch| {
                let mut upper = ch.to_uppercase();
                upper.next().filter(|_| upper.next().is_none())
            });
            let mut forms: Vec<char> = lower.iter().copied().chain(upper).collect();
            forms.sort_unstable();
            forms.dedup();
            forms
        };
        let letters: Vec<Vec<char>> = text.chars().map(forms).collect();
        let patterns = Encoding::ALL.into_iter().filter_map(|encoding| {
            let encode = |forms: &Vec<char>| forms.iter().filter_map(|ch| encoding.encode(*ch)).collect::<Vec<_>>();
            let letters: Vec<Vec<Vec<u8>>> = letters.iter().map(encode).collect();
            let mut first = [false; 256];
            let telling = usize::from(encoding == Encoding::Utf16Be);
            letters.first()?.iter().for_each(|form| first[usize::from(form[telling])] = true);
            // Some characters cannot be written in every encoding.
            letters.iter().all(|forms| !forms.is_empty()).then_some(Pattern { encoding, letters, telling, first })
        });
        let patterns: Vec<Pattern> = patterns.collect();
        let length = |pattern: &Pattern| -> usize {
            pattern.letters.iter().filter_map(|forms| forms.iter().map(Vec::len).max()).sum()
        };
        // A character in UTF-8 may miss up to three bytes.
        Needle { overlap: patterns.iter().map(length).max().unwrap_or(0).max(4) - 1, patterns }
    }

    /// Starts reading a file that begins with `data`.
    pub fn for_file(&self, data: &[u8]) -> Search<'_> {
        let marked = match data {
            [0xff, 0xfe, ..] => Some(Encoding::Utf16Le),
            [0xfe, 0xff, ..] => Some(Encoding::Utf16Be),
            _ => None,
        };
        Search { needle: self, marked, old: false, cut: 0, even: false, odd: false }
    }
}

/// Encodings are chosen by what has been read of the file, otherwise a single letter of an old
/// one would be found in the middle of other characters. The first accent may come late.
pub struct Search<'a> {
    needle: &'a Needle,
    marked: Option<Encoding>,
    /// It is not UTF-8.
    old: bool,
    /// How many bytes at the end begin a character in UTF-8.
    cut: usize,
    /// Where the zeros of Latin letters are tells the order of bytes in UTF-16. In other than
    /// text they are everywhere.
    even: bool,
    odd: bool,
}

impl Search<'_> {
    /// `data` begins at an even offset of the file and its last `new` bytes have not been
    /// here yet.
    pub fn is_in(&mut self, data: &[u8], new: usize) -> bool {
        if self.marked.is_none() {
            let zero_at = |odd: usize| data.iter().skip(odd).step_by(2).any(|byte| *byte == 0);
            self.even = self.even || zero_at(0);
            self.odd = self.odd || zero_at(1);
        }
        if !self.old {
            let unchecked = &data[data.len().saturating_sub(new + self.cut)..];
            match std::str::from_utf8(unchecked) {
                Ok(_) => self.cut = 0,
                Err(error) if error.error_len().is_none() => self.cut = unchecked.len() - error.valid_up_to(),
                Err(_) => self.old = true,
            }
        }
        self.find(data)
    }

    /// Nothing follows after `data`, which has been searched already.
    pub fn is_at_end(&mut self, data: &[u8]) -> bool {
        // What looked like the beginning of a character is a letter of an old encoding.
        let another = self.cut > 0 && !self.old;
        self.old |= another;
        another && self.find(data)
    }

    fn find(&self, data: &[u8]) -> bool {
        let used = |pattern: &&Pattern| match (self.marked, pattern.encoding) {
            (Some(marked), encoding) => encoding == marked,
            (None, Encoding::Utf8) => true,
            (None, Encoding::Utf16Le) => self.odd,
            (None, Encoding::Utf16Be) => self.even,
            (None, Encoding::Windows1250 | Encoding::Iso8859_2) => self.old,
        };
        // How far from each other characters may begin.
        let step = if self.marked.is_some() { 2 } else { 1 };
        self.needle.patterns.iter().filter(used).any(|pattern| {
            let bytes = data.get(pattern.telling..).unwrap_or_default();
            let mut places = bytes.iter().enumerate().step_by(step);
            places.any(|(at, byte)| pattern.first[usize::from(*byte)] && pattern.matches(&data[at..]))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, exact: bool, data: &[u8]) -> bool {
        let needle = Needle::new(text, exact);
        let mut search = needle.for_file(data);
        search.is_in(data, data.len()) || search.is_at_end(data)
    }

    fn encoded(text: &str, encoding: Encoding) -> Vec<u8> {
        text.chars().flat_map(|ch| encoding.encode(ch).unwrap()).collect()
    }

    #[test]
    fn all_encodings() {
        for encoding in Encoding::ALL {
            let data = encoded("xx PŘÍLIŠ žluťoučký kůň", encoding);
            assert_eq!(crate::text::decode_as(&data, encoding, false), "xx PŘÍLIŠ žluťoučký kůň");
            for text in ["příliš", "PŘÍLIŠ Ž", "prilis zlutoucky", "Kun", "xx"] {
                assert!(found(text, false, &data), "{text} {encoding:?}");
            }
            assert!(found("PŘÍLIŠ žluť", true, &data));
            for text in ["příliš", "PRILIS", "žluťoučký Kůň"] {
                assert!(!found(text, true, &data), "{text} {encoding:?}");
            }
            // With diacritics only the same ones.
            assert!(!found("přílis", false, &data) && !found("kůn", false, &data));
        }
    }

    #[test]
    fn utf16_is_read_in_one_order() {
        // The end of one letter and the beginning of the next one are another letter in the
        // other order, or between two characters.
        for (encoding, mark) in [(Encoding::Utf16Le, [0xff, 0xfe]), (Encoding::Utf16Be, [0xfe, 0xff])] {
            for text in ["koža žaba", "\u{6101}x", "\u{6161}\u{0101}"] {
                let plain = encoded(text, encoding);
                let data = [&mark[..], &plain].concat();
                assert!(!found("š", true, &data), "{text} {encoding:?}");
                assert!(found(&text[..text.chars().next().unwrap().len_utf8()], true, &data));
                // Without the mark the zeros tell the order.
                assert!(!plain.contains(&0) || text.contains('\u{6101}') || !found("š", true, &plain), "{text} {encoding:?}");
            }
            assert!(!found("a", true, &[&mark[..], &encoded("š", encoding)].concat()));
            assert!(found("š", true, &[&mark[..], &encoded("koš", encoding)].concat()));
        }
        // Texts of both orders in a program.
        let program = [encoded("koš\0", Encoding::Utf16Le), encoded("\0ryš", Encoding::Utf16Be)].concat();
        assert!(found("koš", false, &program) && found("ryš", false, &program));
    }

    #[test]
    fn letters_are_not_found_inside_others() {
        // Ú in UTF-8 contains the byte of š in Windows-1250.
        assert!(!found("š", false, "Ústí".as_bytes()));
        assert!(found("š", false, &encoded("Košice", Encoding::Windows1250)));
        assert!(!found("š", false, b""));
        // The last letter alone could begin a character in UTF-8.
        assert!(found("kafé", false, &encoded("kafé", Encoding::Windows1250)));
        assert!(!found("é", false, "kafé".as_bytes().split_last().unwrap().1));
        assert!(!found("abc", false, b"ab"));
    }
}
