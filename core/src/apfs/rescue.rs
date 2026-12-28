//! What is left of a damaged list of files on an APFS volume.
//!
//! The list is a tree, and without one of its nodes, there is no way to anything below it. But every node is also in the
//! object map of the volume. So as soon as something is wrong with the tree, all leaves are read once, also those that
//! can only be found with the map. Then they take the place of the tree.
//!
//! An entry in a folder only has a name and a number. Everything else is found by the number, and there the name and the
//! folder are noted once more. So a file whose entry is lost can still be put back in its place. If only the entry
//! is left, a folder can be used as before, and of a file at least the name is known.

use super::tree::{FOOTER, Node, ROOT as TREE_ROOT};
use super::volume::{Child, INODE, Inode, NAME, PRIVATE, ROOT, SYSTEM_NUMBERS, Volume, order, owner, text};
use crate::bytes::*;
use crate::error::{Error, Result};
use crate::rescue::{Ask, Got, LOST, LOST_NAME, Numbers, SUSPICIOUS, Searching, folder_name, read_patiently};
use std::collections::{BTreeMap, HashMap};

/// Kind of a tree: the one with all files and folders.
const FILES: u32 = 0xE;
/// Kind of an additional field of an inode.
const NAME_FIELD: u8 = 4;

/// Where a record is in the list, see [`order`]. The first part says to whom it belongs, and its kind.
type Place = ((u64, u8), u64, Vec<u8>);

/// A part of the list.
struct Leaf {
    first: Place,
    /// Its number. Nothing if it cannot be read.
    oid: Option<u64>,
}

pub(super) struct Rescue {
    /// The number of the top folder.
    pub root: u64,
    /// Every leaf that is left or known to be missing, in their order.
    leaves: Vec<Leaf>,
    /// Items without an entry in their folder, by the number of the folder.
    others: HashMap<u64, Vec<Child>>,
    /// Folders of which only the entry is left, or not even that, with the folder they are in.
    folders: HashMap<u64, u64>,
    /// There can be no other missing leaves.
    is_sure: bool,
    /// Nothing is missing. Either only the way to the files was damaged, or it was a false alarm.
    pub is_complete: bool,
    /// The disk could not read all of the list.
    pub has_bad_places: bool,
    /// Numbers for the log, without any names.
    pub summary: String,
}

/// What is found out while reading the leaves.
#[derive(Default)]
struct Search {
    has_bad_places: bool,
    /// So many times in a row, the disk had no answer.
    unreadable: u32,
    /// Numbers of items with a description, of items with an entry in a folder, and of folders with something in them.
    inodes: Numbers,
    named: Numbers,
    parents: Numbers,
    /// The folders in every folder.
    inside: Vec<(u64, u64)>,
    records: u64,
    has_bad_records: bool,
}

/// What came of reading a node.
enum Answer {
    Good(Node),
    Damaged,
    /// The disk could not read it.
    Nothing,
}

impl Search {
    /// Reads a node. Fails if the disk is gone.
    fn node(&mut self, vol: &Volume, oid: u64, ask: &Ask) -> Result<Answer> {
        ask.go_on()?;
        let r = load(vol, oid);
        self.unreadable = if matches!(r, Err(Error::Io(_))) { self.unreadable + 1 } else { 0 };
        match r {
            Ok(n) => Ok(Answer::Good(n)),
            Err(e) if self.unreadable >= SUSPICIOUS && !(ask.answers)() => Err(e),
            Err(Error::Io(_)) => Ok(Answer::Nothing),
            Err(_) => Ok(Answer::Damaged),
        }
    }

    /// Reads many nodes. Some disks only have trouble for a moment, so the bad ones get another chance.
    fn nodes(&mut self, vol: &Volume, all: &[u64], ask: &Ask, mut f: impl FnMut(&mut Search, usize, Node)) -> Result<()> {
        let bad = read_patiently(all.len(), |i| {
            match self.node(vol, all[i], ask)? {
                Answer::Good(n) => f(self, i, n),
                Answer::Damaged => {}
                Answer::Nothing => return Ok(Got::Nothing),
            }
            Ok(Got::All)
        })?;
        vol.blocks.begin_second_round();
        for i in bad {
            match self.node(vol, all[i], ask)? {
                Answer::Good(n) => f(self, i, n),
                Answer::Damaged => {}
                Answer::Nothing => self.has_bad_places = true,
            }
        }
        Ok(())
    }

    fn take(&mut self, leaf: &Node) {
        for i in 0..leaf.count {
            let Ok((key, value)) = leaf.place(i, (0, 0)) else {
                self.has_bad_records = true;
                continue;
            };
            let (key, value) = (&leaf.block[key], &leaf.block[value]);
            self.records += 1;
            match owner(key) {
                (id, INODE) => {
                    if let Ok(inode) = Inode::parse(id, value) {
                        self.inodes.insert(id);
                        self.parents.insert(inode.parent);
                    }
                }
                (id, NAME) if value.len() >= 18 => {
                    let child = le64(value, 0);
                    self.named.insert(child);
                    self.parents.insert(id);
                    if le16(value, 16) & 0xF == Child::FOLDER {
                        self.inside.push((child, id));
                    }
                }
                _ => {}
            }
        }
    }
}

/// A node of the list of files, wherever it belongs.
fn load(vol: &Volume, oid: u64) -> Result<Node> {
    let b = vol.map.load(oid)?;
    let (is_ours, is_root) = (le32(&b, 28) == FILES, le16(&b, 32) & TREE_ROOT != 0);
    if is_ours { Node::new(b, is_root) } else { Err(Error::corrupt("a node belongs to another tree")) }
}

/// The places of the first and the last record in a node.
fn ends(vol: &Volume, n: &Node) -> Option<(Place, Place)> {
    let at = |i: usize| n.place(i, (0, 0)).ok().map(|(key, _)| place(vol, &n.block[key]));
    Some((at(0)?, at(n.count.checked_sub(1)?)?))
}

fn place(vol: &Volume, key: &[u8]) -> Place {
    let (owner, number, name) = order(key, vol.has_numbers());
    (owner, number, name.to_vec())
}

/// The folder and the name an item itself remembers.
pub(super) fn own_name(v: &[u8]) -> Option<(u64, String)> {
    let count = usize::from(le16(v.get(92..96)?, 0));
    let mut at = 96 + count * 4;
    for i in 0..count {
        let e = v.get(96 + i * 4..100 + i * 4)?;
        let len = usize::from(le16(e, 2));
        if e[0] == NAME_FIELD {
            return Some((le64(v, 0), text(v.get(at..at + len)?))).filter(|(_, name)| !name.is_empty());
        }
        at += len.next_multiple_of(8);
    }
    None
}

impl Rescue {
    /// Reads the whole list.
    pub fn new(vol: &Volume, ask: &Ask) -> Result<Rescue> {
        ask.searching.during(|| vol.blocks.while_searching(|| Rescue::find(vol, ask)))
    }

    fn find(vol: &Volume, ask: &Ask) -> Result<Rescue> {
        const START: Place = ((0, 0), 0, Vec::new());
        const END: Place = ((u64::MAX, u8::MAX), u64::MAX, Vec::new());
        let mut s = Search::default();
        // First everything that the good nodes lead to. Between these places, some of the way is missing.
        let (mut leaves, mut gaps, mut expected) = (Vec::new(), Vec::new(), None);
        let mut todo = vec![(vol.files(), None, START, END)];
        let (mut again, mut is_second_round) = (Vec::new(), false);
        // Every node belongs below only one other. Without this, a hostile disk could keep the search busy for years.
        let mut seen = Numbers::of([vol.files()]);
        loop {
            let Some((oid, level, from, to)) = todo.pop() else {
                if again.is_empty() {
                    break;
                }
                vol.blocks.begin_second_round();
                (todo, is_second_round) = (std::mem::take(&mut again), true);
                continue;
            };
            let node = match s.node(vol, oid, ask)? {
                Answer::Good(n) if level.is_none_or(|l| l == n.level) => n,
                Answer::Nothing if !is_second_round => {
                    again.push((oid, level, from, to));
                    continue;
                }
                other => {
                    s.has_bad_places |= matches!(other, Answer::Nothing);
                    gaps.push((from, to));
                    continue;
                }
            };
            if level.is_none() {
                expected = Some(le64(&node.block, node.block.len() - FOOTER + 24));
            }
            if node.level == 0 {
                // There is only this one.
                leaves.push(Leaf { first: from, oid: Some(oid) });
                continue;
            }
            let below: Vec<(Place, u64)> = (0..node.count)
                .filter_map(|i| {
                    let (key, value) = node.place(i, (0, 0)).ok()?;
                    Some((place(vol, &node.block[key]), le64(node.block[value].get(..8)?, 0)))
                })
                .collect();
            let mut has_all = below.len() == node.count;
            for (i, (first, oid)) in below.iter().enumerate() {
                if seen.contains(*oid) {
                    has_all = false;
                } else if node.level == 1 {
                    leaves.push(Leaf { first: first.clone(), oid: Some(*oid) });
                } else {
                    let end = below.get(i + 1).map_or(&to, |next| &next.0);
                    todo.push((*oid, Some(node.level - 1), first.clone(), end.clone()));
                }
                seen.insert(*oid);
            }
            if !has_all {
                gaps.push((from, to));
            }
        }
        // On a disk with a moving arm, the order makes a large difference.
        let mut places = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            ask.go_on()?;
            places.push((leaf.oid.and_then(|oid| vol.map.place_of(oid)), leaf));
        }
        places.sort_by_key(|(place, _)| *place);
        let mut leaves: Vec<Leaf> = places.into_iter().map(|(_, leaf)| leaf).collect();
        let numbers: Vec<u64> = leaves.iter_mut().filter_map(|l| l.oid.take()).collect();
        s.nodes(vol, &numbers, ask, |s, i, node| {
            if node.level == 0 {
                s.take(&node);
                leaves[i].oid = Some(numbers[i]);
            }
        })?;
        if !gaps.is_empty() {
            Rescue::fill(vol, &mut s, &mut leaves, &gaps, ask)?;
        }
        if s.has_bad_places {
            ask.is_still_there()?;
        }
        if leaves.iter().all(|l| l.oid.is_none()) {
            return Err(Error::corrupt("nothing is left of the list of files"));
        }
        leaves.sort_by(|a, b| a.first.cmp(&b.first));
        s.inside.retain(|(child, _)| !s.inodes.contains(*child));
        // On a system volume that belongs together with a data volume, all numbers are larger.
        let is_in_use = |id: u64| s.inodes.contains(id) || s.parents.contains(id);
        let is_system = vol.root == ROOT && !s.inodes.contains(ROOT) && is_in_use(ROOT | SYSTEM_NUMBERS);
        let nameless = s.inodes.without(&s.named);
        let mut r = Rescue {
            root: if is_system { ROOT | SYSTEM_NUMBERS } else { vol.root },
            others: HashMap::new(),
            folders: s.inside.into_iter().collect(),
            is_sure: gaps.is_empty() && !s.has_bad_records,
            is_complete: false,
            has_bad_places: s.has_bad_places,
            summary: String::new(),
            leaves,
        };
        for id in nameless {
            r.put_back(vol, id);
        }
        r.collect_the_rest(&s.parents, s.inodes, &s.named);
        let has_all_leaves = r.is_sure && r.leaves.iter().all(|l| l.oid.is_some());
        r.is_complete = (has_all_leaves || expected == Some(s.records)) && r.others.is_empty() && r.folders.is_empty();
        let (all, lost) = (r.leaves.len(), r.leaves.iter().filter(|l| l.oid.is_none()).count());
        let (records, wanted) = (s.records, expected.map_or("?".into(), |n| n.to_string()));
        let (put_back, folders, gaps) = (r.others.values().map(Vec::len).sum::<usize>(), r.folders.len(), gaps.len());
        r.summary = format!(
            "{lost} of {all} leaves lost, {gaps} gaps, {records} of {wanted} records, {put_back} items put back, {folders} folders without a description"
        );
        Ok(r)
    }

    /// Finds more leaves with the object map. They have to belong into one of the gaps.
    fn fill(vol: &Volume, s: &mut Search, leaves: &mut Vec<Leaf>, gaps: &[(Place, Place)], ask: &Ask) -> Result<()> {
        let known = Numbers::of(leaves.iter().filter_map(|l| l.oid));
        // With their ends, and with the change that wrote them.
        let mut found: Vec<(Place, Place, u64, u64)> = Vec::new();
        let others: Vec<u64> = vol.map.all().into_iter().filter(|&oid| !known.contains(oid)).collect();
        s.nodes(vol, &others, ask, |_, i, node| {
            if node.level == 0
                && let Some((first, last)) = ends(vol, &node)
                && gaps.iter().any(|(from, to)| *from <= first && last <= *to)
            {
                found.push((first, last, node.block.xid(), others[i]));
            }
        })?;
        // Leftovers of older states would reach into the others. The newest one is right.
        found.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        let mut taken: BTreeMap<Place, Place> = BTreeMap::new();
        let mut new = Vec::new();
        for (first, last, _, oid) in found {
            if taken.range(..=&last).next_back().is_none_or(|(_, end)| *end < first) {
                taken.insert(first.clone(), last);
                new.push((vol.map.place_of(oid), first, oid));
            }
        }
        new.sort_unstable();
        for (_, first, oid) in new {
            if let Answer::Good(node) = s.node(vol, oid, ask)? {
                s.take(&node);
                leaves.push(Leaf { first, oid: Some(oid) });
            }
        }
        Ok(())
    }

    /// Goes through all records that are left, unless somebody stops it. Returns the items without an entry in their folder, with the
    /// number of that.
    pub fn everything(&self, vol: &Volume, searching: &Searching, mut f: impl FnMut(&[u8], &[u8])) -> Vec<(u64, Child)> {
        let numbers: Vec<u64> = self.leaves.iter().filter_map(|l| l.oid).collect();
        let mut leaves: Vec<(Option<u64>, u64)> = numbers.into_iter().map(|oid| (vol.map.place_of(oid), oid)).collect();
        leaves.sort_unstable();
        let mut nodes = leaves.into_iter().take_while(|_| !searching.is_stopped()).filter_map(|(_, oid)| load(vol, oid).ok());
        for node in nodes.by_ref().filter(|n| n.level == 0) {
            let places = (0..node.count).filter_map(|i| node.place(i, (0, 0)).ok());
            places.for_each(|(key, value)| f(&node.block[key], &node.block[value]));
        }
        let with_place = self.others.iter().filter(|(folder, _)| **folder != LOST.into());
        let items = with_place.flat_map(|(folder, list)| list.iter().map(|c| (*folder, c.clone())));
        items.filter(|(_, c)| c.id != LOST.into()).collect()
    }

    /// An item that is not in any folder says itself where it was.
    fn put_back(&mut self, vol: &Volume, id: u64) {
        let mut found = None;
        let _ = self.each(vol, id, INODE, |_, v| {
            let folder = Inode::parse(id, v)?.is_folder();
            found = own_name(v).map(|(parent, name)| (parent, Child { name, id, folder }));
            Ok(())
        });
        // Files in the private folder were deleted while somebody still used them.
        let is_wanted = |p: u64| p >= ROOT && p & !SYSTEM_NUMBERS != PRIVATE && id != self.root;
        if let Some((parent, child)) = found.filter(|(p, _)| is_wanted(*p)) {
            self.others.entry(parent).or_default().push(child);
        }
    }

    /// Some folders still have their contents, but nobody knows any more where they were.
    fn collect_the_rest(&mut self, folders: &Numbers, mut placed: Numbers, named: &Numbers) {
        let top = self.root;
        [0, 1, ROOT, PRIVATE, LOST.into()].into_iter().for_each(|id| placed.insert(id));
        [top, PRIVATE | SYSTEM_NUMBERS].into_iter().for_each(|id| placed.insert(id));
        let lost: Vec<u64> = folders.without(&placed).into_iter().filter(|&id| !named.contains(id)).collect();
        if lost.is_empty() {
            return;
        }
        let folder = |name: String, id: u64| Child { name, id, folder: true };
        self.folders.extend(lost.iter().map(|&id| (id, LOST.into())));
        self.folders.insert(LOST.into(), top);
        self.others.insert(LOST.into(), lost.into_iter().map(|id| folder(folder_name(id), id)).collect());
        self.others.entry(top).or_default().push(folder(LOST_NAME.into(), LOST.into()));
    }

    /// Goes through all records of one kind that belong to an object. Returns whether some of them can be missing.
    pub fn each(&self, vol: &Volume, id: u64, kind: u8, mut f: impl FnMut(&[u8], &[u8]) -> Result<()>) -> Result<bool> {
        let wanted = (id, kind);
        // The leaf before can end with what is wanted.
        let from = self.leaves.partition_point(|l| l.first.0 < wanted).saturating_sub(1);
        let to = self.leaves.partition_point(|l| l.first.0 <= wanted);
        let mut has_gap = false;
        for leaf in &self.leaves[from.min(to)..to] {
            let node = leaf.oid.and_then(|oid| load(vol, oid).ok()).filter(|n| n.level == 0);
            let Some(node) = node else {
                has_gap = true;
                continue;
            };
            for i in node.first((0, 0), |k| owner(k) < wanted)?..node.count {
                let (key, value) = node.place(i, (0, 0))?;
                if owner(&node.block[key.clone()]) != wanted {
                    break;
                }
                f(&node.block[key], &node.block[value])?;
            }
        }
        Ok(has_gap)
    }

    /// Fails if it is not certain that there is none.
    pub fn inode(&self, vol: &Volume, id: u64) -> Result<Option<Inode>> {
        let mut found = None;
        let has_gap = self.each(vol, id, INODE, |_, v| {
            found = Some(Inode::parse(id, v)?);
            Ok(())
        });
        match found {
            None if has_gap? => Err(Error::corrupt("the description of a file is missing")),
            found => Ok(found),
        }
    }

    /// The number of the folder that a folder without any description of its own is in.
    pub fn above(&self, folder: u64) -> Option<u64> {
        self.folders.get(&folder).copied()
    }

    pub fn others(&self, folder: u64) -> &[Child] {
        self.others.get(&folder).map_or(&[], |l| l)
    }

    pub fn is_sure(&self) -> bool {
        self.is_sure
    }
}
