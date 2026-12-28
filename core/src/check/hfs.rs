//! Checks an HFS+ volume.
//!
//! It has three lists, and each of them is a tree: all files and folders, the pieces of files that are in many of them, and the
//! attributes. Every file and folder is in the first list twice, and every folder knows how much is in it. Another file has
//! a bit for every block that says whether it is in use. Comparing all of that finds almost everything that can be wrong.
//!
//! If the list of files turns out to be damaged, [`rescue`](crate::rescue) finds everything that is left of it. Only then it is
//! clear what is really missing.

use super::used::{Bits, CHUNK, Used};
use super::{Balance, Problem, Progress, Report, Sum, circles};
use crate::btree::{AttrKey, BTree, CatalogKey, ExtentKey, Key, Node};
use crate::bytes::*;
use crate::decmpfs;
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::format::*;
use crate::names::to_windows;
use crate::rescue::{Ask, Got, LOST, LOST_NAME, Numbers, SUSPICIOUS, Trouble, Troubles, folder_name, has_lost_its_end, read_patiently};
use crate::volume::{JournalState, ReadOnly, Volume, disk_answers, on_good_place};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

/// Contents of a file: its number, and whether it is the resource fork.
type Fork = (u32, bool);
/// Compares two keys. Nothing if one of them is impossible.
type Compare<'a> = &'a dyn Fn(&[u8], &[u8]) -> Option<Ordering>;
type Take<'a> = fn(&mut Checker<'a>, &Node);

/// The bad blocks of the disk count as a file.
const ID_BAD_BLOCKS: u32 = 5;
const ID_STARTUP: u32 = 7;
/// Deeper folders only exist if some of them are in each other.
const DEEPEST: usize = 1000;

/// The longest second record of an item, with a name of 255 characters.
const LONGEST_THREAD: usize = 10 + 2 * 255;
/// Nothing is missing then, but somebody has damaged the node.
const TOO_LONG: &str = "an entry is longer than it can be";

/// Name of the attribute with access rights, and of the one that a folder gets if several backups share it.
const RIGHTS: &str = "com.apple.system.Security";
const SHARED_FOLDER: &str = "com.apple.system.hfs.firstlink";

/// Kinds of files: pipes, devices, ordinary files, links, sockets and covered ones.
const KINDS_OF_FILES: [u16; 7] = [0o010000, 0o020000, 0o060000, MODE_FILE, MODE_SYMLINK, 0o140000, 0o160000];

// Kinds of attributes.
const INLINE: u32 = 0x10;
const IN_FORK: u32 = 0x20;
const MORE_EXTENTS: u32 = 0x30;

/// One of the lists.
struct List<'a> {
    what: &'static str,
    tree: BTree,
    compare: Compare<'a>,
    /// The longest key it can have.
    max_key: u16,
    /// It is the one with the files and folders.
    is_files: bool,
}

/// A node, as the one above it describes it. Nothing if the way to it is lost.
type Below = Option<(u32, Vec<u8>)>;

/// Something is wrong with a node. If it is only about its connections, what is in it is still right.
struct Fault {
    what: &'static str,
    is_usable: bool,
}

/// Pieces of some contents: where in them they begin, in blocks, and where they are.
#[derive(Default)]
struct Pieces {
    all: Vec<(u32, Extent)>,
    has_owner: bool,
}

/// How much of some contents can be found.
#[derive(PartialEq)]
enum Known {
    All,
    /// All of it, but something about its blocks is written down wrongly.
    Miscounted,
    Part,
}

/// What the list of files says, as far as it has to be compared with something else.
#[derive(Default)]
struct Items {
    files: u64,
    folders: u64,
    /// Files and folders that no Mac shows either.
    hidden: (u64, u64),
    /// All numbers, and the largest of them.
    ids: Numbers,
    largest: u32,
    /// Every item has two records that say the same.
    pairs: Sum,
    /// Items that contradict something else.
    odd: BTreeSet<u32>,
    /// How many items are missing in a folder.
    children: Balance<u32>,
    /// The same for folders in a folder, but only some folders count them, and not all are known to count links to folders.
    subfolders: Balance<u32>,
    counts_folders: Numbers,
    has_folder_links: Numbers,
    /// Items that are marked as if they had attributes, or access rights.
    has_attributes: Numbers,
    has_rights: Numbers,
    /// Folders with the ones they are in.
    folders_in: Vec<(u32, u32)>,
    parents: Numbers,
    /// How many links to shared contents are missing, by the number of the contents, and the contents that exist.
    links: Balance<u32>,
    targets: Numbers,
    /// The same for whole folders, but nobody counts those.
    folder_links: Numbers,
    folder_targets: Numbers,
    /// Files whose contents are packed.
    packed: Numbers,
    /// Files of which not everything can be found, those that look empty, and those with a wrong number of blocks or links.
    incomplete: BTreeSet<u32>,
    looks_empty: BTreeSet<u32>,
    miscounted: u64,
    /// Files of which only the name is left, with their folders.
    only_names: Vec<(u32, Vec<u16>)>,
}

struct Checker<'a> {
    v: Volume,
    progress: &'a Progress,
    answers: &'a dyn Fn() -> bool,
    report: Report,
    used: Used,
    /// Blocks that are claimed more than once.
    twice: Used,
    pieces: HashMap<Fork, Pieces>,
    items: Items,
    /// Items with attributes, those with access rights, and files with a description of how they are packed.
    owners: Numbers,
    with_rights: Numbers,
    described: Numbers,
    /// Shared folders. It is not certain whether a Mac marks them like others with attributes.
    shared: Numbers,
    /// Large attributes by the number of the file and the name: how many blocks they need, and their pieces.
    large: HashMap<(u32, Vec<u8>), (u64, Pieces)>,
    /// The good leaves of the list of files.
    leaves: Vec<u32>,
    /// There are blocks that nobody needs.
    has_waste: bool,
}

fn compare_items(a: &[u8], b: &[u8], case_sensitive: bool) -> Option<Ordering> {
    let (parent, name) = CatalogKey::parse(a).ok()?;
    CatalogKey::new(parent, &name, case_sensitive).compare(b).ok()
}

fn compare_pieces(a: &[u8], b: &[u8]) -> Option<Ordering> {
    ExtentKey::parse(a).ok()?.compare(b).ok()
}

fn compare_attributes(a: &[u8], b: &[u8]) -> Option<Ordering> {
    AttrKey::parse(a).ok()?.compare(b).ok()
}

/// A number that is practically never the same for different records.
fn hash(parts: [&[u8]; 3]) -> u64 {
    let bytes = parts.iter().flat_map(|p| p.iter());
    bytes.fold(0xCBF2_9CE4_8422_2325, |n, &b| (n ^ u64::from(b)).wrapping_mul(0x100_0000_01B3))
}

/// What the record of an item says about it: its number, and everything that its second record has to say as well.
fn half(parent: u32, name: &[u8], rec: &Record) -> (u32, u64) {
    (rec.id(), hash([&parent.to_be_bytes(), &[rec.is_folder().into()], name]))
}

/// The same for the second record, which has the number of the item in its key.
fn second_half(id: u32, t: &Thread, data: &[u8]) -> (u32, u64) {
    (id, hash([&t.parent.to_be_bytes(), &[t.folder.into()], &data[10..10 + 2 * t.name.len()]]))
}

/// A name as it is stored.
fn raw(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// The number behind the start of a name, for example in "iNode123".
fn number_behind(start: &str, name: &[u8]) -> Option<u32> {
    let digits = name.strip_prefix(&*raw(start))?;
    let digits: Option<String> = digits.chunks_exact(2).map(|c| char::from_u32(be16(c, 0).into())).collect();
    digits?.parse().ok()
}

/// Some of the numbers, for the log.
fn first(all: &BTreeSet<u32>) -> Vec<u32> {
    all.iter().copied().take(5).collect()
}

fn add_pieces(pieces: &mut Pieces, mut at: u32, extents: &ExtentRecord) {
    for e in extents.iter().take_while(|e| e.count != 0) {
        pieces.all.push((at, *e));
        at = at.saturating_add(e.count);
    }
}

/// Looks for something wrong with a node that is on this level, at this place between the others.
fn fault(list: &List, node: &Node, height: u16, places: &[Below], nth: usize) -> Option<Fault> {
    let bad = |what| Some(Fault { what, is_usable: false });
    if !node.is_on(height) {
        return bad("it is something else");
    }
    let mut before: Option<&[u8]> = None;
    for i in 0..node.len() {
        let key = node.key(i).ok().filter(|k| (list.compare)(k, k).is_some());
        let Some(key) = key else { return bad("a key is damaged") };
        if before.is_some_and(|b| (list.compare)(b, key) != Some(Ordering::Less)) {
            return bad("it is not in order");
        }
        before = Some(key);
    }
    if height == 1 && list.is_files && has_lost_its_end(node, true) {
        return bad("its end is lost");
    }
    // What is in front of the first key could not be found, and neither what is behind the next one.
    let (first, last) = (node.key(0).unwrap_or_default(), before.unwrap_or_default());
    let above = places[nth].as_ref().map(|b| &*b.1).filter(|k| !k.is_empty());
    let expected = above.map_or(Some(Ordering::Equal), |k| (list.compare)(k, first));
    if expected.is_none_or(Ordering::is_gt) {
        return bad("it begins too early");
    }
    let next = places.get(nth + 1);
    if let Some(Some((_, next))) = next
        && (list.compare)(last, next).is_none_or(Ordering::is_ge)
    {
        return bad("it reaches into the next one");
    }
    let is_connected = |place: Option<&Below>, to: u32| match place {
        None => to == 0,
        // Nobody knows what should be there.
        Some(None) => true,
        Some(Some((num, _))) => to == *num,
    };
    let previous = nth.checked_sub(1).map(|i| &places[i]);
    let is_right = is_connected(previous, node.prev()) && is_connected(next, node.next());
    let what = if expected != Some(Ordering::Equal) { "the key above it is wrong" } else { "its connections are wrong" };
    (!is_right || expected != Some(Ordering::Equal)).then_some(Fault { what, is_usable: true })
}

/// The number of the last file in a leaf, if it is empty, and a sector with nothing but zeros begins somewhere in front of the end
/// of what says so. Mostly, it really is empty. But if the disk has lost the sector, it only looks like that.
fn looks_empty(leaf: &Node) -> Option<u32> {
    const CONTENTS: Range<usize> = 88..88 + FORK_SIZE;
    let (_, data) = leaf.pairs().next_back()?;
    let start = leaf.place(leaf.len() - 1).end - data.len();
    let begin = (start / Node::PART + 1) * Node::PART;
    let sector = begin - start;
    let is_empty = sector < CONTENTS.end && data.get(sector.min(CONTENTS.start)..)?.iter().all(|&b| b == 0);
    // Behind the record, there often is something from earlier times. Then the disk has not lost anything here.
    let is_empty = is_empty && leaf.bytes().get(begin..begin + Node::PART).is_some_and(|b| b.iter().all(|&b| b == 0));
    Record::parse(data).ok().filter(|rec| is_empty && !rec.is_folder()).map(|rec| rec.id())
}

/// Checks the volume on a disk.
pub(crate) fn check(dev: Arc<dyn BlockDevice>, progress: &Progress) -> Result<Report> {
    let v = Volume::open_with(dev, false, progress.searching())?;
    let (dev, header_at) = (v.dev.clone(), v.base + VOLUME_HEADER_OFFSET);
    let answers = move || disk_answers(&*dev, header_at);
    let used = Used::new(v.vh.total_blocks().into());
    let twice = used.clone();
    let mut c = Checker {
        v,
        progress,
        answers: &answers,
        report: Report::default(),
        used,
        twice,
        pieces: HashMap::new(),
        items: Items::default(),
        owners: Numbers::default(),
        with_rights: Numbers::default(),
        described: Numbers::default(),
        shared: Numbers::default(),
        large: HashMap::new(),
        leaves: Vec::new(),
        has_waste: false,
    };
    c.everything()?;
    Ok(c.report)
}

impl<'a> Checker<'a> {
    fn everything(&mut self) -> Result<()> {
        let trees = [Some(&self.v.extents), self.v.attributes.as_ref(), Some(&self.v.catalog)];
        let bytes = |t: &BTree| u64::from(t.hdr.total_nodes - t.hdr.free_nodes) * t.node_size() as u64;
        self.progress.begin(trees.into_iter().flatten().map(bytes).sum::<u64>() + self.used.chunks() * CHUNK / 8);

        self.start();
        let list = List { what: "list of pieces", tree: self.v.extents.clone(), compare: &compare_pieces, max_key: 10, is_files: false };
        let has_pieces = self.list(&list, Checker::take_pieces)?;
        if !has_pieces {
            self.find_the_rest(Troubles { pieces: Trouble::Damage, ..Troubles::NONE })?;
        }
        let mut has_attributes = true;
        if let Some(tree) = self.v.attributes.clone() {
            let list = List { what: "list of attributes", tree, compare: &compare_attributes, max_key: 266, is_files: false };
            has_attributes = self.list(&list, Checker::take_attributes)?;
        }
        self.special_files();
        self.large_attributes();

        let case_sensitive = self.v.is_case_sensitive();
        let compare = |a: &[u8], b: &[u8]| compare_items(a, b, case_sensitive);
        let before = (self.used.clone(), self.twice.clone());
        let list = List { what: "list of files", tree: self.v.catalog.clone(), compare: &compare, max_key: 516, is_files: true };
        let has_files = self.list(&list, Checker::take_items)?;
        if !has_files {
            // Everything that is still in it counts, also if no way leads there any more.
            ((self.used, self.twice), self.items) = (before, Items::default());
            self.find_the_rest(Troubles { files: Trouble::Damage, ..Troubles::NONE })?;
            self.take_the_rest();
        }
        // Without all attributes, nobody knows whether a packed file has its description.
        if has_attributes {
            let without = self.items.packed.without(&self.described);
            self.items.incomplete.extend(without.into_iter().map(|id| id as u32));
        }
        self.space(has_pieces && has_attributes && has_files)?;
        self.compare_items(has_files, has_attributes);
        if !(has_pieces && has_attributes && has_files) {
            self.report.is_incomplete();
        }
        self.ask().go_on()
    }

    fn ask(&self) -> Ask<'a> {
        Ask { answers: self.answers, searching: self.progress.searching() }
    }

    /// Tries to read something. Nothing if it is on a bad place, and an error of the disk only if it is gone.
    fn try_twice<T>(&mut self, mut read: impl FnMut(&mut Volume) -> Result<T>) -> Result<Option<T>> {
        let ask = self.ask();
        ask.go_on()?;
        on_good_place(&|| ask.is_still_there(), || read(&mut self.v))
    }

    /// What is already known since the volume was opened.
    fn start(&mut self) {
        let (at, mut b) = (self.v.base + VOLUME_HEADER_OFFSET, [0; VOLUME_HEADER_SIZE]);
        let is_good = |r: Result<()>, b: &[u8]| r.is_ok() && VolumeHeader::parse(b, u64::MAX).is_ok();
        let r = self.v.dev.read_at(at, &mut b).map_err(Error::from);
        if !is_good(r, &b) {
            // There can be a new one in the journal.
            let r = self.v.cache.read(at, &mut b);
            if !is_good(r, &b) {
                self.report.add(Problem::StartLost, 1, || "the header cannot be used".into());
            }
        }
        if self.v.backups.is_empty() {
            self.report.add(Problem::NoCopy, 1, || "there is no good copy of the header".into());
        }
        if self.v.vh.has(ATTR_INCONSISTENT) {
            self.report.add(Problem::Marked, 1, || "the volume is marked as damaged".into());
        }
        if self.v.read_only == Some(ReadOnly::ChangesLost) {
            self.report.add(Problem::ChangesLost, 1, || "the journal cannot be read completely".into());
        } else if matches!(self.v.journal, JournalState::Unusable) {
            self.report.add(Problem::Journal, 1, || "the journal cannot be used".into());
        }
    }

    // ---- reading the lists ----

    /// Reads a node that others depend on.
    fn node(&mut self, list: &List, num: u32) -> Result<Option<Node>> {
        self.progress.add(list.tree.node_size() as u64);
        match self.try_twice(|v| list.tree.read_node(&mut v.cache, num)) {
            Ok(Some(n)) => return Ok(Some(n)),
            Ok(None) => self.report.add(Problem::Unreadable, 1, || format!("{}: node {num}", list.what)),
            Err(Error::Io(e)) => return Err(e.into()),
            Err(e) => self.report.add_error(&e, list.what),
        }
        Ok(None)
    }

    /// Notes what is wrong with a node. Returns whether it can still be used.
    fn is_usable(&mut self, list: &List, num: u32, fault: Option<Fault>) -> bool {
        let Some(f) = fault else { return true };
        self.report.add(Problem::Broken, 1, || format!("{}: node {num}: {}", list.what, f.what));
        f.is_usable
    }

    /// Goes through a whole list: first everything above the leaves, and then the leaves in the order in which they are on the
    /// disk. If it has a moving arm, that makes a large difference. `take` gets every good leaf. Returns whether all of
    /// them are good.
    fn list(&mut self, list: &List, take: Take<'a>) -> Result<bool> {
        let (tree, what) = (&list.tree, list.what);
        let h = &tree.hdr;
        // A tree without a root is empty, and the list of files never is.
        let is_empty = h.depth == 0 && h.leaf_records == 0 && !list.is_files;
        if !tree.has_header() || h.depth == 0 && !is_empty {
            let is_unreadable = tree.read_parts(&mut self.v.cache, 0).2.is_some();
            let problem = if is_unreadable { Problem::Unreadable } else { Problem::Broken };
            self.report.add(problem, 1, || format!("{what}: its start is lost"));
            return Ok(false);
        }
        if h.max_key != list.max_key || matches!(self.try_twice(|v| tree.has_usual_start(&mut v.cache)), Ok(Some(false))) {
            self.report.add(Problem::Broken, 1, || format!("{what}: its start is not as usual"));
        }
        let mut places: Vec<Below> = Vec::new();
        let (mut seen, mut is_whole) = (Numbers::of([0]), true);
        if h.depth > 0 {
            seen.insert(h.root.into());
            places.push(Some((h.root, Vec::new())));
        }
        for height in (2..=h.depth).rev() {
            let mut below: Vec<Below> = Vec::new();
            for nth in 0..places.len() {
                let Some((num, _)) = places[nth] else {
                    below.push(None);
                    continue;
                };
                let node = self.node(list, num)?;
                let node = node.filter(|n| self.is_usable(list, num, fault(list, n, height, &places, nth)));
                let Some(node) = node else {
                    below.push(None);
                    is_whole = false;
                    continue;
                };
                for i in 0..node.len() {
                    let child = tree.child(&node, i).ok().filter(|&n| n < h.total_nodes && !seen.contains(n.into()));
                    if let Some(child) = child {
                        seen.insert(child.into());
                        below.push(Some((child, node.key(i).unwrap_or_default().to_vec())));
                    } else {
                        self.report.add(Problem::Broken, 1, || format!("{what}: node {num}: an entry leads nowhere"));
                        below.push(None);
                        is_whole = false;
                    }
                }
            }
            places = below;
        }
        self.v.cache.remember_bad_pages(true);
        let leaves = self.leaves(list, &places, take);
        self.v.cache.remember_bad_pages(false);
        let records = leaves?;
        is_whole &= records.is_some();

        // The first leaf and the last one. If nobody knows them, something else was already wrong.
        let is_end = |place: Option<&Below>, num: u32| place.is_none_or(|p| p.as_ref().is_none_or(|b| b.0 == num));
        if !is_end(places.first(), h.first_leaf) || !is_end(places.last(), h.last_leaf) {
            self.report.add(Problem::Broken, 1, || format!("{what}: it begins or ends at another place"));
        }
        if let Some(n) = records.filter(|&n| is_whole && n != u64::from(h.leaf_records)) {
            self.report.add(Problem::Numbers, 1, || format!("{what}: {n} records, {} counted", h.leaf_records));
        }
        self.used_nodes(list, seen, is_whole)?;
        Ok(is_whole)
    }

    /// Reads all leaves. Returns the number of their records, or nothing if not all of them are good.
    fn leaves(&mut self, list: &List, places: &[Below], take: Take<'a>) -> Result<Option<u64>> {
        let tree = &list.tree;
        let known = places.iter().enumerate().filter_map(|(nth, p)| p.as_ref().map(|b| (tree.place(b.0), nth, b.0)));
        let mut order: Vec<(Option<u64>, usize, u32)> = known.collect();
        order.sort_unstable();
        let mut is_done = vec![false; order.len()];
        let (mut is_whole, mut records, mut failures) = (order.len() == places.len(), 0, 0);
        let mut read = |c: &mut Self, n: usize| {
            let (ask, (_, nth, num)) = (c.ask(), order[n]);
            ask.go_on()?;
            let node = match tree.read_node(&mut c.v.cache, num) {
                Err(Error::Io(e)) => {
                    failures += 1;
                    return if failures >= SUSPICIOUS && !(ask.answers)() { Err(Error::Io(e)) } else { Ok(Got::Nothing) };
                }
                r => r.ok(),
            };
            (failures, is_done[n]) = (0, true);
            c.progress.add(tree.node_size() as u64);
            let fault = match &node {
                None => Some(Fault { what: "its records are damaged", is_usable: false }),
                Some(node) => fault(list, node, 1, places, nth),
            };
            // This also has to be noted if there is no node.
            let is_usable = c.is_usable(list, num, fault);
            let node = node.filter(|_| is_usable);
            is_whole &= node.is_some();
            if let Some(node) = node {
                records += node.len() as u64;
                take(c, &node);
            }
            Ok(Got::All)
        };
        let bad = read_patiently(order.len(), |n| read(self, n))?;
        // Some disks only have trouble for a moment.
        self.v.cache.begin_second_round();
        for n in bad {
            read(self, n)?;
        }
        let lost = is_done.iter().filter(|d| !**d).count();
        if lost > 0 {
            self.ask().is_still_there()?;
            self.report.add(Problem::Unreadable, lost as u64, || format!("{}: {lost} of {} leaves", list.what, order.len()));
        }
        Ok((is_whole && lost == 0).then_some(records))
    }

    /// Compares the nodes that were found with those that count as used.
    fn used_nodes(&mut self, list: &List, mut seen: Numbers, is_whole: bool) -> Result<()> {
        let (tree, what) = (&list.tree, list.what);
        let (marked, maps) = match self.try_twice(|v| tree.marked_nodes(&mut v.cache)) {
            Ok(Some(found)) => found,
            Ok(None) => {
                self.report.add(Problem::Unreadable, 1, || format!("{what}: which nodes are in use"));
                return Ok(());
            }
            Err(Error::Io(e)) => return Err(e.into()),
            Err(e) => {
                self.report.add_error(&e, what);
                return Ok(());
            }
        };
        // All others are done.
        self.progress.add(maps.len() as u64 * tree.node_size() as u64);
        maps.into_iter().for_each(|n| seen.insert(n.into()));
        let total = tree.hdr.total_nodes.into();
        let (all, marked) = (marked.len(), Numbers::of(marked.below(total)));
        if all != marked.len() {
            self.report.add(Problem::Numbers, 1, || format!("{what}: {} marks are for nodes behind the end", all - marked.len()));
        }
        let free = seen.without(&marked).len() as u64;
        self.report.add(Problem::Unprotected, free * tree.node_size() as u64, || format!("{what}: {free} nodes count as free"));
        let unknown = marked.without(&seen).len();
        if unknown > 0 && is_whole {
            self.report.add(Problem::Numbers, 1, || format!("{what}: nobody needs {unknown} nodes"));
        }
        let (count, counted) = (marked.len(), u64::from(tree.hdr.total_nodes - tree.hdr.free_nodes));
        if count != counted {
            self.report.add(Problem::Numbers, 1, || format!("{what}: {count} nodes, {counted} counted"));
        }
        Ok(())
    }

    // ---- what is in the lists ----

    fn take_pieces(&mut self, leaf: &Node) {
        for (key, data) in leaf.pairs() {
            self.report.add(Problem::Broken, u64::from(data.len() > EXTENT_RECORD_SIZE), || format!("list of pieces: {TOO_LONG}"));
            let (Ok(k), Some(data)) = (ExtentKey::parse(key), data.get(..EXTENT_RECORD_SIZE)) else {
                self.report.add(Problem::Broken, 1, || "list of pieces: an entry is cut off".into());
                continue;
            };
            let pieces = self.pieces.entry((k.file, k.kind == ForkKind::Resource)).or_default();
            add_pieces(pieces, k.at, &parse_extents(data));
        }
    }

    fn take_attributes(&mut self, leaf: &Node) {
        let [packed, rights, shared] = [decmpfs::ATTRIBUTE, RIGHTS, SHARED_FOLDER].map(|n| n.encode_utf16().collect::<Vec<u16>>());
        for (key, data) in leaf.pairs() {
            let mut is_right = false;
            if let (Ok(k), Some(kind)) = (AttrKey::parse(key), data.get(..4).map(|b| be32(b, 0))) {
                self.owners.insert(k.file.into());
                if k.name == packed {
                    self.described.insert(k.file.into());
                } else if k.name == rights {
                    self.with_rights.insert(k.file.into());
                } else if k.name == shared {
                    self.shared.insert(k.file.into());
                }
                let id = (k.file, key[12..].to_vec());
                is_right = match kind {
                    INLINE => data.len() >= 16 && be32(data, 12) as usize <= data.len() - 16,
                    IN_FORK if data.len() >= 8 + FORK_SIZE => {
                        let fork = ForkData::parse(&data[8..]);
                        let (needed, pieces) = self.large.entry(id).or_default();
                        (*needed, pieces.has_owner) = (fork.size.div_ceil(self.v.bs.into()), true);
                        add_pieces(pieces, 0, &fork.extents);
                        true
                    }
                    MORE_EXTENTS if data.len() >= 8 + EXTENT_RECORD_SIZE => {
                        add_pieces(&mut self.large.entry(id).or_default().1, k.at, &parse_extents(&data[8..]));
                        true
                    }
                    // Nobody has to know what others are for.
                    _ => ![IN_FORK, MORE_EXTENTS].contains(&kind),
                };
            }
            if !is_right {
                self.report.add(Problem::Broken, 1, || "list of attributes: an entry is cut off".into());
            }
        }
    }

    fn take_items(&mut self, leaf: &Node) {
        self.leaves.push(leaf.num);
        self.items.looks_empty.extend(looks_empty(leaf));
        for (key, data) in leaf.pairs() {
            let (parent, name) = (be32(key, 0), &key[6..]);
            let mut longest = LONGEST_THREAD;
            if !name.is_empty() {
                match Record::parse(data) {
                    Ok(rec) => {
                        longest = if rec.is_folder() { FOLDER_RECORD_SIZE } else { FILE_RECORD_SIZE };
                        let (id, says) = half(parent, name, &rec);
                        self.items.pairs.add(id.into(), says, true);
                        self.take_item(parent, name, &rec);
                    }
                    Err(_) => self.report.add(Problem::Broken, 1, || "list of files: a record is damaged".into()),
                }
            } else if let Ok(t) = Thread::parse(data) {
                let (id, says) = second_half(parent, &t, data);
                self.items.pairs.add(id.into(), says, false);
            } else {
                self.report.add(Problem::Broken, 1, || "list of files: a second record is damaged".into());
            }
            self.report.add(Problem::Broken, u64::from(data.len() > longest), || format!("list of files: {TOO_LONG}"));
        }
    }

    /// Finds the items whose two records do not say the same, and those that only have the second one. That needs memory for all
    /// items, so it only happens if there are some.
    fn without_pair(&mut self) -> (BTreeSet<u32>, BTreeSet<u32>) {
        let (mut waiting, mut odd) = (HashMap::new(), BTreeSet::new());
        self.each_leaf(|_, leaf| {
            for (key, data) in leaf.pairs() {
                let (number, name) = (be32(key, 0), &key[6..]);
                let half = if !name.is_empty() {
                    Record::parse(data).map(|rec| (half(number, name, &rec), false))
                } else {
                    Thread::parse(data).map(|t| (second_half(number, &t, data), true))
                };
                let Ok(((id, says), is_second)) = half else { continue };
                match waiting.remove(&id) {
                    Some((other, was_second)) if was_second != is_second => {
                        if other != says {
                            odd.insert(id);
                        }
                    }
                    _ => _ = waiting.insert(id, (says, is_second)),
                }
            }
        });
        let mut only_second = BTreeSet::new();
        waiting.into_iter().for_each(|(id, (_, is_second))| _ = if is_second { only_second.insert(id) } else { odd.insert(id) });
        (odd, only_second)
    }

    fn take_item(&mut self, parent: u32, name: &[u8], rec: &Record) {
        let is_in = |folder: Option<u32>| folder == Some(parent);
        let is_private = is_in(self.v.private_files);
        // Without the folder for the contents, it is a file like any other.
        let is_link = rec.is_file_hard_link() && self.v.private_files.is_some();
        let is_folder_link = rec.is_folder_hard_link() && self.v.private_folders.is_some();
        let (id, i) = (rec.id(), &mut self.items);
        let is_possible = if id == ID_ROOT { parent == ID_ROOT_PARENT } else { id >= ID_FIRST_USER && parent >= ID_ROOT };
        if !is_possible || i.ids.contains(id.into()) {
            i.odd.insert(id);
        }
        i.ids.insert(id.into());
        i.largest = i.largest.max(id);
        i.children.add(parent, -1);
        i.parents.insert(parent.into());
        for (flag, marked) in [(FLAG_HAS_ATTRIBUTES, &mut i.has_attributes), (FLAG_HAS_RIGHTS, &mut i.has_rights)] {
            if rec.flags() & flag != 0 {
                marked.insert(id.into());
            }
        }
        // On volumes from old systems, there is nothing at all in here.
        let kind = rec.mode() & MODE_TYPE_MASK;
        if rec.mode() != 0 && !(if rec.is_folder() { kind == MODE_DIR } else { KINDS_OF_FILES.contains(&kind) }) {
            i.odd.insert(id);
        }
        let is_marked_as_shared = rec.flags() & FLAG_HAS_LINK_CHAIN != 0;
        if rec.is_folder() {
            i.folders += 1;
            i.miscounted += u64::from(is_marked_as_shared && !is_in(self.v.private_folders));
            i.hidden.1 += u64::from(id == ID_ROOT || [self.v.private_files, self.v.private_folders].contains(&Some(id)));
            i.children.add(id, rec.valence().into());
            i.subfolders.add(parent, -1);
            if rec.flags() & FLAG_HAS_FOLDER_COUNT != 0 {
                i.counts_folders.insert(id.into());
                i.subfolders.add(id, rec.folder_count().into());
            }
            i.folders_in.push((id, parent));
            let target = number_behind("dir_", name).filter(|_| is_in(self.v.private_folders));
            target.into_iter().for_each(|n| i.folder_targets.insert(n.into()));
            return;
        }
        i.files += 1;
        let is_journal = parent == ID_ROOT && (name == raw(".journal") || name == raw(".journal_info_block"));
        // A folder with several names counts once, and that is the one where its contents are.
        i.hidden.0 += u64::from(is_journal || is_private || is_folder_link);
        if is_link {
            i.links.add(rec.special(), -1);
        } else if is_folder_link {
            i.folder_links.insert(rec.special().into());
            i.has_folder_links.insert(parent.into());
        } else if let Some(n) = number_behind("iNode", name).filter(|_| is_private) {
            i.targets.insert(n.into());
            i.links.add(n, rec.special().into());
        }
        // If there is something in it anyway, a Mac does not care about the mark.
        if rec.is_compressed() && rec.fork(ForkKind::Data).size == 0 {
            i.packed.insert(id.into());
        }
        // Only contents with several names have more than one link, and they are in a folder of their own.
        let is_ordinary = rec.mode() & MODE_TYPE_MASK == MODE_FILE && !is_private && !rec.is_file_hard_link() && !rec.is_folder_hard_link();
        i.miscounted += u64::from(is_ordinary && (rec.special() > 1 || is_marked_as_shared));
        for kind in [ForkKind::Data, ForkKind::Resource] {
            match self.fork((id, kind == ForkKind::Resource), &rec.fork(kind)) {
                Known::All => {}
                Known::Miscounted => self.items.miscounted += 1,
                Known::Part => _ = self.items.incomplete.insert(id),
            }
        }
    }

    // ---- space ----

    /// Notes that some blocks are in use. Returns false if they do not exist.
    fn claim(&mut self, e: Extent) -> bool {
        let blocks = u64::from(e.start)..u64::from(e.start) + u64::from(e.count);
        let exist = blocks.end <= self.v.vh.total_blocks().into();
        if exist {
            self.used.add(blocks).into_iter().for_each(|b| _ = self.twice.add(b));
        }
        exist
    }

    /// The pieces of a file behind those in its record.
    fn more_pieces(&mut self, id: Fork, f: &ForkData) -> Vec<(u32, Extent)> {
        let kind = if id.1 { ForkKind::Resource } else { ForkKind::Data };
        if self.v.pieces.is_some() {
            // Their list is damaged, so this is what is left of it.
            let runs = self.v.known_map(id.0, kind, f).map_or(Vec::new(), |m| m.runs);
            return runs.iter().skip(EXTENTS_PER_RECORD).map(|r| (r.at, Extent { start: r.start, count: r.count })).collect();
        }
        // If several records have the same number, only the first one gets them.
        let Some(more) = self.pieces.get_mut(&id).filter(|p| !p.has_owner) else { return Vec::new() };
        more.has_owner = true;
        more.all.sort_unstable_by_key(|p| p.0);
        more.all.clone()
    }

    /// Notes the blocks of some contents.
    fn fork(&mut self, id: Fork, f: &ForkData) -> Known {
        let first: Vec<Extent> = f.extents.iter().copied().take_while(|e| e.count != 0).collect();
        // Without eight pieces in the record, there are no more of them.
        let more = if first.len() == EXTENTS_PER_RECORD { self.more_pieces(id, f) } else { Vec::new() };
        let (mut known, mut is_possible, mut has_gap) = (0u64, true, false);
        for e in first {
            is_possible &= self.claim(e);
            known += u64::from(e.count);
        }
        for (at, e) in more {
            is_possible &= self.claim(e);
            has_gap |= u64::from(at) != known;
            known += if has_gap { 0 } else { e.count.into() };
        }
        // Behind the last piece, there should be nothing.
        let has_remains = f.extents.iter().skip_while(|e| e.count != 0).any(|e| *e != Extent::default());
        if !is_possible || known < f.size.div_ceil(self.v.bs.into()) {
            Known::Part
        } else if has_gap || has_remains || known != f.blocks.into() {
            Known::Miscounted
        } else {
            Known::All
        }
    }

    /// Everything that belongs to the volume itself.
    fn special_files(&mut self) {
        let start = VOLUME_HEADER_OFFSET as u32 + VOLUME_HEADER_SIZE as u32;
        self.claim(Extent { start: 0, count: start.div_ceil(self.v.bs) });
        let all = [
            (SpecialFile::Extents, ID_EXTENTS),
            (SpecialFile::Catalog, ID_CATALOG),
            (SpecialFile::Bitmap, ID_BITMAP),
            (SpecialFile::Startup, ID_STARTUP),
            (SpecialFile::Attributes, ID_ATTRIBUTES),
        ];
        for (file, id) in all {
            let fork = self.v.vh.fork(file);
            match self.fork((id, false), &fork) {
                Known::All => {}
                Known::Miscounted => self.report.add(Problem::Numbers, 1, || format!("{file:?}: wrong number of blocks")),
                Known::Part => self.report.add(Problem::Broken, 1, || format!("{file:?}: not all pieces are known")),
            }
        }
        if let Some(bad_blocks) = self.pieces.get_mut(&(ID_BAD_BLOCKS, false)) {
            bad_blocks.has_owner = true;
            std::mem::take(&mut bad_blocks.all).into_iter().for_each(|(_, e)| _ = self.claim(e));
        }
    }

    fn large_attributes(&mut self) {
        for ((file, _), (needed, mut pieces)) in std::mem::take(&mut self.large) {
            pieces.all.sort_unstable_by_key(|p| p.0);
            let (mut known, mut is_right) = (0, pieces.has_owner);
            for (at, e) in pieces.all {
                is_right &= self.claim(e) && u64::from(at) == known;
                known += u64::from(e.count);
            }
            if !is_right || known < needed {
                self.report.add(Problem::Broken, 1, || format!("list of attributes: a large one of {file} is not complete"));
            }
        }
    }

    /// Compares all blocks that belong to something with those that count as used. Only if `is_everything_known`, the others
    /// belong to nobody.
    fn space(&mut self, is_everything_known: bool) -> Result<()> {
        let (total, bs) = (u64::from(self.v.vh.total_blocks()), u64::from(self.v.bs));
        // They are kept for the copy of the header, wherever that is.
        let end = (self.v.vh.volume_size().saturating_sub(1024) / bs)..total;
        let (mut free, mut wasted, mut unprotected, mut is_whole) = (0, 0, Used::new(total), true);
        let mut count = 0;
        for chunk in 0..self.used.chunks() {
            let (first, len) = (chunk * CHUNK, self.used.len_of(chunk));
            let mut b = [0u8; CHUNK as usize / 8];
            let read = self.try_twice(|v| v.map_bytes(first / 8, &mut b[..len.div_ceil(8) as usize]));
            self.progress.add(CHUNK / 8);
            let problem = match read {
                Ok(Some(())) => None,
                Ok(None) => Some(Problem::Unreadable),
                Err(Error::Io(e)) => return Err(e.into()),
                Err(_) => Some(Problem::Broken),
            };
            if let Some(problem) = problem {
                self.report.add(problem, 1, || format!("free space: part {chunk}"));
                is_whole = false;
                continue;
            }
            // On the disk, the first block has the highest bit.
            let marked: Bits = std::array::from_fn(|w| u64::from_le_bytes(std::array::from_fn(|i| b[w * 8 + i].reverse_bits())));
            let is_marked = |block: u64| marked[(block / 64) as usize] >> (block % 64) & 1 != 0;
            for block in end.start.max(first)..end.end.min(first + len) {
                if is_marked(block - first) && !self.used.touches(block..block + 1) {
                    self.used.add(block..block + 1);
                }
            }
            let (missing, unknown) = self.used.compare(chunk, &marked);
            count += missing.iter().map(|r| r.end - r.start).sum::<u64>();
            missing.into_iter().for_each(|b| _ = unprotected.add(b));
            wasted += unknown;
            free += (0..len).filter(|&b| !is_marked(b)).count() as u64;
        }
        if is_whole && is_everything_known {
            self.report.add(Problem::Wasted, wasted * bs, || format!("nobody needs {wasted} blocks"));
            self.has_waste = wasted > 0;
        }
        let counted = u64::from(self.v.vh.free_blocks());
        if is_whole && free != counted {
            self.report.add(Problem::Numbers, 1, || format!("{free} blocks are free, {counted} counted"));
        }
        self.report.add(Problem::Unprotected, count * bs, || format!("blocks {:?} count as free", unprotected.first(3)));
        let files = self.owners_of(&unprotected);
        self.name(Problem::Unprotected, files);
        let twice = std::mem::replace(&mut self.twice, Used::new(0));
        let files = self.owners_of(&twice);
        if !twice.is_empty() {
            let note = || format!("blocks {:?} are used twice", twice.first(3));
            self.report.add(Problem::Overlapping, files.len().max(1) as u64, note);
        }
        self.name(Problem::Overlapping, files);
        Ok(())
    }

    /// Finds the files to which some blocks belong.
    fn owners_of(&mut self, wanted: &Used) -> BTreeSet<u32> {
        let mut found = BTreeSet::new();
        if wanted.is_empty() {
            return found;
        }
        self.each_leaf(|c, leaf| {
            for rec in leaf.pairs().filter_map(|(_, data)| Record::parse(data).ok()).filter(|r| !r.is_folder()) {
                let is_wanted = |e: &Extent| e.count > 0 && wanted.touches(e.start.into()..u64::from(e.start) + u64::from(e.count));
                let has_some = [ForkKind::Data, ForkKind::Resource].iter().any(|&kind| {
                    let more = c.pieces.get(&(rec.id(), kind == ForkKind::Resource));
                    rec.fork(kind).extents.iter().any(is_wanted) || more.is_some_and(|p| p.all.iter().any(|(_, e)| is_wanted(e)))
                });
                if has_some {
                    found.insert(rec.id());
                }
            }
        });
        found
    }

    // ---- comparing ----

    /// Everything that only shows after all items are known. If `is_whole`, none of them can be missing because of something
    /// that was already noted. The same goes for the attributes.
    fn compare_items(&mut self, is_whole: bool, has_attributes: bool) {
        let mut i = std::mem::take(&mut self.items);
        (self.report.files, self.report.folders) = (i.files - i.hidden.0, i.folders - i.hidden.1);
        let mut lost_in = BTreeSet::new();
        // The top folder is in one that does not exist.
        for (folder, n) in i.children.rest().into_iter().filter(|c| c.0 != ID_ROOT_PARENT) {
            if is_whole {
                self.report.add(Problem::Numbers, 1, || format!("folder {folder} counts {n} items too many"));
            } else if n > 0 {
                self.report.add(Problem::Lost, n as u64, || format!("{n} items of folder {folder} are missing"));
                lost_in.insert(folder);
            }
        }

        // Contents with several names, and folders that several backups share.
        let mut without_target = i.folder_links.without(&i.folder_targets);
        for (id, n) in i.links.rest() {
            if !i.targets.contains(id.into()) {
                without_target.push(id.into());
            } else if is_whole {
                // If there are more links than counted, deleting some of them would take the contents from the others.
                let problem = if n < 0 { Problem::Broken } else { Problem::Numbers };
                self.report.add(problem, 1, || format!("contents {id} count {n} links too many"));
            }
        }
        if !without_target.is_empty() {
            let wanted = Numbers::of(without_target);
            self.each_leaf(|_, leaf| {
                let links = leaf.pairs().filter_map(|(_, data)| Record::parse(data).ok()).filter(|r| r.is_file_hard_link() || r.is_folder_hard_link());
                i.incomplete.extend(links.filter(|r| wanted.contains(r.special().into())).map(|r| r.id()));
            });
        }

        if is_whole {
            if !i.pairs.is_same() {
                let (odd, only_second) = self.without_pair();
                i.odd.extend(odd);
                for id in only_second {
                    // The item itself is gone, and only the way back to its folder is left.
                    self.report.add(Problem::Lost, 1, || format!("item {id} only has its second record"));
                    lost_in.extend(self.v.thread(id).ok().flatten().map(|t| t.parent));
                }
            }
            let folders = Numbers::of(i.folders_in.iter().map(|f| f.0.into()).chain([ID_ROOT_PARENT.into()]));
            for id in i.parents.without(&folders) {
                self.report.add(Problem::Broken, 1, || format!("folder {id} does not exist, but has something in it"));
            }
            for id in circles(i.folders_in, ID_ROOT) {
                self.report.add(Problem::Broken, 1, || format!("no way leads to folder {id}"));
            }
            let is_usual = |id: u32| !i.has_folder_links.contains(id.into()) && ![self.v.private_files, self.v.private_folders].contains(&Some(id));
            let is_wrong = |c: &(u32, i64)| i.counts_folders.contains(c.0.into()) && is_usual(c.0);
            for (folder, n) in std::mem::take(&mut i.subfolders).rest().into_iter().filter(is_wrong) {
                self.report.add(Problem::Numbers, 1, || format!("folder {folder} counts {n} folders too many"));
            }
            let marks = [("attributes", &i.has_attributes, &self.owners), ("access rights", &i.has_rights, &self.with_rights)];
            for (what, marked, there) in marks.into_iter().filter(|_| has_attributes) {
                let is_known = |id: &u64| i.ids.contains(*id) && !self.shared.contains(*id);
                let n = marked.without(there).into_iter().chain(there.without(marked)).filter(is_known).count();
                self.report.add(Problem::Numbers, u64::from(n > 0), || format!("{n} items are marked wrongly about {what}"));
            }
            if self.has_waste && !self.report.has_damage() && i.odd.is_empty() && i.incomplete.is_empty() {
                // Nothing else explains the blocks that nobody needs. They could belong to one of these files.
                self.name(Problem::Wasted, std::mem::take(&mut i.looks_empty));
            }
            self.compare_numbers(i.files, i.folders, i.largest);
            let without_file = self.owners.without(&i.ids).into_iter().filter(|&id| id >= ID_FIRST_USER.into()).count();
            self.report.add(Problem::Remains, without_file as u64, || format!("attributes of {without_file} files that do not exist"));
            let without_file = self.pieces.values().filter(|p| !p.has_owner).count();
            if self.v.pieces.is_none() {
                self.report.add(Problem::Remains, without_file as u64, || format!("pieces of {without_file} files that do not exist"));
            }
        }
        self.report.add(Problem::Broken, i.odd.len() as u64, || format!("contradictions about {:?}", first(&i.odd)));
        self.report.add(Problem::Numbers, i.miscounted, || format!("{} files count their blocks or links wrongly", i.miscounted));
        let incomplete = i.incomplete.len() + i.only_names.len();
        let note = || format!("{incomplete} files, for example {:?}, {} of them only have a name", first(&i.incomplete), i.only_names.len());
        self.report.add(Problem::Incomplete, incomplete as u64, note);

        self.name(Problem::Lost, lost_in);
        self.name(Problem::Broken, i.odd);
        self.name(Problem::Incomplete, i.incomplete);
        for (folder, name) in i.only_names.into_iter().take(super::MOST_NAMES) {
            let path = self.path(folder).map(|p| format!("{}\\{}", p.trim_end_matches('\\'), String::from_utf16_lossy(&to_windows(&name))));
            self.report.name(Problem::Incomplete, path);
        }
    }

    /// Compares what the header counts.
    fn compare_numbers(&mut self, files: u64, folders: u64, largest: u32) {
        let h = &self.v.vh;
        // The top folder does not count.
        let all = [("files", files, h.file_count()), ("folders", folders.saturating_sub(1), h.folder_count())];
        for (what, n, counted) in all.into_iter().filter(|(_, n, counted)| *n != u64::from(*counted)) {
            self.report.add(Problem::Numbers, 1, || format!("{n} {what}, {counted} counted"));
        }
        let next = h.next_catalog_id();
        if next <= largest && !h.has(ATTR_IDS_REUSED) {
            self.report.add(Problem::Numbers, 1, || format!("the next number is {next}, but {largest} is in use"));
        }
    }

    // ---- names ----

    fn name(&mut self, problem: Problem, items: BTreeSet<u32>) {
        for id in items.into_iter().take(super::MOST_NAMES) {
            if self.progress.is_stopped() {
                return;
            }
            // Nobody ever gets to see these two.
            let path = self.path(id).filter(|p| !["\\.journal", "\\.journal_info_block"].contains(&&**p));
            self.report.name(problem, path);
        }
    }

    /// Where an item is, as Windows shows it. Nothing if nobody knows it any more.
    fn path(&mut self, id: u32) -> Option<String> {
        let (mut parts, mut at) = (Vec::new(), id);
        for _ in 0..DEEPEST {
            if at == ID_ROOT {
                let path: String = parts.iter().rev().map(|p| format!("\\{p}")).collect();
                return Some(if path.is_empty() { "\\".into() } else { path });
            }
            let Some(t) = self.v.thread(at).ok()? else {
                // This is where everything without a place appears.
                let has_place = at < ID_FIRST_USER || !self.v.is_rescued();
                if has_place {
                    return None;
                }
                parts.extend([folder_name(at.into()), LOST_NAME.into()]);
                at = ID_ROOT;
                continue;
            };
            if Some(t.parent) == self.v.private_files {
                // Nobody knows contents with several names by this one, so the first of the others has to do.
                let first = self.v.item(at).ok()??.rec.link_first();
                (parts, at) = (Vec::new(), Some(first).filter(|&f| f != 0 && f != at)?);
                continue;
            }
            parts.push(String::from_utf16_lossy(&to_windows(&t.name)));
            at = t.parent;
        }
        None
    }

    // ---- if a list is damaged ----

    /// Finds everything that is left of a list.
    fn find_the_rest(&mut self, troubles: Troubles) -> Result<()> {
        let Some(search) = self.v.begin_search(troubles) else { return Ok(()) };
        // It does not have to find out again what the disk cannot read.
        self.v.cache.know_found_bad_pages();
        match search.run(&mut self.v.cache, self.progress.searching()) {
            Ok(found) => self.v.use_found(found),
            Err(Error::Io(e)) => return Err(e.into()),
            // Nothing is left.
            Err(_) => {}
        }
        Ok(())
    }

    /// Goes through everything that is left of the list of files.
    fn take_the_rest(&mut self) {
        let Some((leaves, others)) = self.v.rest_of_files() else { return };
        self.leaves = leaves;
        self.each_leaf(|c, leaf| {
            let items = leaf.pairs().filter(|(key, _)| key.len() > 6);
            items.for_each(|(key, data)| _ = Record::parse(data).map(|rec| c.take_item(be32(key, 0), &key[6..], &rec)));
        });
        for i in others.into_iter().filter(|i| i.parent != LOST && i.rec.id() != LOST) {
            if i.rec.id() == 0 {
                self.items.children.add(i.parent, -1);
                self.items.files += 1;
                self.items.only_names.push((i.parent, i.name));
            } else {
                let name: Vec<u8> = i.name.iter().flat_map(|c| c.to_be_bytes()).collect();
                self.take_item(i.parent, &name, &i.rec);
            }
        }
    }

    /// Goes through all known leaves of the list of files once more.
    fn each_leaf(&mut self, mut f: impl FnMut(&mut Self, &Node)) {
        for num in self.leaves.clone() {
            if self.progress.is_stopped() {
                return;
            }
            if let Ok(leaf) = self.v.leaf_of_files(num) {
                f(self, &leaf);
            }
        }
    }
}
