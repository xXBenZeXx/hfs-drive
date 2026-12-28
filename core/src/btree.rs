//! B-trees: the sorted index files that hold catalog, extents and attributes.
//!
//! A tree is a file made of equally sized nodes. Node 0 describes the tree. Leaf nodes hold
//! the records in order, index nodes above them hold the first key of every node below.

use crate::bytes::*;
use crate::cache::MetaCache;
use crate::error::{Error, Result};
use crate::format::{Extent, ExtentRecord, ForkData, ForkKind};
use crate::rescue::{Numbers, has_lost_its_end, record_len};
use crate::unicode;
use std::cmp::Ordering;

const KIND_LEAF: i8 = -1;
const KIND_INDEX: i8 = 0;
const KIND_HEADER: i8 = 1;
const KIND_MAP: i8 = 2;

const DESCRIPTOR: usize = 14;
/// Deepest tree the format allows.
const MAX_DEPTH: u16 = 16;

const ATTR_BIG_KEYS: u32 = 2;
const ATTR_VARIABLE_INDEX_KEYS: u32 = 4;
const COMPARE_BINARY: u8 = 0xBC;

// ---------------------------------------------------------------------------------------
// Where a file lies on disk

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// Position inside the file, in blocks.
    pub at: u32,
    pub start: u32,
    pub count: u32,
}

/// All pieces of a file in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkMap {
    pub size: u64,
    pub clump: u32,
    pub blocks: u32,
    pub runs: Vec<Run>,
}

/// How many blocks a file has at least and at most. Its size and the number of its blocks should say the same, but on some drives
/// one of them is wrong.
pub(crate) fn expected_blocks(d: &ForkData, block_size: u32) -> (u32, u32) {
    let by_size = u32::try_from(d.size.div_ceil(block_size.into())).unwrap_or(u32::MAX);
    (by_size.min(d.blocks), by_size.max(d.blocks))
}

impl ForkMap {
    /// Takes over the pieces from a catalog record. Longer lists continue in the extents tree.
    pub fn new(d: &ForkData) -> Result<Self> {
        let mut m = ForkMap { size: d.size, clump: d.clump, blocks: d.blocks, runs: Vec::new() };
        for e in d.extents.iter().take_while(|e| e.count != 0) {
            m.push_raw(*e)?;
        }
        Ok(m)
    }

    /// The same up to the first piece that cannot exist on a volume with so many blocks. Nobody knows where the ones behind it
    /// belong.
    pub(crate) fn possible(d: &ForkData, blocks: u32) -> Self {
        let mut m = ForkMap { size: d.size, clump: d.clump, blocks: d.blocks, runs: Vec::new() };
        for e in d.extents.iter().take_while(|e| e.count != 0) {
            if e.start.checked_add(e.count).is_none_or(|end| end > blocks) || m.push_raw(*e).is_err() {
                break;
            }
        }
        m
    }

    /// Whether all pieces are on a volume with so many blocks.
    pub(crate) fn is_within(&self, blocks: u32) -> bool {
        self.runs.iter().all(|r| u64::from(r.start) + u64::from(r.count) <= blocks.into())
    }

    /// Blocks up to the end of the last known piece.
    pub fn mapped(&self) -> u32 {
        self.runs.last().map_or(0, |r| r.at + r.count)
    }

    /// Blocks up to the first one whose place is not known.
    fn known(&self) -> u32 {
        self.runs.iter().fold(0, |known, r| if r.at == known { r.at + r.count } else { known })
    }

    /// Whether every block of the file has a place.
    pub fn is_complete(&self) -> bool {
        self.known() >= self.blocks
    }

    /// Adds a piece exactly as it is recorded on disk.
    pub fn push_raw(&mut self, e: Extent) -> Result<()> {
        let at = self.mapped();
        if at.checked_add(e.count).is_none() || e.start.checked_add(e.count).is_none() {
            return Err(Error::corrupt("impossible extent"));
        }
        self.runs.push(Run { at, start: e.start, count: e.count });
        Ok(())
    }

    /// Adds pieces of which it is known where in the file they begin. Whatever is missing in front of them stays empty.
    pub(crate) fn push_at(&mut self, mut at: u32, pieces: &ExtentRecord) {
        for e in pieces.iter().take_while(|e| e.count != 0) {
            self.runs.push(Run { at, start: e.start, count: e.count });
            at += e.count;
        }
    }

    /// Adds newly allocated space, extending the last piece if they touch.
    pub fn append(&mut self, e: Extent) {
        match self.runs.last_mut() {
            Some(r) if r.start + r.count == e.start => r.count += e.count,
            _ => {
                let at = self.mapped();
                self.runs.push(Run { at, start: e.start, count: e.count })
            }
        }
        self.blocks += e.count;
    }

    /// Cuts the file down to `blocks` and returns what is no longer needed.
    pub fn cut(&mut self, blocks: u32) -> Vec<Extent> {
        let mut freed = Vec::new();
        while let Some(r) = self.runs.last_mut() {
            if r.at >= blocks {
                freed.push(Extent { start: r.start, count: r.count });
                self.runs.pop();
            } else {
                let keep = blocks - r.at;
                if r.count > keep {
                    freed.push(Extent { start: r.start + keep, count: r.count - keep });
                    r.count = keep;
                }
                break;
            }
        }
        self.blocks = self.mapped();
        freed
    }

    /// Finds the disk block for a file block, and how many follow it without a gap.
    pub fn find(&self, block: u32) -> Option<(u32, u32)> {
        let i = self.runs.partition_point(|r| r.at <= block).checked_sub(1)?;
        let r = self.runs[i];
        let inside = block - r.at;
        (inside < r.count).then(|| (r.start + inside, r.count - inside))
    }

    /// Splits a byte range of the file into (offset on the volume, length) pieces.
    pub fn locate(&self, block_size: u32, mut off: u64, mut len: u64) -> Result<Vec<(u64, u64)>> {
        let bs = u64::from(block_size);
        let mut out: Vec<(u64, u64)> = Vec::new();
        while len > 0 {
            let block = u32::try_from(off / bs).map_err(|_| Error::corrupt("file position out of range"))?;
            let (disk, count) =
                self.find(block).ok_or_else(|| Error::corrupt("part of a file has no place on the volume"))?;
            let inside = off % bs;
            let n = (u64::from(count) * bs - inside).min(len);
            let pos = u64::from(disk) * bs + inside;
            match out.last_mut() {
                Some((p, l)) if *p + *l == pos => *l += n,
                _ => out.push((pos, n)),
            }
            off += n;
            len -= n;
        }
        Ok(out)
    }

    /// The part that fits into a catalog record.
    pub fn to_fork_data(&self) -> ForkData {
        let mut d = ForkData { size: self.size, clump: self.clump, blocks: self.blocks, ..Default::default() };
        for (slot, r) in d.extents.iter_mut().zip(&self.runs) {
            *slot = Extent { start: r.start, count: r.count };
        }
        d
    }
}

// ---------------------------------------------------------------------------------------
// Keys

/// A leaf for [`Key::has_lost_its_end`].
pub struct LeafRef<'a>(&'a Node);

/// Something a tree can be searched for.
pub trait Key {
    /// How this key compares to a key from disk (without its length field).
    fn compare(&self, raw: &[u8]) -> Result<Ordering>;
    /// The number of the folder or file a key from disk belongs to, and whether there can be several such keys.
    fn owner(&self, raw: &[u8]) -> Result<(u32, bool)>;
    /// Whether something else shows that a part of a leaf with such keys is lost.
    #[doc(hidden)]
    fn has_lost_its_end(&self, _leaf: LeafRef) -> bool {
        false
    }
    /// The key as it is stored, including its length field.
    fn encode(&self) -> Vec<u8>;
}

fn short_key() -> Error {
    Error::corrupt("index key is cut off")
}

/// Whether a key can come behind another one, by what [`Key::owner`] says about them.
fn can_follow(before: (u32, bool), next: (u32, bool)) -> bool {
    next > before || next == before && next.1
}

/// Folder number and name. An empty name addresses the thread record.
#[derive(Clone, Debug)]
pub struct CatalogKey {
    pub parent: u32,
    pub name: Vec<u16>,
    /// Folded name on ordinary volumes, `None` on case-sensitive ones.
    folded: Option<Vec<u16>>,
}

impl CatalogKey {
    pub fn new(parent: u32, name: &[u16], case_sensitive: bool) -> Self {
        CatalogKey { parent, name: name.to_vec(), folded: (!case_sensitive).then(|| unicode::fold(name)) }
    }
    pub fn thread(id: u32) -> Self {
        CatalogKey { parent: id, name: Vec::new(), folded: None }
    }
    /// Whether this is the key of a thread record. Names count as empty if they only have characters that do not matter.
    pub fn is_like_thread(&self) -> bool {
        self.name.is_empty() || self.folded.as_ref().is_some_and(|f| f.is_empty())
    }
    /// Splits a stored key into folder number and name.
    pub fn parse(raw: &[u8]) -> Result<(u32, Vec<u16>)> {
        let name = Self::raw_name(raw)?;
        Ok((be32(raw, 0), name.chunks_exact(2).map(|c| be16(c, 0)).collect()))
    }
    pub(crate) fn raw_name(raw: &[u8]) -> Result<&[u8]> {
        if raw.len() < 6 {
            return Err(short_key());
        }
        raw.get(6..6 + be16(raw, 4) as usize * 2).ok_or_else(short_key)
    }
}

impl Key for CatalogKey {
    fn compare(&self, raw: &[u8]) -> Result<Ordering> {
        let name = Self::raw_name(raw)?;
        Ok(self.parent.cmp(&be32(raw, 0)).then_with(|| match &self.folded {
            _ if self.name.is_empty() => 0.cmp(&name.len()),
            Some(f) => unicode::cmp_folded(name, f).reverse(),
            None => unicode::cmp_binary(name, &self.name).reverse(),
        }))
    }
    fn owner(&self, raw: &[u8]) -> Result<(u32, bool)> {
        Ok((be32(raw.get(..6).ok_or_else(short_key)?, 0), !Self::raw_name(raw)?.is_empty()))
    }
    fn has_lost_its_end(&self, leaf: LeafRef) -> bool {
        has_lost_its_end(leaf.0, true)
    }
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; 8];
        put_be16(&mut out, 0, 6 + self.name.len() as u16 * 2);
        put_be32(&mut out, 2, self.parent);
        put_be16(&mut out, 6, self.name.len() as u16);
        out.extend(self.name.iter().flat_map(|c| c.to_be_bytes()));
        out
    }
}

/// Addresses the pieces of a file that did not fit into its catalog record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtentKey {
    pub kind: ForkKind,
    pub file: u32,
    /// Position inside the file of the first piece, in blocks.
    pub at: u32,
}

impl ExtentKey {
    fn kind_byte(&self) -> u8 {
        if self.kind == ForkKind::Data { 0 } else { 0xFF }
    }
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < 10 {
            return Err(short_key());
        }
        Ok(ExtentKey {
            kind: if raw[0] == 0 { ForkKind::Data } else { ForkKind::Resource },
            file: be32(raw, 2),
            at: be32(raw, 6),
        })
    }
}

impl Key for ExtentKey {
    fn compare(&self, raw: &[u8]) -> Result<Ordering> {
        if raw.len() < 10 {
            return Err(short_key());
        }
        Ok(self
            .file
            .cmp(&be32(raw, 2))
            .then(self.kind_byte().cmp(&raw[0]))
            .then(self.at.cmp(&be32(raw, 6))))
    }
    fn owner(&self, raw: &[u8]) -> Result<(u32, bool)> {
        raw.get(2..10).map(|r| (be32(r, 0), true)).ok_or_else(short_key)
    }
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; 12];
        put_be16(&mut out, 0, 10);
        out[2] = self.kind_byte();
        put_be32(&mut out, 4, self.file);
        put_be32(&mut out, 8, self.at);
        out
    }
}

/// Addresses an extended attribute of a file or folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrKey {
    pub file: u32,
    pub name: Vec<u16>,
    pub at: u32,
}

impl AttrKey {
    pub fn new(file: u32, name: &str) -> Self {
        AttrKey { file, name: name.encode_utf16().collect(), at: 0 }
    }
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < 12 {
            return Err(short_key());
        }
        let name = raw.get(12..12 + be16(raw, 10) as usize * 2).ok_or_else(short_key)?;
        Ok(AttrKey { file: be32(raw, 2), at: be32(raw, 6), name: name.chunks_exact(2).map(|c| be16(c, 0)).collect() })
    }
}

impl Key for AttrKey {
    fn compare(&self, raw: &[u8]) -> Result<Ordering> {
        let other = AttrKey::parse(raw)?;
        Ok(self
            .file
            .cmp(&other.file)
            .then_with(|| self.name.cmp(&other.name))
            .then(self.at.cmp(&other.at)))
    }
    fn owner(&self, raw: &[u8]) -> Result<(u32, bool)> {
        raw.get(2..12).map(|r| (be32(r, 0), true)).ok_or_else(short_key)
    }
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; 14];
        put_be16(&mut out, 0, 12 + self.name.len() as u16 * 2);
        put_be32(&mut out, 4, self.file);
        put_be32(&mut out, 8, self.at);
        put_be16(&mut out, 12, self.name.len() as u16);
        out.extend(self.name.iter().flat_map(|c| c.to_be_bytes()));
        out
    }
}

// ---------------------------------------------------------------------------------------
// Nodes

#[derive(Clone)]
pub(crate) struct Node {
    pub num: u32,
    data: Vec<u8>,
}

/// What looking at a tree needs that is not in order any more, see [`rescue`](crate::rescue).
impl Node {
    /// The records begin behind these bytes.
    pub const HEAD: usize = DESCRIPTOR;
    /// Damaged nodes are looked at in parts of this size.
    pub const PART: usize = 512;

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
    /// Whether the head says that this is a leaf, and that it has a possible number of records.
    pub fn is_leaf(&self) -> bool {
        let fits = DESCRIPTOR + (self.len() + 1) * 2 <= self.data.len();
        self.kind() == KIND_LEAF && self.height() == 1 && self.len() > 0 && fits
    }
    /// Whether this is any other kind of node.
    pub fn is_no_leaf(&self) -> bool {
        let is_other = match self.kind() {
            KIND_INDEX => (2..=MAX_DEPTH).contains(&self.height().into()),
            KIND_HEADER | KIND_MAP => self.height() == 0,
            _ => false,
        };
        // Garbage can look like it as well.
        is_other && self.len() > 0 && self.check().is_ok()
    }
    /// Whether it is an index node or a leaf that belongs on this level.
    pub fn is_on(&self, height: u16) -> bool {
        let kind = if height == 1 { KIND_LEAF } else { KIND_INDEX };
        self.kind() == kind && u16::from(self.height()) == height && self.len() > 0
    }
    /// Where a record is.
    pub fn place(&self, i: usize) -> std::ops::Range<usize> {
        self.offset(i)..self.offset(i + 1)
    }
    /// All records with their keys.
    pub fn pairs(&self) -> impl DoubleEndedIterator<Item = (&[u8], &[u8])> {
        (0..self.len()).map(|i| {
            let key = self.key(i).unwrap_or_default();
            (key, self.record(i).get(2 + key.len()..).unwrap_or_default())
        })
    }
    /// A leaf that only has these records, which must have been in this one before.
    pub fn with_records(&self, recs: &[Vec<u8>]) -> Option<Node> {
        let mut n = Node::new(self.num, self.data.len(), KIND_LEAF, 1);
        if recs.is_empty() || DESCRIPTOR + 2 + needed(recs) > self.data.len() {
            return None;
        }
        n.set_next(self.next());
        n.set_prev(self.prev());
        n.fill(recs);
        Some(n)
    }
}

impl Node {
    fn new(num: u32, size: usize, kind: i8, height: u8) -> Self {
        let mut n = Node { num, data: vec![0; size] };
        n.data[8] = kind as u8;
        n.data[9] = height;
        put_be16(&mut n.data, size - 2, DESCRIPTOR as u16);
        n
    }

    /// Checks everything the other methods rely on, so that damaged nodes can't cause a crash.
    pub fn check(&self) -> Result<()> {
        let bad = |what: &str| Error::Corrupt(format!("index node {}: {what}", self.num));
        let size = self.data.len();
        let count = self.len();
        if DESCRIPTOR + (count + 1) * 2 > size {
            return Err(bad("too many records"));
        }
        let limit = size - (count + 1) * 2;
        let mut previous = DESCRIPTOR;
        for i in 0..=count {
            let o = self.offset(i);
            if (i == 0 && o != DESCRIPTOR) || o < previous || o > limit || o % 2 != 0 {
                return Err(bad("record positions are damaged"));
            }
            previous = o;
        }
        Ok(())
    }

    pub fn next(&self) -> u32 {
        be32(&self.data, 0)
    }
    fn set_next(&mut self, v: u32) {
        put_be32(&mut self.data, 0, v)
    }
    pub fn prev(&self) -> u32 {
        be32(&self.data, 4)
    }
    fn set_prev(&mut self, v: u32) {
        put_be32(&mut self.data, 4, v)
    }
    fn kind(&self) -> i8 {
        self.data[8] as i8
    }
    fn height(&self) -> u8 {
        self.data[9]
    }
    pub fn len(&self) -> usize {
        be16(&self.data, 10) as usize
    }
    fn set_len(&mut self, v: usize) {
        put_be16(&mut self.data, 10, v as u16)
    }
    fn offset(&self, i: usize) -> usize {
        be16(&self.data, self.data.len() - 2 * (i + 1)) as usize
    }
    fn set_offset(&mut self, i: usize, v: usize) {
        let at = self.data.len() - 2 * (i + 1);
        put_be16(&mut self.data, at, v as u16)
    }
    fn record(&self, i: usize) -> &[u8] {
        &self.data[self.offset(i)..self.offset(i + 1)]
    }
    /// The key of a record, without its length field.
    pub fn key(&self, i: usize) -> Result<&[u8]> {
        let r = self.record(i);
        let len = r.get(..2).map_or(0, |b| be16(b, 0) as usize);
        if len == 0 {
            return Err(short_key());
        }
        r.get(2..2 + len).ok_or_else(short_key)
    }

    fn free_space(&self) -> usize {
        self.data.len() - 2 * (self.len() + 1) - self.offset(self.len())
    }

    /// Adds a record if there is room.
    fn insert(&mut self, i: usize, rec: &[u8]) -> bool {
        if self.free_space() < rec.len() + 2 {
            return false;
        }
        let count = self.len();
        let (at, end) = (self.offset(i), self.offset(count));
        self.data.copy_within(at..end, at + rec.len());
        self.data[at..at + rec.len()].copy_from_slice(rec);
        for k in (i..=count).rev() {
            let o = self.offset(k);
            self.set_offset(k + 1, o + rec.len());
        }
        self.set_offset(i, at);
        self.set_len(count + 1);
        true
    }

    fn remove(&mut self, i: usize) {
        let count = self.len();
        let (at, next, end) = (self.offset(i), self.offset(i + 1), self.offset(count));
        let gone = next - at;
        self.data.copy_within(next..end, at);
        for k in i + 1..=count {
            let o = self.offset(k);
            self.set_offset(k - 1, o - gone);
        }
        self.set_len(count - 1);
        // macOS keeps unused space in nodes clean, and leftovers would only confuse.
        self.data[end - gone..end].fill(0);
        let slot = self.data.len() - 2 * (count + 1);
        self.data[slot..slot + 2].fill(0);
    }

    fn records(&self) -> Vec<Vec<u8>> {
        (0..self.len()).map(|i| self.record(i).to_vec()).collect()
    }

    /// Replaces all records. They must fit.
    fn fill(&mut self, recs: &[Vec<u8>]) {
        let size = self.data.len();
        self.data[DESCRIPTOR..].fill(0);
        let mut at = DESCRIPTOR;
        for (i, r) in recs.iter().enumerate() {
            self.data[at..at + r.len()].copy_from_slice(r);
            put_be16(&mut self.data, size - 2 * (i + 1), at as u16);
            at += r.len();
        }
        put_be16(&mut self.data, size - 2 * (recs.len() + 1), at as u16);
        self.set_len(recs.len());
    }
}

/// Space records take in a node, including their position entries.
fn needed(recs: &[Vec<u8>]) -> usize {
    recs.iter().map(|r| r.len() + 2).sum()
}

// ---------------------------------------------------------------------------------------
// Trees

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub depth: u16,
    pub root: u32,
    pub leaf_records: u32,
    pub first_leaf: u32,
    pub last_leaf: u32,
    pub node_size: u16,
    pub max_key: u16,
    pub total_nodes: u32,
    pub free_nodes: u32,
    pub clump: u32,
    pub compare: u8,
    pub attributes: u32,
}

#[derive(Clone)]
pub struct BTree {
    pub fork: ForkMap,
    pub hdr: Header,
    /// Offset of the volume on its partition.
    base: u64,
    block_size: u32,
    hdr_changed: bool,
}

/// What happened further down while adding or removing a record.
#[derive(Default)]
struct Change {
    /// The node now starts with this key.
    first_key: Option<Vec<u8>>,
    /// The node was split, this is the new right half.
    split: Option<(Vec<u8>, u32)>,
    /// The node lost its last record and is gone.
    empty: bool,
}

impl BTree {
    pub fn open(cache: &mut MetaCache, base: u64, block_size: u32, fork: ForkMap) -> Result<Self> {
        let mut t = BTree { fork, hdr: Header::default(), base, block_size, hdr_changed: false };
        let mut b = [0u8; 120];
        t.read_bytes(cache, 0, &mut b)?;
        if b[8] as i8 != KIND_HEADER {
            return Err(Error::corrupt("index file has no header"));
        }
        t.hdr = Header {
            depth: be16(&b, 14),
            root: be32(&b, 16),
            leaf_records: be32(&b, 20),
            first_leaf: be32(&b, 24),
            last_leaf: be32(&b, 28),
            node_size: be16(&b, 32),
            max_key: be16(&b, 34),
            total_nodes: be32(&b, 36),
            free_nodes: be32(&b, 40),
            clump: be32(&b, 46),
            compare: b[51],
            attributes: be32(&b, 52),
        };
        let h = &t.hdr;
        let bad = |what: &str| Err(Error::Corrupt(format!("index header: {what}")));
        if !h.node_size.is_power_of_two() || h.node_size < 512 {
            return bad("impossible node size");
        }
        if h.depth > MAX_DEPTH || (h.depth == 0) != (h.root == 0) {
            return bad("impossible depth");
        }
        if u64::from(h.total_nodes) * u64::from(h.node_size) > t.fork.size || h.free_nodes > h.total_nodes {
            return bad("impossible number of nodes");
        }
        if h.attributes & ATTR_BIG_KEYS == 0 || h.max_key == 0 {
            return bad("unknown key format");
        }
        Ok(t)
    }

    pub(crate) fn block_size(&self) -> u32 {
        self.block_size
    }
    /// Number of nodes, as far as anybody knows where they are.
    pub(crate) fn nodes_with_place(&self) -> u32 {
        let known = u64::from(self.fork.mapped()) * u64::from(self.block_size) / u64::from(self.hdr.node_size);
        self.hdr.total_nodes.min(known.try_into().unwrap_or(u32::MAX))
    }
    /// Whether anybody knows where a node is, or at least a part of it.
    pub(crate) fn has_place(&self, num: u32) -> bool {
        let block = |at: u64| u32::try_from(at / u64::from(self.block_size)).is_ok_and(|b| self.fork.find(b).is_some());
        block(self.node_at(num)) || block(self.node_at(num) + self.node_size() as u64 - 1)
    }
    pub fn node_size(&self) -> usize {
        self.hdr.node_size as usize
    }
    pub fn is_binary(&self) -> bool {
        self.hdr.compare == COMPARE_BINARY
    }

    fn read_bytes(&self, cache: &mut MetaCache, off: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        for (pos, len) in self.fork.locate(self.block_size, off, buf.len() as u64)? {
            cache.read(self.base + pos, &mut buf[done..done + len as usize])?;
            done += len as usize;
        }
        Ok(())
    }

    fn write_bytes(&self, cache: &mut MetaCache, off: u64, data: &[u8]) -> Result<()> {
        let mut done = 0;
        for (pos, len) in self.fork.locate(self.block_size, off, data.len() as u64)? {
            cache.write(self.base + pos, &data[done..done + len as usize])?;
            done += len as usize;
        }
        Ok(())
    }

    fn node_at(&self, num: u32) -> u64 {
        u64::from(num) * u64::from(self.hdr.node_size)
    }

    pub(crate) fn read_node(&self, cache: &mut MetaCache, num: u32) -> Result<Node> {
        if num >= self.hdr.total_nodes {
            return Err(Error::Corrupt(format!("index refers to node {num}, which does not exist")));
        }
        let mut n = Node { num, data: vec![0; self.node_size()] };
        self.read_bytes(cache, self.node_at(num), &mut n.data)?;
        n.check()?;
        Ok(n)
    }

    /// Reads a node that must lie at a certain height of the tree.
    fn read_level(&self, cache: &mut MetaCache, num: u32, height: u16) -> Result<Node> {
        let n = self.read_node(cache, num)?;
        if num == 0 || !n.is_on(height) {
            return Err(Error::Corrupt(format!("index node {num} is not where it belongs")));
        }
        Ok(n)
    }

    /// Where a node begins on the volume.
    pub(crate) fn place(&self, num: u32) -> Option<u64> {
        self.fork.locate(self.block_size, self.node_at(num), 1).ok()?.first().map(|p| p.0)
    }

    /// Reads whatever is left of a node, and tells for every part of it whether it is there.
    pub(crate) fn read_parts(&self, cache: &mut MetaCache, num: u32) -> (Node, Vec<bool>, Option<Error>) {
        let mut n = Node { num, data: vec![0; self.node_size()] };
        let (mut there, mut problem) = (Vec::new(), None);
        for (i, part) in n.data.chunks_mut(Node::PART).enumerate() {
            let r = self.read_bytes(cache, self.node_at(num) + (i * Node::PART) as u64, part);
            there.push(r.is_ok());
            if let Err(e) = r {
                part.fill(0);
                problem = Some(e);
            }
        }
        (n, there, problem)
    }

    /// Whether the node that describes the tree is arranged as on every other volume. A Mac refuses anything else.
    pub(crate) fn has_usual_start(&self, cache: &mut MetaCache) -> Result<bool> {
        let n = self.read_node(cache, 0)?;
        let places: Vec<usize> = (0..n.len()).map(|i| n.offset(i)).collect();
        Ok(n.kind() == KIND_HEADER && n.height() == 0 && places == [DESCRIPTOR, 120, 248])
    }

    /// The numbers of all nodes that are marked as used, and of those in which these marks are. There can be marks for more
    /// nodes than there are.
    pub(crate) fn marked_nodes(&self, cache: &mut MetaCache) -> Result<(Numbers, Vec<u32>)> {
        let (mut marked, mut maps) = (Numbers::default(), Vec::new());
        self.visit_maps(cache, |at, first, map| {
            maps.push((at / u64::from(self.hdr.node_size)) as u32);
            for n in (first..u32::MAX).take(map.len() * 8) {
                let i = n - first;
                if map[(i / 8) as usize] & 0x80 >> (i % 8) != 0 {
                    marked.insert(n.into());
                }
            }
            false
        })?;
        Ok((marked, maps))
    }

    /// The numbers of all nodes that are in use, if that is known for sure.
    pub(crate) fn used_nodes(&self, cache: &mut MetaCache) -> Option<Numbers> {
        let used = Numbers::of(self.marked_nodes(cache).ok()?.0.below(self.hdr.total_nodes.into()));
        (used.len() == u64::from(self.hdr.total_nodes - self.hdr.free_nodes)).then_some(used)
    }

    /// The list of files after the node that describes it was lost. It can only be used with a
    /// [`rescue`](crate::rescue), because nobody knows where the tree begins. On some volumes, upper and lower case can
    /// matter, and then this also finds out whether they do.
    pub(crate) fn without_header(
        cache: &mut MetaCache,
        base: u64,
        block_size: u32,
        fork: ForkMap,
        can_be_binary: bool,
    ) -> Option<BTree> {
        let is_right = |n: &Node| (0..n.len()).all(|i| record_len(n.record(i)) == Some(n.record(i).len()));
        let (mut t, leaves) = BTree::unusable(base, block_size, fork).with_size_of_nodes(cache, is_right)?;
        let in_order = |is_binary: bool| {
            let is_before = |a: &[u8], b: &[u8]| {
                CatalogKey::parse(a).is_ok_and(|(p, n)| CatalogKey::new(p, &n, is_binary).compare(b).is_ok_and(Ordering::is_lt))
            };
            let key = |n: &Node, i: usize| n.key(i).map_or(Vec::new(), <[u8]>::to_vec);
            leaves.iter().filter(|n| (1..n.len()).all(|i| is_before(&key(n, i - 1), &key(n, i)))).count()
        };
        if can_be_binary && in_order(true) >= in_order(false) {
            t.hdr.compare = COMPARE_BINARY;
        }
        Some(t)
    }

    /// Finds out how large the nodes are after the one that describes the tree was lost. Only with the right size, a leaf
    /// is full of records, and `is_right` says whether it is. Also returns some of the leaves.
    pub(crate) fn with_size_of_nodes(&self, cache: &mut MetaCache, is_right: impl Fn(&Node) -> bool) -> Option<(BTree, Vec<Node>)> {
        let mut t = self.clone();
        for size in (9..16).map(|n| 1u16 << n) {
            let total = u32::try_from(t.fork.size / u64::from(size)).ok()?;
            let attributes = ATTR_BIG_KEYS | ATTR_VARIABLE_INDEX_KEYS;
            t.hdr = Header { node_size: size, total_nodes: total, max_key: 516, attributes, ..Header::default() };
            let (mut leaves, mut num, mut looks, mut failures) = (Vec::new(), 1u32, 0, 0u32);
            while num < total && looks < 1000 {
                let node = t.read_node(cache, num);
                // Every attempt at a bad place can take many seconds, and sometimes a large part of the disk is one. So after some
                // of them in a row, more and more are left out.
                failures = if let Err(Error::Io(_)) = node { failures + 1 } else { 0 };
                leaves.extend(node.ok().filter(|n| n.is_leaf() && is_right(n)));
                num = num.saturating_add(1 << failures.saturating_sub(8).min(20));
                looks += 1;
            }
            if !leaves.is_empty() {
                return Some((t, leaves));
            }
        }
        None
    }

    /// Whether the node that describes the tree could be read.
    pub(crate) fn has_header(&self) -> bool {
        self.hdr.total_nodes > 0
    }

    /// A tree that is too damaged to find anything in it.
    pub(crate) fn unusable(base: u64, block_size: u32, fork: ForkMap) -> BTree {
        BTree { fork, hdr: Header { depth: 1, node_size: 512, ..Header::default() }, base, block_size, hdr_changed: false }
    }

    fn write_node(&self, cache: &mut MetaCache, n: &Node) -> Result<()> {
        self.write_bytes(cache, self.node_at(n.num), &n.data)
    }

    /// Position of the last record that is not greater than the key, and whether it is equal.
    /// `None` if the key comes before all records.
    pub(crate) fn search(&self, n: &Node, key: &dyn Key) -> Result<(Option<usize>, bool)> {
        let (mut lo, mut hi) = (0usize, n.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            match key.compare(n.key(mid)?)? {
                Ordering::Equal => return Ok((Some(mid), true)),
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
            }
        }
        Ok((lo.checked_sub(1), false))
    }

    /// Length of the key part of an index record.
    fn index_key_len(&self, key_len: usize) -> usize {
        2 + if self.hdr.attributes & ATTR_VARIABLE_INDEX_KEYS != 0 { key_len } else { self.hdr.max_key as usize }
    }

    pub(crate) fn child(&self, n: &Node, i: usize) -> Result<u32> {
        let at = self.index_key_len(n.key(i)?.len());
        n.record(i).get(at..at + 4).map(|b| be32(b, 0)).ok_or_else(|| Error::corrupt("index record is cut off"))
    }

    /// Reads a leaf, and makes sure that its records are in order as far as their owners go. Otherwise a damaged place in
    /// it could look like the end of a folder.
    fn read_leaf(&self, cache: &mut MetaCache, num: u32, key: &dyn Key) -> Result<Node> {
        let n = self.read_level(cache, num, 1)?;
        let mut before = None;
        for i in 0..n.len() {
            let owner = key.owner(n.key(i)?)?;
            if before.is_some_and(|b| !can_follow(b, owner)) {
                return Err(Error::Corrupt(format!("index node {num} is not in order")));
            }
            before = Some(owner);
        }
        if key.has_lost_its_end(LeafRef(&n)) {
            return Err(Error::Corrupt(format!("the end of index node {num} is lost")));
        }
        Ok(n)
    }

    /// Leaf node for a key, with the search result inside it.
    fn find_leaf(&self, cache: &mut MetaCache, key: &dyn Key) -> Result<Option<(Node, Option<usize>, bool)>> {
        if self.hdr.depth == 0 {
            return Ok(None);
        }
        let mut num = self.hdr.root;
        for height in (2..=self.hdr.depth).rev() {
            let n = self.read_level(cache, num, height)?;
            let (at, _) = self.search(&n, key)?;
            num = self.child(&n, at.unwrap_or(0))?;
        }
        let leaf = self.read_leaf(cache, num, key)?;
        let (at, exact) = self.search(&leaf, key)?;
        // The leaf before has to end in front of the key, and the next one has to begin behind it. Otherwise something
        // would be missing without a word.
        let is_right = match at {
            None if leaf.prev() != 0 => {
                let before = self.read_leaf(cache, leaf.prev(), key)?;
                key.compare(before.key(before.len() - 1)?)?.is_gt()
            }
            Some(i) if !exact && i + 1 == leaf.len() && leaf.next() != 0 => {
                key.compare(self.read_leaf(cache, leaf.next(), key)?.key(0)?)?.is_lt()
            }
            _ => true,
        };
        if is_right { Ok(Some((leaf, at, exact))) } else { Err(Error::corrupt("the index leads to the wrong place")) }
    }

    /// Contents of the record with exactly this key.
    pub fn get(&self, cache: &mut MetaCache, key: &dyn Key) -> Result<Option<Vec<u8>>> {
        Ok(self.get_with_key(cache, key)?.map(|(_, data)| data))
    }

    /// Like [`Self::get`], but also returns the key as it is stored (upper and lower case may differ).
    pub fn get_with_key(&self, cache: &mut MetaCache, key: &dyn Key) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        match self.find_leaf(cache, key)? {
            Some((leaf, Some(i), true)) => {
                let k = leaf.key(i)?;
                Ok(Some((k.to_vec(), leaf.record(i)[2 + k.len()..].to_vec())))
            }
            _ => Ok(None),
        }
    }

    /// Visits all records from `from` on in order, until the callback returns false.
    pub fn scan(
        &self,
        cache: &mut MetaCache,
        from: &dyn Key,
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let Some((mut leaf, at, exact)) = self.find_leaf(cache, from)? else { return Ok(()) };
        let mut i = match (at, exact) {
            (Some(i), true) => i,
            (Some(i), false) => i + 1,
            (None, _) => 0,
        };
        let mut left = self.hdr.total_nodes;
        loop {
            while i < leaf.len() {
                let k = leaf.key(i)?;
                if !visit(k, &leaf.record(i)[2 + k.len()..])? {
                    return Ok(());
                }
                i += 1;
            }
            // With a wrong connection, records would be missing without a word.
            let (num, next) = (leaf.num, leaf.next());
            if next == 0 {
                return if num == self.hdr.last_leaf { Ok(()) } else { Err(Error::corrupt("the index ends too early")) };
            }
            left = left.checked_sub(1).ok_or_else(|| Error::corrupt("index nodes form a loop"))?;
            let last = from.owner(leaf.key(leaf.len() - 1)?)?;
            leaf = self.read_leaf(cache, next, from)?;
            if leaf.prev() != num || !can_follow(last, from.owner(leaf.key(0)?)?) {
                return Err(Error::corrupt("index nodes are not connected"));
            }
            i = 0;
        }
    }

    // ---- changing ----

    /// Nodes that must be free before a record is added or removed: one split per level and a new root.
    pub fn reserve(&self) -> u32 {
        u32::from(self.hdr.depth) + 2
    }

    /// Overwrites the beginning of an existing record. Its length stays the same.
    pub fn update(&mut self, cache: &mut MetaCache, key: &dyn Key, data: &[u8]) -> Result<()> {
        let Some((leaf, Some(i), true)) = self.find_leaf(cache, key)? else { return Err(Error::NotFound) };
        let at = leaf.offset(i) + 2 + leaf.key(i)?.len();
        if leaf.offset(i + 1) - at < data.len() {
            return Err(Error::corrupt("record is shorter than expected"));
        }
        self.write_bytes(cache, self.node_at(leaf.num) + at as u64, data)
    }

    pub fn insert(&mut self, cache: &mut MetaCache, key: &dyn Key, data: &[u8]) -> Result<()> {
        let mut rec = key.encode();
        rec.extend_from_slice(data);
        if rec.len() % 2 != 0 {
            rec.push(0);
        }
        if rec.len() + 2 > self.node_size() - DESCRIPTOR - 2 {
            return Err(Error::corrupt("record is too large for this index"));
        }
        self.hdr_changed = true;
        if self.hdr.depth == 0 {
            let num = self.take_node(cache)?;
            let mut n = Node::new(num, self.node_size(), KIND_LEAF, 1);
            n.fill(&[rec]);
            self.write_node(cache, &n)?;
            (self.hdr.depth, self.hdr.root) = (1, num);
            (self.hdr.first_leaf, self.hdr.last_leaf) = (num, num);
        } else {
            let change = self.insert_below(cache, self.hdr.root, self.hdr.depth, key, rec)?;
            self.grow(cache, change)?;
        }
        self.hdr.leaf_records = self.hdr.leaf_records.saturating_add(1);
        Ok(())
    }

    fn insert_below(&mut self, cache: &mut MetaCache, num: u32, height: u16, key: &dyn Key, rec: Vec<u8>) -> Result<Change> {
        let mut n = if height == 1 { self.read_leaf(cache, num, key)? } else { self.read_level(cache, num, height)? };
        let (at, exact) = self.search(&n, key)?;
        if height > 1 {
            let i = at.unwrap_or(0);
            let child = self.child(&n, i)?;
            let change = self.insert_below(cache, child, height - 1, key, rec)?;
            return self.child_changed(cache, n, i, child, change);
        }
        if exact {
            return Err(Error::Exists);
        }
        let i = at.map_or(0, |a| a + 1);
        if n.insert(i, &rec) {
            self.write_node(cache, &n)?;
            let first_key = if i == 0 { Some(n.key(0)?.to_vec()) } else { None };
            return Ok(Change { first_key, ..Default::default() });
        }
        let mut recs = n.records();
        // Adding at the very end is the usual case when copying many files. Keep the old node
        // full then instead of leaving a half-empty one behind each time.
        let appended = i == recs.len() && n.next() == 0;
        recs.insert(i, rec);
        let cut = if appended { Some(i) } else { None };
        let mut change = self.store(cache, n, recs, cut)?;
        if i != 0 {
            change.first_key = None;
        }
        Ok(change)
    }

    /// Adjusts an index node after something changed in one of its children.
    fn child_changed(&mut self, cache: &mut MetaCache, n: Node, i: usize, child: u32, change: Change) -> Result<Change> {
        if !change.empty && change.first_key.is_none() && change.split.is_none() {
            return Ok(Change::default());
        }
        let mut recs = n.records();
        let mut first_changed = false;
        if change.empty {
            recs.remove(i);
            first_changed = i == 0;
            if recs.is_empty() {
                self.drop_node(cache, n)?;
                return Ok(Change { empty: true, ..Default::default() });
            }
        } else if let Some(k) = change.first_key {
            recs[i] = self.index_record(&k, child);
            first_changed = i == 0;
        }
        if let Some((k, right)) = change.split {
            recs.insert(i + 1, self.index_record(&k, right));
        }
        let mut result = self.store(cache, n, recs, None)?;
        if !first_changed {
            result.first_key = None;
        }
        Ok(result)
    }

    fn index_record(&self, key: &[u8], child: u32) -> Vec<u8> {
        let mut r = vec![0u8; self.index_key_len(key.len()) + 4];
        put_be16(&mut r, 0, key.len() as u16);
        r[2..2 + key.len()].copy_from_slice(key);
        let at = r.len() - 4;
        put_be32(&mut r, at, child);
        r
    }

    /// Writes a node with new records and splits it if they no longer fit.
    /// Always reports the first key, the caller knows whether that matters.
    fn store(&mut self, cache: &mut MetaCache, mut n: Node, mut recs: Vec<Vec<u8>>, cut: Option<usize>) -> Result<Change> {
        let room = self.node_size() - DESCRIPTOR - 2;
        let mut split = None;
        if needed(&recs) > room {
            let cut = cut.unwrap_or_else(|| {
                let half = needed(&recs) / 2;
                let mut sum = 0;
                let i = recs.iter().position(|r| {
                    sum += r.len() + 2;
                    sum > half
                });
                i.unwrap_or(1).max(1)
            });
            let mut right = recs.split_off(cut);
            // Large records can make the halves uneven.
            while needed(&right) > room && right.len() > 1 {
                recs.push(right.remove(0));
            }
            while needed(&recs) > room && recs.len() > 1 {
                right.insert(0, recs.pop().expect("not empty"));
            }
            if needed(&recs) > room || needed(&right) > room {
                return Err(Error::corrupt("records do not fit into two nodes"));
            }
            let num = self.take_node(cache)?;
            let mut r = Node::new(num, self.node_size(), n.kind(), n.height());
            r.fill(&right);
            r.set_prev(n.num);
            r.set_next(n.next());
            if n.next() != 0 {
                let mut after = self.read_node(cache, n.next())?;
                after.set_prev(num);
                self.write_node(cache, &after)?;
            } else if n.kind() == KIND_LEAF {
                self.hdr.last_leaf = num;
            }
            n.set_next(num);
            self.write_node(cache, &r)?;
            split = Some((r.key(0)?.to_vec(), num));
        }
        n.fill(&recs);
        self.write_node(cache, &n)?;
        self.hdr_changed = true;
        Ok(Change { first_key: Some(n.key(0)?.to_vec()), split, empty: false })
    }

    /// Adds a new root if the old one was split.
    fn grow(&mut self, cache: &mut MetaCache, change: Change) -> Result<()> {
        let Some((right_key, right)) = change.split else { return Ok(()) };
        if self.hdr.depth >= MAX_DEPTH {
            return Err(Error::corrupt("index is too deep"));
        }
        let left = self.hdr.root;
        let left_key = self.read_node(cache, left)?.key(0)?.to_vec();
        let num = self.take_node(cache)?;
        self.hdr.depth += 1;
        let mut root = Node::new(num, self.node_size(), KIND_INDEX, self.hdr.depth as u8);
        root.fill(&[self.index_record(&left_key, left), self.index_record(&right_key, right)]);
        self.write_node(cache, &root)?;
        self.hdr.root = num;
        Ok(())
    }

    /// Removes a record and returns its contents.
    pub fn remove(&mut self, cache: &mut MetaCache, key: &dyn Key) -> Result<Vec<u8>> {
        if self.hdr.depth == 0 {
            return Err(Error::NotFound);
        }
        let mut removed = Vec::new();
        let change = self.remove_below(cache, self.hdr.root, self.hdr.depth, key, &mut removed)?;
        self.hdr_changed = true;
        self.hdr.leaf_records = self.hdr.leaf_records.saturating_sub(1);
        if change.empty {
            self.hdr.depth = 0;
            self.hdr.root = 0;
            return Ok(removed);
        }
        self.grow(cache, change)?;
        // An index node with a single child is only a detour.
        while self.hdr.depth > 1 {
            let root = self.read_level(cache, self.hdr.root, self.hdr.depth)?;
            if root.len() > 1 {
                break;
            }
            self.hdr.root = self.child(&root, 0)?;
            self.hdr.depth -= 1;
            self.release_node(cache, root.num)?;
        }
        Ok(removed)
    }

    fn remove_below(&mut self, cache: &mut MetaCache, num: u32, height: u16, key: &dyn Key, removed: &mut Vec<u8>) -> Result<Change> {
        let mut n = if height == 1 { self.read_leaf(cache, num, key)? } else { self.read_level(cache, num, height)? };
        let (at, exact) = self.search(&n, key)?;
        if height > 1 {
            let i = at.unwrap_or(0);
            let child = self.child(&n, i)?;
            let change = self.remove_below(cache, child, height - 1, key, removed)?;
            return self.child_changed(cache, n, i, child, change);
        }
        let (Some(i), true) = (at, exact) else { return Err(Error::NotFound) };
        let k = n.key(i)?.len();
        *removed = n.record(i)[2 + k..].to_vec();
        if n.len() == 1 {
            self.drop_node(cache, n)?;
            return Ok(Change { empty: true, ..Default::default() });
        }
        n.remove(i);
        self.write_node(cache, &n)?;
        let first_key = if i == 0 { Some(n.key(0)?.to_vec()) } else { None };
        Ok(Change { first_key, ..Default::default() })
    }

    /// Takes an empty node out of the chain of its neighbours and frees it.
    fn drop_node(&mut self, cache: &mut MetaCache, n: Node) -> Result<()> {
        let (prev, next) = (n.prev(), n.next());
        if prev != 0 {
            let mut p = self.read_node(cache, prev)?;
            p.set_next(next);
            self.write_node(cache, &p)?;
        } else if n.kind() == KIND_LEAF {
            self.hdr.first_leaf = next;
        }
        if next != 0 {
            let mut x = self.read_node(cache, next)?;
            x.set_prev(prev);
            self.write_node(cache, &x)?;
        } else if n.kind() == KIND_LEAF {
            self.hdr.last_leaf = prev;
        }
        self.release_node(cache, n.num)
    }

    // ---- which nodes are in use ----

    /// Calls `f` with every map record: (position in the file, first node it covers, bytes).
    /// Stops when `f` returns true.
    fn visit_maps(&self, cache: &mut MetaCache, mut f: impl FnMut(u64, u32, &[u8]) -> bool) -> Result<bool> {
        let mut num = 0u32;
        let mut covered = 0u32;
        let mut left = self.hdr.total_nodes;
        loop {
            let n = self.read_node(cache, num)?;
            let (kind, rec) = if num == 0 { (KIND_HEADER, 2) } else { (KIND_MAP, 0) };
            if n.kind() != kind || n.len() <= rec {
                return Err(Error::corrupt("index has a damaged node map"));
            }
            let map = n.record(rec);
            if f(self.node_at(num) + n.offset(rec) as u64, covered, map) {
                return Ok(true);
            }
            covered = covered.saturating_add(map.len() as u32 * 8);
            num = n.next();
            if num == 0 {
                return Ok(false);
            }
            left = left.checked_sub(1).ok_or_else(|| Error::corrupt("index node maps form a loop"))?;
        }
    }

    /// Marks a free node as used and returns its number.
    fn take_node(&mut self, cache: &mut MetaCache) -> Result<u32> {
        let total = self.hdr.total_nodes;
        let mut hit = None;
        self.visit_maps(cache, |at, first, map| {
            for (i, &b) in map.iter().enumerate() {
                if b != 0xFF {
                    let num = first.saturating_add(i as u32 * 8 + b.leading_ones());
                    if num < total {
                        hit = Some((at + i as u64, b | (0x80 >> b.leading_ones()), num));
                        return true;
                    }
                    return false;
                }
            }
            false
        })?;
        let (at, byte, num) = hit.ok_or(Error::NoSpace)?;
        self.write_bytes(cache, at, &[byte])?;
        self.hdr.free_nodes =
            self.hdr.free_nodes.checked_sub(1).ok_or_else(|| Error::corrupt("index miscounted its free nodes"))?;
        self.hdr_changed = true;
        Ok(num)
    }

    fn release_node(&mut self, cache: &mut MetaCache, num: u32) -> Result<()> {
        let mut hit = None;
        self.visit_maps(cache, |at, first, map| {
            let Some(bit) = num.checked_sub(first).filter(|b| b / 8 < map.len() as u32) else { return false };
            hit = Some((at + u64::from(bit / 8), map[(bit / 8) as usize], 0x80u8 >> (bit % 8)));
            true
        })?;
        let Some((at, byte, mask)) = hit.filter(|(_, byte, mask)| byte & mask != 0) else {
            return Err(Error::corrupt("index node was already free"));
        };
        self.write_bytes(cache, at, &[byte & !mask])?;
        // Newer versions of macOS expect unused nodes to be empty.
        let zero = vec![0u8; self.node_size()];
        self.write_bytes(cache, self.node_at(num), &zero)?;
        self.hdr.free_nodes = self.hdr.free_nodes.saturating_add(1);
        self.hdr_changed = true;
        Ok(())
    }

    /// Takes the enlarged file into use. Its new part must already be filled with zeros.
    pub fn extended(&mut self, cache: &mut MetaCache) -> Result<()> {
        let old = self.hdr.total_nodes;
        let new = u32::try_from(self.fork.size / u64::from(self.hdr.node_size))
            .map_err(|_| Error::corrupt("index is too large"))?;
        // Find the last map node and how many nodes the maps cover so far.
        let (mut last_map, mut covered, mut left) = (0u32, 0u32, old);
        loop {
            let n = self.read_node(cache, last_map)?;
            covered = covered.saturating_add(n.record(if last_map == 0 { 2 } else { 0 }).len() as u32 * 8);
            if n.next() == 0 {
                break;
            }
            last_map = n.next();
            left = left.checked_sub(1).ok_or_else(|| Error::corrupt("index node maps form a loop"))?;
        }
        self.hdr.total_nodes = new;
        let mut added = 0u32;
        let map_len = self.node_size() - DESCRIPTOR - 6;
        while covered < new {
            let num = old + added;
            let mut m = Node::new(num, self.node_size(), KIND_MAP, 0);
            m.fill(&[vec![0u8; map_len]]);
            self.write_node(cache, &m)?;
            let mut before = self.read_node(cache, last_map)?;
            before.set_next(num);
            self.write_node(cache, &before)?;
            last_map = num;
            covered = covered.saturating_add(map_len as u32 * 8);
            added += 1;
        }
        self.hdr.free_nodes += new - old;
        self.hdr_changed = true;
        for num in old..old + added {
            self.mark_used(cache, num)?;
        }
        Ok(())
    }

    fn mark_used(&mut self, cache: &mut MetaCache, num: u32) -> Result<()> {
        let mut hit = None;
        self.visit_maps(cache, |at, first, map| {
            let Some(bit) = num.checked_sub(first).filter(|b| b / 8 < map.len() as u32) else { return false };
            hit = Some((at + u64::from(bit / 8), map[(bit / 8) as usize] | 0x80u8 >> (bit % 8)));
            true
        })?;
        let (at, byte) = hit.ok_or_else(|| Error::corrupt("index node has no place in the map"))?;
        self.write_bytes(cache, at, &[byte])?;
        self.hdr.free_nodes -= 1;
        Ok(())
    }

    /// Writes the header fields back into node 0 if they changed.
    pub fn save_header(&mut self, cache: &mut MetaCache) -> Result<()> {
        if !self.hdr_changed {
            return Ok(());
        }
        let mut b = [0u8; 44];
        self.read_bytes(cache, 0, &mut b)?;
        let h = &self.hdr;
        put_be16(&mut b, 14, h.depth);
        put_be32(&mut b, 16, h.root);
        put_be32(&mut b, 20, h.leaf_records);
        put_be32(&mut b, 24, h.first_leaf);
        put_be32(&mut b, 28, h.last_leaf);
        put_be32(&mut b, 36, h.total_nodes);
        put_be32(&mut b, 40, h.free_nodes);
        self.write_bytes(cache, 0, &b)?;
        self.hdr_changed = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(k: u8, len: usize) -> Vec<u8> {
        let mut r = vec![0, 2, 0, k];
        r.resize(4 + len, k);
        r
    }

    #[test]
    fn node_insert_and_remove_keep_order() {
        let mut n = Node::new(1, 512, KIND_LEAF, 1);
        assert!(n.insert(0, &rec(5, 10)));
        assert!(n.insert(0, &rec(1, 20)));
        assert!(n.insert(1, &rec(3, 4)));
        n.check().unwrap();
        assert_eq!(n.records(), [rec(1, 20), rec(3, 4), rec(5, 10)]);
        n.remove(1);
        n.check().unwrap();
        assert_eq!(n.records(), [rec(1, 20), rec(5, 10)]);
        assert!(!n.insert(0, &rec(9, 480)));
        n.remove(0);
        n.remove(0);
        n.check().unwrap();
        assert_eq!(n.len(), 0);
        assert!(n.data[DESCRIPTOR..510].iter().all(|&b| b == 0));
    }

    #[test]
    fn damaged_nodes_are_rejected() {
        let mut n = Node::new(1, 512, KIND_LEAF, 1);
        n.insert(0, &rec(1, 20));
        n.set_len(300);
        assert!(n.check().is_err());
        n.set_len(1);
        n.set_offset(1, 600);
        assert!(n.check().is_err());
    }

    #[test]
    fn fork_map_finds_pieces() {
        let mut m = ForkMap::default();
        m.append(Extent { start: 100, count: 10 });
        m.append(Extent { start: 110, count: 5 });
        m.append(Extent { start: 50, count: 5 });
        assert_eq!(m.runs.len(), 2);
        assert_eq!(m.find(0), Some((100, 15)));
        assert_eq!(m.find(16), Some((51, 4)));
        assert_eq!(m.find(20), None);
        assert_eq!(m.locate(512, 14 * 512 + 10, 1000).unwrap(), [(114 * 512 + 10, 502), (50 * 512, 498)]);
        assert_eq!(m.cut(12), [Extent { start: 50, count: 5 }, Extent { start: 112, count: 3 }]);
        assert_eq!((m.blocks, m.mapped()), (12, 12));
    }
}
