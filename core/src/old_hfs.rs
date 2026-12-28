//! Reading HFS, the format Macs used from 1985 on, before HFS+ took its place in 1998.
//!
//! Such a volume has at most 65,535 blocks, so its list of files is small. It is read completely when the
//! volume is opened, and nothing is ever changed. The structures are described in "Inside Macintosh: Files".

use crate::apple_double::{AppleDouble, FinderInfo};
use crate::bytes::*;
use crate::check::used::Used;
use crate::check::{Balance, MOST_NAMES, Problem, Report};
use crate::decmpfs::Fork;
use crate::device::{BlockDevice, SameDisk, Still};
use crate::error::{Error, Result};
use crate::format::{ID_CATALOG, ID_ROOT, ID_ROOT_PARENT, SIG_HFS_PLUS, SIG_HFS_STANDARD, windows_date};
use crate::fs::{BACKSLASH, Entry, Info, Listing, VolumeInfo, number_of, split};
use crate::names;
use crate::rescue::{Got, LOST, LOST_NAME, MANY, SUSPICIOUS, folder_name, read_patiently};
use crate::unicode;
use crate::volume::ReadOnly;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
/// These lead from the number of an item to its folder and its name. Files do not always have one.
const FOLDER_THREAD: u8 = 3;
const FILE_THREAD: u8 = 4;

/// Property of the Finder: the item is hidden.
const INVISIBLE: u16 = 0x4000;
const LOCKED: u8 = 1;

/// The second half of the character set of old Macs in Western countries. The first half is ASCII.
const ROMAN: &str = "ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü†°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø\
    ¿¡¬√ƒ≈∆«»…\u{A0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\u{F8FF}ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

/// A piece of a file: its first block and the number of blocks.
type Run = (u16, u16);
/// The same with its position in the file, in blocks.
type Piece = (u32, Run);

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
    /// The same for its resource fork, with the size and the space it takes up.
    fork: (u64, u64, [Run; 3]),
    finder: FinderInfo,
    /// Numbers of everything in a folder, and how many there should be, if that is known.
    children: Vec<u32>,
    count: Option<u16>,
    /// Only the name of the file is left.
    is_lost: bool,
}

impl Item {
    /// An item of which only the name is known.
    fn named(id: u32, folder: bool, parent: u32, name: Vec<u16>) -> Item {
        let info = Info { id: id.into(), folder, ..Info::default() };
        let (runs, fork) = Default::default();
        Item { parent, name, info, runs, fork, finder: [0; 32], children: Vec::new(), count: None, is_lost: !folder }
    }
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
    /// More pieces of files, by the number of the file and the position in it. True is for its resource fork.
    more: BTreeMap<(u32, bool, u16), [Run; 3]>,
    /// Some of them are lost.
    has_lost_pieces: bool,
    /// Something in the lists does not fit together, so files may be missing.
    is_damaged: bool,
}

/// An open file or folder.
pub struct Handle {
    id: u32,
    pieces: Vec<Piece>,
    /// Path as it is written on the drive.
    pub path: Vec<u16>,
}

/// The resource fork of a file.
struct ResourceFork {
    dev: Arc<SameDisk>,
    base: u64,
    bs: u32,
    pieces: Vec<Piece>,
    size: u64,
}

impl Fork for ResourceFork {
    fn size(&self) -> u64 {
        self.size
    }
    fn read(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        if read_pieces(&self.dev, self.base, self.bs, &self.pieces, at, buf)? {
            return Ok(());
        }
        Err(damaged("pieces of a resource fork are missing"))
    }
}

/// Returns whether all of it has a place. The rest is not touched.
fn read_pieces(dev: &SameDisk, base: u64, bs: u32, pieces: &[Piece], off: u64, buf: &mut [u8]) -> Result<bool> {
    let (bs, end) = (u64::from(bs), off + buf.len() as u64);
    let mut covered = 0;
    for &(at, (start, count)) in pieces {
        let (at, len) = (u64::from(at) * bs, u64::from(count) * bs);
        let (from, to) = (off.max(at), end.min(at + len));
        if from < to {
            let place = base + u64::from(start) * bs + (from - at);
            dev.read_at(place, &mut buf[(from - off) as usize..(to - off) as usize])?;
            covered += to - from;
        }
    }
    Ok(covered == buf.len() as u64)
}

fn runs(b: &[u8]) -> [Run; 3] {
    std::array::from_fn(|i| (be16(b, 4 * i), be16(b, 4 * i + 2)))
}

/// Names are the same for a Mac if only upper and lower case are different.
fn name_key(name: &[u16]) -> Vec<u16> {
    unicode::fold(&unicode::decompose(name))
}

/// Which nodes of an index are in use. Nothing if its map is damaged.
fn used_nodes(tree: &[u8], head: &[u8]) -> Option<HashSet<u32>> {
    let (total, free) = (be32(head, RECORDS + 22), be32(head, RECORDS + 26));
    // The map is the third record at the start. If it is too small, there are more nodes for it.
    let mut map = head.get(usize::from(be16(head, NODE - 6))..NODE - 8)?.to_vec();
    let mut next = be32(head, 0);
    while next != 0 && map.len() < tree.len() {
        let more = tree.get((next as usize).checked_mul(NODE)?..)?.get(..NODE)?;
        map.extend_from_slice(&more[RECORDS..NODE - 4]);
        next = be32(more, 0);
    }
    let is_used = |n: &u32| map.get((n / 8) as usize).is_some_and(|b| b & 0x80 >> (n % 8) != 0);
    let used: HashSet<u32> = (0..total.min((tree.len() / NODE) as u32)).filter(is_used).collect();
    (used.len() as u32 == total.checked_sub(free)?).then_some(used)
}

/// Where in the file the pieces of an entry end.
fn end_of(at: u16, runs: &[Run; 3]) -> u32 {
    runs.iter().take_while(|r| r.1 != 0).fold(at.into(), |end, r| end + u32::from(r.1))
}

/// The records in all leaves of an index. If something is wrong with it, `is_damaged` is set, and everything that is
/// left is still there.
fn records<'a>(tree: &'a [u8], is_damaged: &mut bool) -> Vec<(&'a [u8], &'a [u8])> {
    let node = |n: u32| tree.get((n as usize).checked_mul(NODE)?..)?.get(..NODE);
    let leaf = |n: u32| node(n).filter(|n| n[8] == LEAF);
    let all = || (1..(tree.len() / NODE) as u32).filter(|&n| leaf(n).is_some());
    // The leaves are a chain, and it can be followed from both ends. Every one of them knows both of its neighbours.
    let (forward, back) = (0, 4);
    let link = |n: u32, way: usize| leaf(n).map_or(0, |l| be32(l, way));
    let follow = |from: u32, way: usize| {
        let mut chain: Vec<u32> = Vec::new();
        let mut at = from;
        while leaf(at).is_some() && chain.len() < tree.len() / NODE {
            if chain.last().is_some_and(|&before| link(at, forward + back - way) != before) {
                break;
            }
            chain.push(at);
            at = link(at, way);
        }
        let is_whole = at == 0;
        (chain, is_whole)
    };
    let head = node(0).filter(|h| h[8] == INDEX_HEADER && usize::from(be16(h, RECORDS + 18)) == NODE);
    let (mut numbers, is_whole);
    if let Some(h) = head {
        let (first, last) = (be32(h, RECORDS + 10), be32(h, RECORDS + 14));
        let ends_well;
        (numbers, ends_well) = follow(first, forward);
        is_whole = ends_well && numbers.last().copied().unwrap_or(0) == last && link(first, back) == 0;
        if !is_whole {
            numbers.extend(follow(last, back).0.into_iter().rev());
            // Some could still be between two damaged ones.
            if let Some(used) = used_nodes(tree, h) {
                numbers.extend(all().filter(|n| used.contains(n)));
            }
        }
    } else {
        // Now nobody knows which leaves are only the remains of older lists. The longest chain is right, and so are
        // the ones with the first and the last leaf.
        let is_first = |n: &u32| link(link(*n, back), forward) != *n;
        let chains: Vec<Vec<u32>> = all().filter(is_first).map(|n| follow(n, forward).0).collect();
        let longest = |is_wanted: &dyn Fn(&[u32]) -> bool| chains.iter().filter(|c| is_wanted(c)).max_by_key(|c| c.len());
        let has_top = |c: &[u32]| leaf(c[0]).is_some_and(|l| be32(l, back) == 0 && be32(l, RECORDS + 2) == ID_ROOT_PARENT);
        let has_end = |c: &[u32]| link(c[c.len() - 1], forward) == 0;
        let right = [longest(&|_| true), longest(&has_top), longest(&has_end)];
        numbers = right.into_iter().flatten().flatten().copied().collect();
        is_whole = false;
    }
    *is_damaged |= !is_whole;
    let mut seen = HashSet::new();
    numbers.retain(|&n| seen.insert(n));
    let leaves = numbers.into_iter().filter_map(leaf);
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
    out
}

/// Checks the volume on a disk, see [`check`](crate::check).
pub(crate) fn check(dev: Arc<dyn BlockDevice>) -> Result<Report> {
    Ok(FileSystem::open(dev)?.check())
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
            more: BTreeMap::new(),
            has_lost_pieces: false,
            is_damaged: false,
        };
        let list = fs.special_file(&h[130..146], None)?;
        fs.read_list_of_pieces(&list);
        let list = fs.special_file(&h[146..162], Some(ID_CATALOG))?;
        fs.read_items(&list)?;
        Ok(fs)
    }

    /// Reads one of the two indexes: its size and its first pieces are in the header.
    fn special_file(&mut self, b: &[u8], id: Option<u32>) -> Result<Vec<u8>> {
        let size = u64::from(be32(b, 0));
        if size > u64::from(self.blocks) * u64::from(self.bs) {
            return Err(damaged("an index is too large"));
        }
        let mut out = vec![0; size as usize];
        // Without some of its pieces, everything in the others is still there.
        let (pieces, is_all) = self.known_pieces(id.map(|id| (id, false)), runs(&b[4..]), size, size / u64::from(self.bs));
        self.is_damaged |= !is_all;
        if self.read_pieces(&pieces, 0, &mut out).is_err() {
            // Only what is on the bad places is missing then, as long as the disk is still there.
            let mut failures = 0;
            let mut read = |i: usize| {
                let node = &mut out[i * NODE..][..NODE];
                let r = self.read_pieces(&pieces, (i * NODE) as u64, node);
                if r.is_err() {
                    // Nobody knows what a failed attempt leaves behind.
                    node.fill(0);
                }
                failures = if r.is_ok() { 0 } else { failures + 1 };
                match r {
                    Err(e) if failures >= SUSPICIOUS && self.header_now().is_err() => Err(e),
                    r => Ok(if r.is_ok() { Got::All } else { Got::Nothing }),
                }
            };
            let bad = read_patiently(size as usize / NODE, &mut read)?;
            // Some disks only have trouble for a moment.
            let mut is_bad = bad.len() >= MANY;
            for i in if is_bad { Vec::new() } else { bad } {
                is_bad |= read(i)? == Got::Nothing;
            }
            if is_bad {
                self.header_now()?;
                self.is_damaged = true;
            }
        }
        Ok(out)
    }

    fn read_list_of_pieces(&mut self, list: &[u8]) {
        for (key, data) in records(list, &mut self.has_lost_pieces) {
            if key.len() < 7 || data.len() < 12 {
                self.has_lost_pieces = true;
            } else {
                self.more.insert((be32(key, 1), key[0] != 0, be16(key, 5)), runs(data));
            }
        }
        let mut both = self.more.iter().zip(self.more.keys().skip(1));
        let is_same = |a: &(u32, bool, u16), b: &(u32, bool, u16)| (a.0, a.1) == (b.0, b.1);
        let contradicts = both.any(|((place, runs), next)| is_same(place, next) && end_of(place.2, runs) != next.2.into());
        self.is_damaged |= self.has_lost_pieces || contradicts;
    }

    fn read_items(&mut self, list: &[u8]) -> Result<()> {
        let roman: Vec<u16> = ROMAN.encode_utf16().collect();
        // Texts begin with their length.
        let text = |b: &[u8]| -> Option<Vec<u16>> {
            let name = b.get(1..1 + usize::from(*b.first()?))?;
            Some(name.iter().map(|&c| if c < 0x80 { c.into() } else { roman[usize::from(c) - 0x80] }).collect())
        };
        let (mut order, mut threads) = (Vec::new(), Vec::new());
        for (key, data) in records(list, &mut self.is_damaged) {
            let Some(name) = key.get(5..).and_then(text) else {
                self.is_damaged = true;
                continue;
            };
            let date = |at: usize| windows_date(be32(data, at));
            let mut count = None;
            let (mut fork, mut finder) = (Default::default(), [0; 32]);
            let (id, info, runs) = match data.first() {
                Some(&FOLDER) if data.len() >= 70 => {
                    count = Some(be16(data, 4));
                    let info = Info { folder: true, created: date(10), modified: date(14), ..Info::default() };
                    (be32(data, 6), Info { hidden: be16(data, 30) & INVISIBLE != 0, ..info }, Default::default())
                }
                Some(&FILE) if data.len() >= 102 => {
                    let info = Info { created: date(44), modified: date(48), hidden: be16(data, 12) & INVISIBLE != 0, ..Info::default() };
                    let (size, allocated) = (be32(data, 26).into(), be32(data, 30).into());
                    fork = (be32(data, 36).into(), be32(data, 40).into(), runs(&data[86..]));
                    finder[..16].copy_from_slice(&data[4..20]);
                    finder[16..].copy_from_slice(&data[56..72]);
                    (be32(data, 20), Info { size, allocated, read_only: data[2] & LOCKED != 0, ..info }, runs(&data[74..]))
                }
                Some(&(FOLDER_THREAD | FILE_THREAD)) => {
                    threads.push((be32(key, 1), data));
                    continue;
                }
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
            self.items.insert(id, Item { parent, name, info, runs, fork, finder, children: Vec::new(), count, is_lost: false });
            order.push(id);
        }
        if order.is_empty() {
            return Err(damaged("nothing is left of the list of files"));
        }
        if self.is_damaged {
            // If the first record of an item is lost, the second one can still bring it back.
            for (id, data) in threads {
                let found = data.get(10..14).map(|p| be32(p, 0)).zip(data.get(14..).and_then(text));
                let Some((parent, name)) = found.filter(|(_, name)| !name.is_empty()) else { continue };
                if !self.items.contains_key(&id) && (id == ID_ROOT) == (parent == ID_ROOT_PARENT) {
                    self.items.insert(id, Item::named(id, data[0] == FOLDER_THREAD, parent, name));
                    order.push(id);
                }
            }
        }
        if !self.items.get(&ID_ROOT).is_some_and(|r| r.info.folder) {
            if !self.is_damaged {
                return Err(damaged("the top folder is missing"));
            }
            // The header knows the name as well.
            let name = text(&self.header[36..64]).unwrap_or_default();
            self.items.insert(ID_ROOT, Item::named(ID_ROOT, true, ID_ROOT_PARENT, name));
        }
        self.label = names::to_windows(&self.items[&ID_ROOT].name);
        self.collect_the_rest(&mut order);

        let mut folders: HashMap<u32, Vec<(u32, Vec<u16>)>> = HashMap::new();
        for id in order.into_iter().filter(|&id| id != ID_ROOT) {
            let item = &self.items[&id];
            folders.entry(item.parent).or_default().push((id, names::to_windows(&item.name)));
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

    /// Some folders still have their contents, but nobody knows any more where they were.
    fn collect_the_rest(&mut self, order: &mut Vec<u32>) {
        let is_folder = |id: &u32| self.items.get(id).is_some_and(|i| i.info.folder);
        let parents = order.iter().filter(|&&id| id != ID_ROOT).map(|id| self.items[id].parent);
        let lost: BTreeSet<u32> = parents.filter(|p| !is_folder(p)).collect();
        if lost.is_empty() {
            return;
        }
        self.is_damaged = true;
        let mut add = |id: u32, parent: u32, name: &str| {
            // The number can belong to a file, which cannot be right either.
            if self.items.insert(id, Item::named(id, true, parent, name.encode_utf16().collect())).is_none() {
                order.push(id);
            }
        };
        lost.into_iter().for_each(|id| add(id, LOST, &folder_name(id.into())));
        add(LOST, ID_ROOT, LOST_NAME);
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
        if item.is_lost {
            return Err(damaged("only the name of a file is left"));
        }
        // If some of its pieces are lost, the others can still be read.
        let pieces = self.known_pieces(Some((id, false)), item.runs, item.info.size, item.info.allocated / u64::from(self.bs)).0;
        if pieces.is_empty() && item.info.size > 0 {
            return Err(damaged("nothing is left of a file"));
        }
        Ok((Handle { id, pieces, path }, item.info.clone()))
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

    pub fn list(&self, h: &Handle) -> Result<Listing> {
        let folder = self.folder(h)?;
        let entries = folder.children.iter().map(|&id| self.entry_of(id)).collect();
        // Every folder knows how many items it has. The one for lost folders is not one of them.
        let count = folder.children.iter().filter(|&&id| id != LOST).count();
        let is_whole = !self.is_damaged || h.id == LOST || folder.count.is_some_and(|n| count >= n.into());
        Ok(Listing { entries, is_whole })
    }

    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        self.folder(h)?;
        self.child(h.id, name).map(|id| self.entry_of(id)).ok_or(Error::NotFound)
    }

    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        Ok(self.item(self.item(h.id).parent.max(ID_ROOT)).info.clone())
    }

    // ---- resource forks ----

    /// Names of the files in a folder that have a resource fork, and the size of the file it becomes.
    pub fn resource_forks(&self, h: &Handle) -> Result<Vec<(Vec<u16>, Option<u64>)>> {
        let items = self.folder(h)?.children.iter().map(|&id| self.item(id)).filter(|i| i.fork.0 > 0);
        Ok(items.map(|i| (i.name.clone(), AppleDouble::size_with(i.fork.0))).collect())
    }

    /// The resource fork of a file, if it has one.
    pub fn resource_fork(&self, h: &Handle) -> Result<Option<AppleDouble>> {
        let item = self.item(h.id);
        let (size, allocated, first) = item.fork;
        if size == 0 {
            return Ok(None);
        }
        let pieces = self.known_pieces(Some((h.id, true)), first, size, allocated / u64::from(self.bs)).0;
        if pieces.is_empty() {
            return Err(damaged("nothing is left of a resource fork"));
        }
        let fork = ResourceFork { dev: self.dev.clone(), base: self.base, bs: self.bs, pieces, size };
        AppleDouble::new(&item.finder, Box::new(fork)).map(Some)
    }

    // ---- contents ----

    /// The pieces of a file with a certain size, as far as they are known, and whether that is all of them. `total` is the number
    /// of its blocks. Without a number, there can only be the first three. True after the number means its resource fork.
    fn known_pieces(&self, id: Option<(u32, bool)>, first: [Run; 3], size: u64, total: u64) -> (Vec<Piece>, bool) {
        let needed = u32::try_from(size.div_ceil(self.bs.into())).unwrap_or(u32::MAX);
        let (mut out, mut known, mut is_all) = (Vec::new(), 0u32, true);
        // Every entry says where in the file it belongs, so what is behind a gap still has its place.
        let more = id.into_iter().flat_map(|(id, fork)| self.more.range((id, fork, 1)..=(id, fork, u16::MAX)));
        let mut entries = std::iter::once((0, first)).chain(more.map(|(place, runs)| (place.2, *runs))).peekable();
        while let Some((at, runs)) = entries.next().filter(|_| known < needed) {
            let used = || runs.into_iter().take_while(|r| r.1 != 0);
            // Between two entries, nothing is missing unless a part of the list is lost, or the last pieces of the first one. If the
            // numbers do not fit together, the places are not right either. The first pieces are in the list of files, and nobody
            // else knows how many blocks they have.
            let (end, next) = (u64::from(end_of(at, &runs)), entries.peek().map(|n| n.0.into()));
            let goal = next.or(Some(total).filter(|_| at > 0));
            let can_be_missing = self.has_lost_pieces || used().count() < runs.len();
            let fits = goal.is_none_or(|goal| end == goal || can_be_missing && end < goal);
            let exists = used().all(|(start, count)| u32::from(start) + u32::from(count) <= self.blocks.into());
            is_all &= fits && exists && known == at.into();
            known = at.into();
            for (start, count) in used().filter(|_| fits && exists) {
                out.push((known, (start, count)));
                known += u32::from(count);
            }
        }
        (out, is_all && known >= needed)
    }

    fn read_pieces(&self, pieces: &[Piece], off: u64, buf: &mut [u8]) -> Result<bool> {
        read_pieces(&self.dev, self.base, self.bs, pieces, off, buf)
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        let info = &self.item(h.id).info;
        if info.folder {
            return Err(Error::IsADirectory);
        }
        let n = info.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if n > 0 && !self.read_pieces(&h.pieces, off, &mut buf[..n])? {
            return Err(damaged("pieces of a file are missing"));
        }
        Ok(n)
    }

    // ---- looking for errors ----

    pub fn begin_check(&self) -> Still {
        self.dev.still()
    }

    /// Where an item is. Nothing if folders are in each other.
    fn path(&self, id: u32) -> Option<String> {
        let (mut parts, mut at) = (Vec::new(), id);
        while at != ID_ROOT {
            let item = self.items.get(&at).filter(|_| parts.len() < 1000)?;
            parts.push(String::from_utf16_lossy(&item.name));
            at = item.parent;
        }
        let path: String = parts.iter().rev().map(|p| format!("\\{p}")).collect();
        Some(if path.is_empty() { "\\".into() } else { path })
    }

    /// Everything that is wrong with the volume. Its lists were already read, and nothing is ever written, so it is about the
    /// places of the files.
    fn check(&self) -> Report {
        let mut report = Report::default();
        report.add(Problem::Broken, self.is_damaged.into(), || "the lists do not fit together".into());
        let (mut used, mut twice) = (Used::new(self.blocks.into()), Used::new(self.blocks.into()));
        let (mut children, mut incomplete, mut places) = (Balance::default(), Vec::new(), Vec::new());
        let mut claim = |pieces: &[Piece]| {
            let blocks = pieces.iter().map(|&(_, (start, count))| u64::from(start)..u64::from(start) + u64::from(count));
            blocks.for_each(|b| used.add(b).into_iter().for_each(|b| _ = twice.add(b)));
        };
        for (at, id) in [(130, None), (146, Some(ID_CATALOG))] {
            let size = u64::from(be32(&self.header, at));
            claim(&self.known_pieces(id.map(|id| (id, false)), runs(&self.header[at + 4..]), size, size / u64::from(self.bs)).0);
        }
        for (&id, item) in self.items.iter().filter(|(id, _)| ![ID_ROOT, LOST].contains(id)) {
            children.add(item.parent, -1);
            if item.info.folder {
                report.folders += 1;
                continue;
            }
            report.files += 1;
            let (mut is_whole, mut all, contents) = (!item.is_lost, Vec::new(), (item.info.size, item.info.allocated, item.runs));
            for (is_fork, (size, allocated, first)) in [(false, contents), (true, item.fork)] {
                let (pieces, is_all) = self.known_pieces(Some((id, is_fork)), first, size, allocated / u64::from(self.bs));
                claim(&pieces);
                is_whole &= is_all;
                all.extend(pieces);
            }
            incomplete.extend((!is_whole).then_some(id));
            places.push((id, all));
        }
        self.items.iter().filter_map(|(id, i)| i.count.map(|n| (*id, n))).for_each(|(id, n)| children.add(id, n.into()));
        let mut lost_in = Vec::new();
        // Nobody knows how many items there should be in folders that were put back.
        for (folder, n) in children.rest().into_iter().filter(|(id, _)| self.items.get(id).is_some_and(|i| i.count.is_some())) {
            if !self.is_damaged {
                report.add(Problem::Numbers, 1, || format!("folder {folder} counts {n} items too many"));
            } else if n > 0 {
                report.add(Problem::Lost, n as u64, || format!("{n} items of folder {folder} are missing"));
                lost_in.push(folder);
            }
        }
        let is_shared = |p: &Piece| twice.touches(p.1.0.into()..u64::from(p.1.0) + u64::from(p.1.1));
        let shared: Vec<u32> = places.iter().filter(|(_, pieces)| pieces.iter().any(is_shared)).map(|p| p.0).collect();
        let is_twice = (0..twice.chunks()).any(|c| twice.bits(c).iter().any(|&w| w != 0));
        report.add(Problem::Overlapping, if is_twice { shared.len().max(1) as u64 } else { 0 }, || "blocks are used twice".into());
        report.add(Problem::Incomplete, incomplete.len() as u64, || format!("{} files", incomplete.len()));
        for (problem, items) in [(Problem::Lost, lost_in), (Problem::Overlapping, shared), (Problem::Incomplete, incomplete)] {
            report.name(problem, items.into_iter().take(MOST_NAMES).filter_map(|id| self.path(id)));
        }
        report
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

    pub fn stamp(&self) -> Result<u64> {
        Ok(number_of(&self.header_now()?))
    }

    /// Whether somebody else has written to the volume since it was opened.
    pub fn has_changed(&self) -> Result<bool> {
        Ok(self.header_now()? != self.header)
    }
}
