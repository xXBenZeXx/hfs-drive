//! How HFS+ stores, sorts and compares names.
//!
//! Names are UTF-16. Letters with accents are stored split up ("ä" as "a" + "¨").
//! Upper and lower case count as equal, following a fixed table from the 1990s that
//! differs from what Windows does. The sort order depends on it, so it has to match
//! exactly, or a Mac would no longer find the files.

use std::cmp::Ordering;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::{canonical_combining_class, decompose_canonical};

/// Case folding as published in Apple's Technical Note TN1150. 0 means "ignore this character".
fn fold_rule(c: u16) -> u16 {
    match c {
        0x0000 => 0xFFFF,
        0x0041..=0x005A | 0x00C6 | 0x00D0 | 0x00D8 | 0x00DE => c + 0x20,
        0x0110 | 0x0126 | 0x0132 | 0x013F | 0x0141 | 0x014A | 0x0152 | 0x0166 | 0x0182 | 0x0184
        | 0x0187 | 0x018B | 0x0191 | 0x0198 | 0x01A2 | 0x01A4 | 0x01A7 | 0x01AC | 0x01B3 | 0x01B5
        | 0x01B8 | 0x01BC | 0x01E4 => c + 1,
        0x0181 => 0x0253,
        0x0186 => 0x0254,
        0x0189 => 0x0256,
        0x018A => 0x0257,
        0x018E => 0x01DD,
        0x018F => 0x0259,
        0x0190 => 0x025B,
        0x0193 => 0x0260,
        0x0194 => 0x0263,
        0x0196 => 0x0269,
        0x0197 => 0x0268,
        0x019C => 0x026F,
        0x019D => 0x0272,
        0x019F => 0x0275,
        0x01A9 => 0x0283,
        0x01AE => 0x0288,
        0x01B1 => 0x028A,
        0x01B2 => 0x028B,
        0x01B7 => 0x0292,
        0x01C4 | 0x01C5 => 0x01C6,
        0x01C7 | 0x01C8 => 0x01C9,
        0x01CA | 0x01CB => 0x01CC,
        0x01F1 | 0x01F2 => 0x01F3,
        0x03A2 => c,
        0x0391..=0x03A9 => c + 0x20,
        0x03E2..=0x03EE if c % 2 == 0 => c + 1,
        0x0402 | 0x0404..=0x0406 | 0x0408..=0x040B | 0x040F => c + 0x50,
        0x0419 | 0x0476 => c,
        0x0410..=0x042F => c + 0x20,
        0x0460..=0x0480 if c % 2 == 0 => c + 1,
        0x0490..=0x04BE if c % 2 == 0 => c + 1,
        0x04C3 | 0x04C7 | 0x04CB => c + 1,
        0x0531..=0x0556 | 0x10A0..=0x10C5 => c + 0x30,
        0x200C..=0x200F | 0x202A..=0x202E | 0x206A..=0x206F | 0xFEFF => 0,
        0x2160..=0x216F => c + 0x10,
        0xFF21..=0xFF3A => c + 0x20,
        _ => c,
    }
}

fn fold_table() -> &'static [u16] {
    static TABLE: OnceLock<Vec<u16>> = OnceLock::new();
    TABLE.get_or_init(|| (0..=0xFFFFu16).map(fold_rule).collect())
}

/// The name as it takes part in case-insensitive comparisons.
pub fn fold(name: &[u16]) -> Vec<u16> {
    let t = fold_table();
    name.iter().map(|&c| t[c as usize]).filter(|&c| c != 0).collect()
}

/// Compares a name from disk (big-endian bytes) with an already folded name.
pub fn cmp_folded(raw_be: &[u8], folded: &[u16]) -> Ordering {
    let t = fold_table();
    let mut a = raw_be
        .chunks_exact(2)
        .map(|b| t[u16::from_be_bytes([b[0], b[1]]) as usize])
        .filter(|&c| c != 0);
    let mut b = folded.iter().copied();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x != y => return x.cmp(&y),
            _ => {}
        }
    }
}

/// Compares a name from disk with another name, unit by unit (case-sensitive volumes).
pub fn cmp_binary(raw_be: &[u8], name: &[u16]) -> Ordering {
    raw_be
        .chunks_exact(2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .cmp(name.iter().copied())
}

/// Characters HFS+ leaves alone although Unicode would split them today: some ranges
/// Apple excluded on purpose, and letters that did not exist when the format was fixed.
fn stays_composed(c: char) -> bool {
    matches!(c as u32,
        0x2000..=0x2FFF | 0xF900..=0xFAFF | 0x10000.. |
        0x1B06 | 0x1B08 | 0x1B0A | 0x1B0C | 0x1B0E | 0x1B12 | 0x1B3B | 0x1B3D | 0x1B40 | 0x1B41 | 0x1B43)
}

/// Splits accented letters the way HFS+ stores them.
pub fn decompose(name: &[u16]) -> Vec<u16> {
    if name.iter().all(|&c| c < 0xC0) {
        return name.to_vec();
    }
    // Unpaired surrogates are not valid text, but they can occur in names. Keep them.
    let mut units: Vec<Result<char, u16>> = Vec::with_capacity(name.len() + 8);
    for r in char::decode_utf16(name.iter().copied()) {
        match r {
            Ok(c) if stays_composed(c) => units.push(Ok(c)),
            Ok(c) => decompose_canonical(c, |d| units.push(Ok(d))),
            Err(e) => units.push(Err(e.unpaired_surrogate())),
        }
    }
    // Several marks on one letter have a fixed order.
    let class = |u: &Result<char, u16>| u.map_or(0, canonical_combining_class);
    let mut i = 0;
    while i < units.len() {
        if class(&units[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < units.len() && class(&units[i]) != 0 {
            i += 1;
        }
        units[start..i].sort_by_key(class);
    }
    let mut out = Vec::with_capacity(units.len());
    let mut buf = [0u16; 2];
    for u in units {
        match u {
            Ok(c) => out.extend_from_slice(c.encode_utf16(&mut buf)),
            Err(s) => out.push(s),
        }
    }
    out
}

/// Joins split letters again, which is what Windows programs expect. Names that would not
/// survive the way back are returned unchanged.
pub fn compose(raw: &[u16]) -> Vec<u16> {
    if raw.iter().all(|&c| c < 0x300) {
        return raw.to_vec();
    }
    let Ok(text) = String::from_utf16(raw) else {
        return raw.to_vec();
    };
    let joined: Vec<u16> = text.nfc().collect::<String>().encode_utf16().collect();
    if decompose(&joined) == raw { joined } else { raw.to_vec() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }
    fn be(s: &[u16]) -> Vec<u8> {
        s.iter().flat_map(|c| c.to_be_bytes()).collect()
    }
    fn cmp(a: &str, b: &str) -> Ordering {
        cmp_folded(&be(&u(a)), &fold(&u(b)))
    }

    #[test]
    fn case_does_not_matter() {
        assert_eq!(cmp("ReadMe.TXT", "readme.txt"), Ordering::Equal);
        assert_eq!(cmp("ЖУРНАЛ", "журнал"), Ordering::Equal);
        // "ß" has no partner in the table.
        assert_ne!(cmp("strasse", "straße"), Ordering::Equal);
    }

    #[test]
    fn order_matches_the_format() {
        assert_eq!(cmp("a", "B"), Ordering::Less);
        assert_eq!(cmp("abc", "ab"), Ordering::Greater);
        assert_eq!(cmp("", "a"), Ordering::Less);
        // The private folder starts with four zero characters and sorts behind everything.
        assert_eq!(cmp("\0\0\0\0HFS+ Private Data", "\u{FFFD}z"), Ordering::Greater);
        // Invisible direction marks are skipped.
        assert_eq!(cmp("a\u{200F}b", "ab"), Ordering::Equal);
    }

    #[test]
    fn umlauts_are_split_and_joined() {
        let nfc = u("Übergröße für Äpfel.txt");
        let nfd = decompose(&nfc);
        assert_eq!(nfd, u("U\u{308}bergro\u{308}ße fu\u{308}r A\u{308}pfel.txt"));
        assert_eq!(compose(&nfd), nfc);
    }

    #[test]
    fn hangul_and_multiple_marks() {
        let nfc = u("한글 ế");
        assert_eq!(compose(&decompose(&nfc)), nfc);
        // The marks arrive in the wrong order and must be sorted: dot below (220) before circumflex (230).
        assert_eq!(decompose(&u("e\u{302}\u{323}")), u("e\u{323}\u{302}"));
    }

    #[test]
    fn excluded_characters_stay_as_they_are() {
        // Angstrom sign, and a surrogate without a partner.
        let odd = [0x212B, 0xD800, 0x41];
        assert_eq!(decompose(&odd), odd);
        assert_eq!(compose(&odd), odd);
    }

    #[test]
    fn binary_order_for_case_sensitive_volumes() {
        assert_eq!(cmp_binary(&be(&u("A")), &u("a")), Ordering::Less);
        assert_eq!(cmp_binary(&be(&u("a")), &u("a")), Ordering::Equal);
        assert_eq!(cmp_binary(&be(&u("ab")), &u("a")), Ordering::Greater);
    }
}
