//! Names of files, the way APFS compares and stores them.

use super::characters::Characters;
use crate::error::{Error, Result};
use crate::names;
use crate::unicode;
use unicode_normalization::UnicodeNormalization;

/// Room for the length of a name in front of it, including the zero at its end.
pub(super) const LENGTH_BITS: u32 = 10;
/// Longest name Windows and macOS can handle, in units of UTF-16.
const MAX_NAME: usize = 255;

/// The name in the form Windows programs expect.
pub(super) fn shown(name: &str) -> Vec<u16> {
    // The Finder shows a colon as a slash, and HFS+ stores it like that.
    let name: String = name.nfc().map(|c| if c == ':' { '/' } else { c }).collect();
    names::shortened(names::allowed(name.encode_utf16().collect()))
}

/// Names a Mac would not accept must not get on its drive.
fn accepted(name: &[u16], mac: Characters) -> Result<String> {
    let out = String::from_utf16(name).ok().filter(|n| mac.allow(n)).ok_or(Error::InvalidName)?;
    if name.len() > MAX_NAME { Err(Error::NameTooLong) } else { Ok(out) }
}

/// The name of a new item, as it was typed on Windows.
pub(super) fn for_new_item(name: &[u16], mac: Characters) -> Result<String> {
    names::check(name)?;
    accepted(name, mac)
}

/// The new name of an item that is moved or renamed on Windows. Characters that Windows only shows
/// as look-alikes stay what they are if the item had such characters before.
pub(super) fn for_renamed_item(old: &str, new: &[u16], mac: Characters) -> Result<String> {
    let before = shown(old);
    if before == new {
        return Ok(old.into());
    }
    let had_others = before != unicode::compose(&unicode::decompose(&old.encode_utf16().collect::<Vec<u16>>()));
    match names::undo_lookalikes(new) {
        Some(original) if had_others => Ok(accepted(&original, mac)?.replace('/', ":")),
        _ => for_new_item(new, mac),
    }
}

/// Upper and lower case as in Unicode's own table for this purpose.
fn fold(c: char, out: &mut String) {
    match c {
        // Letters without a partner that the rule below would give one.
        'ı' => out.push(c),
        'ẞ' => out.push_str("ss"),
        // The Cherokee got their capital letters first.
        '\u{13A0}'..='\u{13FD}' | '\u{AB70}'..='\u{ABBF}' => out.extend(c.to_uppercase()),
        _ => out.extend(c.to_uppercase().flat_map(char::to_lowercase)),
    }
}

/// Names are the same if this returns the same for them. How accents are stored never matters.
pub(super) fn folded(name: &str, ignore_case: bool) -> String {
    match (ignore_case, name.is_ascii()) {
        (true, true) => name.to_ascii_lowercase(),
        (false, true) => name.into(),
        (false, false) => name.nfd().collect(),
        (true, false) => {
            let mut out = String::with_capacity(name.len() + 8);
            name.nfd().for_each(|c| fold(c, &mut out));
            out.nfd().collect()
        }
    }
}

/// What stands in front of a name in a folder: a number made from it, which decides about the order,
/// and its length.
pub(super) fn number(name: &str, ignore_case: bool) -> u32 {
    let mut crc = !0u32;
    for byte in folded(name, ignore_case).chars().flat_map(|c| (c as u32).to_le_bytes()) {
        crc = CASTAGNOLI[usize::from(crc as u8 ^ byte)] ^ crc >> 8;
    }
    crc << LENGTH_BITS | (name.len() as u32 + 1)
}

/// The usual table for a checksum with this polynomial.
static CASTAGNOLI: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let (mut c, mut bit) = (i as u32, 0);
        while bit < 8 {
            c = if c & 1 != 0 { c >> 1 ^ 0x82F6_3B78 } else { c >> 1 };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn numbers_are_the_same_as_on_a_mac() {
        // These two are on every volume.
        assert_eq!(number("private-dir", true), 0x2B_29A3 << 10 | 12);
        assert_eq!(number("root", true), 0x2D_9C79 << 10 | 5);
        assert_eq!(number("ROOT", true), number("root", true));
        assert_ne!(number("ROOT", false), number("root", false));
    }

    #[test]
    fn case_and_accents_do_not_matter() {
        let same = |a, b| folded(a, true) == folded(b, true);
        assert!(same("Übergröße", "U\u{308}BERGRO\u{308}SSE"));
        assert!(same("ὈΔΥΣΣΕΎΣ", "ὀδυσσεύς"));
        assert!(same("\u{1E9E}", "SS") && same("ﬁ", "FI") && same("Ꮳ", "ꮳ"));
        assert!(!same("ı", "i") && !same("a", "ä"));
        assert_eq!(folded("Ä", false), "A\u{308}");
    }

    #[test]
    fn names_from_windows() {
        let for_new_item = |name: &[u16]| super::for_new_item(name, Characters::Unicode17);
        let for_renamed_item = |old: &str, new: &[u16]| super::for_renamed_item(old, new, Characters::Unicode17);
        assert_eq!(for_new_item(&u("Größe.txt")).unwrap(), "Größe.txt");
        assert!(matches!(for_new_item(&u("a:b")), Err(Error::InvalidName)));
        assert!(matches!(for_new_item(&[0x41, 0xD800]), Err(Error::InvalidName)));
        assert!(matches!(for_new_item(&u(&"x".repeat(256))), Err(Error::NameTooLong)));
        // A name the Finder shows as "a/b?" keeps these characters if something else changes.
        let old = "a:b?.txt";
        let new: Vec<u16> = shown(old).iter().map(|&c| if c == b'b' as u16 { b'c' as u16 } else { c }).collect();
        assert_eq!(for_renamed_item(old, &new).unwrap(), "a:c?.txt");
        assert_eq!(for_renamed_item(old, &shown(old)).unwrap(), old);
        // Without such characters, somebody wants the look-alikes themselves.
        assert_eq!(for_renamed_item("ab.txt", &u("a？.txt")).unwrap(), "a？.txt");
        assert_eq!(for_renamed_item("u\u{308}.txt", &u("ü？.txt")).unwrap(), "ü？.txt");
    }

    #[test]
    fn characters_the_mac_does_not_know() {
        let (old, new) = (Characters::Unicode14, Characters::Unicode17);
        assert!(matches!(for_new_item(&u("🩷.txt"), old), Err(Error::InvalidName)));
        assert_eq!(for_new_item(&u("🩷.txt"), new).unwrap(), "🩷.txt");
        for before in ["a.txt", "a:b.txt"] {
            assert!(matches!(for_renamed_item(before, &u("a∕🩷.txt"), old), Err(Error::InvalidName)));
            assert!(matches!(for_renamed_item(before, &u("a∕\u{378}.txt"), new), Err(Error::InvalidName)));
        }
        // A Mac has put it there, and the name stays the same.
        assert_eq!(for_renamed_item("🩷.txt", &u("🩷.txt"), old).unwrap(), "🩷.txt");
    }
}
