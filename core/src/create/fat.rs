//! The small partition with FAT32 that is on every larger disk that a Mac has set up. It stays empty unless somebody starts a
//! computer from the disk.

use super::{Part, random};
use crate::bytes::*;

const RESERVED: u64 = 32;
const COPIES: u64 = 2;
/// The first unit with contents has this number.
const ROOT: u64 = 2;

/// FAT32 needs at least 65,525 units. With large sectors, that takes more space.
pub fn size(sector: u64) -> u64 {
    if sector == 512 { 200 << 20 } else { 76_800 * sector }
}

/// `start` is the place of the partition on the disk.
pub fn empty(size: u64, sector: u64, start: u64) -> Part {
    let count = size / sector;
    // Every unit is one sector, and each of them has four bytes in the table.
    let mut table = 1;
    while (count - RESERVED - COPIES * table + ROOT) * 4 > table * sector {
        table += 1;
    }
    let units = count - RESERVED - COPIES * table;
    let data = RESERVED + COPIES * table;
    let block = || vec![0u8; sector as usize];

    let mut boot = block();
    boot[..11].copy_from_slice(b"\xEB\x58\x90BSD  4.4");
    put_le16(&mut boot, 11, sector as u16);
    boot[13] = 1;
    put_le16(&mut boot, 14, RESERVED as u16);
    boot[16] = COPIES as u8;
    boot[21] = 0xF8;
    put_le16(&mut boot, 24, 32);
    put_le16(&mut boot, 26, 16);
    put_le32(&mut boot, 28, (start / sector) as u32);
    put_le32(&mut boot, 32, count as u32);
    put_le32(&mut boot, 36, table as u32);
    put_le32(&mut boot, 44, ROOT as u32);
    put_le16(&mut boot, 48, 1);
    put_le16(&mut boot, 50, 6);
    boot[64] = 0x80;
    boot[66] = 0x29;
    boot[67..71].copy_from_slice(&random::<4>());
    boot[71..90].copy_from_slice(b"EFI        FAT32   ");
    let mut info = block();
    put_le32(&mut info, 0, 0x4161_5252);
    put_le32(&mut info, 484, 0x6141_7272);
    // The first unit has the list of files.
    put_le32(&mut info, 488, (units - 1) as u32);
    put_le32(&mut info, 492, ROOT as u32 + 1);
    for b in [&mut boot, &mut info] {
        b[510..512].copy_from_slice(&[0x55, 0xAA]);
    }
    let mut first = block();
    for (i, n) in [0x0FFF_FFF8, 0x0FFF_FFFF, 0x0FFF_FFFF].into_iter().enumerate() {
        put_le32(&mut first, 4 * i, n);
    }
    let mut root = block();
    root[..12].copy_from_slice(b"EFI        \x08");

    let place = |n: u64| n * sector;
    Part {
        blocks: vec![
            (0, [boot.clone(), info.clone()].concat()),
            (place(6), [boot, info].concat()),
            (place(RESERVED), first.clone()),
            (place(RESERVED + table), first),
            (place(data), root),
        ],
        zeros: vec![0..place(data + 1)],
    }
}
