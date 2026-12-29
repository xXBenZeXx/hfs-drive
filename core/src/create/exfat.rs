//! An empty exFAT volume. Windows and every Mac since 2010 can read and write it without another program, so it is good for files
//! that go back and forth. Microsoft has published how it works.

use super::{Part, random};
use crate::bytes::*;
use crate::error::{Error, Result};
use crate::names;

const KB: u64 = 1 << 10;
const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

/// The volume is described by so many sectors, and then again by as many others.
const HEAD: u64 = 12;
/// The first unit with contents has this number.
const FIRST: u64 = 2;
/// Behind the last unit of something.
const END: u32 = u32::MAX;
const LONGEST_NAME: usize = 11;

/// Checks the name of a volume.
pub fn label(name: &[u16]) -> Result<Vec<u16>> {
    names::check(name)?;
    let is_impossible = |&c: &u16| c < 32 || char::from_u32(c.into()).is_some_and(|c| "\"*<>?\\|".contains(c));
    if name.iter().any(is_impossible) {
        return Err(Error::InvalidName);
    }
    if name.len() > LONGEST_NAME { Err(Error::NameTooLong) } else { Ok(name.to_vec()) }
}

/// How characters become capital ones: from the first to the second number, in steps of the third one, and what has to be added.
/// This is what Microsoft recommends for every volume, and Windows writes the same.
const CAPITALS: [(u16, u16, u16, i32); 119] = [
    (0x0061, 0x007A, 1, -32), (0x00E0, 0x00F6, 1, -32), (0x00F8, 0x00FE, 1, -32), (0x00FF, 0x00FF, 1, 121), (0x0101, 0x012F, 2, -1),
    (0x0133, 0x0137, 2, -1), (0x013A, 0x0148, 2, -1), (0x014B, 0x0177, 2, -1), (0x017A, 0x017E, 2, -1), (0x0180, 0x0180, 1, 195),
    (0x0183, 0x0185, 2, -1), (0x0188, 0x0188, 1, -1), (0x018C, 0x018C, 1, -1), (0x0192, 0x0192, 1, -1), (0x0195, 0x0195, 1, 97),
    (0x0199, 0x0199, 1, -1), (0x019A, 0x019A, 1, 163), (0x019E, 0x019E, 1, 130), (0x01A1, 0x01A5, 2, -1), (0x01A8, 0x01A8, 1, -1),
    (0x01AD, 0x01AD, 1, -1), (0x01B0, 0x01B0, 1, -1), (0x01B4, 0x01B6, 2, -1), (0x01B9, 0x01B9, 1, -1), (0x01BD, 0x01BD, 1, -1),
    (0x01BF, 0x01BF, 1, 56), (0x01C6, 0x01C6, 1, -2), (0x01C9, 0x01C9, 1, -2), (0x01CC, 0x01CC, 1, -2), (0x01CE, 0x01DC, 2, -1),
    (0x01DD, 0x01DD, 1, -79), (0x01DF, 0x01EF, 2, -1), (0x01F3, 0x01F3, 1, -2), (0x01F5, 0x01F5, 1, -1), (0x01F9, 0x021F, 2, -1),
    (0x0223, 0x0233, 2, -1), (0x023A, 0x023A, 1, 10795), (0x023C, 0x023C, 1, -1), (0x023E, 0x023E, 1, 10792),
    (0x0242, 0x0242, 1, -1), (0x0247, 0x024F, 2, -1), (0x0253, 0x0253, 1, -210), (0x0254, 0x0254, 1, -206),
    (0x0256, 0x0257, 1, -205), (0x0259, 0x0259, 1, -202), (0x025B, 0x025B, 1, -203), (0x0260, 0x0260, 1, -205),
    (0x0263, 0x0263, 1, -207), (0x0268, 0x0268, 1, -209), (0x0269, 0x0269, 1, -211), (0x026B, 0x026B, 1, 10743),
    (0x026F, 0x026F, 1, -211), (0x0272, 0x0272, 1, -213), (0x0275, 0x0275, 1, -214), (0x027D, 0x027D, 1, 10727),
    (0x0280, 0x0280, 1, -218), (0x0283, 0x0283, 1, -218), (0x0288, 0x0288, 1, -218), (0x0289, 0x0289, 1, -69),
    (0x028A, 0x028B, 1, -217), (0x028C, 0x028C, 1, -71), (0x0292, 0x0292, 1, -219), (0x037B, 0x037D, 1, 130),
    (0x03AC, 0x03AC, 1, -38), (0x03AD, 0x03AF, 1, -37), (0x03B1, 0x03C1, 1, -32), (0x03C2, 0x03C2, 1, -31),
    (0x03C3, 0x03CB, 1, -32), (0x03CC, 0x03CC, 1, -64), (0x03CD, 0x03CE, 1, -63), (0x03D9, 0x03EF, 2, -1), (0x03F2, 0x03F2, 1, 7),
    (0x03F8, 0x03F8, 1, -1), (0x03FB, 0x03FB, 1, -1), (0x0430, 0x044F, 1, -32), (0x0450, 0x045F, 1, -80), (0x0461, 0x0481, 2, -1),
    (0x048B, 0x04BF, 2, -1), (0x04C2, 0x04CE, 2, -1), (0x04CF, 0x04CF, 1, -15), (0x04D1, 0x0513, 2, -1), (0x0561, 0x0586, 1, -48),
    (0x1D7D, 0x1D7D, 1, 3814), (0x1E01, 0x1E95, 2, -1), (0x1EA1, 0x1EF9, 2, -1), (0x1F00, 0x1F07, 1, 8), (0x1F10, 0x1F15, 1, 8),
    (0x1F20, 0x1F27, 1, 8), (0x1F30, 0x1F37, 1, 8), (0x1F40, 0x1F45, 1, 8), (0x1F51, 0x1F57, 2, 8), (0x1F60, 0x1F67, 1, 8),
    (0x1F70, 0x1F71, 1, 74), (0x1F72, 0x1F75, 1, 86), (0x1F76, 0x1F77, 1, 100), (0x1F78, 0x1F79, 1, 128), (0x1F7A, 0x1F7B, 1, 112),
    (0x1F7C, 0x1F7D, 1, 126), (0x1F80, 0x1F87, 1, 8), (0x1F90, 0x1F97, 1, 8), (0x1FA0, 0x1FA7, 1, 8), (0x1FB0, 0x1FB1, 1, 8),
    (0x1FB3, 0x1FB3, 1, 9), (0x1FCC, 0x1FCC, 1, -9), (0x1FD0, 0x1FD1, 1, 8), (0x1FE0, 0x1FE1, 1, 8), (0x1FE5, 0x1FE5, 1, 7),
    (0x1FFC, 0x1FFC, 1, -9), (0x214E, 0x214E, 1, -28), (0x2170, 0x217F, 1, -16), (0x2184, 0x2184, 1, -1), (0x24D0, 0x24E9, 1, -26),
    (0x2C30, 0x2C5E, 1, -48), (0x2C61, 0x2C61, 1, -1), (0x2C68, 0x2C6C, 2, -1), (0x2C76, 0x2C76, 1, -1), (0x2C81, 0x2CE3, 2, -1),
    (0x2D00, 0x2D25, 1, -7264), (0xFF41, 0xFF5A, 1, -32),
];

/// The table on the volume. Long parts of it in which nothing changes are only counted.
fn capitals() -> Vec<u8> {
    const LONG: usize = 512;
    let mut all: Vec<u16> = (0..=u16::MAX).collect();
    for (first, last, step, more) in CAPITALS {
        (first..=last).step_by(step.into()).for_each(|c| all[usize::from(c)] = (i32::from(c) + more) as u16);
    }
    let (mut out, mut at) = (Vec::new(), 0);
    while at < all.len() {
        let same = (at..all.len()).take_while(|&i| usize::from(all[i]) == i).count();
        if same >= LONG {
            out.extend([u16::MAX, same as u16]);
        } else {
            out.extend(&all[at..at + same.max(1)]);
        }
        at += same.max(1);
    }
    out.into_iter().flat_map(u16::to_le_bytes).collect()
}

fn checksum(data: impl IntoIterator<Item = u8>) -> u32 {
    data.into_iter().fold(0, |sum: u32, b| sum.rotate_right(1).wrapping_add(b.into()))
}

/// What is in the whole partition. It begins at `start`, and its size has to consist of whole sectors.
pub fn empty(size: u64, sector: u64, start: u64, label: &[u16]) -> Part {
    let unit = match size {
        ..=0x1000_0000 => 4 * KB,
        n if n <= 32 * GB => 32 * KB,
        _ => 128 * KB,
    };
    // The list of units, and then the units themselves. Both begin where memory chips like it.
    let list = MB;
    let most = (size - list) / unit;
    let units = (list + (most + FIRST) * 4).next_multiple_of(MB);
    let count = (size - units) / unit;

    let table = capitals();
    // What is there from the beginning: who uses which unit, the capital letters, and the list of files.
    let lengths = [count.div_ceil(8), table.len() as u64, unit];
    let mut next = FIRST;
    let places = lengths.map(|len| {
        next += len.div_ceil(unit);
        next - len.div_ceil(unit)
    });
    let used = next - FIRST;
    let mut chain = vec![0u8; (next * 4) as usize];
    put_le32(&mut chain, 0, 0xFFFF_FFF8);
    put_le32(&mut chain, 4, END);
    for no in FIRST..next {
        let is_last = no + 1 == next || places.contains(&(no + 1));
        put_le32(&mut chain, no as usize * 4, if is_last { END } else { no as u32 + 1 });
    }
    let mut bits = vec![0u8; used.div_ceil(8) as usize];
    (0..used as usize).for_each(|n| bits[n / 8] |= 1 << (n % 8));

    let mut root = vec![0u8; 3 * 32];
    (root[0], root[1]) = (0x83, label.len() as u8);
    label.iter().enumerate().for_each(|(i, c)| put_le16(&mut root, 2 + 2 * i, *c));
    for (e, (kind, no)) in root[32..].chunks_mut(32).zip([(0x81, 0), (0x82, 1)]) {
        e[0] = kind;
        put_le32(e, 20, places[no] as u32);
        put_le64(e, 24, lengths[no]);
    }
    put_le32(&mut root, 64 + 4, checksum(table.iter().copied()));

    let s = sector as usize;
    let mut head = vec![0u8; HEAD as usize * s];
    head[..11].copy_from_slice(b"\xEB\x76\x90EXFAT   ");
    put_le64(&mut head, 64, start / sector);
    put_le64(&mut head, 72, size / sector);
    for (at, n) in [(80, list / sector), (84, (units - list) / sector), (88, units / sector), (92, count), (96, places[2])] {
        put_le32(&mut head, at, n as u32);
    }
    head[100..104].copy_from_slice(&random::<4>());
    put_le16(&mut head, 104, 0x100);
    (head[108], head[109], head[110], head[111]) = (sector.ilog2() as u8, (unit / sector).ilog2() as u8, 1, 0x80);
    head[112] = (used * 100 / count) as u8;
    // A computer that starts from it stops here.
    head[120..510].fill(0xF4);
    head[510..512].copy_from_slice(&[0x55, 0xAA]);
    (1..9).for_each(|no| head[(no + 1) * s - 2..(no + 1) * s].copy_from_slice(&[0x55, 0xAA]));
    // Two marks and one number can change at any time.
    let fixed = head[..11 * s].iter().enumerate().filter(|(i, _)| ![106, 107, 112].contains(i));
    let sum = checksum(fixed.map(|(_, b)| *b));
    (11 * s..12 * s).step_by(4).for_each(|at| put_le32(&mut head, at, sum));

    let place = |no: u64| units + (no - FIRST) * unit;
    Part {
        blocks: vec![
            (0, head.clone()),
            (HEAD * sector, head),
            (list, chain),
            (place(places[0]), bits),
            (place(places[1]), table),
            (place(places[2]), root),
        ],
        zeros: vec![0..place(next)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_the_one_from_microsoft() {
        let table = capitals();
        assert_eq!((table.len(), checksum(table)), (5836, 0xE619_D30D));
    }

    #[test]
    fn names() {
        let name = |s: &str| label(&s.encode_utf16().collect::<Vec<_>>());
        for good in ["a", "Größe 1", "Windows 11!", "日本", "a.b", "[x]+=;,"] {
            assert_eq!(String::from_utf16(&name(good).unwrap()).unwrap(), good);
        }
        for bad in ["", ".", "a/b", "a:b", "a\\b", "\"a\"", "a*", "<", ">", "?", "a|b", "a\tb"] {
            assert!(matches!(name(bad), Err(Error::InvalidName)), "{bad}");
        }
        assert!(matches!(name("Zwölf Zeichen"), Err(Error::NameTooLong)));
    }
}
