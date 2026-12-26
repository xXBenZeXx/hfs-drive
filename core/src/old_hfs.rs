//! Reading HFS, the format Macs used from 1985 on, before HFS+ took its place in 1998.
//!
//! Such a volume has at most 65,535 blocks, so its list of files is small. It is read completely when the
//! volume is opened, and nothing is ever changed. The structures are described in "Inside Macintosh: Files".

use crate::bytes::*;
use crate::device::{BlockDevice, SameDisk};
use crate::error::{Error, Result};
use crate::format::{ID_CATALOG, ID_ROOT, ID_ROOT_PARENT, SIG_HFS_PLUS, SIG_HFS_STANDARD, windows_date};
use crate::fs::{BACKSLASH, Entry, Info, VolumeInfo, split};
use crate::names;
use crate::unicode;
use crate::volume::ReadOnly;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Where the header of the volume is, and how long.
const HEADER_AT: u64 = 1024;
const HEADER: usize = 512;
/// Blocks and nodes are made of these.
const SECTOR: u64 = 512;
const NODE: usize = 512;
/// Start of the records in a node.
const RECORDS: usize = 14;

// Kinds of nodes and records.
const LEAF: u8 = 0xFF;
const INDEX_HEADER: u8 = 1;
const FOLDER: u8 = 1;
const FILE: u8 = 2;

/// Property of the Finder: the item is hidden.
const INVISIBLE: u16 = 0x4000;
const LOCKED: u8 = 1;

/// The second half of the character set of old Macs in Western countries. The first half is ASCII.
const ROMAN: &str = "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø\
    ¿¡¬√ƒ≈∆«»…\u{A0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\u{F8FF}ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

/// A piece of a file: its first block and the number of blocks.
type Run = (u16, u16);

fn damaged(what: &str) -> Error {
    Error::corrupt(what)
}

/// Whether there is such a volume, and not just the shell around a newer one.
pub fn is_in(dev: &dyn BlockDevice) -> Result<bool> {
    let mut b = [0; HEADER];
    dev.read_at(HEADER_AT, &mut b)?;
    Ok(be16(&b, 0) == SIG_HFS_STANDARD && be16(&b, 124) != SIG_HFS_PLUS)
}

struct Item {
    parent: u32,
    /// As Windows gets to see it.
    name: Vec<u16>,
    info: Info,
    /// The first pieces of a file. If there are more, they are in a list of their own.
    runs: [Run; 3],
    /// Numbers of everything in a folder.
    children: Vec<u32>,
}

pub struct FileSystem {
    dev: Arc<SameDisk>,
    header: [u8; HEADER],
    label: Vec<u16>,
    created: u64,
    /// Where the first block is, their size, and how many there are.
    base: u64,
    bs: u32,
    blocks: u16,
    items: HashMap<u32, Item>,
    /// Items by their folder and their name, for comparisons.
    names: HashMap<(u32, Vec<u16>), u32>,
    /// More pieces of files, by the number of the file and the position in it.
    more: HashMap<(u32, u16), [Run; 3]>,
    /// Something in the lists does not fit together, so files may be missing.
    is_damaged: bool,
}

/// An open file or folder.
pub struct Handle {
    id: u32,
    runs: Vec<Run>,
    /// Path as it is written on the drive.
    pub path: Vec<u16>,
}

fn runs(b: &[u8]) -> [Run; 3] {
    std::array::from_fn(|i| (be16(b, 4 * i), be16(b, 4 * i + 2)))
}

/// Names are the same for a Mac if only upper and lower case are different.
fn name_key(name: &[u16]) -> Vec<u16> {
    unicode::fold(&unicode::decompose(name))
}

/// The records in all leaves of an index, in their order. If a leaf cannot be reached, `is_damaged` is set, and
/// everything around it is still there.
fn records<'a>(tree: &'a [u8], is_damaged: &mut bool) -> Result<Vec<(&'a [u8], &'a [u8])>> {
    let node = |n: u32| tree.get((n as usize).checked_mul(NODE)?..)?.get(..NODE);
    let head = node(0).filter(|h| h[8] == INDEX_HEADER && usize::from(be16(h, RECORDS + 18)) == NODE);
    let head = head.ok_or_else(|| damaged("an index has no start"))?;
    // The leaves are a chain, and it can be followed from both ends.
    let mut seen = HashSet::new();
    let mut follow = |first: usize, next: usize| {
        let (mut at, mut found) = (be32(head, RECORDS + first), Vec::new());
        while at != 0 {
            let Some(leaf) = node(at).filter(|n| n[8] == LEAF && seen.insert(at)) else { return (found, false) };
            found.push(leaf);
            at = be32(leaf, next);
        }
        (found, true)
    };
    let (mut leaves, is_whole) = follow(10, 0);
    if !is_whole {
        *is_damaged = true;
        let (rest, _) = follow(14, 4);
        leaves.extend(rest.into_iter().rev());
    }
    let mut out = Vec::new();
    for n in leaves {
        let count = usize::from(be16(n, 10));
        let end = NODE.saturating_sub(2 * (count + 1));
        for i in 0..count.min(NODE / 2 - 1) {
            let place = |i: usize| usize::from(be16(n, NODE - 2 * (i + 1)));
            let record = n.get(place(i)..place(i + 1)).filter(|r| place(i) >= RECORDS && place(i + 1) <= end && !r.is_empty());
            let Some(r) = record else {
                *is_damaged = true;
                continue;
            };
            // The data starts at an even position behind the key.
            let key = 1 + usize::from(r[0]);
            match r.get(key.next_multiple_of(2)..) {
                // Deleted.
                _ if key == 1 => {}
                Some(data) => out.push((&r[1..key], data)),
                None => *is_damaged = true,
            }
        }
    }
    Ok(out)
}

impl FileSystem {
    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<FileSystem> {
        let mut h = [0; HEADER];
        dev.read_at(HEADER_AT, &mut h)?;
        // The header changes with every use.
        let dev = Arc::new(SameDisk::new(dev, &[(HEADER_AT, HEADER as u64)]));
        let (blocks, bs, base) = (be16(&h, 18), be32(&h, 20), u64::from(be16(&h, 28)) * SECTOR);
        if be16(&h, 0) != SIG_HFS_STANDARD {
            return Err(damaged("no HFS volume header"));
        }
        if bs == 0 || u64::from(bs) % SECTOR != 0 || blocks == 0 || base + u64::from(blocks) * u64::from(bs) > dev.size() {
            return Err(damaged("impossible size of the volume"));
        }
        let mut fs = FileSystem {
            dev,
            header: h,
            label: Vec::new(),
            created: windows_date(be32(&h, 2)),
            base,
            bs,
            blocks,
            items: HashMap::new(),
            names: HashMap::new(),
            more: HashMap::new(),
            is_damaged: false,
        };
        let list = fs.special_file(&h[130..146], None)?;
        fs.read_pieces(&list)?;
        let list = fs.special_file(&h[146..162], Some(ID_CATALOG))?;
        fs.read_items(&list)?;
        Ok(fs)
    }

    /// Reads one of the two indexes: its size and its first pieces are in the header.
    fn special_file(&self, b: &[u8], id: Option<u32>) -> Result<Vec<u8>> {
        let size = u64::from(be32(b, 0));
        if size > u64::from(self.blocks) * u64::from(self.bs) {
            return Err(damaged("an index is too large"));
        }
        let mut out = vec![0; size as usize];
        self.read_runs(&self.all_runs(id, runs(&b[4..]), size)?, 0, &mut out)?;
        Ok(out)
    }

    fn read_pieces(&mut self, list: &[u8]) -> Result<()> {
        for (key, data) in records(list, &mut self.is_damaged)? {
            if key.len() < 7 || data.len() < 12 {
                self.is_damaged = true;
            } else if key[0] == 0 {
                // Only the contents, not what old Macs called the resource fork.
                self.more.insert((be32(key, 1), be16(key, 5)), runs(data));
            }
        }
        Ok(())
    }

    fn read_items(&mut self, list: &[u8]) -> Result<()> {
        let roman: Vec<u16> = ROMAN.encode_utf16().collect();
        let mut order = Vec::new();
        for (key, data) in records(list, &mut self.is_damaged)? {
            let name = key.get(5).and_then(|&n| key.get(6..6 + usize::from(n)));
            let (Some(name), true) = (name, key.len() >= 6) else {
                self.is_damaged = true;
                continue;
            };
            let name: Vec<u16> =
                name.iter().map(|&c| if c < 0x80 { c.into() } else { roman[usize::from(c) - 0x80] }).collect();
            let date = |at: usize| windows_date(be32(data, at));
            let (id, info, runs) = match data.first() {
                Some(&FOLDER) if data.len() >= 70 => {
                    let info = Info { folder: true, created: date(10), modified: date(14), ..Info::default() };
                    (be32(data, 6), Info { hidden: be16(data, 30) & INVISIBLE != 0, ..info }, Default::default())
                }
                Some(&FILE) if data.len() >= 102 => {
                    let info = Info { created: date(44), modified: date(48), hidden: be16(data, 12) & INVISIBLE != 0, ..Info::default() };
                    let (size, allocated) = (be32(data, 26).into(), be32(data, 30).into());
                    (be32(data, 20), Info { size, allocated, read_only: data[2] & LOCKED != 0, ..info }, runs(&data[74..]))
                }
                // These lead from a number to a name, which is not needed here.
                Some(3 | 4) => continue,
                _ => {
                    self.is_damaged = true;
                    continue;
                }
            };
            let info = Info { id: id.into(), changed: info.modified, accessed: info.modified, ..info };
            let parent = be32(key, 1);
            // Without a name, the path would lead to the folder it is in, and a copy would never end.
            if name.is_empty() || self.items.contains_key(&id) || (id == ID_ROOT) != (parent == ID_ROOT_PARENT) {
                self.is_damaged = true;
                continue;
            }
            self.items.insert(id, Item { parent, name, info, runs, children: Vec::new() });
            order.push(id);
        }
        let root = self.items.get(&ID_ROOT).filter(|r| r.info.folder).ok_or_else(|| damaged("the top folder is missing"))?;
        self.label = names::to_windows(&root.name);

        let mut folders: HashMap<u32, Vec<(u32, Vec<u16>)>> = HashMap::new();
        for id in order.into_iter().filter(|&id| id != ID_ROOT) {
            let item = &self.items[&id];
            if self.items.get(&item.parent).is_some_and(|p| p.info.folder) {
                folders.entry(item.parent).or_default().push((id, names::to_windows(&item.name)));
            } else {
                self.is_damaged = true;
            }
        }
        for (folder, mut list) in folders {
            // Names without replaced characters keep precedence.
            names::make_unique(&mut list, |id, shown| self.items[id].name == shown, name_key);
            for (id, name) in &list {
                self.names.insert((folder, name_key(name)), *id);
            }
            for (id, name) in list {
                self.items.get_mut(&folder).unwrap().children.push(id);
                self.items.get_mut(&id).unwrap().name = name;
            }
        }
        Ok(())
    }

    /// Old Macs note dates in the time of the place where they are. `utc` turns them into what they mean.
    pub fn convert_dates(&mut self, utc: impl Fn(u64) -> u64) {
        let convert = |d: &mut u64| *d = if *d == 0 { 0 } else { utc(*d) };
        convert(&mut self.created);
        for i in self.items.values_mut().map(|i| &mut i.info) {
            [&mut i.created, &mut i.modified, &mut i.changed, &mut i.accessed].into_iter().for_each(convert);
        }
    }

    // ---- about the volume ----

    pub fn volume_info(&self) -> VolumeInfo {
        let bytes = |blocks: u16| u64::from(blocks) * u64::from(self.bs);
        let free = be16(&self.header, 34).min(self.blocks);
        VolumeInfo { total: bytes(self.blocks), free: bytes(free), label: self.label.clone() }
    }

    pub fn is_damaged(&self) -> bool {
        self.is_damaged
    }

    pub fn read_only(&self) -> ReadOnly {
        if self.is_damaged { ReadOnly::OldDamaged } else { ReadOnly::OldFormat }
    }

    pub fn block_size(&self) -> u32 {
        self.bs
    }

    pub fn created(&self) -> u64 {
        self.created
    }

    /// Identifies the volume, as far as HFS allows that.
    pub fn serial(&self) -> u32 {
        be32(&self.header, 2) ^ u32::from(self.blocks).rotate_left(16)
    }

    // ---- finding and opening ----

    fn item(&self, id: u32) -> &Item {
        &self.items[&id]
    }

    /// The number of an item, and its path in the proper spelling.
    fn locate(&self, path: &[u16]) -> Result<(u32, Vec<u16>)> {
        let (mut id, mut proper) = (ID_ROOT, Vec::with_capacity(path.len()));
        let mut parts = split(path).peekable();
        while let Some(part) = parts.next() {
            if !self.item(id).info.folder {
                return Err(Error::PathNotFound);
            }
            let missing = || if parts.peek().is_some() { Error::PathNotFound } else { Error::NotFound };
            id = self.child(id, part).ok_or_else(missing)?;
            proper.push(BACKSLASH);
            proper.extend(&self.item(id).name);
        }
        if proper.is_empty() {
            proper.push(BACKSLASH);
        }
        Ok((id, proper))
    }

    fn child(&self, folder: u32, name: &[u16]) -> Option<u32> {
        self.names.get(&(folder, name_key(name))).copied()
    }

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        Ok(self.item(self.locate(path)?.0).info.clone())
    }

    pub fn open_item(&self, path: &[u16]) -> Result<(Handle, Info)> {
        let (id, path) = self.locate(path)?;
        let item = self.item(id);
        let runs = self.all_runs(Some(id), item.runs, item.info.size)?;
        Ok((Handle { id, runs, path }, item.info.clone()))
    }

    pub fn info(&self, h: &Handle) -> Info {
        self.item(h.id).info.clone()
    }

    fn entry_of(&self, id: u32) -> Entry {
        let i = self.item(id);
        Entry { name: i.name.clone(), info: i.info.clone() }
    }

    fn folder(&self, h: &Handle) -> Result<&Item> {
        Some(self.item(h.id)).filter(|i| i.info.folder).ok_or(Error::NotADirectory)
    }

    pub fn list(&self, h: &Handle) -> Result<Vec<Entry>> {
        Ok(self.folder(h)?.children.iter().map(|&id| self.entry_of(id)).collect())
    }

    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        self.folder(h)?;
        self.child(h.id, name).map(|id| self.entry_of(id)).ok_or(Error::NotFound)
    }

    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        Ok(self.item(self.item(h.id).parent.max(ID_ROOT)).info.clone())
    }

    // ---- contents ----

    /// All pieces of a file with a certain size. Without a number, there can only be the first three.
    fn all_runs(&self, id: Option<u32>, first: [Run; 3], size: u64) -> Result<Vec<Run>> {
        let needed = size.div_ceil(self.bs.into());
        let (mut out, mut known, mut next) = (Vec::new(), 0u64, Some(first));
        while known < needed {
            let before = known;
            for (start, count) in next.into_iter().flatten().take_while(|r| r.1 != 0) {
                if u32::from(start) + u32::from(count) > self.blocks.into() {
                    return Err(damaged("a file lies outside of the volume"));
                }
                out.push((start, count));
                known += u64::from(count);
            }
            if known == before {
                return Err(damaged("pieces of a file are missing"));
            }
            next = id.and_then(|id| self.more.get(&(id, u16::try_from(known).ok()?))).copied();
        }
        Ok(out)
    }

    fn read_runs(&self, runs: &[Run], off: u64, buf: &mut [u8]) -> Result<()> {
        let (bs, end) = (u64::from(self.bs), off + buf.len() as u64);
        let mut at = 0;
        for &(start, count) in runs {
            let len = u64::from(count) * bs;
            let (from, to) = (off.max(at), end.min(at + len));
            if from < to {
                let place = self.base + u64::from(start) * bs + (from - at);
                self.dev.read_at(place, &mut buf[(from - off) as usize..(to - off) as usize])?;
            }
            at += len;
        }
        Ok(())
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        let info = &self.item(h.id).info;
        if info.folder {
            return Err(Error::IsADirectory);
        }
        let n = info.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if n > 0 {
            self.read_runs(&h.runs, off, &mut buf[..n])?;
        }
        Ok(n)
    }

    // ---- while the drive is in use ----

    /// Whether the disk is still the same after the computer slept.
    pub fn wake_up(&self) -> Result<bool> {
        Ok(self.dev.is_same()?)
    }

    pub fn is_outdated(&self) -> bool {
        self.dev.is_outdated()
    }

    fn header_now(&self) -> Result<[u8; HEADER]> {
        let mut b = [0; HEADER];
        self.dev.below().read_at(HEADER_AT, &mut b)?;
        Ok(b)
    }

    /// Whether the disk still holds this volume. Somebody may have formatted it.
    pub fn is_still_there(&self) -> Result<bool> {
        let lasting = |h: &[u8; HEADER]| (be16(h, 0), be32(h, 2), be16(h, 18), be32(h, 20));
        Ok(lasting(&self.header_now()?) == lasting(&self.header))
    }

    /// Whether somebody else has written to the volume since it was opened.
    pub fn has_changed(&self) -> Result<bool> {
        Ok(self.header_now()? != self.header)
    }
}
