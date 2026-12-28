//! Trees of sorted records.
//!
//! Nodes refer to the nodes below them by position, or by a number that has to be looked up in
//! an object map. A map is a tree as well. For every object it knows where each version of it is.

use super::blocks::{Block, Blocks, Vault, kind, lock};
use super::writer::Writer;
use crate::bytes::*;
use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex};

pub(super) const NODE_HEADER: usize = 56;
/// The root ends with a description of the whole tree.
pub(super) const FOOTER: usize = 40;
pub(super) const NO_VALUE: usize = 0xFFFF;

// Properties of a node.
pub(super) const ROOT: u16 = 1;
pub(super) const LEAF: u16 = 2;
/// Keys and values all have the same size.
pub(super) const FIXED: u16 = 4;
/// In sealed volumes, nodes also know the hashes of the nodes below them.
const HASHED: u16 = 8;

/// Property of a tree: nodes are found by position.
const PHYSICAL: u32 = 0x10;

// Properties of an entry in an object map.
pub(super) const DELETED: u32 = 1;
pub(super) const ENCRYPTED: u32 = 4;
/// Nodes of sealed volumes have neither a number nor a checksum.
pub(super) const NO_HEADER: u32 = 8;
/// Changes every time a Mac begins to encrypt or decrypt a volume that already has something on it. The map
/// has this property as well. Everything that still differs from it has to be done.
pub(super) const GENERATION: u32 = 0x10;

pub(super) fn damaged(what: &str) -> Error {
    Error::Corrupt(format!("tree: {what}"))
}

#[derive(Clone)]
pub(super) struct Node {
    pub block: Block,
    pub level: u16,
    pub count: usize,
    pub fixed: bool,
    hashed: bool,
    /// Start of the list of records, start of the keys, end of the values.
    table: usize,
    keys: usize,
    end: usize,
}

impl Node {
    pub fn new(block: Block, root: bool) -> Result<Node> {
        let (flags, level) = (le16(&block, 32), le16(&block, 34));
        let count = le32(&block, 36) as usize;
        let table = NODE_HEADER + usize::from(le16(&block, 40));
        let keys = table + usize::from(le16(&block, 42));
        let end = block.len() - if root { FOOTER } else { 0 };
        let fixed = flags & FIXED != 0;
        let entry = if fixed { 4 } else { 8 };
        let fits = keys <= end && count.checked_mul(entry).is_some_and(|n| n <= keys - table);
        if !fits || (flags & ROOT != 0) != root || (flags & LEAF != 0) != (level == 0) {
            return Err(damaged("impossible node"));
        }
        Ok(Node { block, level, count, fixed, hashed: flags & HASHED != 0, table, keys, end })
    }

    /// Position of a record. `sizes` are those of keys and values if all are the same.
    pub fn place(&self, i: usize, sizes: (usize, usize)) -> Result<(Range<usize>, Range<usize>)> {
        let at = |n: usize| usize::from(le16(&self.block, self.table + n));
        let (key, key_len, back, len) = if self.fixed {
            // Records above the leaves only have the number of a node as their value.
            (at(i * 4), sizes.0, at(i * 4 + 2), if self.level == 0 { sizes.1 } else { 8 })
        } else {
            (at(i * 8), at(i * 8 + 2), at(i * 8 + 4), at(i * 8 + 6))
        };
        let key = self.keys + key..self.keys + key + key_len;
        let value = match self.end.checked_sub(back) {
            _ if back == NO_VALUE => 0..0,
            Some(start) => start..start + len,
            None => return Err(damaged("impossible record")),
        };
        // Every key starts with a number of 64 bits.
        if key.end > self.end || value.end > self.end || key.len() < 8 {
            return Err(damaged("impossible record"));
        }
        Ok((key, value))
    }

    /// Number of records from the start for which `test` is true.
    pub fn first(&self, sizes: (usize, usize), test: impl Fn(&[u8]) -> bool) -> Result<usize> {
        let (mut from, mut to) = (0, self.count);
        while from < to {
            let mid = (from + to) / 2;
            if test(&self.block[self.place(mid, sizes)?.0]) { from = mid + 1 } else { to = mid }
        }
        Ok(from)
    }
}

/// A record in a leaf.
pub struct Record {
    pub(super) block: Block,
    pub(super) key: Range<usize>,
    pub(super) value: Range<usize>,
}

impl Record {
    pub fn key(&self) -> &[u8] {
        &self.block[self.key.clone()]
    }
    pub fn value(&self) -> &[u8] {
        &self.block[self.value.clone()]
    }
}

#[derive(Clone)]
pub struct Tree {
    blocks: Arc<Blocks>,
    /// Without its root, nothing can be found in it.
    pub(super) has_root: bool,
    pub(super) root: Node,
    pub(super) sizes: (usize, usize),
    /// Where the nodes are, unless they are found by position. And the number of the root.
    pub(super) map: Option<(Arc<ObjectMap>, u64)>,
}

impl Tree {
    /// Takes the place of a tree whose root cannot be read.
    pub(super) fn unusable(blocks: &Arc<Blocks>, map: &Arc<ObjectMap>) -> Tree {
        let mut b = vec![0; blocks.size() as usize];
        put_le16(&mut b, 32, ROOT | LEAF);
        let root = Node::new(Block::own(b), true).expect("an empty node");
        Tree { blocks: blocks.clone(), has_root: false, root, sizes: (0, 0), map: Some((map.clone(), 0)) }
    }

    /// `map` and the number of the root are needed for trees whose nodes are not found by position.
    pub fn open(blocks: &Arc<Blocks>, root: Block, map: Option<(&Arc<ObjectMap>, u64)>) -> Result<Tree> {
        let info = root.len() - FOOTER;
        if le32(&root, info + 4) as usize != root.len() {
            return Err(damaged("nodes have an unknown size"));
        }
        let map = match map {
            _ if le32(&root, info) & PHYSICAL != 0 => None,
            Some((m, oid)) => Some((m.clone(), oid)),
            None => return Err(damaged("nodes cannot be found")),
        };
        let sizes = (le32(&root, info + 8) as usize, le32(&root, info + 12) as usize);
        let limit = root.len();
        let root = Node::new(root, true)?;
        // Every key starts with a number of 64 bits.
        if sizes.0 > limit || sizes.1 > limit || root.fixed && sizes.0 < 8 {
            return Err(damaged("impossible size of records"));
        }
        Ok(Tree { blocks: blocks.clone(), has_root: true, root, sizes, map })
    }

    /// Opens a tree that is found by position.
    pub fn at(blocks: &Arc<Blocks>, no: u64) -> Result<Tree> {
        Tree::open(blocks, blocks.at(no, kind::TREE)?, None)
    }

    /// The number of the node to which a record leads.
    pub(super) fn number_below(&self, node: &Node, i: usize) -> Result<u64> {
        let value = &node.block[node.place(i, self.sizes)?.1];
        if value.len() < 8 {
            return Err(damaged("impossible record"));
        }
        let number = le64(value, 0);
        // Apple's description does not mention that these are counted from the root.
        let hashed = self.map.as_ref().filter(|_| node.hashed);
        Ok(hashed.map_or(number, |(_, root)| root.wrapping_add(number)))
    }

    pub(super) fn child(&self, node: &Node, i: usize) -> Result<Node> {
        let number = self.number_below(node, i)?;
        if node.level == 0 { Err(damaged("node on the wrong level")) } else { self.node(number, node.level - 1) }
    }

    /// The node with this number, which has to be on this level.
    pub(super) fn node(&self, number: u64, level: u16) -> Result<Node> {
        let block = match &self.map {
            Some((map, _)) => map.load(number)?,
            None => self.blocks.at(number, kind::TREE_NODE)?,
        };
        let child = Node::new(block, false)?;
        // Without this, a damaged tree could be endless.
        if child.level != level {
            return Err(damaged("node on the wrong level"));
        }
        Ok(child)
    }

    /// The last record for which `test` is true. It has to be true for all records before it.
    pub fn last(&self, test: impl Fn(&[u8]) -> bool) -> Result<Option<Record>> {
        let mut node = self.root.clone();
        loop {
            let Some(i) = node.first(self.sizes, &test)?.checked_sub(1) else { return Ok(None) };
            if node.level == 0 {
                let (key, value) = node.place(i, self.sizes)?;
                return Ok(Some(Record { block: node.block, key, value }));
            }
            node = self.child(&node, i)?;
        }
    }

    /// Goes through all records. After an error, it goes on behind the damaged node.
    pub fn records(&self) -> Records<'_> {
        Records { tree: self, path: vec![(self.root.clone(), 0)], left: self.blocks.count() }
    }

    /// Goes through the records, starting with the first one for which `skip` is not true.
    pub fn from(&self, skip: impl Fn(&[u8]) -> bool) -> Result<Records<'_>> {
        let mut path = Vec::with_capacity(usize::from(self.root.level) + 1);
        let mut node = self.root.clone();
        loop {
            let i = node.first(self.sizes, &skip)?;
            if node.level == 0 {
                path.push((node, i));
                return Ok(Records { tree: self, path, left: self.blocks.count() });
            }
            // The node before may end with records that are wanted.
            let i = i.saturating_sub(1);
            if i >= node.count {
                return Ok(Records { tree: self, path: Vec::new(), left: 0 });
            }
            let child = self.child(&node, i)?;
            path.push((node, i + 1));
            node = child;
        }
    }
}

/// Goes through records in their order.
pub struct Records<'t> {
    tree: &'t Tree,
    /// The way down to the current leaf, with the next record of every node.
    path: Vec<(Node, usize)>,
    /// There cannot be more nodes than blocks.
    left: u64,
}

impl Records<'_> {
    pub fn next(&mut self) -> Result<Option<Record>> {
        loop {
            let Some((node, i)) = self.path.last_mut() else { return Ok(None) };
            if *i >= node.count {
                self.path.pop();
                continue;
            }
            let this = *i;
            *i += 1;
            if node.level == 0 {
                let (key, value) = node.place(this, self.tree.sizes)?;
                return Ok(Some(Record { block: node.block.clone(), key, value }));
            }
            self.left = self.left.checked_sub(1).ok_or_else(|| damaged("too many nodes"))?;
            let child = self.tree.child(node, this)?;
            self.path.push((child, 0));
        }
    }
}

/// Finds objects by their number.
#[derive(Clone)]
pub struct ObjectMap {
    blocks: Arc<Blocks>,
    tree: Option<Arc<Tree>>,
    /// Objects that got a new place after the last checkpoint, or none any more.
    moved: Arc<Mutex<BTreeMap<u64, Option<u64>>>>,
    /// Later versions are not wanted.
    xid: u64,
    /// Opens the nodes of an encrypted volume.
    vault: Option<Arc<Vault>>,
    /// What every entry has if no Mac is in the middle of something.
    properties: u32,
}

impl ObjectMap {
    pub(super) fn open(blocks: &Arc<Blocks>, no: u64, xid: u64, vault: Option<Arc<Vault>>) -> Result<ObjectMap> {
        let map = blocks.at(no, kind::OBJECT_MAP)?;
        let tree = Tree::at(blocks, le64(&map, 48))?;
        if tree.sizes != (16, 16) || !tree.root.fixed {
            return Err(damaged("unknown kind of object map"));
        }
        let properties = le32(&map, 32) & GENERATION | if vault.is_some() { ENCRYPTED } else { 0 };
        Ok(ObjectMap { blocks: blocks.clone(), tree: Some(Arc::new(tree)), moved: Arc::default(), xid, vault, properties })
    }

    /// A map of objects whose places are known.
    pub(super) fn of(blocks: &Arc<Blocks>, places: BTreeMap<u64, u64>) -> ObjectMap {
        let moved = Arc::new(Mutex::new(places.into_iter().map(|(oid, no)| (oid, Some(no))).collect()));
        ObjectMap { blocks: blocks.clone(), tree: None, moved, xid: u64::MAX, vault: None, properties: 0 }
    }

    #[cfg(test)]
    pub(super) fn with_properties_for_test(&self, properties: u32) -> ObjectMap {
        ObjectMap { properties: self.properties & !GENERATION | properties, ..self.clone() }
    }

    /// What the objects have to be encrypted with.
    pub(super) fn vault(&self) -> Option<&Arc<Vault>> {
        self.vault.as_ref()
    }

    /// The map as it was after an earlier change. Everything a snapshot needs is still in it.
    pub(super) fn as_of(&self, xid: u64) -> ObjectMap {
        ObjectMap { xid, moved: Arc::default(), ..self.clone() }
    }

    /// The map as it is on the disk now. Later changes do not get into this one.
    pub(super) fn on_disk(&self) -> ObjectMap {
        ObjectMap { moved: Arc::default(), ..self.clone() }
    }

    /// Notes a new place, and returns what was noted before.
    pub(super) fn set_place(&self, oid: u64, place: Option<u64>) -> Option<Option<u64>> {
        lock(&self.moved).insert(oid, place)
    }

    /// The opposite of [`set_place`](Self::set_place).
    pub(super) fn take_back(&self, oid: u64, before: Option<Option<u64>>) {
        let mut moved = lock(&self.moved);
        match before {
            Some(place) => _ = moved.insert(oid, place),
            None => _ = moved.remove(&oid),
        }
    }

    /// How many objects have a new place.
    pub(super) fn moved(&self) -> usize {
        lock(&self.moved).len()
    }

    /// Where an object is that is going to change.
    pub(super) fn place(&self, oid: u64) -> Result<u64> {
        let missing = || Error::Corrupt(format!("object {oid} is missing"));
        if let Some(place) = lock(&self.moved).get(&oid) {
            return place.ok_or_else(missing);
        }
        let tree = self.tree.as_ref().ok_or_else(missing)?;
        let mut versions = tree.from(|k| le64(k, 0) < oid)?;
        let r = versions.next()?.filter(|r| le64(r.key(), 0) == oid && r.value().len() >= 16).ok_or_else(missing)?;
        if versions.next()?.is_some_and(|r| le64(r.key(), 0) == oid) {
            return Err(damaged("an object has several versions, although there is no snapshot"));
        }
        if le32(r.value(), 0) != self.properties || le32(r.value(), 4) != self.blocks.size() {
            return Err(damaged("unknown kind of object"));
        }
        Ok(le64(r.value(), 8))
    }

    /// Where an object is, as far as the map knows.
    pub(super) fn place_of(&self, oid: u64) -> Option<u64> {
        if let Some(place) = lock(&self.moved).get(&oid) {
            return *place;
        }
        let r = self.tree.as_ref()?.last(|k| k.len() >= 16 && (le64(k, 0), le64(k, 8)) <= (oid, self.xid)).ok()??;
        (le64(r.key(), 0) == oid && r.value().len() >= 16).then(|| le64(r.value(), 8))
    }

    /// The numbers of all objects, in the order of their places on the disk. If the map itself is damaged, some can
    /// be missing.
    pub(super) fn all(&self) -> Vec<u64> {
        let mut newest = HashMap::<u64, (u64, Option<u64>)>::new();
        let mut left = self.blocks.count();
        if let Some(tree) = &self.tree {
            let mut todo = vec![tree.root.clone()];
            while let Some(node) = todo.pop() {
                for i in 0..node.count {
                    if node.level > 0 {
                        // There cannot be more nodes than blocks.
                        todo.extend(tree.child(&node, i).ok().filter(|_| left > 0));
                        left = left.saturating_sub(1);
                        continue;
                    }
                    let Ok((key, value)) = node.place(i, tree.sizes) else { continue };
                    let (key, value) = (&node.block[key], &node.block[value]);
                    if key.len() < 16 || value.len() < 16 {
                        continue;
                    }
                    let (oid, xid) = (le64(key, 0), le64(key, 8));
                    if xid <= self.xid && newest.get(&oid).is_none_or(|known| known.0 <= xid) {
                        newest.insert(oid, (xid, (le32(value, 0) & DELETED == 0).then(|| le64(value, 8))));
                    }
                }
            }
        }
        newest.extend(lock(&self.moved).iter().map(|(&oid, &place)| (oid, (u64::MAX, place))));
        let mut places: Vec<(u64, u64)> = newest.into_iter().filter_map(|(oid, (_, place))| Some((place?, oid))).collect();
        places.sort_unstable();
        places.into_iter().map(|(_, oid)| oid).collect()
    }

    /// Whether something has several versions, as snapshots need them.
    pub(super) fn has_old_versions(&self) -> Result<bool> {
        let Some(tree) = &self.tree else { return Ok(false) };
        let (mut all, mut before) = (tree.from(|_| false)?, None);
        while let Some(r) = all.next()? {
            let oid = le64(r.key(), 0);
            if before.replace(oid) == Some(oid) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Enters the new places. The map with this number moves, too. Returns its new version and place. This one
    /// stays as it is, so that everything can still be read if the checkpoint fails.
    pub(super) fn save(&self, w: &mut Writer, no: u64) -> Result<(ObjectMap, u64)> {
        let mut head = self.blocks.at(no, kind::OBJECT_MAP)?.to_vec();
        let mut tree = Tree::at(&self.blocks, le64(&head, 48))?;
        let moved = lock(&self.moved).clone();
        for (oid, place) in moved {
            let order = |k: &[u8]| le64(k, 0).cmp(&oid);
            let Some(place) = place else {
                tree.remove(w, &order)?;
                continue;
            };
            let key = [oid.to_le_bytes(), w.xid.to_le_bytes()].concat();
            let value = [u64::from(self.blocks.size()) << 32 | u64::from(self.properties), place].map(u64::to_le_bytes).concat();
            tree.put(w, &order, &key, &value)?;
        }
        put_le64(&mut head, 48, tree.root.block.oid());
        let no = w.put_at(Some(no), head)?.oid();
        Ok((ObjectMap { tree: Some(Arc::new(tree)), xid: w.xid, moved: Arc::default(), ..self.clone() }, no))
    }

    /// The newest version of an object.
    pub fn load(&self, oid: u64) -> Result<Block> {
        let place = lock(&self.moved).get(&oid).copied();
        if let Some(Some(no)) = place {
            // It is encrypted in the same way as everything else.
            let block = self.vault.as_ref().map_or_else(|| self.blocks.raw(no), |v| self.blocks.decrypted(no, v))?;
            return Blocks::verified(block, no, oid);
        }
        let Some(tree) = self.tree.as_ref().filter(|_| place.is_none()) else {
            return Err(Error::Corrupt(format!("object {oid} is missing")));
        };
        let wanted = (oid, self.xid);
        // Nodes without a fixed size of records would be damaged, but must not cause a crash.
        let key = |k: &[u8]| (le64(k, 0), if k.len() < 16 { 0 } else { le64(k, 8) });
        let found = tree.last(|k| key(k) <= wanted)?.filter(|r| key(r.key()).0 == oid && r.value().len() >= 16);
        let Some(r) = found else { return Err(Error::Corrupt(format!("object {oid} is missing"))) };
        let (flags, size, no) = (le32(r.value(), 0), le32(r.value(), 4), le64(r.value(), 8));
        if flags & DELETED != 0 {
            return Err(Error::Corrupt(format!("object {oid} was deleted")));
        }
        if size != self.blocks.size() {
            return Err(Error::Corrupt(format!("object {oid} has an impossible size")));
        }
        let block = match &self.vault {
            _ if flags & ENCRYPTED == 0 => self.blocks.raw(no)?,
            Some(v) => self.blocks.decrypted(no, v)?,
            None => return Err(Error::Encrypted),
        };
        if flags & NO_HEADER != 0 { Ok(block) } else { Blocks::verified(block, no, oid) }
    }
}
