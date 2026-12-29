//! Looks at every detail of an exFAT volume, by the description that Microsoft has published. It knows nothing about the program
//! that has made it.

use hfsplus::bytes::{le16, le32, le64};
use hfsplus::device::BlockDevice;
use std::collections::BTreeSet;

/// What somebody would see.
#[derive(Debug, PartialEq)]
pub struct Volume {
    pub label: String,
    pub unit: u64,
    pub units: u64,
    pub used: u64,
    pub size: u64,
}

fn checksum(data: &[u8], skip: &[usize]) -> u32 {
    let mut sum = 0u32;
    for (i, &b) in data.iter().enumerate() {
        if !skip.contains(&i) {
            sum = (if sum & 1 != 0 { 0x8000_0000u32 } else { 0 }).wrapping_add(sum >> 1).wrapping_add(b.into());
        }
    }
    sum
}

/// Everything about a volume without files. `start` and `len` say where it is on the disk.
pub fn look(dev: &dyn BlockDevice, start: u64, len: u64) -> Result<Volume, String> {
    let read = |at: u64, n: u64| {
        assert!(at + n <= len, "{at} {n} is behind the end");
        let mut b = vec![0; n as usize];
        dev.read_at(start + at, &mut b).map(|_| b).map_err(|e| e.to_string())
    };
    let check = |ok: bool, what: &str| if ok { Ok(()) } else { Err(what.to_string()) };
    let sector = u64::from(dev.sector_size());
    let head = read(0, 24 * sector)?;
    let b = &head[..sector as usize];
    check(b[..11] == *b"\xEB\x76\x90EXFAT   " && b[11..64].iter().all(|&b| b == 0) && b[510..512] == [0x55, 0xAA], "first sector")?;
    check(b[512..].iter().all(|&b| b == 0), "behind the first 512 bytes")?;
    check(head[..12 * sector as usize] == head[12 * sector as usize..], "both descriptions are the same")?;
    let (offset, length) = (le64(b, 64), le64(b, 72));
    check(offset * sector == start && length * sector == len, "place on the disk")?;
    let [fat, fat_len, heap, units, root] = [80, 84, 88, 92, 96].map(|at| u64::from(le32(b, at)));
    check((b[108], b[110], b[111]) == (sector.trailing_zeros() as u8, 1, 0x80), "sectors, one list, a disk")?;
    check(le16(b, 104) == 0x100 && le16(b, 106) == 0 && b[113..120] == [0; 7], "version and marks")?;
    check(u32::from(b[109]) <= 25 - u32::from(b[108]), "size of the units")?;
    let unit = sector << b[109];
    check(b[120..510].iter().all(|&b| b == 0xF4), "nobody can start from it")?;
    for no in 1..9 {
        let s = &head[no * sector as usize..(no + 1) * sector as usize];
        check(s.ends_with(&[0, 0, 0x55, 0xAA]) && s[..s.len() - 4].iter().all(|&b| b == 0), "more sectors for starting")?;
    }
    check(head[9 * sector as usize..11 * sector as usize].iter().all(|&b| b == 0), "sectors of the manufacturer")?;
    let sum = checksum(&head[..11 * sector as usize], &[106, 107, 112]);
    check(head[11 * sector as usize..12 * sector as usize].chunks(4).all(|c| le32(c, 0) == sum), "checksum of the description")?;

    check(fat >= 24 && fat + fat_len <= heap && fat_len >= ((units + 2) * 4).div_ceil(sector), "the list of units has room")?;
    check(units <= u64::from(u32::MAX) - 10 && units == (length - heap) / (unit / sector), "number of units")?;
    check((start + heap * sector) % unit == 0 || (heap * sector) % unit == 0, "units begin at a good place")?;
    check(length >= (1 << 20) / sector, "size")?;
    // The first part of the list, and everything behind it is empty.
    let list = read(fat * sector, fat_len * sector)?;
    let next = |no: u64| le32(&list, no as usize * 4);
    check(next(0) == 0xFFFF_FFF8 && next(1) == u32::MAX, "start of the list")?;
    let mut taken = BTreeSet::new();
    let mut contents = |first: u64, size: Option<u64>| -> Result<Vec<u8>, String> {
        let (mut no, mut out) = (first, Vec::new());
        loop {
            check((2..units + 2).contains(&no), "a unit that does not exist")?;
            check(taken.insert(no), "a unit that belongs to two things")?;
            out.extend(read(heap * sector + (no - 2) * unit, unit)?);
            match next(no) {
                u32::MAX => break,
                n => no = n.into(),
            }
        }
        let size = size.unwrap_or(out.len() as u64);
        check(size > 0 && size.div_ceil(unit) == out.len() as u64 / unit, "length of the chain")?;
        check(out.split_off(size as usize).iter().all(|&b| b == 0), "behind the end")?;
        Ok(out)
    };
    let folder = contents(root, None)?;
    let entries: Vec<&[u8]> = folder.chunks(32).take_while(|e| e[0] != 0).collect();
    check(folder[entries.len() * 32..].iter().all(|&b| b == 0), "behind the last entry")?;
    check(entries.iter().map(|e| e[0]).eq([0x83, 0x81, 0x82]), "entries")?;
    let name = entries[0];
    check(name[1] <= 11 && name[2 + 2 * usize::from(name[1])..].iter().all(|&b| b == 0), "name")?;
    let label = String::from_utf16(&(0..usize::from(name[1])).map(|i| le16(name, 2 + 2 * i)).collect::<Vec<_>>()).map_err(|e| e.to_string())?;

    let bits_size = le64(entries[1], 24);
    check(entries[1][1..20] == [0; 19] && bits_size == units.div_ceil(8), "entry about the used units")?;
    let bits = contents(le32(entries[1], 20).into(), Some(bits_size))?;
    let table = contents(le32(entries[2], 20).into(), Some(le64(entries[2], 24)))?;
    check(entries[2][1..4] == [0; 3] && entries[2][8..20] == [0; 12] && le32(entries[2], 4) == checksum(&table, &[]), "checksum of the capital letters")?;
    let mut capitals = Vec::new();
    let mut words = table.chunks(2).map(|c| le16(c, 0));
    while let Some(c) = words.next() {
        // After this mark comes the number of characters that stay the same.
        if c == 0xFFFF && capitals.len() < 0xFFFF {
            let n = words.next().ok_or("the table ends too early")?;
            capitals.extend((0..n).map(|i| capitals.len() as u16 + i).collect::<Vec<_>>());
        } else {
            capitals.push(c);
        }
    }
    check(capitals.len() == 0x10000, "every character has a capital one")?;
    let is_right = |(c, u): (usize, &u16)| *u == char::from(c as u8).to_ascii_uppercase() as u16;
    check(capitals[..128].iter().enumerate().all(is_right), "the letters that everybody has to know")?;
    check(capitals[usize::from('ä' as u16)] == 'Ä' as u16 && capitals[usize::from('я' as u16)] == 'Я' as u16, "other letters")?;

    let used: BTreeSet<u64> = (0..units).filter(|n| bits[(n / 8) as usize] >> (n % 8) & 1 != 0).map(|n| n + 2).collect();
    check(used == taken && bits.last().unwrap() >> ((units - 1) % 8) <= 1, "used units")?;
    check((2..list.len() as u64 / 4).filter(|&n| next(n) != 0).collect::<BTreeSet<_>>() == taken, "nothing else is in the list")?;
    check(b[112] == (used.len() as u64 * 100 / units) as u8, "percentage")?;
    Ok(Volume { label, unit, units, used: used.len() as u64, size: units * unit })
}
