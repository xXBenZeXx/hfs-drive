//! Checks an APFS volume, and the space that it shares with others.
//!
//! Every node has a checksum, so nothing that is damaged goes unnoticed. What is left are places that the disk cannot read,
//! and contradictions, for example because of a mistake in a program. So everything is compared with everything else: files with
//! their entries in folders, contents with the list of blocks that they need, and all blocks with those that count as used.
//!
//! The other volumes in the container are only looked at to find out which blocks they need. That also works without their
//! passwords. Older backups are not compared with anything, but all of their nodes are read.

use super::blocks::{checksum, kind};
use super::container::{Container, Header};
use super::characters::Characters;
use super::names::{number, shown};
use super::rescue::own_name;
use super::shared::Kept;
use super::space::Space;
use super::tree::{DELETED, ENCRYPTED, FOOTER, NO_HEADER, Node, ObjectMap, Tree};
use super::volume::*;
use super::writer::Writer;
use crate::bytes::*;
use crate::check::used::{CHUNK, Used};
use crate::check::{Balance, MOST_NAMES, Problem, Progress, Report, Sum, circles};
use crate::crypt::Key;
use crate::decmpfs;
use crate::device::SameDisk;
use crate::error::{Error, Result};
use crate::fs::number_of;
use crate::rescue::{Ask, Got, LOST_NAME, Numbers, SUSPICIOUS, folder_name, read_patiently};
use crate::volume::on_good_place;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

/// The largest object of a checkpoint, in blocks.
const LARGEST: u64 = 64;
/// Deeper folders only exist if some of them are in each other.
const DEEPEST: usize = 1000;
/// Kind of the record that counts how many files share some contents.
const STREAM: u8 = 6;
/// A folder that does not exist. macOS notes files in it that it may delete if it needs space. These entries are not names, and
/// nobody else is supposed to do anything with them.
const PURGEABLE: u64 = 7;
/// If so many bitmaps in a row cannot be read, the others have to do without. Everybody who writes is waiting meanwhile.
const MOST_FAILURES: u32 = 3;
/// More blocks than any disk has: 256 TB with the usual size. A damaged image can claim anything.
const MOST_BLOCKS: u64 = 1 << 36;

// Positions in the superblock of a volume.
const USED_KIND: usize = 120;
const SNAPSHOTS_KIND: usize = 124;
const MAP: usize = 128;
const USED: usize = 144;
const SNAPSHOTS: usize = 152;
/// The number for the next new item. In the superblock of the container, the one for the next object is somewhere else.
const NEXT_ITEM: usize = 176;
const NEXT_OBJECT: usize = 88;
/// Number of blocks for the objects of checkpoints. With this mark, they are in several places.
const DATA_COUNT: usize = 108;
const IN_PIECES: u32 = 1 << 31;
/// Newer fields in the superblocks of a container and of a volume that were in use on volumes from macOS 15 and 26 on which no block was
/// left over. Others may lead to something that has blocks, for example the driver with which a Mac starts.
const USUAL_IN_CONTAINER: (Range<usize>, [usize; 4]) = (1272..1400, [1296, 1304, 1312, 1384]);
const USUAL_IN_VOLUME: (Range<usize>, [usize; 6]) = (1024..1200, [1040, 1056, 1064, 1104, 1120, 1128]);
/// Numbers of files, folders, links and everything else.
const COUNTERS: usize = 184;

/// A container as it is on the disk when a check begins.
pub(crate) struct View {
    container: Container,
    number: usize,
    key: Option<Key>,
    marks: Marks,
    /// Whether there is anything in the container that this program does not know, and what is wrong with the checkpoint. That
    /// also changes all the time.
    is_everything_known: bool,
    checkpoint: Option<String>,
    /// Somebody can write to the container, and leaves everything that belongs to this state as it is for now.
    kept: Option<Kept>,
}

/// What the container says about its blocks. If somebody writes, this is overwritten soon, so it is read at once.
struct Marks {
    /// All blocks that count as used.
    used: Used,
    /// Parts of which nobody knows it, see [`CHUNK`].
    unknown: HashSet<u64>,
    /// Blocks that wait until nobody needs them any more, and those that belong to the space manager.
    others: Vec<(u64, u64)>,
    /// What was wrong with all of that.
    report: Report,
}

/// The objects of the last checkpoint: their numbers and where they are, and the one that describes the space.
fn objects(c: &Container) -> Result<(BTreeMap<u64, u64>, Vec<u8>)> {
    let (blocks, manager) = (&c.blocks, le64(&c.head, 152));
    let (mut places, mut found) = (BTreeMap::new(), None);
    for list in c.lists() {
        for e in Container::entries(&list?) {
            let (oid, place, count) = (le64(e, 24), le64(e, 32), u64::from(le32(e, 8) / blocks.size()));
            if !(1..=LARGEST).contains(&count) || place.checked_add(count).is_none_or(|end| end > blocks.count()) {
                return Err(Error::corrupt("an object of the checkpoint has an impossible place"));
            }
            let mut b = Vec::new();
            for no in place..place + count {
                b.extend_from_slice(&blocks.raw(no)?);
            }
            if le64(&b, 0) != checksum(&b) || le64(&b, 8) != oid || le64(&b, 16) != c.xid() || b[24..32] != e[..8] {
                return Err(Error::corrupt("an object of the checkpoint is damaged"));
            }
            places.insert(oid, place);
            if oid == manager && le16(&b, 24) == kind::SPACE_MANAGER {
                found = Some(b);
            }
        }
    }
    Ok((places, found.ok_or_else(|| Error::corrupt("nothing describes the space"))?))
}

/// How many blocks there are. The container can claim one more than the disk has.
fn count(c: &Container) -> u64 {
    le64(&c.head, 40).clamp(c.blocks.count(), c.blocks.count() + 1)
}

impl Marks {
    fn read(c: &Container) -> Marks {
        Self::try_read(c).unwrap_or_else(|e| {
            let mut report = Report::default();
            report.add_error(&e, "free space");
            let used = Used::new(count(c));
            Marks { unknown: (0..used.chunks()).collect(), used, others: Vec::new(), report }
        })
    }

    fn try_read(c: &Container) -> Result<Marks> {
        let (places, manager) = objects(c)?;
        let space = Space::read(&c.blocks, manager, &Arc::new(ObjectMap::of(&c.blocks, places)))?;
        let (mut used, mut unknown, mut report) = (Used::new(count(c)), HashSet::new(), Report::default());
        let mut all = space.chunks();
        let mut failures = 0;
        while let Some((first, len, counted, map)) = all.next().filter(|_| failures < MOST_FAILURES) {
            let parts = first / CHUNK..(first + len).div_ceil(CHUNK);
            let map = match map {
                Ok(map) => map,
                Err(e) => {
                    report.add_error(&e, "free space");
                    unknown.extend(parts);
                    failures += u32::from(matches!(e, Error::Io(_)));
                    continue;
                }
            };
            failures = 0;
            let mut free = len;
            for (no, part) in parts.zip(map.chunks_exact(CHUNK as usize / 8)) {
                free -= used.set(no, &std::array::from_fn(|w| le64(part, w * 8)));
            }
            if free != counted {
                report.add(Problem::Numbers, 1, || format!("{free} blocks behind block {first} are free, {counted} counted"));
            }
        }
        if failures == MOST_FAILURES {
            unknown.extend(0..used.chunks());
        }
        Ok(Marks { used, unknown, others: space.others(), report })
    }
}

impl View {
    /// Nobody may write while this runs.
    pub fn open(dev: Arc<SameDisk>, number: usize, key: Option<&Key>) -> Result<View> {
        let container = Container::open_for(dev, key.map(|k| (number, k)))?;
        if count(&container) > MOST_BLOCKS {
            return Err(Error::Unsupported("the container claims an impossible size".into()));
        }
        let marks = Marks::read(&container);
        let writer = Writer::open(&container);
        // Nobody follows checkpoints in several places here.
        let is_in_pieces = le32(&container.head, DATA_COUNT) & IN_PIECES != 0;
        let is_everything_known = writer.is_ok() && !is_in_pieces && !has_unknown_fields(&container.head, &USUAL_IN_CONTAINER);
        let is_damaged = |e: &Error| matches!(e, Error::Corrupt(_)) && container.is_newest;
        let checkpoint = writer.err().filter(is_damaged).map(|e| e.to_string());
        Ok(View { container, number, key: key.cloned(), marks, is_everything_known, checkpoint, kept: None })
    }

    /// Somebody can write from now on.
    pub(super) fn with(self, kept: Kept) -> View {
        View { kept: Some(kept), ..self }
    }

    /// Somebody has needed the space of this state, so it may not be complete any more.
    pub fn is_lost(&self) -> bool {
        self.kept.as_ref().is_some_and(Kept::is_lost)
    }

    pub fn check(&self, progress: &Progress) -> Result<Report> {
        let c = &self.container;
        let answers = || c.is_on(c.blocks.device()).unwrap_or(false);
        let mut checker = Checker {
            view: self,
            c,
            ask: Ask { answers: &answers, searching: progress.searching() },
            progress,
            report: self.marks.report.clone(),
            used: Used::new(count(c)),
            twice: Used::new(count(c)),
            instead: None,
            is_everything_known: self.is_everything_known,
            nodes: Vec::new(),
            leaves: Vec::new(),
            has_other_nodes: false,
        };
        // Whatever is wrong with the space is wrong with the checkpoint as well.
        if let Some(e) = self.checkpoint.as_ref().filter(|_| checker.report.is_fine()) {
            checker.add(Problem::Broken, 1, || format!("checkpoint: {e}"));
        }
        c.blocks.while_searching(|| checker.everything())?;
        Ok(checker.report)
    }
}

/// A tree that is about to be checked.
struct List<'a> {
    what: &'static str,
    tree: &'a Tree,
    compare: &'a dyn Fn(&[u8], &[u8]) -> Ordering,
}

/// The number of a node, and the key that leads to it. Nothing if the way to it is lost.
type Below = Option<(u64, Vec<u8>)>;

/// A version of a node. Older ones only belong to backups. If the node was removed since then, the last one only says that.
struct Version {
    oid: u64,
    xid: u64,
    flags: u32,
    place: u64,
}

impl Version {
    fn exists(&self) -> bool {
        self.flags & DELETED == 0
    }
}

/// Which blocks belong to the contents of files, as the volume notes them.
struct Noted {
    now: Used,
    /// Copies of a file can share its blocks. These are the first block, how many there are, and how many files use them, if that
    /// is another number than one.
    shared: Vec<(u64, u64, u32)>,
    /// Everything that older backups need.
    older: Used,
    has_backups: bool,
}

/// What is known about the contents of a file or a large attribute. Copies of a file can share them.
#[derive(Default)]
struct Contents {
    /// Where the parts begin and where they end. If nothing is missing, that is the same, except for the first and the last one.
    /// There can be hundreds of thousands of them, and they come in any order.
    parts: Sum,
    /// The end of the last one.
    end: u64,
    is_impossible: bool,
    /// So many bytes are needed, and by whom.
    needed: u64,
    owner: u64,
    /// How many files use them, and how many there should be. Nobody counts it for an attribute.
    users: u32,
    counted: Option<u32>,
    is_attribute: bool,
    /// So many bytes were never written, and so many the files have noted.
    holes: u64,
    holes_noted: Option<u64>,
    /// So many bytes all parts have together, as the files have noted it.
    allocated: Option<u64>,
}

impl Contents {
    fn add(&mut self, at: u64, len: u64) {
        self.parts.add(at, 0, true);
        self.parts.add(at + len, 0, false);
        self.end = self.end.max(at + len);
    }

    fn is_complete(&self) -> bool {
        let mut parts = self.parts;
        parts.add(self.end, 0, true);
        parts.add(0, 0, false);
        !self.is_impossible && parts.is_same() && self.end >= self.needed
    }

    /// Nothing else has to be known about them.
    fn is_done(&self) -> bool {
        let has_right_sizes = self.holes_noted == Some(self.holes) && self.allocated == Some(self.end);
        let is_counted = self.is_attribute || self.counted == Some(self.users) && has_right_sizes;
        self.users > 0 && is_counted && self.is_complete()
    }
}

/// What is known about the names of an item. Every item also notes its folder and its first name itself.
#[derive(Default)]
struct Name {
    /// How many entries in folders are missing.
    missing: i64,
    /// This is 0 if the only entry says the same as the item.
    difference: u64,
    has_several: bool,
    /// The same for what it is: a file, a folder or something else.
    kinds: i64,
}

impl Name {
    /// `own` is the name that the item itself has, with the number of its folder.
    fn of(i: &Inode, own: Option<(u64, String)>) -> Name {
        let names = if i.is_folder() { 1 } else { i.count().into() };
        Name {
            missing: names,
            // Without a name, there is nothing to compare either.
            has_several: i.has_several_names() || own.is_none(),
            difference: own.map_or(0, |(folder, name)| hash(folder, &name)),
            kinds: names * i64::from(i.kind()),
        }
    }

    /// What an entry in a folder says about its item.
    fn in_folder(vol: &Volume, key: &[u8], v: &[u8]) -> Name {
        let kind = i64::from(le16(v, 16) & 0xF);
        Name { missing: -1, difference: hash(owner(key).0, &name_in(vol, key)), has_several: false, kinds: -kind }
    }

    /// Everything that an item with one name says about itself, or its entry about the item.
    fn says(&self) -> u64 {
        self.difference ^ self.kinds.unsigned_abs()
    }
}

/// An entry about a file that macOS may delete.
fn is_no_name(folder: u64, kind: u8) -> bool {
    kind == NAME && folder & !SYSTEM_NUMBERS == PURGEABLE
}

/// Whether a superblock has something in a field that this program does not know.
fn has_unknown_fields<const N: usize>(b: &[u8], usual: &(Range<usize>, [usize; N])) -> bool {
    usual.0.clone().step_by(8).any(|at| le64(b, at) != 0 && !usual.1.contains(&at))
}

/// Whether a folder is the one for deleted files.
fn is_hidden(folder: u64) -> bool {
    folder & !SYSTEM_NUMBERS == PRIVATE
}

/// The name in the key of an entry.
fn name_in(vol: &Volume, key: &[u8]) -> String {
    text(key.get(if vol.has_numbers() { 12 } else { 10 }..).unwrap_or_default())
}

/// Only an entry of something with several names has a number of its own.
fn has_own_number(v: &[u8]) -> bool {
    const OWN_NUMBER: u8 = 1;
    let count = v.get(18..20).map_or(0, |n| le16(n, 0).into());
    v.get(22..).unwrap_or_default().chunks_exact(4).take(count).any(|e| e[0] == OWN_NUMBER)
}

/// What the list of files says, as far as it has to be compared with something else.
struct Files {
    /// How many files, folders, links and others there are.
    count: [u64; 4],
    /// How many files and folders somebody sees. If a file has several names, that is several files.
    seen: (u64, u64),
    /// Items with a description, those with an entry in a folder, folders, and everything that has something in it.
    inodes: Numbers,
    named: Numbers,
    folders: Numbers,
    parents: Numbers,
    /// How many entries are missing in a folder.
    children: Balance<u64>,
    /// Whether all items with one name have an entry that says the same, and what is known about all others.
    entries: Sum,
    names: HashMap<u64, Name>,
    /// Files that somebody has deleted while they were open. A Mac moves them to a hidden folder and forgets them the next time.
    deleted: Numbers,
    /// Folders with the ones they are in.
    folders_in: Vec<(u64, u64)>,
    contents: HashMap<u64, Contents>,
    /// Contents that are complete, except for those of empty files.
    done: Numbers,
    /// Files whose contents are packed, and those with a description of how.
    packed: Numbers,
    described: Numbers,
    /// Files that claim to be nothing but placeholders for something in iCloud, although they have contents.
    placeholders: BTreeSet<u64>,
    /// All blocks with contents, and every further use of them.
    used: Used,
    again: Vec<Range<u64>>,
    /// The largest number of an item.
    largest: u64,
    /// Records that make no sense, and the items they are about.
    broken: u64,
    odd: BTreeSet<u64>,
}

impl Files {
    fn new(blocks: u64) -> Files {
        Files {
            count: [0; 4],
            seen: (0, 0),
            inodes: Numbers::default(),
            named: Numbers::default(),
            folders: Numbers::default(),
            parents: Numbers::default(),
            children: Balance::default(),
            entries: Sum::default(),
            names: HashMap::new(),
            deleted: Numbers::default(),
            folders_in: Vec::new(),
            contents: HashMap::new(),
            done: Numbers::default(),
            packed: Numbers::default(),
            described: Numbers::default(),
            placeholders: BTreeSet::new(),
            used: Used::new(blocks),
            again: Vec::new(),
            largest: 0,
            broken: 0,
            odd: BTreeSet::new(),
        }
    }

    /// Takes in a record.
    fn take(&mut self, vol: &Volume, key: &[u8], v: &[u8]) {
        let (id, kind) = owner(key);
        if is_no_name(id, kind) {
            return;
        }
        if id & SYSTEM_NUMBERS == 0 {
            self.largest = self.largest.max(id);
        }
        let is_right = match kind {
            INODE => Inode::parse(id, v).map(|i| self.take_inode(&i, own_name(v))).is_ok() && Inode::has_usual_fields(v),
            NAME if v.len() >= 18 => {
                let (item, kind) = (le64(v, 0), le16(v, 16) & 0xF);
                self.take_entry(id, item, kind == Child::FOLDER);
                let entry = Name::in_folder(vol, key, v);
                if is_hidden(id) {
                    self.deleted.insert(item);
                } else if has_own_number(v) {
                    self.about_name(item, entry);
                } else {
                    self.entries.add(item, entry.says(), false);
                }
                // Without the right number, nobody finds the entry. For newer characters, this program could be wrong.
                let name = name_in(vol, key);
                let is_known = || Characters::Unicode9.allow(&name);
                !vol.has_numbers() || key.len() >= 12 && (number(&name, !vol.is_case_sensitive()) == le32(key, 8) || !is_known())
            }
            ATTRIBUTE if key.len() >= 10 && v.len() >= 4 => self.take_attribute(id, &text(&key[10..]), v),
            STREAM if v.len() >= 4 => {
                self.about(id, |c| c.counted = Some(le32(v, 0)));
                true
            }
            EXTENT if key.len() >= 16 => {
                self.take_part(vol, id, le64(key, 8), v);
                true
            }
            // Nobody needs the others for reading.
            kind => ![NAME, ATTRIBUTE, STREAM, EXTENT].contains(&kind),
        };
        if !is_right {
            self.broken += 1;
            self.odd.insert(id);
        }
    }

    /// `own` is the name that the item itself has, with the number of its folder.
    fn take_inode(&mut self, i: &Inode, own: Option<(u64, String)>) {
        let which = if i.is_ordinary_file() { 0 } else if i.is_folder() { 1 } else if i.is_link() { 2 } else { 3 };
        // The top folder and the one for deleted files do not count.
        self.count[which] += u64::from(i.id & !SYSTEM_NUMBERS > PRIVATE);
        self.inodes.insert(i.id);
        if i.is_folder() {
            self.folders.insert(i.id);
            self.children.add(i.id, i.count().into());
        }
        let about = Name::of(i, own);
        if is_hidden(i.parent) {
            self.deleted.insert(i.id);
        } else if about.missing == 1 && !about.has_several {
            self.entries.add(i.id, about.says(), true);
        } else {
            self.about_name(i.id, about);
        }
        if i.has_contents {
            // Some files are only placeholders for something in iCloud.
            let needed = if i.is_ordinary_file() && !i.is_dataless() { i.size } else { 0 };
            self.about(i.stream, |c| {
                c.users += 1;
                c.holes_noted = Some(c.holes_noted.map_or(i.holes, |n| n.min(i.holes)));
                c.allocated = Some(c.allocated.map_or(i.allocated, |n| n.max(i.allocated)));
                if needed >= c.needed {
                    (c.needed, c.owner) = (needed, i.id);
                }
            });
        }
        if i.is_compressed() {
            self.packed.insert(i.id);
        }
        if i.is_dataless() && i.allocated > 0 {
            self.placeholders.insert(i.id);
        }
    }

    fn take_entry(&mut self, folder: u64, item: u64, is_folder: bool) {
        // The top folder has an entry as well.
        if folder != 1 && !is_hidden(folder) {
            *(if is_folder { &mut self.seen.1 } else { &mut self.seen.0 }) += 1;
        }
        self.named.insert(item);
        self.parents.insert(folder);
        self.children.add(folder, -1);
        if is_folder {
            self.folders_in.push((item, folder));
        }
    }

    /// Adds something to what is known about the names of an item, and forgets it as soon as everything is right.
    fn about_name(&mut self, item: u64, new: Name) {
        let n = self.names.entry(item).or_default();
        n.missing += new.missing;
        n.kinds += new.kinds;
        n.difference ^= new.difference;
        n.has_several |= new.has_several;
        if n.missing == 0 && n.kinds == 0 && (n.difference == 0 || n.has_several) {
            self.names.remove(&item);
        }
    }

    fn take_attribute(&mut self, id: u64, name: &str, v: &[u8]) -> bool {
        const LARGE: u16 = 1;
        if name == decmpfs::ATTRIBUTE {
            self.described.insert(id);
        }
        if le16(v, 0) & LARGE != 0 {
            let Some(place) = v.get(4..20) else { return false };
            self.about(le64(place, 0), |c| {
                (c.needed, c.owner, c.is_attribute) = (le64(place, 8), id, true);
                c.users += 1;
            });
        }
        true
    }

    fn take_part(&mut self, vol: &Volume, contents: u64, at: u64, v: &[u8]) {
        let part = vol.part(at, v);
        if let Ok(p) = &part
            && p.block != 0
        {
            self.again.extend(self.used.add(p.block..p.block + p.len / u64::from(vol.blocks.size())));
        }
        self.about(contents, |c| match part {
            Ok(p) => {
                c.holes = c.holes.saturating_add(if p.block == 0 { p.len } else { 0 });
                c.add(p.at, p.len);
            }
            Err(_) => c.is_impossible = true,
        });
    }

    /// Adds something to what is known about contents, and forgets them as soon as everything about them is right.
    fn about(&mut self, contents: u64, f: impl FnOnce(&mut Contents)) {
        let c = self.contents.entry(contents).or_default();
        f(c);
        if c.is_done() {
            if c.needed > 0 {
                self.done.insert(contents);
            }
            self.contents.remove(&contents);
        }
    }
}

struct Checker<'a> {
    view: &'a View,
    c: &'a Container,
    ask: Ask<'a>,
    progress: &'a Progress,
    report: Report,
    used: Used,
    /// Blocks that are claimed more than once.
    twice: Used,
    /// Everything that is found at the moment counts as this problem.
    instead: Option<Problem>,
    /// There is nothing in the container that this program does not know, so whatever nobody needs is not needed.
    is_everything_known: bool,
    /// All nodes of the volume as it is now, in the order of their numbers.
    nodes: Vec<Version>,
    /// The leaves of its list of files, in the order in which they are on the disk.
    leaves: Vec<u64>,
    /// There are nodes that do not belong to this list. On a volume without anything unusual, that cannot be.
    has_other_nodes: bool,
}

fn by_two_numbers(a: &[u8], b: &[u8]) -> Ordering {
    let place = |k: &[u8]| (le64(k, 0), if k.len() < 16 { 0 } else { le64(k, 8) });
    place(a).cmp(&place(b))
}

/// Several records can belong to the same number. Then their order does not matter here.
fn by_owner(a: &[u8], b: &[u8]) -> Ordering {
    owner(a).cmp(&owner(b)).then(Ordering::Less)
}

/// A number that is practically never the same for different names or folders.
fn hash(folder: u64, name: &str) -> u64 {
    number_of(&[&folder.to_le_bytes(), name.as_bytes()].concat())
}

/// Some of the numbers, for the log.
fn first(all: &BTreeSet<u64>) -> Vec<u64> {
    all.iter().copied().take(5).collect()
}

/// Looks for something wrong with a node. `above` is the key that leads to it, and `next` the one that leads to the next node.
fn fault(list: &List, node: &Node, above: Option<&[u8]>, next: Option<&[u8]>) -> Option<&'static str> {
    let mut before: Option<&[u8]> = None;
    let mut places = Vec::with_capacity(2 * node.count);
    for i in 0..node.count {
        let Ok((key, value)) = node.place(i, list.tree.sizes) else { return Some("a record is damaged") };
        places.extend([(key.start, key.end), (value.start, value.end)].into_iter().filter(|p| p.0 < p.1));
        let key = &node.block[key];
        let is_right = match before {
            Some(b) => (list.compare)(b, key).is_lt(),
            None => above.is_none_or(|a| a == key || (list.compare)(a, key).is_le()),
        };
        if !is_right {
            return Some("it is not in order");
        }
        before = Some(key);
    }
    places.sort_unstable();
    if places.windows(2).any(|w| w[1].0 < w[0].1) {
        return Some("its records overlap");
    }
    let is_too_long = before.is_some_and(|b| next.is_some_and(|n| (list.compare)(b, n).is_ge()));
    is_too_long.then_some("it reaches into the next one")
}

impl Checker<'_> {
    fn everything(&mut self) -> Result<()> {
        let (number, c) = (self.view.number, self.c);
        let missing = le64(&c.head, 40).saturating_sub(count(c));
        self.add(Problem::Broken, u64::from(missing > 0), || format!("{missing} blocks behind the end of the disk are missing"));
        if c.is_behind {
            self.add(Problem::ChangesLost, 1, || format!("state {} of {}", c.xid(), c.newest));
        }
        self.container()?;
        // The others come first. It does not take long to find out what they need.
        self.instead = Some(Problem::Neighbour);
        for (n, _) in c.volumes().into_iter().filter(|v| v.0 != number) {
            let Some(head) = self.get("a volume", || c.volume(n))? else { continue };
            self.nodes_of(&head)?;
            let mut theirs = self.noted_by(&head)?;
            // With backups, blocks can be noted several times.
            theirs.older.add_all(&theirs.now);
            self.claim_all(&theirs.older);
        }
        self.instead = None;
        let Some(head) = self.get("the volume", || c.volume(number))? else { return Ok(()) };
        let mut versions = self.nodes_of(&head)?.into_iter().peekable();
        let mut older = Vec::new();
        while let Some(v) = versions.next() {
            // The last version of a node belongs to the volume as it is now, unless the node was removed.
            let is_last = versions.peek().is_none_or(|next| next.oid != v.oid);
            if v.exists() {
                if is_last { self.nodes.push(v) } else { older.push(v) }
            }
        }
        let noted = self.noted_by(&head)?;
        self.progress.begin((self.nodes.len() + older.len()) as u64 * u64::from(c.blocks.size()));
        let vol = self.volume()?;
        if let Some(vol) = &vol {
            self.files(vol, &noted)?;
        }
        self.older_versions(vol.as_ref(), older)?;
        self.ask.go_on()
    }

    /// The version of a node that belongs to the volume as it is now.
    fn version(&self, oid: u64) -> Option<&Version> {
        self.nodes.binary_search_by_key(&oid, |v| v.oid).ok().map(|i| &self.nodes[i])
    }

    fn add(&mut self, problem: Problem, count: u64, note: impl FnOnce() -> String) {
        match self.instead {
            // Small errors of the others do not matter for this one.
            Some(_) if problem.is_harmless() => {}
            other => self.report.add(other.unwrap_or(problem), count, note),
        }
    }

    /// Reads something. If that is not possible, it is noted, and there is nothing. Only if the disk is gone, this fails.
    fn get<T>(&mut self, what: &str, read: impl FnMut() -> Result<T>) -> Result<Option<T>> {
        self.ask.go_on()?;
        let ask = Ask { ..self.ask };
        match on_good_place(&|| ask.is_still_there(), read) {
            Ok(Some(t)) => return Ok(Some(t)),
            Ok(None) => self.add(Problem::Unreadable, 1, || what.into()),
            Err(Error::Io(e)) => return Err(e.into()),
            Err(e) => self.add(Problem::Broken, 1, || format!("{what}: {e}")),
        }
        self.is_everything_known = false;
        Ok(None)
    }

    /// Notes that some blocks are in use.
    fn claim(&mut self, what: &str, start: u64, count: u64) {
        match start.checked_add(count).filter(|&end| end <= self::count(self.c)) {
            Some(end) => self.used.add(start..end).into_iter().for_each(|b| _ = self.twice.add(b)),
            None => self.add(Problem::Broken, 1, || format!("{what}: block {start} does not exist")),
        }
    }

    fn claim_all(&mut self, blocks: &Used) {
        self.used.add_all(blocks).into_iter().for_each(|b| _ = self.twice.add(b));
    }

    // ---- trees ----

    /// Goes through a whole tree: first everything above the leaves, and then the leaves in the order in which they are on the
    /// disk. If it has a moving arm, that makes a large difference. Returns whether everything in it is good.
    fn walk(&mut self, list: &List, take: &mut dyn FnMut(&[u8], &[u8])) -> Result<bool> {
        let (tree, what) = (list.tree, list.what);
        let mut take_all = |node: &Node| {
            let places = (0..node.count).filter_map(|i| node.place(i, tree.sizes).ok());
            places.for_each(|(key, value)| take(&node.block[key], &node.block[value]));
        };
        if tree.map.is_none() {
            self.claim(what, tree.root.block.oid(), 1);
        }
        self.progress.add(tree.root.block.len() as u64);
        let root = tree.map.as_ref().map(|m| m.1);
        let fault_of_root = fault(list, &tree.root, None, None);
        if let Some(fault) = fault_of_root.or_else(|| self.is_older(tree, root.unwrap_or(0), &tree.root)) {
            self.add(Problem::Broken, 1, || format!("{what}: the root: {fault}"));
            return Ok(false);
        }
        let (mut seen, mut is_whole) = (Numbers::of(root), true);
        if tree.root.level == 0 {
            take_all(&tree.root);
            return Ok(self.compare_counts(list, tree.root.count as u64, 1, &seen));
        }
        let mut places: Vec<Below> = Vec::new();
        self.below(list, &tree.root, &mut seen, &mut places);
        for level in (1..tree.root.level).rev() {
            let mut below = Vec::new();
            for nth in 0..places.len() {
                let Some((number, above)) = &places[nth] else {
                    below.push(None);
                    continue;
                };
                let node = self.get(what, || tree.node(*number, level))?;
                self.progress.add(tree.root.block.len() as u64);
                let next = places.get(nth + 1).and_then(|n| n.as_ref()).map(|n| &*n.1);
                let fault = node.as_ref().and_then(|n| fault(list, n, Some(above), next).or_else(|| self.is_older(tree, *number, n)));
                fault.into_iter().for_each(|f| self.add(Problem::Broken, 1, || format!("{what}: node {number}: {f}")));
                match node.filter(|_| fault.is_none()) {
                    Some(node) => self.below(list, &node, &mut seen, &mut below),
                    None => below.push(None),
                }
            }
            places = below;
        }
        let place = |number: u64| if tree.map.is_some() { self.version(number).map(|v| v.place) } else { Some(number) };
        let known = places.iter().enumerate().filter_map(|(nth, p)| p.as_ref().map(|b| (place(b.0), nth, b.0)));
        let mut order: Vec<(Option<u64>, usize, u64)> = known.collect();
        order.sort_unstable();
        is_whole &= order.len() == places.len();

        let mut is_done = vec![false; order.len()];
        let (mut failures, mut records) = (0, 0);
        let mut read = |c: &mut Self, n: usize| {
            c.ask.go_on()?;
            let (_, nth, number) = order[n];
            let node = match tree.node(number, 0) {
                Err(Error::Io(e)) => {
                    failures += 1;
                    return if failures >= SUSPICIOUS && !(c.ask.answers)() { Err(Error::Io(e)) } else { Ok(Got::Nothing) };
                }
                r => r,
            };
            (failures, is_done[n]) = (0, true);
            c.progress.add(tree.root.block.len() as u64);
            let above = places[nth].as_ref().map(|p| &*p.1);
            let next = places.get(nth + 1).and_then(|n| n.as_ref()).map(|n| &*n.1);
            let fault = match &node {
                Err(e) => Some(e.to_string()),
                Ok(node) => fault(list, node, above, next).or_else(|| c.is_older(tree, number, node)).map(String::from),
            };
            match (node, fault) {
                (Ok(node), None) => {
                    records += node.count as u64;
                    take_all(&node);
                }
                (_, fault) => {
                    c.add(Problem::Broken, 1, || format!("{what}: node {number}: {}", fault.unwrap_or_default()));
                    is_whole = false;
                }
            }
            Ok(Got::All)
        };
        let bad = read_patiently(order.len(), |n| read(self, n))?;
        // Some disks only have trouble for a moment.
        self.c.blocks.begin_second_round();
        for n in bad {
            read(self, n)?;
        }
        let lost = is_done.iter().filter(|d| !**d).count();
        if lost > 0 {
            self.ask.is_still_there()?;
            self.add(Problem::Unreadable, lost as u64, || format!("{what}: {lost} of {} leaves", order.len()));
        }
        is_whole &= lost == 0;
        if tree.map.is_some() {
            self.leaves = order.iter().map(|o| o.2).collect();
        }
        if is_whole {
            // The root is only among them if it has a number.
            let nodes = seen.len() + u64::from(root.is_none());
            is_whole = self.compare_counts(list, records, nodes, &seen);
        }
        self.is_everything_known &= is_whole;
        Ok(is_whole)
    }

    /// Whether a node is another version than the map of the volume says. Other trees do not need one.
    fn is_older(&self, tree: &Tree, number: u64, node: &Node) -> Option<&'static str> {
        let version = tree.map.as_ref().and_then(|_| self.version(number)).filter(|v| v.flags & NO_HEADER == 0);
        version.filter(|v| v.xid != node.block.xid()).map(|_| "it is another version")
    }

    /// Compares what the root of a tree counts with what was found, and the nodes that were found with those that the map of the
    /// volume knows. A part of the tree could be missing without any other sign. Returns whether everything is there.
    fn compare_counts(&mut self, list: &List, records: u64, nodes: u64, seen: &Numbers) -> bool {
        let (root, what) = (&list.tree.root.block, list.what);
        let info = root.len() - FOOTER;
        let counted = (le64(root, info + 24), le64(root, info + 32));
        let is_right = counted == (records, nodes);
        self.add(Problem::Broken, u64::from(!is_right), || format!("{what}: {:?} records and nodes, {counted:?} counted", (records, nodes)));
        let is_reached = list.tree.map.is_none() || self.nodes.iter().all(|v| seen.contains(v.oid));
        self.has_other_nodes |= !is_reached;
        is_right
    }

    /// Notes all nodes below another one.
    fn below(&mut self, list: &List, node: &Node, seen: &mut Numbers, places: &mut Vec<Below>) {
        for i in 0..node.count {
            let key = node.place(i, list.tree.sizes).map_or(Vec::new(), |(key, _)| node.block[key].to_vec());
            match list.tree.number_below(node, i).ok().filter(|n| !seen.contains(*n)) {
                Some(number) => {
                    seen.insert(number);
                    if list.tree.map.is_none() {
                        self.claim(list.what, number, 1);
                    }
                    places.push(Some((number, key)));
                }
                None => {
                    self.add(Problem::Broken, 1, || format!("{}: an entry leads nowhere", list.what));
                    places.push(None);
                }
            }
        }
    }

    // ---- who needs which blocks ----

    /// Everything that belongs to the container itself.
    fn container(&mut self) -> Result<()> {
        let (c, head) = (self.c, &self.c.head);
        self.claim("start", 0, 1);
        if let Some(false) = self.get("start", || c.blocks.raw(0).map(|b| b.is_intact()))? {
            self.add(Problem::Broken, 1, || "start: wrong checksum".into());
        }
        self.claim("checkpoints", le64(head, 112), le32(head, 104).into());
        if le32(head, DATA_COUNT) & IN_PIECES == 0 {
            self.claim("checkpoints", le64(head, 120), le32(head, DATA_COUNT).into());
        }
        let keys = le64(head, 1296);
        if keys != 0 {
            // If they are damaged, this volume could not even be open. Those of the others are of no concern here.
            self.claim("keys", keys, le64(head, 1304));
            c.keybag().map_or(Vec::new(), |k| k.places()).into_iter().for_each(|(start, count)| self.claim("keys", start, count));
        }
        self.view.marks.others.iter().for_each(|&(start, end)| self.claim("space manager", start, end - start));
        let versions = self.map("map of the container", le64(head, 160))?;
        versions.iter().filter(|v| v.exists()).for_each(|v| self.claim("a volume", v.place, 1));
        Ok(())
    }

    /// Reads a map of objects and returns all versions of them, in their order.
    fn map(&mut self, what: &'static str, no: u64) -> Result<Vec<Version>> {
        let blocks = &self.c.blocks;
        let (mut versions, mut broken) = (Vec::new(), 0);
        self.claim(what, no, 1);
        let Some(map) = self.get(what, || blocks.at(no, kind::OBJECT_MAP))? else { return Ok(versions) };
        // The second tree only has the numbers of the backups.
        for (at, is_first) in [(48, true), (56, false)] {
            if le64(&map, at) == 0 && !is_first {
                continue;
            }
            let Some(tree) = self.get(what, || Tree::at(blocks, le64(&map, at)))? else { continue };
            self.walk(&List { what, tree: &tree, compare: &by_two_numbers }, &mut |key, v| {
                if is_first && key.len() >= 16 && v.len() >= 16 {
                    versions.push(Version { oid: le64(key, 0), xid: le64(key, 8), flags: le32(v, 0), place: le64(v, 8) });
                } else if is_first {
                    broken += 1;
                }
            })?;
        }
        self.add(Problem::Broken, broken, || format!("{what}: an entry is cut off"));
        versions.sort_unstable_by_key(|v| (v.oid, v.xid));
        Ok(versions)
    }

    /// Finds all nodes of a volume, also those that only older backups need.
    fn nodes_of(&mut self, head: &Header) -> Result<Vec<Version>> {
        self.is_everything_known &= !has_unknown_fields(&head.0, &USUAL_IN_VOLUME);
        let versions = self.map("map of a volume", le64(&head.0, MAP))?;
        versions.iter().filter(|v| v.exists()).for_each(|v| self.claim("a node", v.place, 1));
        let (next, largest) = (le64(&self.c.head, NEXT_OBJECT), versions.last().map_or(0, |v| v.oid));
        self.add(Problem::Broken, u64::from(next <= largest), || format!("the next object is {next}, but {largest} is in use"));
        Ok(versions)
    }

    /// Finds all blocks with contents that a volume has noted.
    fn noted_by(&mut self, head: &Header) -> Result<Noted> {
        let (h, blocks, usual) = (&head.0, &self.c.blocks, self.instead);
        let nothing = Used::new(count(self.c));
        let mut noted = Noted { now: nothing.clone(), shared: Vec::new(), older: nothing, has_backups: false };
        if le32(h, USED_KIND) & PHYSICAL == 0 || le32(h, SNAPSHOTS_KIND) & PHYSICAL == 0 {
            self.is_everything_known = false;
            return Ok(noted);
        }
        noted.shared = self.used_blocks(le64(h, USED), &mut noted.now)?;
        let mut backups = Vec::new();
        if let Some(tree) = self.get("list of backups", || Tree::at(blocks, le64(h, SNAPSHOTS)))? {
            self.walk(&List { what: "list of backups", tree: &tree, compare: &by_owner }, &mut |key, v| {
                if owner(key).1 == SNAPSHOT && v.len() >= 16 {
                    backups.push((le64(v, 0), le64(v, 8)));
                }
            })?;
        }
        noted.has_backups = !backups.is_empty();
        self.instead = usual.or(Some(Problem::Backups));
        // On a damaged drive, thousands of them could say that they have the same one.
        let mut seen = Numbers::default();
        for (used, superblock) in backups {
            self.claim("a backup", superblock, 1);
            self.get("a backup", || Header::new(blocks.at(superblock, kind::VOLUME)?))?;
            if used != 0 && !seen.contains(used) {
                seen.insert(used);
                self.used_blocks(used, &mut noted.older)?;
            }
        }
        self.instead = usual;
        Ok(noted)
    }

    /// Adds everything from a list of blocks with contents. Returns those that have another number of users than one, see
    /// [`Noted`].
    fn used_blocks(&mut self, root: u64, all: &mut Used) -> Result<Vec<(u64, u64, u32)>> {
        const WHAT: &str = "list of used blocks";
        let (blocks, limit) = (&self.c.blocks, count(self.c));
        let (mut shared, mut broken) = (Vec::new(), 0);
        let Some(tree) = self.get(WHAT, || Tree::at(blocks, root))? else { return Ok(shared) };
        self.walk(&List { what: WHAT, tree: &tree, compare: &by_two_numbers }, &mut |key, v| {
            let start = owner(key).0;
            let count = if v.len() < 20 { 0 } else { le64(v, 0) & 0x0FFF_FFFF_FFFF_FFFF };
            if count > 0 && start.checked_add(count).is_some_and(|end| end <= limit) {
                all.add(start..start + count);
                shared.extend(Some((start, count, le32(v, 16))).filter(|s| s.2 != 1));
            } else {
                broken += 1;
            }
        })?;
        self.add(Problem::Broken, broken, || format!("{WHAT}: impossible blocks"));
        shared.sort_unstable();
        Ok(shared)
    }

    // ---- the volume itself ----

    /// Opens the volume, or what is left of it.
    fn volume(&mut self) -> Result<Option<Volume>> {
        let (view, c) = (self.view, self.c);
        let open = || Volume::open(c, view.number, view.key.as_ref());
        if let Some(vol) = self.get("start of the list of files", open)? {
            return Ok(Some(vol));
        }
        match Volume::open_rest(c, view.number, view.key.as_ref(), &self.ask) {
            Ok(vol) => Ok(Some(vol)),
            Err(Error::Io(e)) => Err(e.into()),
            // Nothing is left.
            Err(_) => Ok(None),
        }
    }

    fn files(&mut self, vol: &Volume, noted: &Noted) -> Result<()> {
        let blocks = count(self.c);
        let (mut files, mut is_whole, mut rescued) = (Files::new(blocks), false, None);
        if vol.rescue.is_none() {
            let has_numbers = vol.has_numbers();
            let compare = |a: &[u8], b: &[u8]| order(a, has_numbers).cmp(&order(b, has_numbers));
            let list = List { what: "list of files", tree: &vol.tree, compare: &compare };
            is_whole = self.walk(&list, &mut |key, v| files.take(vol, key, v))?;
            if is_whole && self.has_other_nodes && !noted.has_backups && vol.check_for_changes().is_ok() {
                self.add(Problem::Broken, 1, || "no way leads to some nodes of the volume".into());
                is_whole = false;
            }
        }
        if let Some(tree) = vol.extents().filter(|_| is_whole) {
            let list = List { what: "list of contents", tree, compare: &by_two_numbers };
            self.walk(&list, &mut |key, v| if key.len() >= 16 { files.take_part(vol, le64(key, 0), le64(key, 8), v) })?;
        }
        if !is_whole {
            self.report.is_incomplete();
            // Everything that is still in it counts, also if no way leads there any more.
            files = Files::new(blocks);
            let vol = match vol.rescue.is_none().then(|| vol.search(&self.ask)) {
                None => vol,
                Some(Ok(found)) => rescued.insert(vol.with_rescue(found)),
                Some(Err(Error::Io(e))) => return Err(e.into()),
                Some(Err(_)) => return self.space(noted, &files, vol),
            };
            for (folder, child) in vol.everything_left(self.ask.searching, |key, v| files.take(vol, key, v)) {
                files.take_entry(folder, child.id, child.folder);
            }
        }
        let vol = rescued.as_ref().unwrap_or(vol);
        self.compare(vol, &mut files, is_whole, noted);
        self.space(noted, &files, vol)
    }

    /// Everything that only shows after all items are known. If `is_whole`, none of them can be missing because of something that
    /// was already noted.
    fn compare(&mut self, vol: &Volume, files: &mut Files, is_whole: bool, noted: &Noted) {
        (self.report.files, self.report.folders) = files.seen;
        // On other volumes, something can be different for reasons that this program does not know.
        let is_usual = is_whole && !noted.has_backups && vol.check_for_changes().is_ok();
        let (mut lost_in, mut incomplete) = (BTreeSet::new(), BTreeSet::new());
        // The top folder is in one that does not exist.
        for (folder, n) in std::mem::take(&mut files.children).rest().into_iter().filter(|c| c.0 != 1 && !is_hidden(c.0)) {
            if is_usual {
                self.add(Problem::Numbers, 1, || format!("folder {folder} counts {n} items too many"));
            } else if !is_whole && n > 0 {
                self.add(Problem::Lost, n as u64, || format!("{n} items of folder {folder} are missing"));
                lost_in.insert(folder);
            }
        }
        [ROOT, PRIVATE, vol.root, PRIVATE | SYSTEM_NUMBERS].into_iter().for_each(|id| files.named.insert(id));
        if is_whole {
            files.odd.extend(files.inodes.without(&files.named));
            files.folders.insert(1);
            files.odd.extend(files.parents.without(&files.folders));
            files.odd.extend(circles(std::mem::take(&mut files.folders_in), 1));
        }
        if is_usual {
            self.compare_names(vol, files);
        }
        let is_known = |id: &u64| files.inodes.contains(*id) && files.named.contains(*id) && !files.deleted.contains(*id);
        for (id, n) in std::mem::take(&mut files.names).into_iter().filter(|(id, _)| is_usual && is_known(id)) {
            if n.missing > 0 {
                self.add(Problem::Numbers, 1, || format!("item {id} counts {} names too many", n.missing));
            } else {
                // It has another name than its entry says, or is something else. Or there are more names than counted, and then
                // deleting some of them would take the contents from the others.
                files.odd.insert(id);
            }
        }
        if is_usual {
            files.odd.append(&mut files.placeholders);
        }
        let without = Numbers::of(files.named.without(&files.inodes));
        let known = [ROOT, PRIVATE, vol.root, PRIVATE | SYSTEM_NUMBERS];
        let nameless: Vec<u64> = without.without(&Numbers::of(known));
        incomplete.extend(files.packed.without(&files.described));
        let has_lost_blocks = is_usual && self.compare_uses(files, noted);
        for (id, c) in std::mem::take(&mut files.contents) {
            if c.users == 0 && !is_usual {
                continue;
            } else if c.users == 0 {
                // A file usually has the same number as its contents. If it exists, it has lost them.
                if files.done.contains(id) {
                    self.add(Problem::Numbers, 1, || format!("contents {id} have more parts than counted"));
                } else if files.inodes.contains(id) {
                    incomplete.insert(id);
                } else {
                    self.add(Problem::Remains, 1, || format!("contents {id} do not belong to anything"));
                }
                continue;
            }
            let has_new_holes = !c.is_attribute && c.holes_noted.is_some_and(|n| n < c.holes);
            let is_complete = c.is_complete() || !c.is_impossible && vol.has_all_parts(id, c.needed);
            // It looks empty, but it still has its parts.
            let is_emptied = is_usual && !c.is_attribute && c.needed == 0 && c.allocated.is_some_and(|n| n < c.end);
            if c.users > 0 && (!is_complete || has_new_holes && has_lost_blocks || is_emptied) {
                incomplete.insert(c.owner);
            } else if is_usual && c.users > 0 && c.counted.is_none_or(|n| n < c.users) && !c.is_attribute {
                files.odd.insert(c.owner);
            } else if is_usual && c.counted.is_some_and(|n| n > c.users) {
                self.add(Problem::Numbers, 1, || format!("contents {id} count {:?} users instead of {}", c.counted, c.users));
            } else if is_usual && !c.is_attribute && c.holes_noted.is_some_and(|n| n != c.holes) {
                self.add(Problem::Numbers, 1, || format!("contents {id} have {} bytes of holes, {:?} counted", c.holes, c.holes_noted));
            } else if is_usual && !c.is_attribute && c.allocated.is_some_and(|n| n != c.end) {
                self.add(Problem::Numbers, 1, || format!("contents {id} have {} bytes, {:?} counted", c.end, c.allocated));
            }
        }
        if is_usual {
            let (h, deleted) = (&vol.header().0, files.deleted.len());
            for (what, (n, at)) in ["files", "folders", "links", "others"].iter().zip(files.count.iter().zip((COUNTERS..).step_by(8))) {
                if !(n.saturating_sub(deleted)..=*n).contains(&le64(h, at)) {
                    self.add(Problem::Numbers, 1, || format!("{n} {what}, {} counted", le64(h, at)));
                }
            }
            let (next, largest) = (le64(h, NEXT_ITEM), files.largest);
            // A new item would get the number of another one.
            self.add(Problem::Broken, u64::from(next <= largest), || format!("the next number is {next}, but {largest} is in use"));
        }

        self.add(Problem::Broken, files.broken.max(files.odd.len() as u64), || format!("contradictions about {:?}", first(&files.odd)));
        let count = incomplete.len() + nameless.len();
        let note = || format!("{count} items, for example {:?}, {} of them only have a name", first(&incomplete), nameless.len());
        self.add(Problem::Incomplete, count as u64, note);
        for (problem, items) in [(Problem::Lost, lost_in), (Problem::Broken, std::mem::take(&mut files.odd)), (Problem::Incomplete, incomplete)] {
            self.name(vol, problem, items);
        }
        if !nameless.is_empty() {
            // Only their entries know where they were.
            let (wanted, mut found) = (Numbers::of(nameless), Vec::new());
            self.each_record(vol, |key, v| {
                let (folder, kind) = owner(key);
                let is_name = kind == NAME && v.len() >= 18 && !is_no_name(folder, kind);
                if is_name && found.len() < MOST_NAMES && wanted.contains(le64(v, 0)) {
                    found.push((owner(key).0, name_in(vol, key)));
                }
            });
            for (folder, name) in found {
                let path = path(vol, folder).map(|p| format!("{}\\{}", p.trim_end_matches('\\'), String::from_utf16_lossy(&shown(&name))));
                self.report.name(Problem::Incomplete, path);
            }
        }
    }

    /// Leaves only what is wrong with the names of items. If something is, nobody knows yet what, and finding that out needs memory
    /// for all of them.
    fn compare_names(&mut self, vol: &Volume, files: &mut Files) {
        // If the other names of an item were removed, its last entry still has a number of its own.
        files.names.retain(|&id, n| {
            let is_last = n.missing == -1 && !n.has_several;
            if is_last {
                files.entries.add(id, n.says(), false);
            }
            !is_last
        });
        if files.entries.is_same() {
            return;
        }
        files.names.clear();
        self.each_record(vol, |key, v| {
            let (id, kind) = owner(key);
            if kind == INODE
                && let Ok(i) = Inode::parse(id, v)
                && !is_hidden(i.parent)
            {
                files.about_name(id, Name::of(&i, own_name(v)));
            } else if kind == NAME && v.len() >= 18 && !is_hidden(id) && !is_no_name(id, kind) {
                files.about_name(le64(v, 0), Name::in_folder(vol, key, v));
            }
        });
    }

    /// Compares how often blocks are used with how often the volume has noted it. Returns whether some are used less often.
    fn compare_uses(&mut self, files: &Files, noted: &Noted) -> bool {
        let (mut unknown, mut unused) = (0, 0);
        for part in 0..files.used.chunks() {
            let (missing, others) = files.used.compare(part, &noted.now.bits(part));
            unknown += missing.iter().map(|r| r.end - r.start).sum::<u64>();
            unused += others;
        }
        // Nobody has to use what is noted without a user.
        let without: Vec<_> = noted.shared.iter().filter(|n| n.2 == 0).collect();
        unused -= without.iter().filter(|n| !files.used.touches(n.0..n.0 + n.1)).map(|n| n.1).sum::<u64>().min(unused);
        unknown += without.iter().filter(|n| files.used.touches(n.0..n.0 + n.1)).map(|n| n.1).sum::<u64>();
        self.add(Problem::Numbers, u64::from(unused > 0), || format!("{unused} noted blocks have no users"));
        // What is left are blocks that are used more than once.
        let noted: Vec<(u64, u64, u32)> = noted.shared.iter().filter(|n| n.2 > 1).map(|n| (n.0, n.1, n.2 - 1)).collect();
        let mut found = vec![0u64; noted.len()];
        for Range { start, end } in files.again.iter().cloned() {
            let mut at = start;
            let mut i = noted.partition_point(|n| n.0 + n.1 <= at);
            while at < end {
                let Some(&(first, len, _)) = noted.get(i).filter(|n| n.0 < end) else {
                    unknown += end - at;
                    break;
                };
                unknown += first.saturating_sub(at);
                let until = end.min(first + len);
                found[i] += until - at.max(first);
                (at, i) = (until, i + 1);
            }
        }
        self.add(Problem::Broken, u64::from(unknown > 0), || format!("{unknown} blocks with contents are not noted"));
        let mut has_lost_some = unused > 0;
        for (&(start, count, users), found) in noted.iter().zip(found) {
            let counted = count.saturating_mul(users.into());
            has_lost_some |= found < counted;
            // If there are more users than counted, deleting one of them would take the contents from the others.
            let problem = if found > counted { Problem::Broken } else { Problem::Numbers };
            self.add(problem, u64::from(found != counted), || format!("{count} blocks at {start} are shared {found} times, {counted} counted"));
        }
        has_lost_some
    }

    // ---- space ----

    /// Compares all blocks that belong to something with those that count as used.
    fn space(&mut self, noted: &Noted, files: &Files, vol: &Volume) -> Result<()> {
        self.claim_all(&files.used);
        // Backups share most of their contents with the volume as it is now.
        self.used.add_all(&noted.older);
        let (marks, bytes) = (&self.view.marks, u64::from(self.c.blocks.size()));
        let (mut unprotected, mut wasted, mut count) = (Used::new(self::count(self.c)), 0, 0);
        for part in (0..self.used.chunks()).filter(|p| !marks.unknown.contains(p)) {
            let (missing, unknown) = self.used.compare(part, &marks.used.bits(part));
            count += missing.iter().map(|r| r.end - r.start).sum::<u64>();
            missing.into_iter().for_each(|b| _ = unprotected.add(b));
            wasted += unknown;
        }
        self.add(Problem::Unprotected, count * bytes, || format!("blocks {:?} count as free", unprotected.first(3)));
        if self.is_everything_known && marks.unknown.is_empty() {
            self.add(Problem::Wasted, wasted * bytes, || format!("nobody needs {wasted} blocks"));
        }
        let owners = self.owners_of(vol, &unprotected);
        self.name(vol, Problem::Unprotected, owners);
        let twice = std::mem::replace(&mut self.twice, Used::new(0));
        if !twice.is_empty() {
            let owners = self.owners_of(vol, &twice);
            self.add(Problem::Overlapping, owners.len().max(1) as u64, || format!("blocks {:?} are used twice", twice.first(3)));
            self.name(vol, Problem::Overlapping, owners);
        }
        Ok(())
    }

    /// Finds the files to which some blocks belong.
    fn owners_of(&mut self, vol: &Volume, wanted: &Used) -> BTreeSet<u64> {
        let (mut found, mut contents) = (BTreeSet::new(), Numbers::default());
        if wanted.is_empty() || vol.extents().is_some() {
            return found;
        }
        self.each_record(vol, |key, v| {
            if let (id, EXTENT) = owner(key)
                && let Ok(p) = vol.part(0, v)
                && p.block != 0
                && wanted.touches(p.block..p.block + p.len / u64::from(vol.blocks.size()))
            {
                contents.insert(id);
            }
        });
        self.each_record(vol, |key, v| {
            if let (id, INODE) = owner(key)
                && Inode::parse(id, v).is_ok_and(|i| i.has_contents && contents.contains(i.stream))
            {
                found.insert(id);
            }
        });
        found
    }

    // ---- backups ----

    /// Reads all nodes that only older backups need.
    fn older_versions(&mut self, vol: Option<&Volume>, mut older: Vec<Version>) -> Result<()> {
        let blocks = &self.c.blocks;
        let vault = vol.and_then(|v| v.vault.as_ref());
        older.sort_unstable_by_key(|v| v.place);
        let mut is_done = vec![false; older.len()];
        let (mut broken, mut failures) = (0, 0);
        let mut read = |c: &mut Self, n: usize| {
            c.ask.go_on()?;
            let v = &older[n];
            let block = match vault.filter(|_| v.flags & ENCRYPTED != 0) {
                Some(vault) => blocks.decrypted(v.place, vault),
                None => blocks.raw(v.place),
            };
            let block = match block {
                Err(Error::Io(e)) => {
                    failures += 1;
                    return if failures >= SUSPICIOUS && !(c.ask.answers)() { Err(Error::Io(e)) } else { Ok(Got::Nothing) };
                }
                r => r.ok(),
            };
            (failures, is_done[n]) = (0, true);
            c.progress.add(blocks.size().into());
            // Without a key, nobody can tell. The same goes for nodes without a checksum.
            let is_closed = v.flags & ENCRYPTED != 0 && vault.is_none() || v.flags & NO_HEADER != 0;
            broken += u64::from(!is_closed && !block.is_some_and(|b| b.is_intact() && b.oid() == v.oid && b.xid() == v.xid));
            Ok(Got::All)
        };
        let bad = read_patiently(older.len(), |n| read(self, n))?;
        blocks.begin_second_round();
        for n in bad {
            read(self, n)?;
        }
        let lost = is_done.iter().filter(|d| !**d).count() as u64;
        if lost > 0 {
            self.ask.is_still_there()?;
        }
        self.add(Problem::Backups, broken + lost, || format!("{broken} nodes are damaged, and {lost} cannot be read"));
        Ok(())
    }

    // ---- names ----

    fn name(&mut self, vol: &Volume, problem: Problem, items: BTreeSet<u64>) {
        let items = items.into_iter().take_while(|_| !self.progress.is_stopped());
        let paths: Vec<String> = items.take(MOST_NAMES).filter_map(|id| path(vol, id)).collect();
        self.report.name(problem, paths);
    }

    /// Goes through the list of files once more, or through what is left of it, unless somebody has stopped the check.
    fn each_record(&self, vol: &Volume, mut f: impl FnMut(&[u8], &[u8])) {
        if vol.rescue.is_some() {
            vol.everything_left(self.ask.searching, f);
            return;
        }
        let mut take_all = |node: &Node| {
            let places = (0..node.count).filter_map(|i| node.place(i, vol.tree.sizes).ok());
            places.for_each(|(key, value)| f(&node.block[key], &node.block[value]));
        };
        if vol.tree.root.level == 0 {
            return take_all(&vol.tree.root);
        }
        for &number in self.leaves.iter().take_while(|_| !self.progress.is_stopped()) {
            let _ = vol.tree.node(number, 0).map(|node| take_all(&node));
        }
    }
}

/// Where an item is, as Windows shows it. Nothing if nobody knows it any more.
fn path(vol: &Volume, id: u64) -> Option<String> {
    let (mut parts, mut at) = (Vec::new(), id);
    for _ in 0..DEEPEST {
        if at == vol.root {
            let path: String = parts.iter().rev().map(|p| format!("\\{p}")).collect();
            return Some(if path.is_empty() { "\\".into() } else { path });
        }
        let mut found = None;
        let _ = vol.each(at, INODE, |_, v| {
            found = own_name(v);
            Ok(())
        });
        match found {
            Some((parent, name)) => {
                parts.push(String::from_utf16_lossy(&shown(&name)));
                at = parent;
            }
            // This is where everything without a place appears.
            None if vol.rescue.is_some() => {
                parts.extend([folder_name(at), LOST_NAME.into()]);
                at = vol.root;
            }
            None => return None,
        }
    }
    None
}
