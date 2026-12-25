//! Recognizes text files and turns them into Unicode: UTF-8, UTF-16 and the two encodings Czech
//! and Slovak files used before them.

/// Windows-1250 from 0x80; U+FFFD where a byte means nothing.
const WINDOWS_1250: &str = "\
    €\u{fffd}‚\u{fffd}„…†‡\u{fffd}‰Š‹ŚŤŽŹ\u{fffd}‘’“”•–—\u{fffd}™š›śťžź\
    \u{a0}ˇ˘Ł¤Ą¦§¨©Ş«¬\u{ad}®Ż°±˛ł´µ¶·¸ąş»Ľ˝ľż\
    ŔÁÂĂÄĹĆÇČÉĘËĚÍÎĎĐŃŇÓÔŐÖ×ŘŮÚŰÜÝŢß\
    ŕáâăäĺćçčéęëěíîďđńňóôőö÷řůúűüýţ˙";

/// ISO 8859-2 from 0xA0; bytes below are control characters no text contains.
const ISO_8859_2: &str = "\
    \u{a0}Ą˘Ł¤ĽŚ§¨ŠŞŤŹ\u{ad}ŽŻ°ą˛ł´ľśˇ¸šşťź˝žż\
    ŔÁÂĂÄĹĆÇČÉĘËĚÍÎĎĐŃŇÓÔŐÖ×ŘŮÚŰÜÝŢß\
    ŕáâăäĺćçčéęëěíîďđńňóôőö÷řůúűüýţ˙";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1250,
    Iso8859_2,
}

impl Encoding {
    pub const ALL: [Encoding; 5] =
        [Encoding::Utf8, Encoding::Windows1250, Encoding::Iso8859_2, Encoding::Utf16Le, Encoding::Utf16Be];

    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Windows1250 => "Windows-1250",
            Encoding::Iso8859_2 => "ISO 8859-2",
        }
    }

    /// `None` when the encoding does not have the character.
    pub fn encode(self, ch: char) -> Option<Vec<u8>> {
        let one_byte = |table: &str, first: u8| match ch {
            '\0'..='\x7f' => Some(vec![ch as u8]),
            '\u{fffd}' => None,
            _ => table.chars().position(|known| known == ch).map(|at| vec![first + at as u8]),
        };
        let units = |bytes: fn(u16) -> [u8; 2]| ch.encode_utf16(&mut [0; 2]).iter().flat_map(|unit| bytes(*unit)).collect();
        match self {
            Encoding::Utf8 => Some(ch.encode_utf8(&mut [0; 4]).as_bytes().to_vec()),
            Encoding::Utf16Le => Some(units(u16::to_le_bytes)),
            Encoding::Utf16Be => Some(units(u16::to_be_bytes)),
            Encoding::Windows1250 => one_byte(WINDOWS_1250, 0x80),
            Encoding::Iso8859_2 => one_byte(ISO_8859_2, 0xa0),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Decoded {
    pub text: String,
    pub encoding: Encoding,
}

/// Reads `data` in the encoding the user chose, whatever they are. U+FFFD stands for what means
/// nothing in it.
pub fn decode_as(data: &[u8], encoding: Encoding, truncated: bool) -> String {
    let utf16 = |bom: [u8; 2], unit: fn([u8; 2]) -> u16| {
        let data = data.strip_prefix(&bom).unwrap_or(data);
        let units = data.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
        let mut text: String = char::decode_utf16(units).map(|unit| unit.unwrap_or('\u{fffd}')).collect();
        if data.len() % 2 != 0 {
            text.push('\u{fffd}');
        }
        text
    };
    let one_byte = |table: &str, first: u8| {
        let table: Vec<char> = table.chars().collect();
        data.iter().map(|byte| one_byte_char(*byte, &table, first).unwrap_or('\u{fffd}')).collect()
    };
    let mut text = match encoding {
        Encoding::Utf8 => String::from_utf8_lossy(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data)).into_owned(),
        Encoding::Utf16Le => utf16([0xff, 0xfe], u16::from_le_bytes),
        Encoding::Utf16Be => utf16([0xfe, 0xff], u16::from_be_bytes),
        Encoding::Windows1250 => one_byte(WINDOWS_1250, 0x80),
        Encoding::Iso8859_2 => one_byte(ISO_8859_2, 0xa0),
    };
    if truncated && text.ends_with('\u{fffd}') {
        text.pop();
    }
    // The text widget takes no NUL.
    text.replace('\0', "\u{fffd}")
}

fn one_byte_char(byte: u8, table: &[char], first: u8) -> Option<char> {
    match byte {
        0..=0x7f => Some(char::from(byte)),
        _ => table.get(usize::from(byte.checked_sub(first)?)).copied().filter(|ch| *ch != '\u{fffd}'),
    }
}

/// The text in `data`, or `None` for binary data. `truncated` says that the file goes on, so
/// that a character may be cut at the end.
pub fn decode(data: &[u8], truncated: bool) -> Option<Decoded> {
    if let Some(rest) = data.strip_prefix(&[0xff, 0xfe]) {
        return decode_utf16(rest, truncated, u16::from_le_bytes).map(|text| Decoded { text, encoding: Encoding::Utf16Le });
    }
    if let Some(rest) = data.strip_prefix(&[0xfe, 0xff]) {
        return decode_utf16(rest, truncated, u16::from_be_bytes).map(|text| Decoded { text, encoding: Encoding::Utf16Be });
    }
    if data.contains(&0) {
        return None;
    }
    let data = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    let utf8 = match std::str::from_utf8(data) {
        Ok(text) => Some(text),
        Err(error) if truncated && error.error_len().is_none() => std::str::from_utf8(&data[..error.valid_up_to()]).ok(),
        Err(_) => None,
    };
    match utf8 {
        Some(text) => Some(Decoded { text: text.to_owned(), encoding: Encoding::Utf8 }),
        None => decode_legacy(data),
    }
}

fn decode_utf16(data: &[u8], truncated: bool, unit: fn([u8; 2]) -> u16) -> Option<String> {
    if data.len() % 2 != 0 && !truncated {
        return None;
    }
    let units = data.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
    let mut decoded = char::decode_utf16(units).peekable();
    let mut text = String::with_capacity(data.len() / 2);
    while let Some(next) = decoded.next() {
        match next {
            Ok('\0') => return None,
            Ok(ch) => text.push(ch),
            Err(_) if truncated && decoded.peek().is_none() => {}
            Err(_) => return None,
        }
    }
    Some(text)
}

/// One byte per character. Any bytes could be read so, therefore what does not look like
/// a text in a language with Latin letters is refused.
fn decode_legacy(data: &[u8]) -> Option<Decoded> {
    let is_control = |byte: u8| byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r' | 0x0c | 0x1b) || byte == 0x7f;
    if data.iter().any(|byte| is_control(*byte)) {
        return None;
    }
    let (table, first, encoding) = if is_iso_8859_2(data) {
        (ISO_8859_2, 0xa0, Encoding::Iso8859_2)
    } else {
        (WINDOWS_1250, 0x80, Encoding::Windows1250)
    };
    let table: Vec<char> = table.chars().collect();
    let text = data
        .iter()
        .map(|byte| one_byte_char(*byte, &table, first))
        .collect::<Option<String>>()?;
    // Short Czech words can consist mostly of accented letters. Many letters from other languages
    // mean another alphabet, such as Cyrillic.
    let accented = data.iter().filter(|byte| **byte >= 0x80).count();
    let is_usual = |ch: char| ch.is_ascii() || CZECH_AND_SLOVAK.contains(ch) || !ch.is_alphabetic();
    if accented * 2 > data.len() && !text.chars().all(is_usual) {
        return None;
    }
    Some(Decoded { text, encoding })
}

const CZECH_AND_SLOVAK: &str = "ÁÄČĎÉĚÍĹĽŇÓÔŔŘŠŤÚŮÝŽáäčďéěíĺľňóôŕřšťúůýž";

/// The encodings differ in the letters š, ť and ž, which Windows-1250 has below 0xA0. What they
/// are in ISO 8859-2 are mostly symbols in Windows-1250, which do not stand so in a word. Windows
/// had far more users, so it wins when in doubt: a file with the only word `žák` is `ľák`.
fn is_iso_8859_2(data: &[u8]) -> bool {
    if data.iter().any(|byte| (0x80..0xa0).contains(byte)) {
        return false;
    }
    // Below 0xC0 those which are letters in both encodings.
    let is_letter = |byte: Option<&u8>| {
        byte.is_some_and(|byte| {
            byte.is_ascii_alphabetic()
                || *byte >= 0xc0
                || matches!(byte, 0xa3 | 0xa5 | 0xaa | 0xaf | 0xb3 | 0xb9 | 0xba | 0xbc | 0xbe | 0xbf)
        })
    };
    // ě ř ů and their capitals, in both encodings; Slovak has none of them.
    let is_czech = data.iter().any(|byte| matches!(byte, 0xcc | 0xd8 | 0xd9 | 0xec | 0xf8 | 0xf9));
    // Bytes of Ť and ť, in Windows-1250 « »: how many there are outside words, how many of them
    // begin a word and how many end one.
    let (mut upper, mut upper_begins, mut upper_ends) = (0, 0, 0);
    let (mut lower, mut lower_ends) = (0, 0);
    for (index, byte) in data.iter().enumerate() {
        let following = data.get(index + 1);
        let next = is_letter(following);
        let previous = index > 0 && is_letter(data.get(index - 1));
        let is_iso = match byte {
            // Š Ž, in Windows-1250 © ®.
            0xa9 | 0xae => next,
            // ľ, there µ, which begins a unit.
            0xb5 => next && previous,
            // š, there ą.
            0xb9 => next || previous,
            // ž, there ľ, which no Slovak word has before e, é, i, í, y and ý.
            0xbe => is_czech || following.is_some_and(|byte| matches!(byte, b'e' | b'i' | b'y' | 0xe9 | 0xed | 0xfd)),
            0xab | 0xbb if next && previous => true,
            0xab => {
                upper += 1;
                upper_begins += usize::from(next);
                upper_ends += usize::from(previous);
                false
            }
            0xbb => {
                lower += 1;
                lower_ends += usize::from(previous);
                false
            }
            _ => false,
        };
        if is_iso {
            return true;
        }
    }
    // Quotation marks come in pairs. A single » before a word can be an arrow.
    upper_begins > lower || upper_ends > lower || lower_ends > upper
}

/// Lines with the offset, 16 bytes and what they are in ASCII.
pub fn hex_dump(data: &[u8]) -> String {
    let mut output = String::new();
    for (line, bytes) in data.chunks(16).enumerate() {
        use std::fmt::Write;

        let _ = write!(output, "{:08x}  ", line * 16);
        for index in 0..16 {
            if let Some(byte) = bytes.get(index) {
                let _ = write!(output, "{byte:02x} ");
            } else {
                output.push_str("   ");
            }
            if index == 7 {
                output.push(' ');
            }
        }
        output.push_str(" |");
        for byte in bytes {
            output.push(if (0x20..=0x7e).contains(byte) {
                char::from(*byte)
            } else {
                '.'
            });
        }
        output.push_str("|\n");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANGRAM: &str = "Příliš žluťoučký kůň úpěl ďábelské ódy. ŠŤASTNÝ ŽIVOT\r\n";

    fn encode(text: &str, table: &str, first: u8) -> Vec<u8> {
        text.chars()
            .map(|ch| match u8::try_from(ch) {
                Ok(byte) if byte < 0x80 => byte,
                _ => first + table.chars().position(|known| known == ch).expect("character of the encoding") as u8,
            })
            .collect()
    }

    fn decoded(data: &[u8]) -> Option<(String, &'static str)> {
        decode(data, false).map(|decoded| (decoded.text, decoded.encoding.name()))
    }

    #[test]
    fn tables_are_complete() {
        assert_eq!(WINDOWS_1250.chars().count(), 128);
        assert_eq!(ISO_8859_2.chars().count(), 96);
    }

    #[test]
    fn czech_in_all_encodings() {
        assert_eq!(decoded(PANGRAM.as_bytes()), Some((PANGRAM.to_owned(), "UTF-8")));
        assert_eq!(decoded(&encode(PANGRAM, WINDOWS_1250, 0x80)), Some((PANGRAM.to_owned(), "Windows-1250")));
        assert_eq!(decoded(&encode(PANGRAM, ISO_8859_2, 0xa0)), Some((PANGRAM.to_owned(), "ISO 8859-2")));
        // The known bytes of Windows, not only what our table says.
        assert_eq!(decoded(b"\x8ei\x9eka a \x9akola"), Some(("Žižka a škola".to_owned(), "Windows-1250")));
        assert_eq!(decoded("\u{feff}ahoj".as_bytes()), Some(("ahoj".to_owned(), "UTF-8")));
        for (bom, unit, name) in [
            ([0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2], "UTF-16 LE"),
            ([0xfe, 0xff], u16::to_be_bytes, "UTF-16 BE"),
        ] {
            let data: Vec<u8> = bom.into_iter().chain(PANGRAM.encode_utf16().flat_map(unit)).collect();
            assert_eq!(decoded(&data), Some((PANGRAM.to_owned(), name)));
        }
    }

    #[test]
    fn symbols_do_not_mean_the_other_encoding() {
        let text = "Copyright © 2003, značka ® a «citát» na kopci, ľad";
        assert_eq!(decoded(&encode(text, WINDOWS_1250, 0x80)), Some((text.to_owned(), "Windows-1250")));
    }

    #[test]
    fn short_texts() {
        for text in ["žena", "život", "počítačová síť", "Ťuk na dveře", "SÍŤ DÁL", "šťastný", "může", "kůň", "říší", "veľký ťah, šum"] {
            assert_eq!(decoded(&encode(text, WINDOWS_1250, 0x80)), Some((text.to_owned(), "Windows-1250")));
            let (iso, _) = decoded(&encode(text, ISO_8859_2, 0xa0)).unwrap();
            assert_eq!(iso, text);
        }
        // Only the other encoding would need a letter from below 0xA0.
        for text in ["ľad", "«citát»", "«Ahoj!» a «nazdar», řekl", "»citát«", "» další", "cieľ", "učiteľ", "5 µm", "« zpět"] {
            assert_eq!(decoded(&encode(text, WINDOWS_1250, 0x80)), Some((text.to_owned(), "Windows-1250")));
        }
    }

    #[test]
    fn binary_data_are_no_text() {
        assert_eq!(decoded(b"ab\0c"), None);
        assert_eq!(decoded(&[0x41, 0x01, 0xe1]), None);
        // Unassigned in Windows-1250.
        assert_eq!(decoded(b"abcdef \x81"), None);
        // Cyrillic letters would come out as nonsense.
        assert_eq!(decoded(&[0xcf, 0xf0, 0xe8, 0xe2, 0xe5, 0xf2]), None);
        assert_eq!(decoded(&[0xff, 0xfe, 0x00, 0x00]), None);
    }

    #[test]
    fn chosen_encoding() {
        for (encoding, table, first) in
            [(Encoding::Windows1250, WINDOWS_1250, 0x80), (Encoding::Iso8859_2, ISO_8859_2, 0xa0)]
        {
            // Too little to be recognized.
            assert_eq!(decode_as(&encode("než žák", table, first), encoding, false), "než žák");
        }
        for encoding in Encoding::ALL {
            // Nonsense, but something the text widget can show.
            let all: Vec<u8> = (0..=255).collect();
            assert!(!decode_as(&all, encoding, false).contains('\0'));
            assert_eq!(decode_as(&[], encoding, false), "");
        }
        assert_eq!(decode_as("\u{feff}kůň".as_bytes(), Encoding::Utf8, false), "kůň");
        assert_eq!(decode_as(&"kůň".as_bytes()[..4], Encoding::Utf8, false), "ků\u{fffd}");
        assert_eq!(decode_as(&"kůň".as_bytes()[..4], Encoding::Utf8, true), "ků");
        // Without the mark at the beginning UTF-16 cannot be recognized.
        assert_eq!(decode_as(&[0x41, 0x00, 0x48, 0x01], Encoding::Utf16Le, false), "Aň");
        assert_eq!(decode_as(&[0x00, 0x41, 0x01, 0x48, 0x01], Encoding::Utf16Be, false), "Aň\u{fffd}");
        assert_eq!(decode_as(&[0x00, 0x41, 0x01, 0x48, 0x01], Encoding::Utf16Be, true), "Aň");
    }

    #[test]
    fn character_cut_at_the_end() {
        let data = "aé".as_bytes();
        assert_eq!(decode(&data[..2], true).map(|decoded| decoded.text), Some("a".to_owned()));
        // Half of a surrogate pair.
        let data = [0xff, 0xfe, 0x61, 0x00, 0x3d, 0xd8];
        assert_eq!(decode(&data, true).map(|decoded| decoded.text), Some("a".to_owned()));
        assert_eq!(decode(&data, false), None);
        // Half of a unit.
        for data in [[0xff, 0xfe, 0x41, 0x00, 0x42], [0xfe, 0xff, 0x00, 0x41, 0x00]] {
            assert_eq!(decode(&data, true).map(|decoded| decoded.text), Some("A".to_owned()));
            assert_eq!(decode(&data, false), None);
        }
    }
}
