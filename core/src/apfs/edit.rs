//! Changing trees.
//!
//! A node is never repaired in place. Its records are put together again without gaps between
//! them, and the [`Writer`] decides where the new version of the node goes.

use super::blocks::{Block, HEADER, kind};
use super::tree::{FIXED, FOOTER, LEAF, NO_VALUE, NODE_HEADER, Node, ROOT, Record, Tree, damaged};
use super::writer::Writer;
use crate::bytes::*;
use crate::error::Result;
use std::cmp::Ordering;
use std::ops::Range;

/// Position of the two types in the header of an object.
pub(super) const TYPES: usize = 24;
/// What an object is. The rest says how it is found, and whether it is encrypted.
const KIND: u32 = 0xFFFF;

// Positions in the description of a tree.
const LONGEST_KEY: usize = 16;
const LONGEST_VALUE: usize = 20;
const KEYS: usize = 24;
const NODES: usize = 32;

/// Keys with their values.
type Records<'a> = Vec<(&'a [u8], &'a [u8])>;
type Owned = Vec<(Vec<u8>, Vec<u8>)>;

/// How records are laid out in the nodes of a tree.
#[derive(Clone, Copy)]
pub(super) struct Shape {
    /// Size of a node.
    pub size: usize,
    /// Size of keys and values if all are the same.
    pub fixed: Option<(usize, usize)>,
}

impl Shape {
    /// Space for records, including the table with their positions.
    fn space(&self, root: bool) -> usize {
        self.size - NODE_HEADER - if root { FOOTER } else { 0 }
    }

    /// Size of the table. Nodes with records of a fixed size always have the largest one they can need.
    fn table(&self, level: u16, root: bool, count: usize) -> usize {
        match self.fixed {
            Some((k, v)) => (self.space(root) / (k + if level == 0 { v } else { 8 } + 4)).next_multiple_of(8) * 4,
            None => count.next_multiple_of(8).max(8) * 8,
        }
    }

    /// How many records of a fixed size fit into a node.
    pub fn capacity(&self, level: u16, root: bool) -> usize {
        let (key, value) = self.fixed.unwrap_or((0, 8));
        let table = self.table(level, root, 0);
        ((self.space(root) - table) / (key + if level == 0 { value } else { 8 })).min(table / 4)
    }

    /// Space that records need.
    fn used(&self, level: u16, root: bool, records: &[(&[u8], &[u8])]) -> usize {
        self.table(level, root, records.len()) + records.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
    }

    fn fits(&self, level: u16, root: bool, records: &[(&[u8], &[u8])]) -> bool {
        let room = self.fixed.is_none() || records.len() <= self.capacity(level, root);
        room && self.used(level, root, records) <= self.space(root)
    }

    /// Distributes records over as many nodes as necessary. If they were only added behind the first
    /// `old` ones, those stay where they are, because even more might follow.
    #[allow(clippy::single_range_in_vec_init)]
    fn divide(&self, level: u16, records: &[(&[u8], &[u8])], old: Option<usize>) -> Vec<Range<usize>> {
        let n = records.len();
        let fits = |r: &Range<usize>| self.fits(level, false, &records[r.clone()]);
        if n == 0 {
            return Vec::new();
        }
        if fits(&(0..n)) {
            return vec![0..n];
        }
        if let Some(old) = old.filter(|&o| o > 0 && fits(&(0..o)) && fits(&(o..n))) {
            return vec![0..old, old..n];
        }
        if let Some(middle) = self.middle(level, records) {
            return vec![0..middle, middle..n];
        }
        // Very large records can need a node of their own.
        let (mut out, mut from) = (Vec::new(), 0);
        for i in 1..=n {
            if i == n || !fits(&(from..i + 1)) {
                out.push(from..i);
                from = i;
            }
        }
        out
    }

    /// Where to divide records between two nodes, so that the one with more in it has as little as
    /// possible.
    fn middle(&self, level: u16, records: &[(&[u8], &[u8])]) -> Option<usize> {
        let total: usize = records.iter().map(|(k, v)| k.len() + v.len() + 8).sum();
        let (mut before, mut best) = (0, None);
        for (i, (k, v)) in records.iter().enumerate() {
            let larger = before.max(total - before);
            let fits = |r: &[(&[u8], &[u8])]| self.fits(level, false, r);
            if i > 0 && best.is_none_or(|(b, _)| larger < b) && fits(&records[..i]) && fits(&records[i..]) {
                best = Some((larger, i));
            }
            before += k.len() + v.len() + 8;
        }
        best.map(|(_, i)| i)
    }

    /// Puts a node together. The root has a description of the tree at its end.
    fn node<K: AsRef<[u8]>, V: AsRef<[u8]>>(&self, level: u16, records: &[(K, V)], footer: Option<&[u8]>) -> Result<Vec<u8>> {
        let records: Records = records.iter().map(|(k, v)| (k.as_ref(), v.as_ref())).collect();
        let mut b = vec![0; self.size];
        let root = footer.is_some();
        if !self.fits(level, root, &records) {
            // In a damaged tree, a single record can be larger than a node.
            return Err(damaged("impossible record"));
        }
        let table = self.table(level, root, records.len());
        let keys = NODE_HEADER + table;
        let end = self.size - if root { FOOTER } else { 0 };
        let (mut key_at, mut value_at) = (0, 0);
        for (i, (key, value)) in records.iter().enumerate() {
            b[keys + key_at..][..key.len()].copy_from_slice(key);
            value_at += value.len();
            b[end - value_at..][..value.len()].copy_from_slice(value);
            if self.fixed.is_some() {
                let at = NODE_HEADER + 4 * i;
                put_le16(&mut b, at, key_at as u16);
                put_le16(&mut b, at + 2, if value.is_empty() { NO_VALUE as u16 } else { value_at as u16 });
            } else {
                for (j, n) in [key_at, key.len(), value_at, value.len()].into_iter().enumerate() {
                    put_le16(&mut b, NODE_HEADER + 8 * i + 2 * j, n as u16);
                }
            }
            key_at += key.len();
        }
        let flags = [(root, ROOT), (level == 0, LEAF), (self.fixed.is_some(), FIXED)];
        put_le16(&mut b, 32, flags.iter().filter(|f| f.0).map(|f| f.1).sum());
        put_le16(&mut b, 34, level);
        put_le32(&mut b, 36, records.len() as u32);
        put_le16(&mut b, 42, table as u16);
        // Everything between keys and values is free, and there is nothing free among them.
        put_le16(&mut b, 44, key_at as u16);
        put_le16(&mut b, 46, (end - value_at - keys - key_at) as u16);
        for at in [48, 52] {
            put_le16(&mut b, at, NO_VALUE as u16);
        }
        if let Some(f) = footer {
            b[end..].copy_from_slice(f);
        }
        Ok(b)
    }

    /// Builds a whole tree out of records with a fixed size. It gets the same root as another tree.
    pub fn build(&self, root: &[u8], mut records: Owned, mut new_oid: impl FnMut() -> u64) -> Result<Vec<Vec<u8>>> {
        let mut footer = root[root.len() - FOOTER..].to_vec();
        put_le64(&mut footer, KEYS, records.len() as u64);
        let (mut out, mut level) = (Vec::new(), 0);
        while records.len() > self.capacity(level, true) {
            let mut above = Owned::new();
            // Other nodes have a bit more room than the root, but one alone would not make sense.
            let parts = records.len().div_ceil(self.capacity(level, false)).max(2);
            for part in records.chunks(records.len().div_ceil(parts)) {
                let (oid, mut b) = (new_oid(), self.node(level, part, None)?);
                b[TYPES..HEADER].copy_from_slice(&root[TYPES..HEADER]);
                put_le32(&mut b, TYPES, le32(root, TYPES) & !KIND | u32::from(kind::TREE_NODE));
                put_le64(&mut b, 8, oid);
                above.push((part[0].0.clone(), oid.to_le_bytes().to_vec()));
                out.push(b);
            }
            records = above;
            level += 1;
        }
        put_le64(&mut footer, NODES, out.len() as u64 + 1);
        let mut b = self.node(level, &records, Some(&footer))?;
        b[8..HEADER].copy_from_slice(&root[8..HEADER]);
        out.insert(0, b);
        Ok(out)
    }
}

/// Compares the key of a record with the one that is wanted.
pub(super) type Order<'a> = &'a dyn Fn(&[u8]) -> Ordering;

impl Node {
    fn records(&self, sizes: (usize, usize)) -> Result<Records<'_>> {
        (0..self.count).map(|i| self.place(i, sizes).map(|(k, v)| (&self.block[k], &self.block[v]))).collect()
    }
}

impl Tree {
    fn shape(&self) -> Shape {
        Shape { size: self.root.block.len(), fixed: self.root.fixed.then_some(self.sizes) }
    }

    /// The way to a record, or to where it would have to be. And whether it exists.
    fn find(&self, order: Order) -> Result<(Vec<(Node, usize)>, bool)> {
        let mut path = Vec::with_capacity(usize::from(self.root.level) + 1);
        let mut node = self.root.clone();
        while node.level > 0 {
            let i = node.first(self.sizes, |k| order(k).is_le())?.saturating_sub(1);
            if node.count == 0 {
                return Err(damaged("empty node"));
            }
            let child = self.child(&node, i)?;
            path.push((node, i));
            node = child;
        }
        let i = node.first(self.sizes, |k| order(k).is_lt())?;
        let found = i < node.count && order(&node.block[node.place(i, self.sizes)?.0]).is_eq();
        path.push((node, i));
        Ok((path, found))
    }

    pub(super) fn get(&self, order: Order) -> Result<Option<Record>> {
        let (mut path, found) = self.find(order)?;
        match path.pop().filter(|_| found) {
            Some((node, i)) => {
                let (key, value) = node.place(i, self.sizes)?;
                Ok(Some(Record { block: node.block, key, value }))
            }
            None => Ok(None),
        }
    }

    /// Adds a record. If `order` finds one, it is replaced.
    pub(super) fn put(&mut self, w: &mut Writer, order: Order, key: &[u8], value: &[u8]) -> Result<()> {
        let (path, found) = self.find(order)?;
        self.splice(w, path, usize::from(found), vec![(key.to_vec(), value.to_vec())])
    }

    /// Removes a record and returns whether there was one.
    pub(super) fn remove(&mut self, w: &mut Writer, order: Order) -> Result<bool> {
        let (path, found) = self.find(order)?;
        if found {
            self.splice(w, path, 1, Vec::new())?;
        }
        Ok(found)
    }

    /// Writes a node, and returns it in its new version.
    fn store(&self, w: &mut Writer, old: Option<&Block>, mut data: Vec<u8>) -> Result<Block> {
        let is_root = old.is_some_and(|b| b.kind() == kind::TREE);
        data[TYPES..HEADER].copy_from_slice(&self.root.block[TYPES..HEADER]);
        if !is_root {
            let rest = le32(&data, TYPES) & !KIND;
            put_le32(&mut data, TYPES, rest | u32::from(kind::TREE_NODE));
        }
        match &self.map {
            Some((map, _)) => w.put_object(map, old.map(|b| b.oid()), data),
            None => w.put_at(old.map(|b| b.oid()), data),
        }
    }

    fn discard(&self, w: &mut Writer, node: &Node) -> Result<()> {
        match &self.map {
            Some((map, _)) => w.drop_object(map, node.block.oid()),
            None => w.free(node.block.oid(), node.block.oid() + 1),
        }
    }

    /// Replaces records in the leaf at the end of a path, and does everything that follows from it.
    fn splice(&mut self, w: &mut Writer, mut path: Vec<(Node, usize)>, remove: usize, insert: Owned) -> Result<()> {
        let (shape, sizes) = (self.shape(), self.sizes);
        let mut footer = self.root.block[self.root.block.len() - FOOTER..].to_vec();
        let keys = le64(&footer, KEYS).checked_add_signed(insert.len() as i64 - remove as i64);
        put_le64(&mut footer, KEYS, keys.ok_or_else(|| damaged("wrong number of records"))?);
        for (k, v) in &insert {
            let longest = (le32(&footer, LONGEST_KEY).max(k.len() as u32), le32(&footer, LONGEST_VALUE).max(v.len() as u32));
            put_le32(&mut footer, LONGEST_KEY, longest.0);
            put_le32(&mut footer, LONGEST_VALUE, longest.1);
        }
        let mut nodes = le64(&footer, NODES);
        let count = |nodes: &mut u64, by: i64| -> Result<()> {
            *nodes = nodes.checked_add_signed(by).ok_or_else(|| damaged("wrong number of nodes"))?;
            Ok(())
        };
        let (mut remove, mut insert, mut finished) = (remove, insert, false);

        while path.len() > 1 {
            let (node, at) = path.pop().unwrap();
            let (above, nth) = path.last_mut().unwrap();
            let own = node.records(sizes)?;
            let mut records = own.clone();
            records.splice(at..at + remove, insert.iter().map(|(k, v)| (&k[..], &v[..])));

            // A node with little in it is joined with the one next to it, if there is room.
            let mut neighbour = None;
            if !records.is_empty() && above.count > 1 && shape.used(node.level, false, &records) < shape.space(false) / 3 {
                let i = if *nth > 0 { *nth - 1 } else { 1 };
                neighbour = Some((self.child(above, i)?, i));
            }
            let mut joined = None;
            if let Some((other, i)) = &neighbour {
                let theirs = other.records(sizes)?;
                let all: Records = if i < nth { [&theirs[..], &records].concat() } else { [&records[..], &theirs].concat() };
                if shape.fits(node.level, false, &all) && shape.used(node.level, false, &all) <= shape.space(false) / 4 * 3 {
                    (records, joined) = (all, Some(other));
                    *nth = (*nth).min(*i);
                }
            }

            let parts = shape.divide(node.level, &records, (at == own.len() && joined.is_none()).then_some(at));
            let mut up = Owned::new();
            for part in &parts {
                let old = up.is_empty().then_some(&node.block);
                count(&mut nodes, i64::from(old.is_none()))?;
                let b = self.store(w, old, shape.node(node.level, &records[part.clone()], None)?)?;
                up.push((records[part.start].0.to_vec(), b.oid().to_le_bytes().to_vec()));
            }
            for gone in parts.is_empty().then_some(&node).into_iter().chain(joined) {
                self.discard(w, gone)?;
                count(&mut nodes, -1)?;
            }
            // If the node is still found in the same way, nothing changes above it.
            if joined.is_none() && up.len() == 1 && up[0].0 == own[0].0 && le64(&up[0].1, 0) == node.block.oid() {
                finished = true;
                break;
            }
            (remove, insert) = (1 + usize::from(joined.is_some()), up);
        }

        let data = if finished {
            put_le64(&mut footer, NODES, nodes);
            let mut b = self.root.block.to_vec();
            let end = b.len() - FOOTER;
            b[end..].copy_from_slice(&footer);
            b
        } else {
            let at = path[0].1;
            let own = self.root.records(sizes)?;
            let (mut records, mut level) = (own.clone(), self.root.level);
            records.splice(at..at + remove, insert.iter().map(|(k, v)| (&k[..], &v[..])));
            // If there is only one node below the root, the root takes over what is in it.
            let (mut only, mut up) = (None, Owned::new());
            if level > 0 && records.len() == 1 {
                only = Some(self.node(le64(records[0].1, 0), level - 1)?);
            }
            if let Some(child) = &only {
                let theirs = child.records(sizes)?;
                if shape.fits(child.level, true, &theirs) {
                    self.discard(w, child)?;
                    count(&mut nodes, -1)?;
                    (records, level) = (theirs, child.level);
                } else if let Some(i) = shape.middle(child.level, &theirs) {
                    // The root has a bit less room. So there will be two nodes that are half full.
                    for (old, part) in [(Some(&child.block), &theirs[..i]), (None, &theirs[i..])] {
                        let b = self.store(w, old, shape.node(child.level, part, None)?)?;
                        up.push((part[0].0.to_vec(), b.oid().to_le_bytes().to_vec()));
                    }
                    count(&mut nodes, 1)?;
                    records = up.iter().map(|(k, v)| (&k[..], &v[..])).collect();
                }
            } else if records.is_empty() {
                level = 0;
            }
            // If the root is full, its records move to nodes below it.
            if !shape.fits(level, true, &records) {
                let mut up = Owned::new();
                let mut parts = shape.divide(level, &records, (at == own.len()).then_some(at));
                // Other nodes have a bit more room than the root, but one alone would not make sense.
                if parts.len() == 1 && let Some(i) = shape.middle(level, &records) {
                    parts = vec![0..i, i..records.len()];
                }
                for part in parts {
                    let b = self.store(w, None, shape.node(level, &records[part.clone()], None)?)?;
                    up.push((records[part.start].0.to_vec(), b.oid().to_le_bytes().to_vec()));
                    count(&mut nodes, 1)?;
                }
                put_le64(&mut footer, NODES, nodes);
                shape.node(level + 1, &up, Some(&footer))?
            } else {
                put_le64(&mut footer, NODES, nodes);
                shape.node(level, &records, Some(&footer))?
            }
        };
        let root = self.store(w, Some(&self.root.block), data)?;
        self.root = Node::new(root, true)?;
        Ok(())
    }
}
