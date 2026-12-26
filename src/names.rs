//! Order of names as people expect it, and looking for them without diacritics.
//!
//! The order is the Czech one whatever the language of the system is: č, ř, š and ž are letters
//! of their own, ch goes after h, other marks matter only in otherwise equal names. Numbers are
//! compared by their value, so `file10` goes after `file2`.

use std::borrow::Cow;

/// Lower-case letters with diacritics after the letter they are made of.
const ACCENTED: [(char, &str); 19] = [
    ('a', "áàâäãåāăąæ"),
    ('c', "čćĉċç"),
    ('d', "ďđ"),
    ('e', "éěèêëēĕėę"),
    ('g', "ĝğġģ"),
    ('h', "ĥħ"),
    ('i', "íìîïĩīĭį"),
    ('j', "ĵ"),
    ('k', "ķ"),
    ('l', "ľĺļŀł"),
    ('n', "ňñńņ"),
    ('o', "óôöòõøōŏőœ"),
    ('r', "řŕŗ"),
    ('s', "šśŝşșß"),
    ('t', "ťţŧț"),
    ('u', "úůùûüũūŭűų"),
    ('w', "ŵ"),
    ('y', "ýÿŷ"),
    ('z', "žźż"),
];

const CARON: char = '\u{30c}';

fn is_mark(ch: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&ch)
}

/// The letter without its mark and the number of the mark, 0 for none.
fn split(ch: char) -> (char, u8) {
    if ch.is_ascii() || ch > 'ț' {
        return (ch, 0);
    }
    for (base, accented) in ACCENTED {
        if let Some(at) = accented.chars().position(|known| known == ch) {
            return (base, at as u8 + 1);
        }
    }
    (ch, 0)
}

/// All lower-case letters made of `base`, without it.
pub fn accented(base: char) -> impl Iterator<Item = char> {
    ACCENTED.into_iter().filter(move |(known, _)| *known == base).flat_map(|(_, accented)| accented.chars())
}

fn has_marks(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(|ch| is_mark(ch) || split(ch).1 > 0)
}

/// `text`, which is in lower case, without diacritics.
fn without_marks(text: &str) -> Cow<'_, str> {
    if !has_marks(text) {
        return Cow::Borrowed(text);
    }
    text.chars().filter(|ch| !is_mark(*ch)).map(|ch| split(ch).0).collect::<String>().into()
}

/// What the user typed to find names: without diacritics it finds also names that have them,
/// with diacritics only the same ones.
#[derive(Clone, Debug)]
pub struct Typed {
    /// In lower case.
    pub text: String,
    exact: bool,
}

impl Typed {
    pub fn new(text: &str) -> Typed {
        let text = text.to_lowercase();
        Typed { exact: has_marks(&text), text }
    }

    pub fn without_marks(&self) -> bool {
        !self.exact
    }

    /// The form of a lower-case name to compare with the text.
    pub fn seen<'a>(&self, name: &'a str) -> Cow<'a, str> {
        if self.exact { Cow::Borrowed(name) } else { without_marks(name) }
    }
}

const END: u8 = 0;
const SYMBOL: u8 = 1;
const NUMBER: u8 = 2;
const LETTER: u8 = 3;
/// Letters of other alphabets.
const OTHER: u8 = 0xff;

/// Position of a Czech letter; `č` is `c` with its first mark.
fn letter(base: char, mark: u8) -> Option<u8> {
    if !base.is_ascii_lowercase() {
        return None;
    }
    let mut position = (base as u8 - b'a') * 2;
    if base > 'h' {
        // Leaves a place for ch.
        position += 1;
    }
    Some(LETTER + position + u8::from(mark == 1 && matches!(base, 'c' | 'r' | 's' | 'z')))
}

const CH: u8 = LETTER + (b'h' - b'a') * 2 + 1;

/// A key whose order as bytes is the order of names.
pub fn sort_key(name: &str) -> Box<[u8]> {
    let lower = name.to_lowercase();
    let mut key = Vec::with_capacity(lower.len() * 2 + 8);
    // Marks that do not make a letter of its own, with the number of the letter they are on.
    let mut marks: Vec<u8> = Vec::new();
    let mut plain = 0usize;
    let mut chars = lower.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_digit() {
            let mut digits = if ch == '0' { String::new() } else { ch.to_string() };
            while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                if digit != '0' || !digits.is_empty() {
                    digits.push(digit);
                }
            }
            key.extend([NUMBER, digits.len().min(255) as u8]);
            key.extend(digits.as_bytes());
            plain += 1;
            continue;
        }
        if is_mark(ch) {
            push_mark(&mut marks, plain, 0x80 | (ch as u32 & 0x7f) as u8);
            continue;
        }
        let (base, mut mark) = split(ch);
        // The system of Apple stores a letter and its mark separately.
        if mark == 0 && matches!(base, 'c' | 'r' | 's' | 'z') && chars.next_if_eq(&CARON).is_some() {
            mark = 1;
        }
        plain += 1;
        match letter(base, mark) {
            Some(_) if base == 'c' && mark == 0 && chars.next_if_eq(&'h').is_some() => key.push(CH),
            Some(position) => {
                key.push(position);
                if mark > u8::from(matches!(base, 'c' | 'r' | 's' | 'z')) {
                    push_mark(&mut marks, plain, mark);
                }
            }
            None if ch.is_ascii() => key.extend([SYMBOL, ch as u8]),
            None => {
                key.push(OTHER);
                key.extend(&(ch as u32).to_be_bytes()[1..]);
            }
        }
    }
    key.push(END);
    key.append(&mut marks);
    key.into()
}

/// The name with an earlier mark goes later: `dab`, `daň`, `dáb`.
fn push_mark(marks: &mut Vec<u8>, position: usize, mark: u8) {
    marks.push(255 - position.min(254) as u8);
    marks.push(mark);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn assert_order(names: &[&str]) {
        let mut sorted = names.to_vec();
        sorted.reverse();
        sorted.sort_by_cached_key(|name| (sort_key(name), name.to_string()));
        assert_eq!(sorted, names);
    }

    #[test]
    fn czech_order() {
        assert_order(&[
            "_a", "1", "citron", "Cukr", "čáp", "ďábel", "dub", "had", "chata", "ibis", "pes", "Příliš", "sova", "šíp", "zebra", "žába", "яблоко",
        ]);
        // Marks which do not make a letter of its own matter only in the end.
        assert_order(&["dab", "dáb", "dabe", "dan", "daň", "daně"]);
        assert_order(&["rada", "ráda", "radar", "řada"]);
        assert_order(&["a", "a b", "a.txt", "ab"]);
    }

    #[test]
    fn numbers_by_value() {
        assert_order(&["File1", "file2", "file10", "file10b", "file100", "filea"]);
        assert_order(&["1. kapitola", "2. kapitola", "10. kapitola"]);
        assert_order(&["v1.2", "v1.10", "v2.0"]);
        assert_order(&["a001", "a01", "a1", "a002"]);
        let long = "9".repeat(200);
        assert_order(&["7", "1234", &long]);
    }

    /// The system of Apple and others may give the same name in two forms.
    #[test]
    fn composed_and_decomposed_letters_are_together() {
        assert_order(&["cukr", "c\u{30c}áp", "čas", "dub"]);
        assert_order(&["pero", "Pr\u{30c}i\u{301}lis\u{30c}", "sova"]);
        assert_eq!(Typed::new("prilis").seen("pr\u{30c}i\u{301}lis\u{30c}"), "prilis");
    }

    #[test]
    fn typed_without_marks_finds_names_with_them() {
        assert!(Typed::new("Prilis").seen("příliš žluťoučký").starts_with("prilis"));
        assert_eq!(Typed::new("Příliš").seen("prilis"), "prilis");
        assert_eq!(Typed::new("Příliš").text, "příliš");
        assert_eq!(Typed::new("příliš").seen("příliš"), "příliš");
    }
}
