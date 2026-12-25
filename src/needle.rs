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
    /// The longest match in bytes.
    pub longest: usize,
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
        Needle { longest: patterns.iter().map(length).max().unwrap_or(0), patterns }
    }

    /// Starts reading a file that begins with `data`. The encodings are chosen by it, otherwise
    /// a single letter of an old one would be found in the middle of other characters.
    pub fn for_file(&self, data: &[u8]) -> Search<'_> {
        let old = std::str::from_utf8(data).is_err_and(|error| error.error_len().is_some());
        let wide = data.contains(&0);
        let used = |pattern: &&Pattern| match pattern.encoding {
            Encoding::Utf8 => true,
            Encoding::Utf16Le | Encoding::Utf16Be => wide,
            Encoding::Windows1250 | Encoding::Iso8859_2 => old,
        };
        Search { patterns: self.patterns.iter().filter(used).collect() }
    }
}

pub struct Search<'a> {
    patterns: Vec<&'a Pattern>,
}

impl Search<'_> {
    pub fn is_in(&self, data: &[u8]) -> bool {
        self.patterns.iter().any(|pattern| {
            let bytes = data.get(pattern.telling..).unwrap_or_default();
            bytes.iter().enumerate().any(|(at, byte)| pattern.first[usize::from(*byte)] && pattern.matches(&data[at..]))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, exact: bool, data: &[u8]) -> bool {
        Needle::new(text, exact).for_file(data).is_in(data)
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
    fn letters_are_not_found_inside_others() {
        // Ú in UTF-8 contains the byte of š in Windows-1250.
        assert!(!found("š", false, "Ústí".as_bytes()));
        assert!(found("š", false, &encoded("Košice", Encoding::Windows1250)));
        assert!(!found("š", false, b""));
        assert!(!found("abc", false, b"ab"));
    }
}
