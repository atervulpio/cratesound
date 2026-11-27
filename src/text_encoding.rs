//! Turning bytes from a file this application did not write into text.
//!
//! Two kinds of sidecar file are read as text here — `.lrc` lyrics and
//! `.cue` sheets — and both routinely come off a tracker in whatever
//! encoding the person who made them happened to have. Neither format
//! carries a declaration of its own encoding, so this is guesswork; the
//! point is to guess the way the files actually are, rather than fail.
//!
//! The order is: a byte-order mark if there is one, then UTF-8 if the
//! bytes are valid UTF-8, then Windows-1251. Only Windows-1251, and no
//! attempt to tell legacy single-byte encodings apart: they have no
//! signature to detect them by, so choosing between several would be
//! guessing twice. The bytes below 0x80 are ASCII in every one of them,
//! so a file's structure — timestamps, keywords — survives whichever it
//! really is, and only the words depend on getting it right.

/// Decodes `raw` to text, honouring a byte-order mark and falling back
/// to Windows-1251 for anything that is not valid UTF-8.
///
/// Reading these files with `read_to_string` fails outright on the
/// first byte that is not UTF-8. For lyrics that would mean no lyrics
/// at all, silently, exactly as if the file were not there.
pub fn decode_text(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        return String::from_utf16_lossy(&rest.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<u16>>());
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        return String::from_utf16_lossy(&rest.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect::<Vec<u16>>());
    }
    let body = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    match std::str::from_utf8(body) {
        Ok(text) => text.to_string(),
        Err(_) => body.iter().map(|&b| cp1251_char(b)).collect(),
    }
}

/// One Windows-1251 byte as a character. The lower half is ASCII; the
/// upper half is the table below, which is the encoding's own layout.
fn cp1251_char(b: u8) -> char {
    const UPPER: [char; 128] = [
        '\u{402}', '\u{403}', '‚', '\u{453}', '„', '…', '†', '‡', '€', '‰', '\u{409}', '‹', '\u{40a}', '\u{40c}', '\u{40b}', '\u{40f}', '\u{452}', '‘', '’', '“', '”', '•', '–', '—', '\u{98}', '™', '\u{459}', '›', '\u{45a}', '\u{45c}', '\u{45b}', '\u{45f}', '\u{a0}', '\u{40e}', '\u{45e}', '\u{408}', '¤',
        '\u{490}', '¦', '§', '\u{401}', '©', '\u{404}', '«', '¬', '\u{ad}', '®', '\u{407}', '°', '±', '\u{406}', '\u{456}', '\u{491}', 'µ', '¶', '·', '\u{451}', '№', '\u{454}', '»', '\u{458}', '\u{405}', '\u{455}', '\u{457}', '\u{410}', '\u{411}', '\u{412}', '\u{413}', '\u{414}', '\u{415}', '\u{416}', '\u{417}', '\u{418}', '\u{419}',
        '\u{41a}', '\u{41b}', '\u{41c}', '\u{41d}', '\u{41e}', '\u{41f}', '\u{420}', '\u{421}', '\u{422}', '\u{423}', '\u{424}', '\u{425}', '\u{426}', '\u{427}', '\u{428}', '\u{429}', '\u{42a}', '\u{42b}', '\u{42c}', '\u{42d}', '\u{42e}', '\u{42f}', '\u{430}', '\u{431}', '\u{432}', '\u{433}', '\u{434}', '\u{435}', '\u{436}', '\u{437}', '\u{438}', '\u{439}', '\u{43a}', '\u{43b}', '\u{43c}', '\u{43d}', '\u{43e}', '\u{43f}',
        '\u{440}', '\u{441}', '\u{442}', '\u{443}', '\u{444}', '\u{445}', '\u{446}', '\u{447}', '\u{448}', '\u{449}', '\u{44a}', '\u{44b}', '\u{44c}', '\u{44d}', '\u{44e}', '\u{44f}',
    ];
    if b < 0x80 {
        b as char
    } else {
        UPPER[(b - 0x80) as usize]
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// Windows-1251 is what a `.lrc` or `.cue` off a Russian-language
    /// tracker actually tends to be, and reading it as UTF-8 fails on
    /// the first Cyrillic byte.
    #[test]
    fn windows_1251_bytes_come_back_as_the_words_they_stand_for() {
        // Collected rather than left as a literal array, so the
        // premise check below is a real runtime check and not one the
        // compiler folds away with a warning about it.
        let raw: Vec<u8> = [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2].into_iter().collect(); // "Privet", in Cyrillic
        assert!(std::str::from_utf8(&raw).is_err(), "test premise: not UTF-8");
        assert_eq!(decode_text(&raw), "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
    }

    #[test]
    fn utf8_is_read_as_utf8_with_or_without_a_mark() {
        assert_eq!(decode_text("\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}".as_bytes()), "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice("\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}".as_bytes());
        assert_eq!(decode_text(&with_bom), "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}", "the mark is not part of the text");
        assert_eq!(decode_text(b"plain ascii"), "plain ascii");
    }

    /// UTF-16 with a mark is what Windows ripping tools write, and it
    /// must not fall through to the single-byte guess — every character
    /// would come apart into two.
    #[test]
    fn utf16_with_a_mark_is_decoded_as_utf16() {
        let le: Vec<u8> = [0xFF, 0xFE].iter().copied().chain("\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}".encode_utf16().flat_map(|u| u.to_le_bytes())).collect();
        assert_eq!(decode_text(&le), "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
        let be: Vec<u8> = [0xFE, 0xFF].iter().copied().chain("\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}".encode_utf16().flat_map(|u| u.to_be_bytes())).collect();
        assert_eq!(decode_text(&be), "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
    }

    #[test]
    fn the_lower_half_is_ascii_in_every_case() {
        for b in 0u8..0x80 {
            assert_eq!(cp1251_char(b), b as char, "byte {b:#04x} must decode as its ASCII character");
        }
    }
}
