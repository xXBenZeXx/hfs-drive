//! What is left of a damaged list of pieces on an HFS+ volume.
//!
//! A large file can lie on the disk in many pieces. Where the first eight of them are is in the list of files. All others
//! are in a list of their own, which is a tree as well. If a part of it is damaged, the other parts are still right. Every
//! entry says which file it belongs to and where in the file its pieces begin, so only a part of that file is lost.

use crate::btree::{BTree, ExtentKey, ForkMap, Node, expected_blocks};
use crate::bytes::*;
use crate::cache::MetaCache;
use crate::error::Result;
use crate::format::*;
use crate::rescue::{Ask, Choice, Leaf, Numbers, is_whole_chain, read_all};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

/// Length of the key of an entry, and of all of it. All of them are the same.
const KEY: usize = 12;
const ENTRY: usize = KEY + EXTENT_RECORD_SIZE;

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    /// The file, which of its contents, and where in them the pieces begin, in blocks. The list is sorted by that.
    place: (u32, bool, u32),
    pieces: ExtentRecord,
    /// It cannot have been damaged. If this is not certain, its end has to be where the next entry begins.
    is_sure: bool,
    /// Nothing can be missing between this entry and the next one.
    is_followed: bool,
}

impl Entry {
    fn parse(b: &[u8], blocks: u32) -> Option<Entry> {
        let key = ExtentKey::parse(&b[2..KEY]).ok()?;
        let is_key = be16(b, 0) as usize == KEY - 2 && [0, 0xFF].contains(&b[2]) && key.file != 0;
        let pieces = parse_extents(&b[KEY..]);
        let used = pieces.iter().take_while(|e| e.count > 0).count();
        let exists = |e: &Extent| e.start.checked_add(e.count).is_some_and(|end| end <= blocks);
        let is_possible = used > 0 && pieces[..used].iter().all(exists) && pieces[used..].iter().all(|e| e.count == 0);
        let place = (key.file, key.kind == ForkKind::Resource, key.at);
        let e = Entry { place, pieces, is_sure: false, is_followed: false };
        (is_key && is_possible && e.end() <= u32::MAX.into()).then_some(e)
    }

    /// Where the next pieces of the same file begin.
    fn end(&self) -> u64 {
        u64::from(self.place.2) + self.pieces.iter().map(|e| u64::from(e.count)).sum::<u64>()
    }

    fn key(&self) -> Vec<u8> {
        let (file, is_resource, at) = self.place;
        let mut out = vec![if is_resource { 0xFF } else { 0 }, 0];
        out.extend(file.to_be_bytes());
        out.extend(at.to_be_bytes());
        out
    }
}

fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let place = |k: &[u8]| ExtentKey::parse(k).map_or((0, false, 0), |k| (k.file, k.kind == ForkKind::Resource, k.at));
    place(a).cmp(&place(b))
}

/// What a part of a node looks like.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Good,
    /// Nothing in it can be checked.
    Unknown,
    /// It has something that is no entry.
    Bad,
}

/// The good entries in a node, and whether that is all there was. `blocks` is the size of the volume.
fn entries(node: &Node, parts: &[bool], blocks: u32) -> (Vec<Entry>, bool) {
    let b = node.bytes();
    let is_empty = |r: Range<usize>| b[r].iter().all(|&b| b == 0);
    // Every entry has its place in the last part of the node.
    let room = (b.len() - Node::HEAD - 2) / (ENTRY + 2);
    let has_head = parts[0] && node.is_leaf() && node.len() <= room;
    let count = if has_head { node.len() } else { room };
    let parts_of = |r: &Range<usize>| r.start / Node::PART..r.end.div_ceil(Node::PART);
    let places = (0..count).map(|i| Node::HEAD + i * ENTRY).map(|at| at..at + ENTRY);
    let mut looks = vec![Part::Unknown; parts.len()];
    let mut out: Vec<(Range<usize>, Entry)> = Vec::new();
    for r in places.filter(|r| parts[parts_of(r)].iter().all(|&p| p)) {
        if !has_head && is_empty(r.clone()) {
            continue;
        }
        let entry = Entry::parse(&b[r.clone()], blocks);
        // An entry can reach into the next part. If the others in the first one are good, it is broken there.
        let is_next = entry.is_none() && looks[r.start / Node::PART] == Part::Good;
        let part = &mut looks[if is_next { r.end - 1 } else { r.start } / Node::PART];
        *part = if entry.is_none() || *part == Part::Bad { Part::Bad } else { Part::Good };
        out.extend(entry.map(|e| (r, e)));
    }
    let is_in_order = out.windows(2).all(|w| w[0].1.place < w[1].1.place);
    let is_all_there = parts.iter().all(|&p| p);
    let is_whole = has_head && is_all_there && is_in_order && out.len() == count && node.check().is_ok();
    if has_head {
        // The last entry can reach into a part in which no other one begins. Behind it, there are only zeros.
        let (end, last) = (Node::HEAD + count * ENTRY, (Node::HEAD + count * ENTRY - 1) / Node::PART);
        if looks[last] == Part::Unknown && is_empty(end..((last + 1) * Node::PART).min(b.len() - 2 * (count + 1))) {
            looks[last] = Part::Good;
        }
    }
    let of = |r: &Range<usize>| looks[parts_of(r)].iter().copied();
    out.retain(|(r, _)| of(r).all(|p| p != Part::Bad));
    // If the disk says which parts are bad, all others are right.
    let is_sure = |r: &Range<usize>| has_head && is_in_order && (!is_all_there || of(r).all(|p| p == Part::Good));
    let is_followed = |i: usize| out.get(i + 1).is_some_and(|n| n.0.start == out[i].0.end);
    let more = out.iter().enumerate().map(|(i, (r, e))| Entry { is_sure: is_sure(r), is_followed: is_followed(i), ..e.clone() });
    (more.collect(), is_whole)
}

/// Whether two of the entries claim the same place on the volume.
fn have_common_blocks(all: &[Entry]) -> bool {
    let pieces = all.iter().flat_map(|e| e.pieces.iter().take_while(|p| p.count > 0));
    let mut places: Vec<(u32, u32)> = pieces.map(|p| (p.start, p.start + p.count)).collect();
    places.sort_unstable();
    places.windows(2).any(|w| w[1].0 < w[0].1)
}

pub(crate) struct Pieces {
    /// Everything that is left, in the order of the list.
    all: Vec<Entry>,
    /// Size of the volume, and of a block.
    blocks: u32,
    block_size: u32,
    /// Everybody knows which parts of the list are in use. Otherwise there can be entries from older lists.
    is_certain: bool,
    /// Nothing is missing. Either only the way to the entries was damaged, or it was a false alarm.
    pub is_complete: bool,
    /// The disk could not read all of the list.
    pub has_bad_places: bool,
    /// Numbers for the log.
    pub summary: String,
}

impl Pieces {
    /// Reads the whole list. `blocks` is the size of the volume, and `unused` the first number that no file has ever had.
    pub fn new(tree: &BTree, cache: &mut MetaCache, blocks: u32, unused: u32, ask: &Ask) -> Result<Pieces> {
        cache.remember_bad_pages(true);
        let r = ask.searching.during(|| Pieces::find(tree, cache, blocks, unused, ask));
        cache.remember_bad_pages(false);
        r
    }

    fn find(tree: &BTree, cache: &mut MetaCache, blocks: u32, unused: u32, ask: &Ask) -> Result<Pieces> {
        let without_header;
        let mut tree = tree;
        if !tree.has_header() {
            let is_right = |n: &Node| entries(n, &vec![true; n.bytes().len() / Node::PART], blocks).1;
            if let Some((found, _)) = tree.with_size_of_nodes(cache, is_right) {
                without_header = found;
                tree = &without_header;
            }
        }
        let (mut leaves, mut contents) = (Vec::new(), HashMap::new());
        let (mut no_leaves, mut impossible) = (Numbers::default(), Numbers::default());
        let (has_bad_places, is_certain) = read_all(tree, cache, ask, |node, parts| {
            if node.is_no_leaf() {
                no_leaves.insert(node.num.into());
                return;
            }
            let (list, is_whole) = entries(&node, parts, blocks);
            if let (Some(first), Some(last)) = (list.iter().min_by_key(|e| e.place), list.iter().max_by_key(|e| e.place)) {
                if last.place.0 >= unused {
                    impossible.insert(node.num.into());
                }
                let has_head = parts[0] && node.is_leaf();
                leaves.push(Leaf::new(&node, has_head, (first.key(), last.key()), is_whole));
                contents.insert(node.num, list);
            }
        })?;
        let mut is_right = true;
        if is_certain {
            leaves.sort_by(|a, b| compare(&a.first, &b.first));
        } else {
            let choice = Choice { tree: &tree.hdr, no_leaves: &no_leaves, impossible: &impossible, is_strict: true };
            (leaves, is_right) = choice.of(leaves, compare);
        }
        let mut all: Vec<Entry> = Vec::new();
        for (i, leaf) in leaves.iter().enumerate() {
            all.extend(contents.remove(&leaf.num).into_iter().flatten());
            let is_next = |n: &Leaf| n.is_whole && leaf.is_connected(n);
            let is_followed = leaf.is_whole && leaves.get(i + 1).map_or(leaf.next == Some(0), is_next);
            all.last_mut().into_iter().for_each(|e| e.is_followed = is_followed);
        }
        for i in 1..all.len() {
            let (e, next) = (&all[i - 1], &all[i]);
            let is_same = (e.place.0, e.place.1) == (next.place.0, next.place.1);
            if e.is_followed && is_same && e.end() != next.place.2.into() {
                // One of its numbers is wrong, and then the places are not right either.
                all[i - 1].is_sure = false;
            }
        }
        if !is_certain && !is_whole_chain(&leaves) {
            // An entry from an older list would lead to the contents of other files. If there is any sign of one, none of them
            // counts, because nobody can tell which one it is.
            is_right &= !have_common_blocks(&all);
            all.retain(|_| is_right);
        }
        all.sort_by_key(|e| (e.place, !e.is_sure));
        // If two of them say different things about the same place, nobody knows which one is right.
        let is_same = |a: &Entry, b: &Entry| a.place == b.place;
        let contradicts = |g: &[Entry]| g.iter().any(|e| e.is_sure == g[0].is_sure && e.pieces != g[0].pieces);
        let is_clear = all.chunk_by(is_same).all(|g| g.len() == 1);
        let mut clear: Vec<Entry> = Vec::new();
        for g in all.chunk_by(is_same) {
            if contradicts(g) {
                clear.last_mut().into_iter().for_each(|e| e.is_followed = false);
            } else {
                clear.push(g[0].clone());
            }
        }
        let all = clear;
        let (count, wanted) = (all.len(), tree.hdr.leaf_records);
        let has_all = is_whole_chain(&leaves) || tree.has_header() && is_certain && count == wanted as usize;
        let summary = format!("{} leaves with {count} of {wanted} lists of pieces", leaves.len());
        let block_size = tree.block_size();
        Ok(Pieces { all, blocks, block_size, is_certain, is_complete: has_all && is_clear, has_bad_places, summary })
    }

    /// Where the contents of a file are, as far as anybody knows. `d` is what the list of files says about them. The places
    /// of lost pieces stay empty. The second part is false if something in the list does not fit together.
    pub fn map(&self, id: u32, kind: ForkKind, d: &ForkData) -> (ForkMap, bool) {
        let mut m = ForkMap::possible(d, self.blocks);
        let mut fits = m.runs.len() == d.extents.iter().take_while(|e| e.count != 0).count();
        let of_file = |e: &&Entry| (e.place.0, e.place.1) == (id, kind == ForkKind::Resource);
        let from = self.all.partition_point(|e| e.place < (id, kind == ForkKind::Resource, m.mapped()));
        let list: Vec<&Entry> = self.all[from..].iter().take_while(of_file).collect();
        let (least, most) = expected_blocks(d, self.block_size);
        // An older list can have entries for the same number. The right ones lead to the end of the file without a gap.
        let follow = |at: u64, e: &&Entry| (at == e.place.2.into()).then(|| e.end());
        if !self.is_certain && list.iter().try_fold(m.mapped().into(), follow) != Some(d.blocks.into()) {
            return (m, fits && list.is_empty());
        }
        for (i, e) in list.iter().enumerate() {
            // Between two entries, or behind the last one, others can be missing. But one next to a damaged place could be damaged
            // itself. Then its end is not where the next one begins.
            let next = list[i + 1..].iter().find(|n| n.is_sure || !e.is_sure).map(|n| u64::from(n.place.2));
            let goal = next.unwrap_or(most.into());
            let is_short = next.is_none() && e.is_followed && e.end() < least.into();
            let is_right = e.end() == goal || e.is_sure && e.end() < goal && !is_short;
            fits &= is_right && e.place.2 == m.mapped();
            if is_right && e.place.2 >= m.mapped() {
                m.push_at(e.place.2, &e.pieces);
            }
        }
        (m, fits)
    }
}
