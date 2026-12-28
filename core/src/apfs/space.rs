//! Which blocks of a container are free.
//!
//! Every block has a bit that tells whether it is in use. The bits for 128 MB fill one block, and
//! lists say where those blocks are and how much is free. Bits and lists never change in place
//! either. New versions of them come from a pool of their own.
//!
//! Blocks that are not needed any more first go to a queue, because the state of the container that
//! is on the disk still refers to them.

use super::blocks::{Block, Blocks, HEADER, checksum, kind};
use super::edit::Shape;
use super::ranges::Ranges;
use super::tree::{ObjectMap, Tree};
use crate::bytes::*;
use crate::error::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

// Positions in the object that describes the space. Two devices would be possible, but the second
// one only exists on a Fusion Drive.
const BLOCK_SIZE: usize = 32;
const CHUNK_BLOCKS: usize = 36;
const LIST_CHUNKS: usize = 40;
const GROUP_LISTS: usize = 44;
const COUNT: usize = 48;
const CHUNKS: usize = 56;
const LISTS: usize = 64;
const GROUPS: usize = 68;
const FREE: usize = 72;
const PLACES: usize = 80;
const SECOND_COUNT: usize = 96;
const POOL_COUNT: usize = 152;
const POOL_MAPS: usize = 160;
const RING_COUNT: usize = 164;
const RING: usize = 168;
const POOL: usize = 176;
const RESERVED_BY_VOLUMES: usize = 184;
/// The queues of the pool and of everything else, 40 bytes each.
const QUEUES: usize = 200;
const RING_HEAD: usize = 320;
const RING_TAIL: usize = 322;
const RING_CHANGES: usize = 324;
const RING_CURRENT: usize = 328;
const RING_NEXT: usize = 332;

/// Start and size of the entries in a list of chunks.
const ENTRIES: usize = 40;
const ENTRY: usize = 32;
/// Blocks and free blocks of a chunk only use this part of their field.
const COUNT_MASK: u32 = 0xF_FFFF;
/// A place in the ring that does not wait for its turn.
const NOT_FREE: u16 = 0xFFFF;

/// How many changes ago something has to be freed before it is used again. One would be enough. But
/// if the latest state gets damaged, a Mac can still go back to an older one.
const PATIENCE: u64 = 4;
/// The same for the pool, which has exactly enough space for this.
const POOL_PATIENCE: u64 = 2;
/// How many gaps to compare at most, for containers that are full of small ones, and in how many
/// different chunks. Their bits have to be read from the disk.
const MAX_GAPS: u32 = 2000;
const MAX_CHUNKS: u32 = 64;

fn damaged(what: &str) -> Error {
    Error::Corrupt(format!("space manager: {what}"))
}

/// First bit from `from` up to `end` that is set (or not), `end` if there is none.
fn find_bit(bits: &[u8], from: u64, end: u64, set: bool) -> u64 {
    let flip = if set { 0 } else { !0 };
    let mut at = from;
    while at < end {
        let word = (le64(bits, at as usize / 64 * 8) ^ flip) >> (at % 64);
        if word != 0 {
            return (at + u64::from(word.trailing_zeros())).min(end);
        }
        at = (at / 64 + 1) * 64;
    }
    end
}

/// Sets bits, or clears them. Returns false if one of them already was like that.
fn set_bits(bits: &mut [u8], from: u64, end: u64, on: bool) -> bool {
    if find_bit(bits, from, end, on) != end {
        return false;
    }
    for at in (from / 8)..end.div_ceil(8) {
        let (first, last) = (from.max(at * 8) % 8, (end - at * 8).min(8));
        let mask = (0xFFu16 << first & !(0xFFFF << last)) as u8;
        bits[at as usize] = if on { bits[at as usize] | mask } else { bits[at as usize] & !mask };
    }
    true
}

/// Size of the keys and values in a queue.
const QUEUED: (usize, usize) = (16, 8);

/// Blocks with what has to be written to them.
pub(super) type Written = Vec<(u64, Vec<u8>)>;

/// Blocks that were freed, sorted by the change that did it.
struct Queue {
    entries: BTreeMap<(u64, u64), u64>,
    blocks: u64,
    /// The root of the tree on the disk.
    root: Block,
    /// The most nodes there can be.
    limit: usize,
}

impl Queue {
    /// `raw` is its description in the space manager.
    fn open(blocks: &Arc<Blocks>, raw: &[u8], objects: &Arc<ObjectMap>, count: u64) -> Result<Queue> {
        let oid = le64(raw, 8);
        let root = objects.load(oid)?;
        let tree = Tree::open(blocks, root.clone(), Some((objects, oid)))?;
        if tree.sizes != QUEUED || !tree.root.fixed {
            return Err(damaged("unknown kind of queue"));
        }
        let (mut entries, mut seen, mut total) = (BTreeMap::new(), Ranges::default(), 0);
        let mut records = tree.from(|_| false)?;
        while let Some(r) = records.next()? {
            let (xid, start) = (le64(r.key(), 0), le64(r.key(), 8));
            // A single block does not need a number.
            let n = if r.value().is_empty() { 1 } else { le64(r.value(), 0) };
            let exists = start.checked_add(n).is_some_and(|end| end <= count);
            if n == 0 || !exists || seen.touches(start, start + n) {
                return Err(damaged("impossible entry in a queue"));
            }
            seen.insert(start, start + n);
            entries.insert((xid, start), n);
            total += n;
        }
        if total != le64(raw, 0) {
            return Err(damaged("wrong length of a queue"));
        }
        Ok(Queue { entries, blocks: total, root, limit: le16(raw, 24).into() })
    }

    fn shape(&self) -> Shape {
        Shape { size: self.root.len(), fixed: Some(QUEUED) }
    }

    /// Updates the description of the queue and returns the nodes of its tree.
    fn save(&mut self, raw: &mut [u8], new_oid: impl FnMut() -> u64) -> Result<Vec<Vec<u8>>> {
        let records = self.entries.iter().map(|(&(xid, start), &n)| {
            let key = [xid, start].map(u64::to_le_bytes).concat();
            (key, if n == 1 { Vec::new() } else { n.to_le_bytes().to_vec() })
        });
        let nodes = self.shape().build(&self.root, records.collect(), new_oid)?;
        if nodes.len() > self.limit.max(1) {
            return Err(damaged("a queue is too long"));
        }
        put_le64(raw, 0, self.blocks);
        put_le64(raw, 16, self.entries.keys().next().map_or(0, |k| k.0));
        Ok(nodes)
    }

    fn add(&mut self, xid: u64, start: u64, end: u64) {
        let (mut start, mut count) = (start, end - start);
        self.blocks += count;
        if let Some((&(x, s), &n)) = self.entries.range(..(xid, start)).next_back()
            && x == xid
            && s + n == start
        {
            (start, count) = (s, n + count);
        }
        if let Some(n) = self.entries.remove(&(xid, end)) {
            count += n;
        }
        self.entries.insert((xid, start), count);
    }

    /// Takes out some blocks of the first entry, if they were freed by this change or before it.
    fn take_first(&mut self, xid: u64, most: impl FnOnce(u64, u64) -> u64) -> Option<(u64, u64)> {
        let (&(x, start), &n) = self.entries.first_key_value().filter(|(k, _)| k.0 <= xid)?;
        let count = most(start, start + n);
        if count == 0 {
            return None;
        }
        self.entries.remove(&(x, start));
        if count < n {
            self.entries.insert((x, start + count), n - count);
        }
        self.blocks -= count;
        Some((start, start + count))
    }

    /// Takes out everything that was freed up to a certain change.
    fn take(&mut self, xid: u64) -> Vec<(u64, u64)> {
        let later = self.entries.split_off(&(xid + 1, 0));
        let taken: Vec<(u64, u64)> = std::mem::replace(&mut self.entries, later).into_iter().map(|((_, s), n)| (s, s + n)).collect();
        self.blocks -= taken.iter().map(|(s, e)| e - s).sum::<u64>();
        taken
    }

    /// How many entries there can be.
    fn room(&self) -> usize {
        let shape = self.shape();
        match self.limit {
            0 | 1 => shape.capacity(0, true),
            // One of the nodes only leads to the others.
            n => (n - 1).min(shape.capacity(1, true)) * shape.capacity(0, false),
        }
    }
}

/// A block of the pool with the changes made to it.
struct Page {
    place: u64,
    data: Vec<u8>,
    changed: bool,
}

/// What blocks are needed for. Contents and nodes are kept apart, so that both stay in one piece.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum For {
    Nodes,
    Contents,
}

pub(super) struct Space {
    blocks: Arc<Blocks>,
    /// The object that describes the space. Everything that is not known here stays as it is.
    raw: Vec<u8>,
    count: u64,
    chunk: u64,
    lists: Vec<Page>,
    /// Lists of lists, which only very large containers need.
    groups: Vec<Page>,
    /// The bits of the chunks in which something was changed.
    bits: BTreeMap<u64, Vec<u8>>,
    free: u64,
    /// Bits of the pool, and which of their blocks were changed.
    pool: Vec<u8>,
    pool_changed: BTreeSet<usize>,
    pool_queue: Queue,
    queue: Queue,
    /// Blocks that were not in use at the time of the last checkpoint.
    fresh: Ranges,
    /// Blocks that are about to be used.
    reserved: Ranges,
    /// Where to look for free blocks next.
    next: [u64; 2],
    /// Blocks that were freed by this change or a later one must keep what is in them, because somebody still reads it.
    pub hold: Option<u64>,
}

impl Space {
    /// Checks everything that can be checked quickly. `objects` finds what belongs to the checkpoint.
    pub fn open(blocks: &Arc<Blocks>, raw: Vec<u8>, objects: &Arc<ObjectMap>) -> Result<Space> {
        let unsupported = |what: &str| Err(Error::Unsupported(format!("space manager: {what}")));
        if le64(&raw, SECOND_COUNT) != 0 {
            return unsupported("there is a second device");
        }
        if le64(&raw, RESERVED_BY_VOLUMES) != 0 {
            return unsupported("some volumes have space of their own");
        }
        if le64(&raw, COUNT) > blocks.count() {
            return unsupported("not all of the last block exists");
        }
        Space::read(blocks, raw, objects)
    }

    /// The same for somebody who does not want to change anything. If a Mac has made the container from an HFS+ volume, only a
    /// part of the last block can exist.
    pub fn read(blocks: &Arc<Blocks>, raw: Vec<u8>, objects: &Arc<ObjectMap>) -> Result<Space> {
        let size = blocks.size();
        let (count, chunk) = (le64(&raw, COUNT), u64::from(le32(&raw, CHUNK_BLOCKS)));
        let (per_list, per_group) = (u64::from(le32(&raw, LIST_CHUNKS)), u64::from(le32(&raw, GROUP_LISTS)));
        let possible = le32(&raw, BLOCK_SIZE) == size && chunk == u64::from(size) * 8 && count <= blocks.count() + 1;
        if !possible || per_list == 0 || per_group == 0 || (size as usize - ENTRIES) / ENTRY < per_list as usize {
            return Err(damaged("impossible sizes"));
        }
        let chunks = count.div_ceil(chunk);
        let (lists, groups) = (u64::from(le32(&raw, LISTS)), u64::from(le32(&raw, GROUPS)));
        let pool = le64(&raw, POOL_COUNT);
        let maps = u64::from(le32(&raw, POOL_MAPS));
        let ring = u64::from(le32(&raw, RING_COUNT));
        if le64(&raw, CHUNKS) != chunks || lists != chunks.div_ceil(per_list) || (groups != 0 && groups != lists.div_ceil(per_group)) {
            return Err(damaged("impossible number of lists"));
        }
        let fits = |at: usize, len: u64| at as u64 + len <= raw.len() as u64;
        let (changes, current, next) = (le32(&raw, RING_CHANGES) as usize, le32(&raw, RING_CURRENT) as usize, le32(&raw, RING_NEXT) as usize);
        let places = le32(&raw, PLACES) as usize;
        let inside = fits(places, 8 * if groups > 0 { groups } else { lists }) && fits(changes, 8 * maps) && fits(current, 2 * maps) && fits(next, 2 * ring);
        let (ring_start, pool_start) = (le64(&raw, RING), le64(&raw, POOL));
        let exists = |start: u64, len: u64| start.checked_add(len).is_some_and(|end| end <= count);
        if !inside || maps != pool.div_ceil(chunk) || ring <= maps || ring > 0xFFFF || !exists(ring_start, ring) || !exists(pool_start, pool) {
            return Err(damaged("impossible pool"));
        }

        let object = |place: u64, wanted: u16| -> Result<Page> {
            Ok(Page { place, data: blocks.at(place, wanted)?.to_vec(), changed: false })
        };
        let first: Vec<u64> = (0..if groups > 0 { groups } else { lists }).map(|i| le64(&raw, places + 8 * i as usize)).collect();
        let mut group_pages = Vec::new();
        let mut list_places = first.clone();
        if groups > 0 {
            list_places.clear();
            for (i, &place) in first.iter().enumerate() {
                let page = object(place, kind::CHUNK_GROUPS)?;
                let n = le32(&page.data, HEADER + 4) as usize;
                if le32(&page.data, HEADER) as usize != i || n > (page.data.len() - ENTRIES) / 8 {
                    return Err(damaged("impossible list of lists"));
                }
                list_places.extend((0..n).map(|j| le64(&page.data, ENTRIES + 8 * j)));
                group_pages.push(page);
            }
        }
        let list_pages = list_places.iter().map(|&place| object(place, kind::CHUNKS)).collect::<Result<Vec<Page>>>()?;
        if list_pages.len() as u64 != lists {
            return Err(damaged("wrong number of lists"));
        }

        // The pool has its own bits, and several places for them that take turns.
        let mut pool_bits = Vec::new();
        for i in 0..maps as usize {
            let at = le16(&raw, current + 2 * i);
            if u64::from(at) >= ring {
                return Err(damaged("impossible place in the ring"));
            }
            pool_bits.extend_from_slice(&blocks.raw(ring_start + u64::from(at))?);
        }

        let pool_queue = Queue::open(blocks, &raw[QUEUES..], objects, count)?;
        let queue = Queue::open(blocks, &raw[QUEUES + 40..], objects, count)?;
        if pool_queue.entries.iter().any(|(&(_, s), &n)| s < pool_start || s + n > pool_start + pool) {
            return Err(damaged("impossible entry in a queue"));
        }
        let mut s = Space {
            blocks: blocks.clone(),
            count,
            chunk,
            lists: list_pages,
            groups: group_pages,
            bits: BTreeMap::new(),
            free: le64(&raw, FREE),
            pool: pool_bits,
            pool_changed: BTreeSet::new(),
            pool_queue,
            queue,
            fresh: Ranges::default(),
            reserved: Ranges::default(),
            next: [0, 0],
            hold: None,
            raw,
        };
        s.check_lists(chunks, per_list as usize)?;
        // Nodes start at the beginning, and contents where there is a lot of space.
        let emptiest = (0..chunks).max_by_key(|&c| (s.chunk_free(c), std::cmp::Reverse(c))).unwrap_or(0);
        s.next[For::Contents as usize] = emptiest * chunk;
        Ok(s)
    }

    fn check_lists(&self, chunks: u64, per_list: usize) -> Result<()> {
        let mut free = 0;
        for (i, l) in self.lists.iter().enumerate() {
            let expected = (chunks as usize - i * per_list).min(per_list);
            if le32(&l.data, HEADER) as usize != i || le32(&l.data, HEADER + 4) as usize != expected {
                return Err(damaged("impossible list"));
            }
        }
        for c in 0..chunks {
            let (list, at) = self.entry(c);
            let e = &self.lists[list].data[at..at + ENTRY];
            let blocks = (self.count - c * self.chunk).min(self.chunk);
            let (n, unused, bits) = (le32(e, 16) & COUNT_MASK, le32(e, 20) & COUNT_MASK, le64(e, 24));
            if le64(e, 8) != c * self.chunk || u64::from(n) != blocks || unused > n || bits >= self.count || (bits == 0 && unused != n) {
                return Err(damaged("impossible chunk"));
            }
            free += u64::from(unused);
        }
        if free != self.free { Err(damaged("wrong number of free blocks")) } else { Ok(()) }
    }

    /// List and position of a chunk.
    fn entry(&self, chunk: u64) -> (usize, usize) {
        let per_list = le32(&self.raw, LIST_CHUNKS) as u64;
        ((chunk / per_list) as usize, ENTRIES + ENTRY * (chunk % per_list) as usize)
    }

    fn chunk_free(&self, chunk: u64) -> u64 {
        let (list, at) = self.entry(chunk);
        u64::from(le32(&self.lists[list].data, at + 20) & COUNT_MASK)
    }

    fn chunk_len(&self, chunk: u64) -> u64 {
        (self.count - chunk * self.chunk).min(self.chunk)
    }

    /// Runs `f` with the bits of a chunk.
    fn with_bits<T>(&self, chunk: u64, f: impl FnOnce(&[u8]) -> T) -> Result<T> {
        if let Some(b) = self.bits.get(&chunk) {
            return Ok(f(b));
        }
        let (list, at) = self.entry(chunk);
        match le64(&self.lists[list].data, at + 24) {
            0 => Ok(f(&vec![0; self.blocks.size() as usize])),
            place => Ok(f(&self.blocks.raw(place)?)),
        }
    }

    /// For somebody who wants to compare it with something else: the first block of every part, how many blocks it has, how many
    /// of them are free as they are counted, and the bits. The parts come in the order in which their bits are on the disk.
    pub fn chunks(&self) -> impl Iterator<Item = (u64, u64, u64, Result<Vec<u8>>)> + '_ {
        let place = |c: u64| { let (list, at) = self.entry(c); le64(&self.lists[list].data, at + 24) };
        let mut all: Vec<(u64, u64)> = (0..self.count.div_ceil(self.chunk)).map(|c| (place(c), c)).collect();
        all.sort_unstable();
        all.into_iter().map(|(_, c)| (c * self.chunk, self.chunk_len(c), self.chunk_free(c), self.with_bits(c, |b| b.to_vec())))
    }

    /// Blocks that count as used although no volume needs them: those that wait in the queue, the pool and the ring.
    pub fn others(&self) -> Vec<(u64, u64)> {
        let own = [(le64(&self.raw, RING), le32(&self.raw, RING_COUNT).into()), (le64(&self.raw, POOL), le64(&self.raw, POOL_COUNT))];
        let waiting = self.queue.entries.iter().map(|(&(_, start), &count)| (start, count));
        waiting.chain(own).map(|(start, count)| (start, start + count)).collect()
    }

    // ---- what is free ----

    /// Number of blocks.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Blocks that can be handed out right now.
    pub fn available(&self) -> u64 {
        self.free - self.reserved.iter().map(|(s, e)| e - s).sum::<u64>()
    }

    /// Blocks that are free, or will be soon.
    pub fn free(&self) -> u64 {
        self.free + self.queue.blocks
    }

    /// Whether blocks wait that can become free with a checkpoint.
    pub fn has_waiting(&self) -> bool {
        self.queue.blocks > 0
    }

    /// How many blocks the space manager and its queues need in a checkpoint at most.
    pub fn most_objects(&self) -> usize {
        // The queue is emptied long before it has more nodes than one root can lead to.
        self.raw.len() / self.blocks.size() as usize + self.pool_queue.limit.max(1) + self.queue.limit.max(1).min(1 + self.queue.shape().capacity(1, true))
    }

    /// How many entries the queue has room for, and how many of them are left.
    pub fn room(&self) -> usize {
        self.queue.room()
    }

    pub fn room_left(&self) -> usize {
        self.queue.room().saturating_sub(self.queue.entries.len())
    }

    pub fn is_queue_half_full(&self) -> bool {
        self.queue.entries.len() > self.queue.room() / 2
    }

    /// Whether another change might not fit in front of the next checkpoint.
    pub fn is_crowded(&self) -> bool {
        self.is_queue_half_full() || self.bits.len() > self.most_chunks() / 2
    }

    /// Whether an object is part of the space manager.
    pub fn owns(&self, object: &[u8]) -> bool {
        let is_node = matches!(le16(object, 24), kind::TREE | kind::TREE_NODE);
        le64(object, 8) == le64(&self.raw, 8) || is_node && object[28..32] == self.queue.root[28..32]
    }

    /// First block at or after `from` that is free (or not), `limit` if there is none before it.
    fn next_block(&self, from: u64, limit: u64, used: bool) -> Result<u64> {
        let mut at = from;
        while at < limit {
            let c = at / self.chunk;
            let (first, end) = (c * self.chunk, (c * self.chunk + self.chunk_len(c)).min(limit));
            let free = self.chunk_free(c);
            // Most chunks are either full or empty.
            if used && free == self.chunk_len(c) || !used && free == 0 {
                at = end;
                continue;
            }
            let found = first + self.with_bits(c, |b| find_bit(b, at - first, end - first, used))?;
            if found < end {
                return Ok(found);
            }
            at = end;
        }
        Ok(limit)
    }

    /// First usable stretch at or after `from` and before `limit`, not longer than `want`.
    fn next_gap(&self, from: u64, limit: u64, want: u64) -> Result<Option<(u64, u64)>> {
        let mut at = from;
        loop {
            let start = self.next_block(at, limit, false)?;
            if start >= limit {
                return Ok(None);
            }
            let end = self.next_block(start, limit.min(start.saturating_add(want)), true)?;
            match self.reserved.split(start, end).into_iter().find(|p| !p.2) {
                Some((s, e, _)) => return Ok(Some((s, e))),
                None => at = end,
            }
        }
    }

    /// Finds up to `want` free blocks in one piece, directly at `goal` if possible. They are kept
    /// for the caller, who has to [`use`](Self::take) them or [`give them back`](Self::give_back).
    pub fn reserve(&mut self, goal: Option<u64>, want: u64, purpose: For) -> Result<(u64, u64)> {
        if want == 0 {
            // The search for it would never end.
            return Err(damaged("nobody needs these blocks"));
        }
        let mut found = None;
        if let Some(g) = goal.filter(|&g| g < self.count) {
            found = self.next_gap(g, self.count.min(g.saturating_add(want)), want)?.filter(|r| r.0 == g);
        }
        let first = self.next[purpose as usize].min(self.count);
        if found.is_none() {
            let (mut seen, mut chunks, mut chunk) = (0, 0, u64::MAX);
            'search: for (from, to) in [(first, self.count), (0, first)] {
                let mut at = from;
                while let Some((s, e)) = self.next_gap(at, to, want)? {
                    if found.is_none_or(|(a, b)| e - s > b - a) {
                        found = Some((s, e));
                    }
                    seen += 1;
                    chunks += u32::from(s / self.chunk != chunk);
                    chunk = s / self.chunk;
                    if e - s == want || seen >= MAX_GAPS || chunks >= MAX_CHUNKS {
                        break 'search;
                    }
                    at = e;
                }
            }
        }
        let (start, end) = found.ok_or(Error::NoSpace)?;
        self.next[purpose as usize] = end;
        self.reserved.insert(start, end);
        Ok((start, end))
    }

    /// Reserved blocks that are not needed after all.
    pub fn give_back(&mut self, start: u64, end: u64) {
        self.reserved.remove(start, end);
    }

    /// From now on, these blocks are in use.
    pub fn take(&mut self, start: u64, end: u64) -> Result<()> {
        self.mark(start, end, true)?;
        self.reserved.remove(start, end);
        self.fresh.insert(start, end);
        Ok(())
    }

    /// The opposite of [`take`](Self::take). If they are still needed, the blocks stay reserved.
    pub fn take_back(&mut self, start: u64, end: u64, keep: bool) -> Result<()> {
        self.fresh.remove(start, end);
        if keep {
            self.reserved.insert(start, end);
        }
        self.mark(start, end, false)
    }

    /// Whether nobody but the running change knows these blocks.
    pub fn is_fresh(&self, start: u64, end: u64) -> bool {
        self.fresh.find(start).is_some_and(|(_, e)| end <= e)
    }

    /// These blocks are not needed any more. Returns those that are free immediately.
    pub fn release(&mut self, start: u64, end: u64, xid: u64) -> Result<Vec<(u64, u64)>> {
        let mut now = Vec::new();
        for (s, e, fresh) in self.fresh.split(start, end) {
            if fresh {
                self.take_back(s, e, false)?;
                // Nodes can use them again soon.
                self.next[For::Nodes as usize] = self.next[For::Nodes as usize].min(s);
                now.push((s, e));
            } else {
                self.queue.add(xid, s, e);
            }
        }
        Ok(now)
    }

    fn mark(&mut self, start: u64, end: u64, used: bool) -> Result<()> {
        if end > self.count || start >= end {
            return Err(damaged("impossible blocks"));
        }
        let mut at = start;
        while at < end {
            let c = at / self.chunk;
            let first = c * self.chunk;
            let until = end.min(first + self.chunk);
            if !self.bits.contains_key(&c) {
                let b = self.with_bits(c, |b| b.to_vec())?;
                self.bits.insert(c, b);
            }
            let free = self.chunk_free(c);
            let bits = self.bits.get_mut(&c).unwrap();
            if !set_bits(bits, at - first, until - first, used) || (used && free < until - at) {
                return Err(damaged(if used { "a block is used twice" } else { "a block was freed twice" }));
            }
            let free = if used { free - (until - at) } else { free + (until - at) };
            let (list, e) = self.entry(c);
            let raw = &mut self.lists[list].data;
            let rest = le32(raw, e + 20) & !COUNT_MASK;
            put_le32(raw, e + 20, rest | free as u32);
            self.lists[list].changed = true;
            self.free = if used { self.free - (until - at) } else { self.free + (until - at) };
            at = until;
        }
        Ok(())
    }

    /// Bits of how many chunks can change until the next checkpoint. All of them need a new place, and
    /// the old ones have to wait in the queue of the pool, together with those of the change before.
    fn most_chunks(&self) -> usize {
        self.pool_queue.room() / 3
    }

    /// Whether so many different chunks were changed that it is time for a checkpoint.
    pub fn is_scattered(&self) -> bool {
        self.bits.len() > self.most_chunks()
    }

    /// Makes blocks available that were freed long enough ago. With `now`, everything that the state
    /// on the disk does not need. `xid` is the number of the running change.
    pub fn recycle(&mut self, xid: u64, now: bool) -> Result<()> {
        let until = xid.saturating_sub(if now { 1 } else { PATIENCE });
        let until = self.hold.map_or(until, |first| until.min(first.saturating_sub(1)));
        loop {
            let mut left = self.most_chunks().saturating_sub(self.bits.len());
            let (bits, chunk) = (&self.bits, self.chunk);
            let some = self.queue.take_first(until, |start, end| {
                let mut at = start;
                while at < end && (left > 0 || bits.contains_key(&(at / chunk))) {
                    left -= usize::from(!bits.contains_key(&(at / chunk)));
                    at = (at / chunk + 1) * chunk;
                }
                at.min(end) - start
            });
            let Some((start, end)) = some else { return Ok(()) };
            self.mark(start, end, false)?;
            self.next[For::Nodes as usize] = self.next[For::Nodes as usize].min(start);
        }
    }

    // ---- the next checkpoint ----

    fn mark_pool(&mut self, nth: u64, used: bool) -> Result<()> {
        if !set_bits(&mut self.pool, nth, nth + 1, used) {
            return Err(damaged("a block of the pool is used twice"));
        }
        self.pool_changed.insert((nth / self.chunk) as usize);
        Ok(())
    }

    /// Finds a new place for a block from the pool.
    fn renew(&mut self, old: u64, xid: u64) -> Result<u64> {
        let count = le64(&self.raw, POOL_COUNT);
        let free = find_bit(&self.pool, 0, count, false);
        if free == count {
            return Err(damaged("the pool is empty"));
        }
        self.mark_pool(free, true)?;
        if old != 0 {
            self.pool_queue.add(xid, old, old + 1);
        }
        Ok(le64(&self.raw, POOL) + free)
    }

    /// Prepares everything for the checkpoint `xid`. Returns blocks that have to be written, and
    /// objects that belong into the area with the checkpoints.
    pub fn save(&mut self, xid: u64, mut new_oid: impl FnMut() -> u64) -> Result<(Written, Vec<Vec<u8>>)> {
        let mut out = Vec::new();
        let first = le64(&self.raw, POOL);
        for (s, e) in self.pool_queue.take(xid.saturating_sub(POOL_PATIENCE)) {
            (s..e).try_for_each(|b| self.mark_pool(b.wrapping_sub(first), false))?;
        }
        for (c, bits) in std::mem::take(&mut self.bits) {
            let (list, at) = self.entry(c);
            let place = self.renew(le64(&self.lists[list].data, at + 24), xid)?;
            let raw = &mut self.lists[list].data;
            put_le64(raw, at, xid);
            put_le64(raw, at + 24, place);
            out.push((place, bits));
        }
        for i in 0..self.lists.len() {
            if !self.lists[i].changed {
                continue;
            }
            let place = self.renew(self.lists[i].place, xid)?;
            finish(&mut self.lists[i], place, xid, &mut out);
            if self.groups.is_empty() {
                let places = le32(&self.raw, PLACES) as usize;
                put_le64(&mut self.raw, places + 8 * i, place);
            } else {
                let per_group = le32(&self.raw, GROUP_LISTS) as usize;
                let g = &mut self.groups[i / per_group];
                put_le64(&mut g.data, ENTRIES + 8 * (i % per_group), place);
                g.changed = true;
            }
        }
        for i in 0..self.groups.len() {
            if self.groups[i].changed {
                let place = self.renew(self.groups[i].place, xid)?;
                finish(&mut self.groups[i], place, xid, &mut out);
                let places = le32(&self.raw, PLACES) as usize;
                put_le64(&mut self.raw, places + 8 * i, place);
            }
        }
        self.save_pool(xid, &mut out)?;

        let nodes = self.pool_queue.save(&mut self.raw[QUEUES..], &mut new_oid)?;
        let more = self.queue.save(&mut self.raw[QUEUES + 40..], &mut new_oid)?;
        put_le64(&mut self.raw, FREE, self.free);
        Ok((out, [vec![self.raw.clone()], nodes, more].concat()))
    }

    /// The bits of the pool have several places in a ring, and always move on to the next one.
    fn save_pool(&mut self, xid: u64, out: &mut Written) -> Result<()> {
        let size = self.blocks.size() as usize;
        let (changes, current, next) = (le32(&self.raw, RING_CHANGES) as usize, le32(&self.raw, RING_CURRENT) as usize, le32(&self.raw, RING_NEXT) as usize);
        let (start, count) = (le64(&self.raw, RING), le32(&self.raw, RING_COUNT));
        for i in std::mem::take(&mut self.pool_changed) {
            let raw = &mut self.raw;
            let (head, tail, old) = (le16(raw, RING_HEAD), le16(raw, RING_TAIL), le16(raw, current + 2 * i));
            let after = if u32::from(head) < count { le16(raw, next + 2 * usize::from(head)) } else { NOT_FREE };
            if u32::from(tail) >= count || u32::from(after) >= count {
                return Err(damaged("the ring is broken"));
            }
            put_le16(raw, next + 2 * usize::from(head), NOT_FREE);
            put_le16(raw, next + 2 * usize::from(tail), old);
            put_le16(raw, next + 2 * usize::from(old), NOT_FREE);
            put_le16(raw, RING_HEAD, after);
            put_le16(raw, RING_TAIL, old);
            put_le16(raw, current + 2 * i, head);
            put_le64(raw, changes + 8 * i, xid);
            out.push((start + u64::from(head), self.pool[i * size..][..size].to_vec()));
        }
        Ok(())
    }

    /// The checkpoint is on the disk.
    pub fn saved(&mut self) {
        self.fresh.clear();
    }
}

/// Gives a list its new place.
fn finish(page: &mut Page, place: u64, xid: u64, out: &mut Written) {
    page.place = place;
    page.changed = false;
    put_le64(&mut page.data, 8, place);
    put_le64(&mut page.data, 16, xid);
    let sum = checksum(&page.data);
    put_le64(&mut page.data, 0, sum);
    out.push((place, page.data.clone()));
}
