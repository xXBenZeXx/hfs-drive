//! The partition table that Macs with an Intel or Apple processor use.

use super::new_id;
use crate::bytes::*;
use std::ops::Range;

/// Kinds of partitions, as they are on disk.
pub const EFI: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
pub const HFS: [u8; 16] = crate::partition::GPT_HFS;
pub const APFS: [u8; 16] = crate::partition::GPT_APFS;
/// Something that Windows can read.
pub const DATA: [u8; 16] = [0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7];

pub struct Partition {
    pub kind: [u8; 16],
    /// In bytes.
    pub place: Range<u64>,
    pub name: Vec<u16>,
}

const ENTRIES: usize = 128;
const ENTRY: usize = 128;
/// The name of a partition, in characters.
const LONGEST_NAME: usize = 36;

/// Parts of the table with their places, in the order in which they have to be written.
pub struct Table(pub Vec<(u64, Vec<u8>)>);

/// Where partitions can be.
pub fn usable(size: u64, sector: u64) -> Range<u64> {
    let entries = (ENTRIES * ENTRY) as u64;
    let end = size / sector * sector;
    2 * sector + entries..end - entries - sector
}

fn crc(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut c, &b| {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 };
        }
        c
    })
}

pub fn table(size: u64, sector: u64, partitions: &[Partition]) -> Table {
    let (last, usable) = (size / sector - 1, usable(size, sector));
    let mut entries = vec![0u8; ENTRIES * ENTRY];
    for (p, e) in partitions.iter().zip(entries.chunks_exact_mut(ENTRY)) {
        e[..16].copy_from_slice(&p.kind);
        e[16..32].copy_from_slice(&new_id());
        put_le64(e, 32, p.place.start / sector);
        put_le64(e, 40, p.place.end / sector - 1);
        p.name.iter().take(LONGEST_NAME).enumerate().for_each(|(i, c)| put_le16(e, 56 + 2 * i, *c));
    }
    let id = new_id();
    let header = |here: u64, other: u64, list: u64| {
        let mut h = vec![0u8; sector as usize];
        h[..8].copy_from_slice(b"EFI PART");
        put_le32(&mut h, 8, 0x1_0000);
        put_le32(&mut h, 12, 92);
        put_le64(&mut h, 24, here);
        put_le64(&mut h, 32, other);
        put_le64(&mut h, 40, usable.start / sector);
        put_le64(&mut h, 48, usable.end / sector - 1);
        h[56..72].copy_from_slice(&id);
        put_le64(&mut h, 72, list);
        put_le32(&mut h, 80, ENTRIES as u32);
        put_le32(&mut h, 84, ENTRY as u32);
        put_le32(&mut h, 88, crc(&entries));
        let sum = crc(&h[..92]);
        put_le32(&mut h, 16, sum);
        h
    };
    // Tells old programs that the disk is not empty.
    let mut first = vec![0u8; sector as usize];
    first[446..458].copy_from_slice(&[0, 0xFE, 0xFF, 0xFF, 0xEE, 0xFE, 0xFF, 0xFF, 1, 0, 0, 0]);
    put_le32(&mut first, 458, last.min(u32::MAX.into()) as u32);
    first[510..512].copy_from_slice(&[0x55, 0xAA]);
    let copy = usable.end / sector;
    Table(vec![
        (copy * sector, entries.clone()),
        (last * sector, header(last, 1, copy)),
        (2 * sector, entries.clone()),
        (sector, header(1, last, 2)),
        (0, first),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_is_the_usual_one() {
        assert_eq!(crc(b"123456789"), 0xCBF4_3926);
    }
}
