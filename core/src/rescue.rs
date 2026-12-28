//! What is left of a damaged list of files on an HFS+ volume.
//!
//! The list is a tree. If one of its nodes is damaged, there is no way to anything below it, and the rest of a
//! folder is lost as well. So as soon as something is wrong with the list, all of its nodes are read, one
//! after the other. The leaves that are still good take the place of the tree.
//!
//! Everything on the volume is in the list twice. The first record is found by folder and name, and has all the
//! details. The second one is found by the number of the item, and only leads back to folder and name. If
//! the first one is lost, the second one still tells what is missing. For a folder, that is even enough to use
//! it as before, because everything in it only knows its number.

use crate::btree::{BTree, CatalogKey, Header, Key, Node};
use crate::bytes::*;
use crate::cache::MetaCache;
use crate::error::{Error, Result};
use crate::format::*;
use crate::volume::Item;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering as Order};
use std::time::{Duration, Instant};

/// The folder for folders without a place. First Aid on a Mac uses the same name. No volume uses the number.
pub(crate) const LOST: u32 = 12;
pub(crate) const LOST_NAME: &str = "lost+found";
/// After so many unreadable nodes in a row, it could be that the whole disk is gone.
pub(crate) const SUSPICIOUS: u32 = 8;
/// How often a whole list of files is read because the disk did not answer, and then nothing is wrong with it.
pub(crate) const MOST_ALARMS: u32 = 3;

/// Lets others see that a list of files is being searched. On a failing disk, that can take minutes.
#[derive(Default)]
pub struct Searching {
    /// When each of them has begun.
    since: Mutex<Vec<Instant>>,
    is_unwanted: AtomicBool,
}

impl Searching {
    fn since(&self) -> std::sync::MutexGuard<'_, Vec<Instant>> {
        self.since.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// How long it has been going on, if it is.
    pub fn time(&self) -> Option<Duration> {
        self.since().iter().map(|s| s.elapsed()).max()
    }
    /// Nobody needs the result any more, because the drive is going to be ejected.
    pub fn stop(&self) {
        self.is_unwanted.store(true, Order::Relaxed);
    }
    pub fn is_stopped(&self) -> bool {
        self.is_unwanted.load(Order::Relaxed)
    }
    pub(crate) fn during<T>(&self, search: impl FnOnce() -> T) -> T {
        let now = Instant::now();
        self.since().push(now);
        let result = search();
        let mut since = self.since();
        let own = since.iter().position(|s| *s == now);
        own.into_iter().for_each(|i| _ = since.remove(i));
        result
    }
}

/// What a search has to know from time to time.
pub(crate) struct Ask<'a> {
    /// Whether the disk is still there.
    pub answers: &'a dyn Fn() -> bool,
    pub searching: &'a Searching,
}

impl Ask<'_> {
    /// Fails if somebody has stopped the search.
    pub fn go_on(&self) -> Result<()> {
        if self.searching.is_stopped() { Err(Error::Io(std::io::Error::other("the search was stopped"))) } else { Ok(()) }
    }

    /// For the end of a search in which the disk had no answer at some places. Fails if it is gone, because then those
    /// places are not really bad.
    pub fn is_still_there(&self) -> Result<()> {
        if (self.answers)() { Ok(()) } else { Err(Error::Io(std::io::Error::other("the disk is gone"))) }
    }
}

/// What went wrong while looking something up in the list of files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trouble {
    None,
    /// The disk did not answer. That can be over in a moment.
    NoAnswer,
    Damage,
}

impl Trouble {
    pub fn note<T>(&mut self, r: &Result<T>) {
        match r {
            Err(Error::Corrupt(_)) => *self = Trouble::Damage,
            Err(Error::Io(_)) if *self == Trouble::None => *self = Trouble::NoAnswer,
            _ => {}
        }
    }
}

/// What went wrong in the two lists of an HFS+ volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Troubles {
    /// In the list of files.
    pub files: Trouble,
    /// In the one for files that are in many [`pieces`](crate::pieces).
    pub pieces: Trouble,
}

impl Troubles {
    pub const NONE: Troubles = Troubles { files: Trouble::None, pieces: Trouble::None };
}

/// With so many bad places, trying all of them again would take too long.
pub(crate) const MANY: usize = 16;

/// Places the disk cannot read. Every attempt can take many seconds. Some disks only have trouble for a moment, so there
/// is a second round, but only if there are few of them.
#[derive(Default)]
pub(crate) struct BadPlaces {
    /// How often it was tried, and in which round the last time.
    places: HashMap<u64, (u32, u32)>,
    round: u32,
}

impl BadPlaces {
    pub fn is_hopeless(&self, place: u64) -> bool {
        let is_enough = |&(tries, round): &(u32, u32)| tries > 1 || round == self.round || self.places.len() >= MANY;
        self.places.get(&place).is_some_and(is_enough)
    }
    pub fn note(&mut self, place: u64) {
        let known = self.places.entry(place).or_default();
        *known = (known.0 + 1, self.round);
    }
    /// This one can be read after all.
    pub fn forget(&mut self, place: u64) {
        self.places.remove(&place);
    }
    pub fn begin_second_round(&mut self) {
        self.round += 1;
    }
}

/// How much of something could be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Got {
    All,
    Some,
    Nothing,
}

/// Reads many parts that lie one behind the other on the disk, and returns the ones that were not complete. Every bad
/// place can take many seconds, and often it is a large one. So after some failures in a row, more and more parts are
/// left out, and later the end of the bad place is looked for from behind.
pub(crate) fn read_patiently(count: usize, mut read: impl FnMut(usize) -> Result<Got>) -> Result<Vec<usize>> {
    let mut bad = Vec::new();
    let mut is_there = |i: usize, bad: &mut Vec<usize>| {
        let got = read(i)?;
        if got != Got::All {
            bad.push(i);
        }
        Ok::<bool, Error>(got != Got::Nothing)
    };
    let (mut next, mut failures, mut last_failure) = (0, 0, None);
    let mut left_out: Vec<Range<usize>> = Vec::new();
    loop {
        if next < count && !is_there(next, &mut bad)? {
            left_out.extend(last_failure.replace(next).map(|f| f + 1..next));
            failures += 1;
            next += 1 + if failures < MANY { 0 } else { 1 << (failures - MANY).min(12) };
            continue;
        }
        let from = last_failure.take().map_or(next, |f| f + 1);
        let mut to = next.min(count);
        while to > from {
            to -= 1;
            if !is_there(to, &mut bad)? {
                left_out.push(from..to);
                break;
            }
        }
        if next >= count {
            break;
        }
        failures = 0;
        next += 1;
    }
    // There can also be something good in the middle of what was left out, between two bad places.
    let enough = bad.len() + MANY;
    while bad.len() < enough {
        let Some(largest) = (0..left_out.len()).max_by_key(|&i| left_out[i].len()) else { break };
        let r = left_out.swap_remove(largest);
        if r.is_empty() {
            break;
        }
        let middle = r.start + r.len() / 2;
        let (mut from, mut to) = (middle, middle);
        if is_there(middle, &mut bad)? {
            while from > r.start && is_there(from - 1, &mut bad)? {
                from -= 1;
            }
            to += 1;
            while to < r.end && is_there(to, &mut bad)? {
                to += 1;
            }
            // The next one before the good ones is bad.
            from = from.saturating_sub(1).max(r.start);
        }
        left_out.push(r.start..from);
        left_out.push((to + 1).min(r.end)..r.end);
    }
    Ok(bad)
}

/// The name for a folder of which only the number is known.
pub(crate) fn folder_name(id: u64) -> String {
    format!("Folder {id}")
}

/// A set of numbers. Most of them are close to each other.
#[derive(Default)]
pub(crate) struct Numbers(HashMap<u64, Box<[u64; 64]>>);

impl Numbers {
    const PER_PAGE: u64 = 64 * 64;

    pub fn of(all: impl IntoIterator<Item = u64>) -> Numbers {
        let mut numbers = Numbers::default();
        all.into_iter().for_each(|n| numbers.insert(n));
        numbers
    }

    pub fn insert(&mut self, n: u64) {
        let page = self.0.entry(n / Self::PER_PAGE).or_insert_with(|| Box::new([0; 64]));
        page[(n % Self::PER_PAGE / 64) as usize] |= 1 << (n % 64);
    }

    pub fn len(&self) -> u64 {
        self.0.values().flat_map(|p| p.iter()).map(|w| u64::from(w.count_ones())).sum()
    }

    pub fn contains(&self, n: u64) -> bool {
        let page = self.0.get(&(n / Self::PER_PAGE));
        page.is_some_and(|p| p[(n % Self::PER_PAGE / 64) as usize] >> (n % 64) & 1 != 0)
    }

    /// All numbers up to a limit, in their order.
    pub fn below(&self, limit: u64) -> Vec<u64> {
        let mut all = self.without(&Numbers::default());
        all.truncate(all.partition_point(|&n| n < limit));
        all
    }

    /// All numbers that are not in the other set, in their order.
    pub fn without(&self, other: &Numbers) -> Vec<u64> {
        let mut out = Vec::new();
        for (page, bits) in &self.0 {
            let others = other.0.get(page);
            for (i, word) in bits.iter().enumerate() {
                let mut left = word & !others.map_or(0, |o| o[i]);
                while left != 0 {
                    out.push(page * Self::PER_PAGE + i as u64 * 64 + u64::from(left.trailing_zeros()));
                    left &= left - 1;
                }
            }
        }
        out.sort_unstable();
        out
    }
}

/// A part of a list that can still be read.
pub(crate) struct Leaf {
    pub num: u32,
    /// Its first and its last key.
    pub first: Vec<u8>,
    pub last: Vec<u8>,
    /// The leaves next to it, if it still knows them.
    pub previous: Option<u32>,
    pub next: Option<u32>,
    /// None of its records is missing.
    pub is_whole: bool,
}

impl Leaf {
    /// Without its head, a node does not know its neighbours.
    pub fn new(node: &Node, has_head: bool, keys: (Vec<u8>, Vec<u8>), is_whole: bool) -> Leaf {
        let link = |n: u32| has_head.then_some(n);
        let ((first, last), previous, next) = (keys, link(node.prev()), link(node.next()));
        Leaf { num: node.num, first, last, previous, next, is_whole }
    }

    pub fn is_connected(&self, next: &Leaf) -> bool {
        self.next == Some(next.num) || next.previous == Some(self.num)
    }
}

/// Whether nothing is missing between leaves in their order.
pub(crate) fn is_whole_chain(leaves: &[Leaf]) -> bool {
    let (Some(first), Some(last)) = (leaves.first(), leaves.last()) else { return false };
    let has_ends = first.previous == Some(0) && last.next == Some(0);
    has_ends && leaves.iter().all(|l| l.is_whole) && leaves.windows(2).all(|w| w[0].is_connected(&w[1]))
}

/// Reads all nodes of a list, as far as the disk can, and hands out what is there of each of them. Returns whether some
/// places are bad, and whether it is certain that all of the nodes are in use.
pub(crate) fn read_all(
    tree: &BTree,
    cache: &mut MetaCache,
    ask: &Ask,
    mut take: impl FnMut(Node, &[bool]),
) -> Result<(bool, bool)> {
    let used = tree.used_nodes(cache).map(|u| u.without(&Numbers::of([0])));
    let count = used.as_ref().map_or(tree.nodes_with_place().saturating_sub(1) as usize, Vec::len);
    let nth = |i: usize| used.as_ref().map_or(i as u32 + 1, |u| u[i] as u32);
    let mut unreadable = 0;
    let bad = read_patiently(count, |i| {
        ask.go_on()?;
        if !tree.has_place(nth(i)) {
            // Nobody knows where it is, but that says nothing about the disk.
            return Ok(Got::All);
        }
        let (node, parts, problem) = tree.read_parts(cache, nth(i));
        let is_there = parts.contains(&true);
        unreadable = if is_there { 0 } else { unreadable + 1 };
        match problem {
            Some(e) if unreadable >= SUSPICIOUS && !(ask.answers)() => return Err(e),
            // These come later.
            Some(_) => return Ok(if is_there { Got::Some } else { Got::Nothing }),
            None => take(node, &parts),
        }
        Ok(Got::All)
    })?;
    cache.begin_second_round();
    let mut has_bad_places = false;
    for i in bad {
        ask.go_on()?;
        let (node, parts, problem) = tree.read_parts(cache, nth(i));
        has_bad_places |= problem.is_some();
        take(node, &parts);
    }
    if has_bad_places {
        ask.is_still_there()?;
    }
    Ok((has_bad_places, used.is_some()))
}

/// How to find the right leaves if nobody knows which nodes are in use.
pub(crate) struct Choice<'a> {
    pub tree: &'a Header,
    /// Nodes that are something else.
    pub no_leaves: &'a Numbers,
    /// Leaves about files that have never been on this volume. They are from before it was formatted.
    pub impossible: &'a Numbers,
    /// A leaf only counts if it is connected with the others, at least through one that is lost.
    pub is_strict: bool,
}

impl Choice<'_> {
    /// Some of the leaves can be the remains of older lists, with files that were deleted long ago, or even from before the
    /// drive was formatted. The right ones are connected with each other. They are returned in their order. The second part is
    /// false if there were such remains, and one of them could still be among the others.
    pub fn of(&self, all: Vec<Leaf>, compare: impl Fn(&[u8], &[u8]) -> Ordering) -> (Vec<Leaf>, bool) {
        let index: HashMap<u32, usize> = all.iter().enumerate().map(|(i, l)| (l.num, i)).collect();
        // Every leaf knows both of its neighbours, unless this part of it is lost.
        let (mut after, mut before) = (vec![None; all.len()], vec![None; all.len()]);
        for (i, leaf) in all.iter().enumerate() {
            let neighbour = |n: Option<u32>| n.and_then(|n| index.get(&n).copied());
            for (a, b) in [(Some(i), neighbour(leaf.next)), (neighbour(leaf.previous), Some(i))] {
                let (Some(a), Some(b)) = (a, b) else { continue };
                let agree = all[a].next.is_none_or(|n| n == all[b].num) && all[b].previous.is_none_or(|n| n == all[a].num);
                let is_free = after[a].is_none() && before[b].is_none();
                if agree && is_free && compare(&all[a].last, &all[b].first).is_lt() {
                    (after[a], before[b]) = (Some(b), Some(a));
                }
            }
        }
        let mut chains: Vec<Vec<usize>> = (0..all.len())
            .filter(|&i| before[i].is_none())
            .map(|i| std::iter::successors(Some(i), |&i| after[i]).collect())
            .collect();
        let is_impossible = |c: &[usize]| c.iter().any(|&i| self.impossible.contains(all[i].num.into()));
        let ends = |c: &[usize]| (&all[c[0]], &all[c[c.len() - 1]]);
        // The only leaf of a list has no neighbours. But if others lead to it, there can also be zeros in the place of its
        // connections, because of a damage.
        let neighbours: HashSet<u32> = all.iter().flat_map(|l| [l.previous, l.next]).flatten().collect();
        let is_doubtful = |l: &Leaf| (l.previous, l.next) == (Some(0), Some(0)) && neighbours.contains(&l.num);
        let is_all = |c: &[usize]| {
            let (first, last) = ends(c);
            first.previous == Some(0) && last.next == Some(0) && !is_doubtful(first)
        };
        // The neighbours of a leftover are something else by now, or belong to others. An impossible connection says nothing.
        let is_over = |own: &Leaf, n: Option<u32>, back: fn(&Leaf) -> Option<u32>| {
            let is_other = |b: u32| b != own.num && b < self.tree.total_nodes;
            let has_other = |&i: &usize| !is_doubtful(&all[i]) && back(&all[i]).is_some_and(is_other);
            n.is_some_and(|n| index.get(&n).map_or(self.no_leaves.contains(n.into()), has_other))
        };
        let is_leftover = |c: &[usize]| {
            let (first, last) = ends(c);
            is_over(first, first.previous, |l| l.next) || is_over(last, last.next, |l| l.previous)
        };
        let is_named = |c: &[usize]| {
            let (first, last) = ends(c);
            self.tree.root != 0 && (first.num == self.tree.first_leaf || last.num == self.tree.last_leaf)
        };
        chains.sort_by_key(|c| std::cmp::Reverse((is_named(c), !is_impossible(c), is_all(c), !is_leftover(c), c.len())));
        let best = chains.first().map(|c| c[0]);
        if chains.first().is_some_and(|c| is_all(c)) {
            // Nothing can be missing in it.
            chains.truncate(1);
        }
        // Whatever reaches into something better is a leftover as well.
        let (mut kept, mut has_remains) = (Vec::<Vec<usize>>::new(), false);
        for c in chains {
            let (first, last) = ends(&c);
            let at = kept.partition_point(|k| compare(&ends(k).0.first, &first.first).is_lt());
            let is_behind = at == 0 || compare(&ends(&kept[at - 1]).1.last, &first.first).is_lt();
            let is_before = kept.get(at).is_none_or(|k| compare(&last.last, &ends(k).0.first).is_lt());
            if kept.is_empty() || is_behind && is_before && !is_leftover(&c) && !is_impossible(&c) {
                kept.insert(at, c);
            } else {
                has_remains = true;
            }
        }
        if let Some(at) = kept.iter().position(|c| Some(c[0]) == best).filter(|_| self.is_strict) {
            // The same lost leaf is next to both of them.
            let is_lost = |n: u32| n != 0 && !index.contains_key(&n) && !self.no_leaves.contains(n.into());
            let is_connected = |a: usize| {
                let (last, first) = (ends(&kept[a]).1.next, ends(&kept[a + 1]).0.previous);
                last.is_some_and(is_lost) && last == first
            };
            let from = (0..at).rev().take_while(|&a| is_connected(a)).last().unwrap_or(at);
            let to = (at..kept.len() - 1).take_while(|&a| is_connected(a)).last().map_or(at, |a| a + 1);
            kept = kept.drain(from..=to).collect();
        }
        let mut leaves: Vec<Option<Leaf>> = all.into_iter().map(Some).collect();
        (kept.into_iter().flatten().filter_map(|i| leaves[i].take()).collect(), !has_remains)
    }
}

/// What is in the good leaves.
#[derive(Default)]
struct Contents {
    /// Numbers of items with a proper record, of those with a second one, and of folders with something in them.
    items: Numbers,
    threads: Numbers,
    folders: Numbers,
    records: u64,
}

impl Contents {
    fn take(&mut self, leaf: &Node) {
        for (key, data) in leaf.pairs() {
            self.records += 1;
            if let Ok(rec) = Record::parse(data) {
                self.items.insert(rec.id().into());
                self.folders.insert(be32(key, 0).into());
            } else if let Ok(t) = Thread::parse(data) {
                self.threads.insert(be32(key, 0).into());
                self.folders.insert(t.parent.into());
            }
        }
    }
}

pub(crate) struct Rescue {
    /// All good leaves in their order.
    leaves: Vec<Leaf>,
    /// Leaves that are damaged themselves, with everything that is still good in them.
    mended: HashMap<u32, Node>,
    /// Items without a proper record in one of the leaves, by the number of their folder.
    others: HashMap<u32, Vec<Item>>,
    case_sensitive: bool,
    block_size: u32,
    /// Nothing is missing. Either only the way to the files was damaged, or it was a false alarm.
    pub is_complete: bool,
    /// The disk could not read all of the list.
    pub has_bad_places: bool,
    /// Numbers for the log, without any names.
    pub summary: String,
}

/// Length of the record at the start of these bytes, if they look like one from the list of files.
pub(crate) fn record_len(b: &[u8]) -> Option<usize> {
    let key = usize::from(be16(b.get(..2)?, 0));
    let name = usize::from(be16(b.get(6..8)?, 0));
    if key != 6 + 2 * name || name > 255 || be32(b, 2) == 0 {
        return None;
    }
    let data = b.get(2 + key..)?;
    let len = match be16(data.get(..2)?, 0) {
        REC_FOLDER if name > 0 => FOLDER_RECORD_SIZE,
        REC_FILE if name > 0 => FILE_RECORD_SIZE,
        REC_FOLDER_THREAD | REC_FILE_THREAD if name == 0 => 10 + 2 * usize::from(be16(data.get(8..10)?, 0)),
        _ => return None,
    };
    (data.len() >= len).then_some(2 + key + len)
}

/// Whether a record from a damaged leaf makes sense as a whole. If it could be that only its beginning is left, a file
/// must not look as if it was empty, and a folder has to have possible dates.
fn is_plausible(b: &[u8], can_be_cut: bool, block_size: u32) -> bool {
    /// The end of 1969. Many files are from the first day after that, because a program did not know the right date.
    const OLDEST: u32 = 2_082_844_800 - 86_400;
    let Ok((_, name)) = CatalogKey::parse(&b[2..]) else { return false };
    let data = &b[8 + 2 * name.len()..];
    let is_name = |n: &[u16]| String::from_utf16(n).is_ok_and(|n| !n.contains('\0') || n == PRIVATE_FILES);
    let Ok(rec) = Record::parse(data) else {
        return Thread::parse(data).is_ok_and(|t| t.parent != 0 && !t.name.is_empty() && is_name(&t.name));
    };
    let is_number = rec.id() >= ID_FIRST_USER || rec.id() == ID_ROOT;
    // Before Mac OS X, there was no mode.
    let is_kind = rec.mode() == 0 || rec.is_folder() == (rec.mode() & MODE_TYPE_MASK == MODE_DIR);
    if !is_name(&name) || !is_number || !is_kind {
        return false;
    }
    if rec.is_folder() {
        let dates = [rec.create_date(), rec.content_date(), rec.attribute_date(), rec.access_date()];
        return !can_be_cut || dates.iter().all(|&d| d == 0 || d >= OLDEST);
    }
    // The end of the record has the places of the contents, so nothing else has to be looked at.
    let is_fork = |f: &ForkData| {
        let used = f.extents.iter().take_while(|e| e.count > 0).count();
        let blocks: u64 = f.extents.iter().map(|e| u64::from(e.count)).sum();
        let has_all = blocks == f.blocks.into() || used == EXTENTS_PER_RECORD && blocks < f.blocks.into();
        has_all && f.extents[used..].iter().all(|e| e.count == 0) && f.size <= u64::from(f.blocks) * u64::from(block_size)
    };
    let forks = [ForkKind::Data, ForkKind::Resource].map(|k| rec.fork(k));
    let is_special = rec.is_compressed() || rec.is_file_hard_link() || rec.is_folder_hard_link();
    let has_something = is_special || forks.iter().any(|f| f.blocks > 0);
    forks.iter().all(is_fork) && (has_something || !can_be_cut)
}

/// Notes that nobody knows whether a file has a resource fork, because the place that says so was overwritten. The impossible
/// size leads to an error for everyone who asks. This record only exists in memory.
fn doubt_resource_fork(record: &mut [u8]) {
    let data = 2 + usize::from(be16(record, 0));
    let Ok(mut rec) = Record::parse(&record[data..]) else { return };
    // A link leads to another file, and compressed files are checked when somebody reads them.
    if !rec.is_folder() && !rec.is_symlink() && !rec.is_compressed() && rec.resource_size() == 0 {
        rec.set_fork(ForkKind::Resource, &ForkData { size: u64::MAX, ..ForkData::default() });
        record[data..][..rec.raw().len()].copy_from_slice(rec.raw());
    }
}

/// Whether the end of a name in this record was overwritten with zeros. If only something else in it is wrong, the item at
/// least still has its name.
fn is_cut((key, data): (&[u8], &[u8])) -> bool {
    let is_cut = |n: &[u16]| n.last() == Some(&0);
    let Ok((_, name)) = CatalogKey::parse(key) else { return true };
    is_cut(&name) || name.is_empty() && Thread::parse(data).is_ok_and(|t| is_cut(&t.name))
}

/// Whether there are only zeros from some place inside the last record on. Everything else is in order then, but a file
/// would look as if it was empty. Since Mac OS X, every file has a mode, and since 10.7 also a date when it was added to its
/// folder. If the record is only cut behind them, there is nothing that could tell. To be `sure`, all the others in the
/// leaf need to have a mode.
pub(crate) fn has_lost_its_end(leaf: &Node, sure: bool) -> bool {
    /// Where the mode and the date are in the data of a record, and the flag that says that there is a date.
    const MODE: Range<usize> = 42..44;
    const DATE_ADDED: Range<usize> = 68..72;
    const HAS_DATE_ADDED: u16 = 0x80;
    let last = leaf.place(leaf.len() - 1);
    let data = last.start + 2 + usize::from(be16(leaf.bytes(), last.start));
    let next_part = (data / Node::PART + 1) * Node::PART;
    if next_part >= last.end || be16(leaf.bytes(), data) != REC_FILE || leaf.bytes()[next_part..last.end].iter().any(|&b| b != 0) {
        return false;
    }
    if be16(leaf.bytes(), data + 2) & HAS_DATE_ADDED != 0 {
        return next_part < data + DATE_ADDED.end;
    }
    let is_item = |data: &[u8]| data.len() >= MODE.end && [REC_FILE, REC_FOLDER].contains(&be16(data, 0));
    let mut others = leaf.pairs().take(leaf.len() - 1).filter(|(_, d)| is_item(d)).peekable();
    let is_usual = others.peek().is_some() && others.all(|(_, d)| be16(&d[MODE], 0) != 0);
    next_part < data + MODE.end && (is_usual || !sure)
}

/// Finds the good records in a node that is damaged or could not be read completely. The second part is false if
/// there were others.
fn good_records(node: &Node, parts: &[bool], block_size: u32) -> (Vec<Vec<u8>>, bool) {
    let b = node.bytes();
    let parts_of = |r: &Range<usize>| r.start / Node::PART..r.end.div_ceil(Node::PART);
    let is_there = |r: &Range<usize>| parts[parts_of(r)].iter().all(|&p| p);
    // The end of a node says where its records are.
    let place = |i: usize| {
        let at = b.len().checked_sub(2 * (i + 1))?;
        is_there(&(at..at + 2)).then(|| usize::from(be16(b, at)))
    };
    let has_head = node.is_leaf();
    let count = if has_head {
        node.len()
    } else {
        // The last entry is the place behind the last record.
        let mut n = 0;
        while place(0) == Some(Node::HEAD) && place(n + 1).is_some_and(|p| Some(p) > place(n)) {
            n += 1;
        }
        n
    };
    let end = b.len().saturating_sub(2 * (count + 1));
    let record = |at: usize| {
        let r = at..at + record_len(b.get(at..end)?)?;
        (at >= Node::HEAD && is_there(&r)).then_some(r)
    };
    // Records follow each other without a gap.
    let from_the_end = |i: usize| record(place(i)?).filter(|r| place(i + 1).is_none_or(|next| next == r.end));
    let mut found: BTreeSet<(usize, usize)> = (0..count).filter_map(from_the_end).map(|r| (r.start, r.end)).collect();
    // So the first ones can also be found without knowing their places.
    let mut at = Node::HEAD;
    for _ in 0..if has_head { count } else { 0 } {
        let Some(len) = b.get(at..end).and_then(record_len) else { break };
        found.extend(record(at).map(|r| (r.start, r.end)));
        at += len;
    }
    // If the disk did not say which parts are bad, those in which a record begins are good. A record can also reach into
    // another one, and then the rest of it has to be looked at.
    let is_known = !parts.iter().all(|&p| p);
    let good: BTreeSet<usize> = found.iter().map(|(start, _)| start / Node::PART).collect();
    let is_good = |r: &Range<usize>| {
        is_known || is_plausible(&b[r.clone()], parts_of(r).any(|p| !good.contains(&p)), block_size)
    };
    let (mut out, mut end_of_last) = (Vec::new(), 0);
    for (start, end) in found {
        if start >= end_of_last && is_good(&(start..end)) {
            end_of_last = end;
            let mut record = b[start..end].to_vec();
            // The size of the resource fork is so far in front of the end of a file. If it is in a part in which nothing
            // begins and this record has only zeros, there may have been one.
            let size = end.saturating_sub(FORK_SIZE).max(start)..end.saturating_sub(FORK_SIZE - 8).max(start);
            let is_lost = |p: usize| {
                let part = p * Node::PART..(p + 1) * Node::PART;
                !good.contains(&p) && b[start.max(part.start)..end.min(part.end)].iter().all(|&b| b == 0)
            };
            if !is_known && parts_of(&size).any(is_lost) {
                doubt_resource_fork(&mut record);
            }
            out.push(record);
        }
    }
    let is_whole = has_head && out.len() == count;
    (out, is_whole)
}

/// An item of which only the second record is left. A folder is as good as before, but where the contents of a file
/// are is not known any more. See [`Record::parse`] for the number 0.
fn restored(id: u32, t: Thread) -> Item {
    let rec = if t.folder { Record::new(true, id, 0) } else { Record::new(false, 0, 0) };
    Item { parent: t.parent, name: t.name, rec, link: None }
}

/// Compares two keys from the list of files.
fn compare(a: &[u8], b: &[u8], case_sensitive: bool) -> Ordering {
    be32(a, 0).cmp(&be32(b, 0)).then_with(|| {
        let name = CatalogKey::parse(a).map_or(Vec::new(), |k| k.1);
        CatalogKey::new(be32(a, 0), &name, case_sensitive).compare(b).unwrap_or(Ordering::Equal)
    })
}

impl Rescue {
    /// Reads the whole list. `unused` is the first number that no file or folder has ever had.
    pub fn new(tree: &BTree, cache: &mut MetaCache, case_sensitive: bool, unused: u32, ask: &Ask) -> Result<Rescue> {
        cache.remember_bad_pages(true);
        let r = ask.searching.during(|| Rescue::find(tree, cache, case_sensitive, unused, ask));
        cache.remember_bad_pages(false);
        r
    }

    fn find(tree: &BTree, cache: &mut MetaCache, case_sensitive: bool, unused: u32, ask: &Ask) -> Result<Rescue> {
        let mut r = Rescue {
            leaves: Vec::new(),
            mended: HashMap::new(),
            others: HashMap::new(),
            case_sensitive,
            block_size: tree.block_size(),
            is_complete: false,
            has_bad_places: false,
            summary: String::new(),
        };
        let (mut found, mut no_leaves, mut impossible) = (Contents::default(), Numbers::default(), Numbers::default());
        let (has_bad_places, is_certain) = read_all(tree, cache, ask, |node, parts| {
            if node.is_no_leaf() {
                no_leaves.insert(node.num.into());
            } else if let Some(node) = r.take(node, parts) {
                found.take(&node);
                if node.pairs().any(|(key, data)| be32(key, 0).max(Record::parse(data).map_or(0, |r| r.id())) >= unused) {
                    impossible.insert(node.num.into());
                }
            }
        })?;
        r.has_bad_places = has_bad_places;
        if r.leaves.is_empty() {
            return Err(Error::corrupt("nothing is left of the list of files"));
        }
        if is_certain {
            let strays = r.sort();
            r.take_in(tree, cache, strays, &found.items);
        } else {
            let all = std::mem::take(&mut r.leaves);
            let count = all.len();
            let choice = Choice { tree: &tree.hdr, no_leaves: &no_leaves, impossible: &impossible, is_strict: false };
            r.leaves = choice.of(all, |a, b| compare(a, b, case_sensitive)).0;
            if r.leaves.len() < count {
                found = Contents::default();
                for i in 0..r.leaves.len() {
                    found.take(&r.node(tree, cache, r.leaves[i].num)?);
                }
            }
        }
        for id in found.threads.without(&found.items) {
            if let Ok(Some((_, data))) = r.get(tree, cache, &CatalogKey::thread(id as u32))
                && let Ok(t) = Thread::parse(&data)
            {
                r.add(id as u32, t);
            }
        }
        let records = found.records;
        r.collect_the_rest(&found.folders, found.items);
        r.is_complete = r.others.is_empty() && (is_whole_chain(&r.leaves) || records == u64::from(tree.hdr.leaf_records));
        r.leaves.iter_mut().for_each(|l| l.last = Vec::new());
        let (good, mended, wanted) = (r.leaves.len(), r.mended.len(), tree.hdr.leaf_records);
        let put_back = r.others.values().map(|l| l.len()).sum::<usize>();
        r.summary = format!("{good} leaves, {mended} of them mended, {records} of {wanted} records, {put_back} items put back");
        Ok(r)
    }

    /// Takes in a leaf, as far as it is good.
    fn take(&mut self, node: Node, parts: &[bool]) -> Option<Node> {
        let has_head = parts[0] && node.is_leaf();
        let (node, is_whole) = self.mend(node, parts)?;
        let mut keys = node.pairs().map(|(k, _)| k.to_vec());
        let first = keys.next()?;
        let last = keys.next_back().unwrap_or_else(|| first.clone());
        drop(keys);
        self.leaves.push(Leaf::new(&node, has_head, (first, last), is_whole));
        Some(node)
    }

    fn key(&self, parent: u32, name: &[u16]) -> CatalogKey {
        CatalogKey::new(parent, name, self.case_sensitive)
    }

    fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
        compare(a, b, self.case_sensitive)
    }

    /// Returns a leaf the way it can be used, and whether all of it is there. Nothing if nothing in it is good.
    fn mend(&mut self, node: Node, parts: &[bool]) -> Option<(Node, bool)> {
        if parts.iter().all(|&p| p) && self.is_in_order(&node) && !node.pairs().any(is_cut) && !has_lost_its_end(&node, false) {
            return Some((node, true));
        }
        let (mut records, is_whole) = good_records(&node, parts, self.block_size);
        records.sort_by(|a, b| self.compare(&a[2..], &b[2..]));
        records.dedup_by(|a, b| self.compare(&a[2..], &b[2..]).is_eq());
        let good = node.with_records(&records)?;
        self.mended.insert(good.num, good.clone());
        Some((good, is_whole))
    }

    fn is_in_order(&self, node: &Node) -> bool {
        if !node.is_leaf() || node.check().is_err() {
            return false;
        }
        let mut before: Option<&[u8]> = None;
        (0..node.len()).all(|i| {
            let Some(key) = node.key(i).ok().filter(|k| CatalogKey::parse(k).is_ok()) else { return false };
            before.replace(key).is_none_or(|b| self.compare(b, key) == Ordering::Less)
        })
    }

    /// Brings the leaves into their order. Those that do not fit between the others are returned.
    fn sort(&mut self) -> Vec<Leaf> {
        let mut all = std::mem::take(&mut self.leaves);
        all.sort_by(|a, b| self.compare(&a.first, &b.first));
        let (mut kept, mut strays) = (Vec::<Leaf>::new(), Vec::new());
        for leaf in all {
            let mut fits = true;
            while let Some(before) = kept.last()
                && self.compare(&before.last, &leaf.first) != Ordering::Less
            {
                // If one of them reaches over the other, it has a wrong key.
                fits = self.compare(&before.last, &leaf.last) == Ordering::Greater;
                if !fits {
                    break;
                }
                strays.extend(kept.pop());
            }
            if fits { kept.push(leaf) } else { strays.push(leaf) }
        }
        self.leaves = kept;
        strays
    }

    /// Everything that is only in leaves without a place still counts.
    fn take_in(&mut self, tree: &BTree, cache: &mut MetaCache, strays: Vec<Leaf>, items: &Numbers) {
        for leaf in strays {
            let Ok(node) = self.node(tree, cache, leaf.num) else { continue };
            for (key, data) in node.pairs() {
                let Ok((parent, name)) = CatalogKey::parse(key) else { continue };
                if let Ok(rec) = Record::parse(data) {
                    let there = self.get(tree, cache, &self.key(parent, &name)).ok().flatten();
                    let is_same = there.and_then(|(_, d)| Record::parse(&d).ok()).is_some_and(|r| r.id() == rec.id());
                    if !is_same {
                        self.others.entry(parent).or_default().push(Item { parent, name, rec, link: None });
                    }
                } else if let Some(t) = Thread::parse(data).ok().filter(|_| !items.contains(parent.into())) {
                    self.add(parent, t);
                }
            }
        }
    }

    fn add(&mut self, id: u32, t: Thread) {
        // The top folder is where it always is.
        if id != ID_ROOT && !t.name.is_empty() {
            self.others.entry(t.parent).or_default().push(restored(id, t));
        }
    }

    /// Some folders still have their contents, but nobody knows any more where they were.
    fn collect_the_rest(&mut self, folders: &Numbers, mut placed: Numbers) {
        [0, ID_ROOT_PARENT, ID_ROOT, LOST].into_iter().for_each(|id| placed.insert(id.into()));
        self.others.values().flatten().for_each(|i| placed.insert(i.rec.id().into()));
        let folder = |parent: u32, name: &str, id: u32| Item { parent, name: name.encode_utf16().collect(), ..Item::folder(id) };
        let lost: Vec<Item> =
            folders.without(&placed).into_iter().map(|id| folder(LOST, &folder_name(id), id as u32)).collect();
        if !lost.is_empty() {
            self.others.insert(LOST, lost);
            self.others.entry(ID_ROOT).or_default().push(folder(ID_ROOT, LOST_NAME, LOST));
        }
    }

    /// See [`Volume::rest_of_files`](crate::volume::Volume::rest_of_files).
    pub fn rest(&self, tree: &BTree) -> (Vec<u32>, Vec<Item>) {
        let mut leaves: Vec<u32> = self.leaves.iter().map(|l| l.num).collect();
        leaves.sort_unstable_by_key(|&num| tree.place(num));
        (leaves, self.others.values().flatten().cloned().collect())
    }

    pub fn node(&self, tree: &BTree, cache: &mut MetaCache, num: u32) -> Result<Node> {
        if let Some(n) = self.mended.get(&num) {
            return Ok(n.clone());
        }
        let n = tree.read_node(cache, num)?;
        // Some disks do not always answer the same.
        let is_same = n.is_leaf() && (0..n.len()).all(|i| n.key(i).and_then(CatalogKey::raw_name).is_ok());
        if is_same { Ok(n) } else { Err(Error::corrupt("the list of files has changed")) }
    }

    /// Number of leaves that begin with this key or with one before it.
    fn position(&self, key: &CatalogKey) -> usize {
        self.leaves.partition_point(|l| key.compare(&l.first).is_ok_and(|o| o != Ordering::Less))
    }

    /// The record with exactly this key, and the key as it is stored.
    pub fn get(&self, tree: &BTree, cache: &mut MetaCache, key: &CatalogKey) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let Some(i) = self.position(key).checked_sub(1) else { return Ok(None) };
        let node = self.node(tree, cache, self.leaves[i].num)?;
        let (at, is_exact) = tree.search(&node, key)?;
        Ok(at.filter(|_| is_exact).and_then(|i| node.pairs().nth(i)).map(|(k, d)| (k.to_vec(), d.to_vec())))
    }

    /// An item without a proper record in the list.
    pub fn other(&self, key: &CatalogKey) -> Option<Item> {
        let is_same = |i: &&Item| key.compare(&self.key(i.parent, &i.name).encode()[2..]).is_ok_and(Ordering::is_eq);
        self.others.get(&key.parent)?.iter().find(is_same).cloned()
    }

    /// Everything that is left of a folder. The second part is false if something may be missing.
    pub fn list(&self, tree: &BTree, cache: &mut MetaCache, folder: u32) -> (Vec<Item>, bool) {
        if folder == LOST {
            return (self.others.get(&LOST).cloned().unwrap_or_default(), true);
        }
        let (mut out, mut is_whole) = (Vec::new(), false);
        let from = self.position(&CatalogKey::thread(folder)).saturating_sub(1);
        let mut before: Option<&Leaf> = None;
        let mut has_end = false;
        for leaf in &self.leaves[from..] {
            is_whole &= before.is_none_or(|b| b.is_connected(leaf));
            before = Some(leaf);
            let Ok(node) = self.node(tree, cache, leaf.num) else {
                is_whole = false;
                continue;
            };
            is_whole &= leaf.is_whole;
            for (key, data) in node.pairs().filter(|(k, _)| be32(k, 0) >= folder) {
                has_end = be32(key, 0) > folder;
                if has_end {
                    break;
                }
                match CatalogKey::parse(key) {
                    // The contents of a folder begin with its own second record.
                    Ok((_, name)) if name.is_empty() => is_whole = leaf.is_whole,
                    Ok((parent, name)) => {
                        let rec = Record::parse(data).unwrap_or_else(|_| Record::new(false, 0, 0));
                        out.push(Item { parent, name, rec, link: None });
                    }
                    Err(_) => is_whole = false,
                }
            }
            if has_end {
                break;
            }
        }
        is_whole &= has_end || before.is_some_and(|l| l.next == Some(0));
        self.add_others(folder, &mut out);
        (out, is_whole)
    }

    fn add_others(&self, folder: u32, list: &mut Vec<Item>) {
        let Some(others) = self.others.get(&folder) else { return };
        let names: HashMap<Vec<u16>, usize> = list.iter().enumerate().map(|(i, item)| (item.name.clone(), i)).collect();
        for other in others {
            match names.get(&other.name) {
                // The name was still there, but nothing else.
                Some(&i) if list[i].rec.id() == 0 => list[i] = other.clone(),
                // Something else has this name now.
                Some(_) if other.rec.id() == 0 => {}
                _ => list.push(other.clone()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How often a part is read, for a disk with bad places.
    fn reads(count: usize, bad: &[Range<usize>]) -> Vec<usize> {
        let mut reads = vec![0; count];
        let is_bad = |i: usize| bad.iter().any(|b| b.contains(&i));
        let found = read_patiently(count, |i| {
            reads[i] += 1;
            Ok(if is_bad(i) { Got::Nothing } else { Got::All })
        })
        .unwrap();
        assert!(found.iter().all(|&i| is_bad(i)));
        assert_eq!(found.len(), (0..count).filter(|&i| is_bad(i) && reads[i] > 0).count());
        reads
    }

    #[test]
    fn large_bad_places_do_not_take_forever() {
        for (count, bad) in [
            (0, vec![]),
            (1, vec![0..1]),
            (100, vec![]),
            (100, vec![3..4, 5..8, 99..100]),
            (100, vec![0..100]),
            (3000, vec![200..2000, 2500..2517]),
            (20_000, vec![1..19_999]),
            (5000, vec![0..40, 60..4990]),
            (5000, vec![100..5000]),
            (20_000, vec![0..5000, 5500..20_000]),
            (60_000, vec![100..20_000, 22_200..40_000, 42_200..59_990]),
        ] {
            let reads = reads(count, &bad);
            let is_bad = |i: usize| bad.iter().any(|b| b.contains(&i));
            assert!(reads.iter().all(|&n| n < 2), "nothing is read twice: {count} {bad:?}");
            let failures = (0..count).filter(|&i| is_bad(i) && reads[i] > 0).count();
            assert!(failures <= 36 * bad.len() + 2 * MANY, "{failures} failures: {count} {bad:?}");
            // Everything between two bad places is there, unless it is much smaller than they are.
            assert_eq!((0..count).find(|&i| !is_bad(i) && reads[i] == 0), None, "{count} {bad:?}");
        }
    }

    #[test]
    fn a_second_round_for_a_few_bad_places() {
        let mut places = BadPlaces::default();
        (0..5).for_each(|p| places.note(p));
        assert!(places.is_hopeless(3) && !places.is_hopeless(7));
        places.begin_second_round();
        assert!(!places.is_hopeless(3));
        places.note(3);
        assert!(places.is_hopeless(3) && !places.is_hopeless(4));
        places.begin_second_round();
        assert!(places.is_hopeless(3) && !places.is_hopeless(4));
        (5..5 + MANY as u64).for_each(|p| places.note(p));
        places.begin_second_round();
        assert!(places.is_hopeless(4) && !places.is_hopeless(1000));
    }

    #[test]
    fn numbers_far_apart() {
        let all = [0, 1, 63, 64, 4095, 4096, 1_000_000, u64::MAX];
        let (mut a, mut b) = (Numbers::default(), Numbers::default());
        all.iter().for_each(|&n| a.insert(n));
        assert!(all.iter().all(|&n| a.contains(n)) && ![2, 62, 65, 4097, 999_999].iter().any(|&n| a.contains(n)));
        [1, 64, 4096, 5000].iter().for_each(|&n| b.insert(n));
        assert_eq!(a.without(&b), [0, 63, 4095, 1_000_000, u64::MAX]);
    }
}
