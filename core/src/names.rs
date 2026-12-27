//! Translates between names on a Mac drive and names Windows can handle.
//!
//! Macs allow characters that Windows forbids, such as `?` or `"`. Those are shown as
//! look-alikes ("What？.txt"). Opening such a file finds the original again.

use crate::error::{Error, Result};
use crate::unicode;
use std::collections::HashMap;

/// (on the Mac, shown on Windows)
const LOOKALIKES: [(u16, u16); 9] = [
    (b'/' as u16, 0xFF0F),
    (b'\\' as u16, 0xFF3C),
    (b':' as u16, 0xFF1A),
    (b'*' as u16, 0xFF0A),
    (b'?' as u16, 0xFF1F),
    (b'"' as u16, 0xFF02),
    (b'<' as u16, 0xFF1C),
    (b'>' as u16, 0xFF1E),
    (b'|' as u16, 0xFF5C),
];
/// Control characters appear as their pictures, for example "Icon␍".
const CONTROL_PICTURES: u16 = 0x2400;
const SPACE: u16 = b' ' as u16;
const DOT: u16 = b'.' as u16;
const SHOWN_SPACE: u16 = 0x2420;
const SHOWN_DOT: u16 = 0xFF0E;
/// Difference between "A" and the wide "Ａ".
const WIDE: u16 = 0xFEE0;

/// Longest name HFS+ can store, in UTF-16 units after splitting accents.
pub const MAX_NAME: usize = 255;

/// Names like CON or NUL.txt mean devices on Windows.
fn is_device_name(name: &[u16]) -> bool {
    let stem = name.split(|&c| c == DOT).next().unwrap_or(&[]);
    let Ok(stem) = String::from_utf16(stem) else { return false };
    let stem = stem.trim_end().to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        s => {
            let digit = s.strip_prefix("COM").or_else(|| s.strip_prefix("LPT"));
            matches!(digit, Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
        }
    }
}

/// The name Windows gets to see for a name on the Mac drive.
pub fn to_windows(raw: &[u16]) -> Vec<u16> {
    allowed(unicode::compose(raw))
}

/// Replaces everything in a name that Windows does not allow.
pub fn allowed(name: Vec<u16>) -> Vec<u16> {
    let mut out = name;
    for c in out.iter_mut() {
        if *c < 0x20 {
            *c += CONTROL_PICTURES;
        } else if let Some(&(_, shown)) = LOOKALIKES.iter().find(|(mac, _)| mac == c) {
            *c = shown;
        }
    }
    // Windows silently drops spaces and dots at the end of a name.
    match out.last_mut() {
        Some(c) if *c == SPACE => *c = SHOWN_SPACE,
        Some(c) if *c == DOT => *c = SHOWN_DOT,
        _ => {}
    }
    if is_device_name(&out) {
        out[0] += WIDE;
    }
    out
}

/// Undoes the replacements of [`to_windows`]. `None` if there is nothing to undo.
pub(crate) fn undo_lookalikes(name: &[u16]) -> Option<Vec<u16>> {
    let mut out: Vec<u16> = name
        .iter()
        .map(|&c| match c {
            0x2400..=0x241F => c - CONTROL_PICTURES,
            _ => LOOKALIKES.iter().find(|(_, shown)| *shown == c).map_or(c, |(mac, _)| *mac),
        })
        .collect();
    match out.last_mut() {
        Some(c) if *c == SHOWN_SPACE => *c = SPACE,
        Some(c) if *c == SHOWN_DOT => *c = DOT,
        _ => {}
    }
    if let Some(&first) = out.first()
        && (WIDE + 0x41..=WIDE + 0x7A).contains(&first)
    {
        let mut plain = out.clone();
        plain[0] -= WIDE;
        if is_device_name(&plain) {
            out = plain;
        }
    }
    (out != name).then_some(out)
}

/// Names to look for on the Mac drive when Windows asks for `name`, most likely one first.
pub fn candidates(name: &[u16]) -> Vec<Vec<u16>> {
    let mut list = vec![unicode::decompose(name)];
    let mut add = |n: Vec<u16>| {
        if !list.contains(&n) {
            list.push(n);
        }
    };
    // Written by something that did not split accents.
    add(name.to_vec());
    if let Some(original) = undo_lookalikes(name) {
        add(unicode::decompose(&original));
        add(original);
    }
    list
}

/// True if [`to_windows`] may have changed this name beyond recognition, so that only a look
/// through the whole folder can tell whether it exists.
pub fn needs_folder_scan(name: &[u16]) -> bool {
    name.contains(&DUPLICATE_MARK) || undo_lookalikes(name).is_some()
}

/// Separates the counter when two Mac names would look the same on Windows.
const DUPLICATE_MARK: u16 = 0x207D; // ⁽

/// Makes the n-th duplicate of a shown name distinguishable: "a？b⁽2⁾.txt".
pub fn numbered(name: &[u16], n: usize) -> Vec<u16> {
    let mut mark = vec![DUPLICATE_MARK];
    mark.extend(n.to_string().encode_utf16());
    mark.push(0x207E);
    marked(name, &mark)
}

/// Cuts a name that is too long for Windows: "a very long na….txt".
pub fn shortened(name: Vec<u16>) -> Vec<u16> {
    if name.len() > MAX_NAME { marked(&name, &[0x2026]) } else { name }
}

/// Puts something in front of the extension. Windows allows 255 units, so the first part may
/// have to be shortened.
pub fn marked(name: &[u16], mark: &[u16]) -> Vec<u16> {
    const LONGEST_EXTENSION: usize = 32;
    let dot = name.iter().rposition(|&c| c == DOT).filter(|&p| p > 0 && name.len() - p <= LONGEST_EXTENSION);
    let (stem, extension) = name.split_at(dot.unwrap_or(name.len()));
    let mut stem = &stem[..stem.len().min(MAX_NAME - mark.len() - extension.len())];
    // Never cut a character in half.
    if let Some((0xD800..0xDC00, rest)) = stem.split_last() {
        stem = rest;
    }
    [stem, mark, extension].concat()
}

/// Gives every item of a folder a name of its own. `key` turns names into something that is the
/// same if Windows cannot tell them apart. Items for which `exact` is true keep their names.
/// Returns whether any of them got another name.
pub fn make_unique<T>(
    list: &mut [(T, Vec<u16>)],
    exact: impl Fn(&T, &[u16]) -> bool,
    key: impl Fn(&[u16]) -> Vec<u16>,
) -> bool {
    let mut changed = false;
    let mut taken: HashMap<Vec<u16>, usize> = HashMap::with_capacity(list.len());
    // Before any name changes.
    let is_exact: Vec<bool> = list.iter().map(|(item, shown)| exact(item, shown)).collect();
    for turn in [true, false] {
        for ((_, shown), _) in list.iter_mut().zip(&is_exact).filter(|(_, e)| **e == turn) {
            let mut k = key(shown);
            let mut n = *taken.get(&k).unwrap_or(&0) + 1;
            taken.insert(k.clone(), n);
            if n > 1 {
                let plain = shown.clone();
                while taken.contains_key(&k) {
                    *shown = numbered(&plain, n);
                    k = key(shown);
                    n += 1;
                }
                taken.insert(k, 1);
                changed = true;
            }
        }
    }
    changed
}

/// Refuses names that cannot exist on a Mac.
pub(crate) fn check(name: &[u16]) -> Result<()> {
    let impossible = |&c: &u16| c == b':' as u16 || c == b'/' as u16 || c == 0;
    if name.is_empty() || name == [DOT] || name == [DOT, DOT] || name.iter().any(impossible) {
        return Err(Error::InvalidName);
    }
    Ok(())
}

/// Checks a name typed on Windows and brings it into the form HFS+ stores.
pub fn for_new_item(name: &[u16]) -> Result<Vec<u16>> {
    check(name)?;
    decomposed(name)
}

fn decomposed(name: &[u16]) -> Result<Vec<u16>> {
    let raw = unicode::decompose(name);
    if raw.len() > MAX_NAME { Err(Error::NameTooLong) } else { Ok(raw) }
}

/// The new name of an item that is moved or renamed on Windows. Characters that Windows only
/// shows as look-alikes stay what they are if the item had such characters before.
pub fn for_renamed_item(old: &[u16], new: &[u16]) -> Result<Vec<u16>> {
    let shown = to_windows(old);
    if shown == new {
        return Ok(old.to_vec());
    }
    match undo_lookalikes(new) {
        Some(original) if shown != unicode::compose(old) => decomposed(&original),
        _ => for_new_item(new),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }
    fn shown(s: &str) -> String {
        String::from_utf16(&to_windows(&u(s))).unwrap()
    }

    #[test]
    fn forbidden_characters_are_replaced_and_found_again() {
        for name in ["What? \"Yes\" <1/2>|*.txt", "Icon\r", "ends with dot.", "ends with space ", "NUL", "con.txt", "a:b\\c"] {
            let win = to_windows(&u(name));
            assert!(candidates(&win).contains(&u(name)), "{name:?} is not found again");
            assert!(!win.iter().any(|&c| c < 0x20 || "\\/:*?\"<>|".encode_utf16().any(|f| f == c)), "{name:?}");
        }
        assert_eq!(shown("What?.txt"), "What？.txt");
        assert_eq!(shown("Icon\r"), "Icon␍");
        assert_eq!(shown("nul.txt"), "ｎul.txt");
    }

    #[test]
    fn ordinary_names_stay_the_same() {
        for name in ["Brief an Oma.docx", "console.log", "COM10", "Nullpunkt", ".DS_Store", "日本語。txt"] {
            assert_eq!(shown(name), name);
            assert!(!needs_folder_scan(&u(name)));
        }
    }

    #[test]
    fn umlauts_are_joined_for_windows() {
        assert_eq!(shown("U\u{308}ber.txt"), "Über.txt");
        assert_eq!(candidates(&u("Über.txt"))[0], u("U\u{308}ber.txt"));
    }

    #[test]
    fn new_names_are_checked() {
        assert!(matches!(for_new_item(&u("..")), Err(Error::InvalidName)));
        assert!(matches!(for_new_item(&u("a:b")), Err(Error::InvalidName)));
        // 200 umlauts take 400 units once they are split.
        assert!(matches!(for_new_item(&u(&"ü".repeat(200))), Err(Error::NameTooLong)));
        assert_eq!(for_new_item(&u("für")).unwrap(), u("fu\u{308}r"));
    }

    #[test]
    fn renaming_keeps_special_characters() {
        let old = u("What?.txt");
        assert_eq!(for_renamed_item(&old, &u("What？.txt")).unwrap(), old);
        assert_eq!(for_renamed_item(&old, &u("What？ now.txt")).unwrap(), u("What? now.txt"));
        // Typed by someone on Windows, so it is meant to be the wide character.
        assert_eq!(for_renamed_item(&u("a.txt"), &u("What？.txt")).unwrap(), u("What？.txt"));
    }

    #[test]
    fn duplicates_get_a_counter() {
        assert_eq!(String::from_utf16(&numbered(&u("a？b.txt"), 2)).unwrap(), "a？b⁽2⁾.txt");
        assert_eq!(String::from_utf16(&numbered(&u(".hidden"), 2)).unwrap(), ".hidden⁽2⁾");
        assert!(needs_folder_scan(&numbered(&u("a"), 2)));
        let long = numbered(&u(&format!("{}.txt", "x".repeat(251))), 12);
        assert_eq!(long.len(), MAX_NAME);
        assert!(long.ends_with(&u("⁽12⁾.txt")));
    }
}
