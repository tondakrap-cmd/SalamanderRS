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

#[derive(Debug, PartialEq)]
pub struct Decoded {
    pub text: String,
    pub encoding: &'static str,
}

/// The text in `data`, or `None` for binary data. `truncated` says that the file goes on, so
/// that a character may be cut at the end.
pub fn decode(data: &[u8], truncated: bool) -> Option<Decoded> {
    if let Some(rest) = data.strip_prefix(&[0xff, 0xfe]) {
        return decode_utf16(rest, truncated, u16::from_le_bytes).map(|text| Decoded { text, encoding: "UTF-16 LE" });
    }
    if let Some(rest) = data.strip_prefix(&[0xfe, 0xff]) {
        return decode_utf16(rest, truncated, u16::from_be_bytes).map(|text| Decoded { text, encoding: "UTF-16 BE" });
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
        Some(text) => Some(Decoded { text: text.to_owned(), encoding: "UTF-8" }),
        None => decode_legacy(data),
    }
}

fn decode_utf16(data: &[u8], truncated: bool, unit: fn([u8; 2]) -> u16) -> Option<String> {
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
    let accented = data.iter().filter(|byte| **byte >= 0x80).count();
    if data.iter().any(|byte| is_control(*byte)) || accented * 2 > data.len() {
        return None;
    }
    let (table, first, encoding) = if is_iso_8859_2(data) {
        (ISO_8859_2, 0xa0, "ISO 8859-2")
    } else {
        (WINDOWS_1250, 0x80, "Windows-1250")
    };
    let table: Vec<char> = table.chars().collect();
    let text = data
        .iter()
        .map(|byte| match byte {
            0..=0x7f => Some(char::from(*byte)),
            _ => table.get(usize::from(byte.checked_sub(first)?)).copied().filter(|ch| *ch != '\u{fffd}'),
        })
        .collect::<Option<String>>()?;
    Some(Decoded { text, encoding })
}

/// The encodings differ in the letters š, ť and ž, which Windows-1250 has below 0xA0. What they
/// are in ISO 8859-2 are mostly symbols in Windows-1250, which do not stand so in a word. Windows
/// had far more users, so it wins when in doubt.
fn is_iso_8859_2(data: &[u8]) -> bool {
    if data.iter().any(|byte| (0x80..0xa0).contains(byte)) {
        return false;
    }
    let is_letter = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphabetic() || *byte >= 0xc0);
    data.iter().enumerate().any(|(index, byte)| {
        let next = is_letter(data.get(index + 1));
        let previous = index > 0 && is_letter(data.get(index - 1));
        match byte {
            // Š Ž, in Windows-1250 © ®.
            0xa9 | 0xae => next,
            // š, there ą.
            0xb9 => next || previous,
            // Ť ť, there « ».
            0xab | 0xbb => next && previous,
            _ => false,
        }
    })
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
        decode(data, false).map(|decoded| (decoded.text, decoded.encoding))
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
    fn character_cut_at_the_end() {
        let data = "aé".as_bytes();
        assert_eq!(decode(&data[..2], true).map(|decoded| decoded.text), Some("a".to_owned()));
        // Half of a surrogate pair.
        let data = [0xff, 0xfe, 0x61, 0x00, 0x3d, 0xd8];
        assert_eq!(decode(&data, true).map(|decoded| decoded.text), Some("a".to_owned()));
        assert_eq!(decode(&data, false), None);
    }
}
