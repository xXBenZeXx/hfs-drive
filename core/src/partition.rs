//! Finds the volumes on a disk, whatever kind of partition table it uses.

use crate::bytes::*;
use crate::corestorage;
use crate::device::BlockDevice;
use crate::format::{SIG_HFS_PLUS, SIG_HFS_STANDARD, SIG_HFSX, VOLUME_HEADER_OFFSET};
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    /// No partition table, the volume fills the whole device.
    None,
    Gpt,
    /// Apple Partition Map, used by Macs before Intel.
    Apm,
    Mbr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content {
    HfsPlus,
    /// HFS+ wrapped in an old HFS volume (Mac OS 8 and 9).
    HfsPlusWrapped,
    /// The predecessor, used until 1998.
    HfsStandard,
    Apfs,
    /// Layer below encrypted HFS+ volumes and Fusion Drives.
    CoreStorage,
    /// Helper for starting a Mac or repairing it. macOS does not show it either.
    Boot,
    AppleRaid,
    Other,
}

impl Content {
    pub fn is_readable(self) -> bool {
        use Content::*;
        matches!(self, HfsPlus | HfsPlusWrapped | HfsStandard | Apfs | CoreStorage)
    }
    /// Made by a Mac, so the user should hear about it even if it can't be opened.
    pub fn is_mac(self) -> bool {
        !matches!(self, Content::Boot | Content::Other)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// Number as counted in the partition table, starting at 1. 0 without a table.
    pub index: u32,
    pub offset: u64,
    pub len: u64,
    pub scheme: Scheme,
    pub content: Content,
    /// What else identifies it in the partition table. If that is different, somebody has
    /// partitioned the disk again, and the contents are only leftovers.
    pub mark: Vec<u8>,
}

/// The type numbers are stored in a mixed byte order. These are the bytes as they are on disk.
pub(crate) const GPT_HFS: [u8; 16] = [0x00, 0x53, 0x46, 0x48, 0, 0, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
pub(crate) const GPT_APFS: [u8; 16] = [0xEF, 0x57, 0x34, 0x7C, 0, 0, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
const GPT_CORE_STORAGE: [u8; 16] =
    [0x72, 0x6F, 0x74, 0x53, 0x67, 0x61, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
const GPT_RAID: [u8; 16] = [0x44, 0x49, 0x41, 0x52, 0, 0, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
const GPT_BOOT: [u8; 16] = [0x74, 0x6F, 0x6F, 0x42, 0, 0, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC];
const MBR_HFS: u8 = 0xAF;

/// Looks at the first bytes of a partition to see what is really in it. If they cannot be
/// read, the other partitions may still be fine.
fn probe(dev: &dyn BlockDevice, offset: u64) -> Option<Content> {
    let mut b = [0u8; 512];
    if offset.saturating_add(VOLUME_HEADER_OFFSET + 512) > dev.size() {
        return None;
    }
    dev.read_at(offset + VOLUME_HEADER_OFFSET, &mut b).ok()?;
    match (be16(&b, 0), be16(&b, 2)) {
        (SIG_HFS_PLUS, 4) | (SIG_HFSX, 5) => return Some(Content::HfsPlus),
        // The old master directory block names the embedded signature at offset 124.
        (SIG_HFS_STANDARD, _) if be16(&b, 124) == SIG_HFS_PLUS => return Some(Content::HfsPlusWrapped),
        (SIG_HFS_STANDARD, _) => return Some(Content::HfsStandard),
        _ => {}
    }
    dev.read_at(offset, &mut b).ok()?;
    if corestorage::is_header(&b) {
        return Some(Content::CoreStorage);
    }
    (&b[32..36] == b"NXSB").then_some(Content::Apfs)
}

fn read_gpt(dev: &dyn BlockDevice, sector: u64) -> io::Result<Option<Vec<Partition>>> {
    let mut h = [0u8; 512];
    if dev.size() < sector * 34 {
        return Ok(None);
    }
    dev.read_at(sector, &mut h)?;
    if &h[..8] != b"EFI PART" {
        return Ok(None);
    }
    let table = le64(&h, 72).saturating_mul(sector);
    let count = le32(&h, 80).min(1024);
    let entry = le32(&h, 84) as usize;
    if !(128..=4096).contains(&entry) {
        return Ok(None);
    }
    let mut raw = vec![0u8; entry * count as usize];
    if table.saturating_add(raw.len() as u64) > dev.size() {
        return Ok(None);
    }
    dev.read_at(table, &mut raw)?;
    let mut out = Vec::new();
    for (i, e) in raw.chunks_exact(entry).enumerate() {
        let kind: &[u8] = &e[..16];
        if kind.iter().all(|&b| b == 0) {
            continue;
        }
        let (first, last) = (le64(e, 32), le64(e, 40));
        let Some(blocks) = last.checked_sub(first).and_then(|n| n.checked_add(1)) else { continue };
        let (offset, len) = (first.saturating_mul(sector), blocks.saturating_mul(sector));
        if offset >= dev.size() {
            continue;
        }
        let content = match kind {
            k if k == GPT_CORE_STORAGE => Content::CoreStorage,
            k if k == GPT_RAID => Content::AppleRaid,
            k if k == GPT_BOOT => Content::Boot,
            k => match probe(dev, offset) {
                Some(c) => c,
                None if k == GPT_HFS => Content::HfsPlus,
                None if k == GPT_APFS => Content::Apfs,
                None => Content::Other,
            },
        };
        // Its type and its own number.
        let mark = e[..32].to_vec();
        out.push(Partition { index: i as u32 + 1, offset, len, scheme: Scheme::Gpt, content, mark });
    }
    Ok(Some(out))
}

fn read_apm(dev: &dyn BlockDevice) -> io::Result<Option<Vec<Partition>>> {
    let mut b = [0u8; 512];
    dev.read_at(0, &mut b)?;
    let declared = if be16(&b, 0) == 0x4552 { u64::from(be16(&b, 2)) } else { 0 }; // "ER"
    // Entries normally follow each other in steps of 512 bytes, even if the disk says otherwise.
    for step in [512, declared, 2048, 4096] {
        if step < 512 || step * 2 > dev.size() {
            continue;
        }
        dev.read_at(step, &mut b)?;
        if be16(&b, 0) != 0x504D {
            continue; // not "PM"
        }
        let count = be32(&b, 4).min(256);
        let mut out = Vec::new();
        for i in 0..u64::from(count) {
            let at = step * (i + 1);
            if at + 512 > dev.size() {
                break;
            }
            dev.read_at(at, &mut b)?;
            if be16(&b, 0) != 0x504D {
                break;
            }
            let (offset, len) = (u64::from(be32(&b, 8)) * step, u64::from(be32(&b, 12)) * step);
            let kind: String = b[48..80].iter().take_while(|&&c| c != 0).map(|&c| c as char).collect();
            if offset >= dev.size() || ["Apple_partition_map", "Apple_Free", "Apple_Boot"].contains(&kind.as_str()) {
                continue;
            }
            let content = match probe(dev, offset) {
                Some(c) => c,
                None if kind == "Apple_RAID" => Content::AppleRaid,
                None => Content::Other,
            };
            let mark = kind.into_bytes();
            out.push(Partition { index: i as u32 + 1, offset, len, scheme: Scheme::Apm, content, mark });
        }
        return Ok(Some(out));
    }
    Ok(None)
}

/// Whether the partition table of ordinary PCs is in use, if this is the first sector. Programs that
/// write one do not always erase another table that was there before. Next to a GPT, it only
/// protects that and says so, and on disks for old Macs the sector starts with "ER".
fn is_mbr_in_use(b: &[u8; 512], sectors: u64) -> bool {
    const PROTECTS_GPT: u8 = 0xEE;
    let entries = || b[446..510].chunks_exact(16);
    let fits = |e: &[u8]| {
        let (first, count) = (u64::from(le32(e, 8)), le32(e, 12));
        e[4] != 0 && e[4] != PROTECTS_GPT && (1..sectors).contains(&first) && count != 0
    };
    // A program that starts the computer can be there instead. It hardly ever looks like this.
    let is_table = entries().all(|e| e[0] & 0x7F == 0 && (e[4] == 0 || fits(e))) && entries().any(fits);
    is_table && b[510..] == [0x55, 0xAA] && b[..2] != *b"ER"
}

fn read_mbr(dev: &dyn BlockDevice) -> io::Result<Option<Vec<Partition>>> {
    let mut b = [0u8; 512];
    dev.read_at(0, &mut b)?;
    if b[510] != 0x55 || b[511] != 0xAA {
        return Ok(None);
    }
    let sector = u64::from(dev.sector_size());
    let mut out = Vec::new();
    for i in 0..4usize {
        let e = &b[446 + i * 16..462 + i * 16];
        let (kind, first, count) = (e[4], u64::from(le32(e, 8)), u64::from(le32(e, 12)));
        if kind == 0 || count == 0 || first * sector >= dev.size() {
            continue;
        }
        let offset = first * sector;
        let content = match probe(dev, offset) {
            Some(c) => c,
            None if kind == MBR_HFS => Content::HfsPlus,
            None => Content::Other,
        };
        // The number of the disk and the type of the partition.
        let mark = [&b[440..444], &[kind]].concat();
        out.push(Partition { index: i as u32 + 1, offset, len: count * sector, scheme: Scheme::Mbr, content, mark });
    }
    Ok(Some(out))
}

/// Lists all partitions of a disk or image.
pub fn scan(dev: &dyn BlockDevice) -> io::Result<Vec<Partition>> {
    if dev.size() < 4096 {
        return Ok(Vec::new());
    }
    let whole =
        |content| Partition { index: 0, offset: 0, len: dev.size(), scheme: Scheme::None, content, mark: Vec::new() };
    let native = u64::from(dev.sector_size());
    let mut first = [0u8; 512];
    dev.read_at(0, &mut first)?;
    if is_mbr_in_use(&first, dev.size() / native) {
        return Ok(read_mbr(dev)?.unwrap_or_default());
    }
    // USB adapters sometimes change the sector size a disk was partitioned with, so try both.
    for sector in [native, if native == 4096 { 512 } else { 4096 }] {
        if let Some(p) = read_gpt(dev, sector)? {
            return Ok(p);
        }
    }
    if let Some(p) = read_apm(dev)? {
        return Ok(p);
    }
    if let Some(content) = probe(dev, 0) {
        return Ok(vec![whole(content)]);
    }
    Ok(read_mbr(dev)?.unwrap_or_default())
}
