//! Collects changes to a container, and brings them to the disk in one step.
//!
//! Nothing that the state on the disk still needs is ever overwritten. A checkpoint first writes
//! everything that changed to unused blocks, together with new lists of what is where. Then a new
//! superblock makes all of it valid at once. If that one is missing after a power failure, the state
//! before is still complete.

use super::blocks::{Block, Blocks, HEADER, Vault, Waiting, checksum, kind, sealed};
use super::container::Container;
use super::edit::TYPES;
use super::space::{For, Space, Written};
use super::tree::ObjectMap;
use super::volume::Volume;
use crate::bytes::*;
use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

// Positions in the superblock of the container.
const RO_FEATURES: usize = 56;
const NEXT_OID: usize = 88;
const NEXT_XID: usize = 96;
const LIST_BLOCKS: usize = 104;
const DATA_BLOCKS: usize = 108;
const LIST_BASE: usize = 112;
const DATA_BASE: usize = 120;
const LIST_NEXT: usize = 128;
const DATA_NEXT: usize = 132;
const LIST_INDEX: usize = 136;
const LIST_LEN: usize = 140;
const DATA_INDEX: usize = 144;
const DATA_LEN: usize = 148;
const SPACE_MANAGER: usize = 152;
const MAP: usize = 160;
const REAPER: usize = 168;
const TEST: usize = 176;
const COUNTERS: std::ops::Range<usize> = 984..1240;
/// Blocks that must not be used, because the container is getting smaller.
const BLOCKED: usize = 1248;
const EVICTED: usize = 1256;
const FLAGS: usize = 1264;
/// Has to disappear with the first change.
const TEMPORARY: u64 = 0x2;

/// Property of the reaper: it has begun with something.
const IN_THE_MIDDLE: u32 = 0x2;

/// Entries in the list of a checkpoint, and where they start.
const ENTRY: usize = 40;
/// Marks the last of these lists.
const LAST: u32 = 1;
/// The largest space manager.
const MOST_BLOCKS: u64 = 4;
/// Largest amount written in one go.
const PIECE: usize = 1 << 20;
/// No change needs more steps than this. In a damaged tree, one could go on until there is no memory left.
const MOST_STEPS: u64 = if cfg!(test) { 100_000 } else { 10_000_000 };
/// A block that was not changed before counts more, because it stays in memory.
const NEW_BLOCK: u64 = 20;

/// What has to happen to undo a change.
enum Undo {
    Put(u64, Option<Waiting>),
    /// The last part says whether the blocks belong to the caller, who might try again.
    Taken(u64, u64, bool),
    Moved(ObjectMap, u64, Option<Option<u64>>),
}

pub(super) struct Writer {
    blocks: Arc<Blocks>,
    /// The superblock of the last checkpoint, with a new number for the next object.
    head: Vec<u8>,
    map: Arc<ObjectMap>,
    /// Number of the running change. It becomes valid with the next checkpoint.
    pub xid: u64,
    pub space: Space,
    /// Objects that every checkpoint has to write again: their entry in its list, and what is in them.
    kept: Vec<(Vec<u8>, Vec<u8>)>,
    undo: Vec<Undo>,
    /// Blocks that have a new version because of the change, and how much it has done so far.
    touched: HashSet<u64>,
    steps: u64,
    /// Blocks that the change does not need any more.
    freed: Vec<(u64, u64)>,
    /// How many blocks more are in use because of the change.
    pub balance: i64,
    /// Blocks that have to stay free.
    pub keep: u64,
    changed: bool,
    /// The copy of the superblock at the very beginning is not the latest one.
    start_is_old: bool,
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Error::Unsupported(what.into()))
}

impl Writer {
    /// Fails if there is anything in the container this program does not know well enough.
    pub fn open(c: &Container) -> Result<Writer> {
        let (blocks, head) = (&c.blocks, &c.head);
        if !c.is_newest {
            return Err(Error::corrupt("the latest state of the container is not complete"));
        }
        // macOS never uses anything else, so nothing else could be compared with a real container.
        if blocks.size() != 4096 {
            return unsupported("the blocks have an unusual size");
        }
        if le64(head, RO_FEATURES) != 0 {
            return unsupported("the container has new features");
        }
        if le64(head, BLOCKED) != 0 || le64(head, EVICTED) != 0 || le32(head, TEST) != 0 {
            return unsupported("the size of the container is being changed");
        }
        // The disk a Mac starts from has several volumes that depend on each other.
        if c.volumes().iter().any(|(_, v)| v.as_ref().map_or(true, |h| h.has_role())) {
            return unsupported("the container belongs to a Mac or to Time Machine");
        }
        // Nobody knows what such a volume needs from everything that belongs to the whole container.
        for (_, v) in c.volumes() {
            match Volume::check(&v?) {
                Ok(()) => {}
                Err(Error::HalfEncrypted) => return unsupported("a Mac has not finished to encrypt or decrypt a volume"),
                Err(e) => return Err(e),
            }
        }
        let (lists, data) = (le32(head, LIST_BLOCKS), le32(head, DATA_BLOCKS));
        if lists >> 31 != 0 || data >> 31 != 0 {
            return unsupported("the area for checkpoints is in pieces");
        }
        let exists = |base: usize, len: u32| le64(head, base).checked_add(len.into()).is_some_and(|end| end <= blocks.count());
        let inside = [LIST_NEXT, LIST_INDEX].iter().all(|&at| le32(head, at) < lists)
            && [DATA_NEXT, DATA_INDEX].iter().all(|&at| le32(head, at) < data)
            && exists(LIST_BASE, lists)
            && exists(DATA_BASE, data);
        if !inside || le64(head, NEXT_XID) <= head.xid() {
            return Err(Error::corrupt("the area for checkpoints is damaged"));
        }

        let mut places = BTreeMap::new();
        let mut kept = Vec::new();
        for list in c.lists() {
            for e in Container::entries(&list?) {
                let (oid, place) = (le64(e, 24), le64(e, 32));
                let count = u64::from(le32(e, 8) / blocks.size());
                // Between about 3 and 8 TB, the space manager does not fit into a single block.
                if count == 0 || count > MOST_BLOCKS || count > 1 && le16(e, 0) != kind::SPACE_MANAGER {
                    return unsupported("the checkpoint has an object with an unusual size");
                }
                let end = le64(head, DATA_BASE) + u64::from(data);
                if place < le64(head, DATA_BASE) || place + count > end {
                    return unsupported("an object of the checkpoint is in pieces");
                }
                let mut b = Vec::new();
                for no in place..place + count {
                    b.extend_from_slice(&blocks.raw(no)?);
                }
                let is_right = le64(&b, 0) == checksum(&b) && le64(&b, 8) == oid && le64(&b, 16) == head.xid();
                if !is_right || b[TYPES..HEADER] != e[..8] || places.insert(oid, place).is_some() {
                    return Err(Error::corrupt("an object of the checkpoint is damaged"));
                }
                kept.push((e.to_vec(), b));
            }
        }
        let find = |oid: u64, wanted: u16| {
            let b = kept.iter().map(|(_, b)| b).find(|b| le64(b, 8) == oid && le16(b, TYPES) == wanted);
            b.ok_or_else(|| Error::corrupt("the checkpoint is not complete"))
        };
        // The reaper deletes large things step by step. It has to be finished. Its lists stay when they are empty,
        // for example after a Mac has encrypted a new volume.
        let reaper = find(le64(head, REAPER), kind::REAPER)?;
        let is_idle = le32(reaper, 64) & IN_THE_MIDDLE == 0 && le64(reaper, 32) == le64(reaper, 40).wrapping_add(1);
        let (mut list, mut lists, mut is_empty) = (le64(reaper, 48), 0, true);
        while list != 0 && lists <= kept.len() {
            let b = find(list, kind::REAPER_LIST)?;
            is_empty &= le32(b, 48) == 0;
            (list, lists) = (le64(b, 32), lists + 1);
        }
        if !is_idle || !is_empty || lists != le32(reaper, 68) as usize {
            return unsupported("a Mac has not finished to delete something");
        }
        let manager = find(le64(head, SPACE_MANAGER), kind::SPACE_MANAGER)?.clone();
        let space = Space::open(blocks, manager, &Arc::new(ObjectMap::of(blocks, places)))?;
        if space.count() != le64(head, 40) {
            return Err(Error::corrupt("the container has two different sizes"));
        }
        // The space manager and its queues are put together again every time.
        kept.retain(|(_, b)| !space.owns(b));
        if 2 * (kept.len() + space.most_objects()) > data as usize {
            return unsupported("the area for checkpoints is too small");
        }
        let map = blocks.at(le64(head, MAP), kind::OBJECT_MAP)?;
        check_map(&map, KEPT_BY_HAND)?;
        // The copy at the beginning has counters that only macOS needs. If they are the same everywhere,
        // a new copy only changes the first sector, so it can never be half written.
        let mut head = head.to_vec();
        if let Ok(start) = blocks.raw(0)
            && start.xid() == c.xid()
            && start.is_intact()
        {
            head[COUNTERS].copy_from_slice(&start[COUNTERS]);
        }
        let flags = le64(&head, FLAGS) & !TEMPORARY;
        put_le64(&mut head, FLAGS, flags);
        Ok(Writer {
            blocks: blocks.clone(),
            head,
            map: c.map.clone(),
            xid: c.xid().max(le64(&c.head, NEXT_XID) - 1) + 1,
            space,
            kept,
            undo: Vec::new(),
            touched: HashSet::new(),
            steps: 0,
            freed: Vec::new(),
            balance: 0,
            keep: 0,
            changed: false,
            start_is_old: false,
        })
    }

    pub fn blocks(&self) -> &Arc<Blocks> {
        &self.blocks
    }

    /// The objects of the container itself.
    pub fn map(&self) -> &Arc<ObjectMap> {
        &self.map
    }

    // ---- a single change ----

    /// Something is about to change. Ends with [`accept`](Self::accept) or [`take_back`](Self::take_back).
    pub fn begin(&mut self, keep: u64) {
        debug_assert!(self.undo.is_empty() && self.freed.is_empty());
        (self.balance, self.keep, self.steps) = (0, keep, 0);
        self.touched.clear();
    }

    /// Whether the queues have room for everything that was freed, and for some entries more.
    pub fn has_room(&self, more: usize) -> bool {
        self.freed.len() + more <= self.space.room_left() && !self.space.is_scattered()
    }

    pub fn accept(&mut self) -> Result<()> {
        self.changed = true;
        self.undo.clear();
        for (start, end) in std::mem::take(&mut self.freed) {
            for (s, e) in self.space.release(start, end, self.xid)? {
                self.blocks.forget_waiting(s, e);
            }
        }
        Ok(())
    }

    pub fn take_back(&mut self) -> Result<()> {
        self.freed.clear();
        while let Some(u) = self.undo.pop() {
            match u {
                Undo::Put(no, before) => self.blocks.take_back(no, before),
                Undo::Taken(start, end, keep) => self.space.take_back(start, end, keep)?,
                Undo::Moved(map, oid, before) => map.take_back(oid, before),
            }
        }
        Ok(())
    }

    /// Uses blocks that were reserved for something.
    pub fn take(&mut self, start: u64, end: u64) -> Result<()> {
        self.space.take(start, end)?;
        self.undo.push(Undo::Taken(start, end, true));
        self.balance += (end - start) as i64;
        Ok(())
    }

    /// These blocks are not needed any more once the change is complete.
    pub fn free(&mut self, start: u64, end: u64) -> Result<()> {
        self.freed.push((start, end));
        self.balance -= (end - start) as i64;
        Ok(())
    }

    fn new_block(&mut self) -> Result<u64> {
        if self.space.available() <= self.keep {
            return Err(Error::NoSpace);
        }
        let (start, end) = self.space.reserve(None, 1, For::Nodes)?;
        self.space.take(start, end)?;
        self.undo.push(Undo::Taken(start, end, false));
        self.balance += 1;
        Ok(start)
    }

    /// Where the new version of something goes. What was already written for this checkpoint can stay
    /// where it is.
    fn place_for(&mut self, old: Option<u64>) -> Result<u64> {
        if let Some(old) = old {
            if self.space.is_fresh(old, old + 1) {
                return Ok(old);
            }
            self.free(old, old + 1)?;
        }
        self.new_block()
    }

    fn put(&mut self, place: u64, oid: u64, mut data: Vec<u8>, vault: Option<Arc<Vault>>) -> Result<Block> {
        put_le64(&mut data, 8, oid);
        put_le64(&mut data, 16, self.xid);
        let b = Block::own(data);
        let before = self.blocks.put(place, b.clone(), vault);
        self.steps += 1;
        if self.touched.insert(place) {
            // Versions from the middle of a change are never needed again.
            self.undo.push(Undo::Put(place, before));
            self.steps += NEW_BLOCK;
        }
        if self.steps > MOST_STEPS {
            return Err(Error::corrupt("a change does not come to an end"));
        }
        Ok(b)
    }

    /// Writes an object that is found by its place, which changes.
    pub fn put_at(&mut self, old: Option<u64>, data: Vec<u8>) -> Result<Block> {
        let place = self.place_for(old)?;
        self.put(place, place, data, None)
    }

    pub fn new_oid(&mut self) -> u64 {
        let oid = le64(&self.head, NEXT_OID);
        put_le64(&mut self.head, NEXT_OID, oid + 1);
        oid
    }

    fn set_place(&mut self, map: &ObjectMap, oid: u64, place: Option<u64>) {
        let before = map.set_place(oid, place);
        self.undo.push(Undo::Moved(map.clone(), oid, before));
    }

    /// Writes an object that is found by its number. Without one, it is a new object.
    pub fn put_object(&mut self, map: &ObjectMap, oid: Option<u64>, data: Vec<u8>) -> Result<Block> {
        let old = oid.map(|oid| map.place(oid)).transpose()?;
        let place = self.place_for(old)?;
        let oid = oid.unwrap_or_else(|| self.new_oid());
        if old != Some(place) {
            self.set_place(map, oid, Some(place));
        }
        self.put(place, oid, data, map.vault().cloned())
    }

    pub fn drop_object(&mut self, map: &ObjectMap, oid: u64) -> Result<()> {
        let place = map.place(oid)?;
        self.free(place, place + 1)?;
        self.set_place(map, oid, None);
        Ok(())
    }

    // ---- checkpoints ----

    /// The next checkpoint is necessary even if no volume changes.
    pub fn mark_changed(&mut self) {
        self.changed = true;
    }

    /// Makes all blocks available that were freed before the last checkpoint.
    pub fn recycle(&mut self) -> Result<()> {
        self.space.recycle(self.xid, true)
    }

    /// Something has changed since the last checkpoint.
    pub fn is_changed(&self) -> bool {
        self.changed
    }

    /// Brings all changes to the disk. Contents of files that were written before are safe, too. `most` is the
    /// number of blocks that were kept for this.
    pub fn commit<'v>(&mut self, volumes: impl Iterator<Item = &'v mut Volume>, most: u64) -> Result<()> {
        if !self.changed {
            return Ok(self.blocks.device().flush()?);
        }
        let xid = self.xid;
        self.begin(0);
        for v in volumes.filter(|v| v.is_changed()) {
            v.save(self)?;
        }
        let (map, place) = self.map.clone().save(self, le64(&self.head, MAP))?;
        debug_assert!(self.undo.iter().filter(|u| matches!(u, Undo::Taken(.., false))).count() as u64 <= most);
        self.accept()?;
        self.space.recycle(xid, false)?;

        // From here on, only the checkpoint itself is left.
        let mut oid = le64(&self.head, NEXT_OID);
        let (bare, objects) = self.space.save(xid, || {
            oid += 1;
            oid - 1
        })?;
        let mut head = self.head.clone();
        put_le64(&mut head, 16, xid);
        put_le64(&mut head, NEXT_OID, oid);
        put_le64(&mut head, NEXT_XID, xid + 1);
        put_le64(&mut head, MAP, place);
        let mut writes = bare;
        writes.extend(self.blocks.all_waiting().into_iter().map(|(no, w)| (no, w.for_disk(no))));

        // Both areas are rings. The last checkpoint has to stay complete until this one is.
        let ring = |head: &[u8], count: usize, next: usize, len: usize, needed: usize| {
            let (count, start) = (le32(head, count) as usize, le32(head, next) as usize);
            if needed + le32(head, len) as usize > count {
                return Err(Error::corrupt("the area for checkpoints is too small"));
            }
            Ok((0..=needed).map(|i| ((start + i) % count) as u32).collect::<Vec<u32>>())
        };
        let size = self.blocks.size() as usize;
        let mut entries = Vec::new();
        let mut new: Vec<(Option<&Vec<u8>>, Vec<u8>)> = objects.into_iter().map(|b| (None, b)).collect();
        new.extend(self.kept.iter().map(|(e, b)| (Some(e), b.clone())));
        let count = new.iter().map(|(_, b)| b.len() / size).sum();
        let places = ring(&head, DATA_BLOCKS, DATA_NEXT, DATA_LEN, count)?;
        // An object with several blocks must not be torn apart at the end of the ring. If it would be,
        // smaller ones fill the space in front of it. The space manager is always the first in the list.
        let before_end = (le32(&head, DATA_BLOCKS) - places[0]) as usize;
        if before_end < new[0].1.len() / size {
            if new.len() <= before_end || new[1..].iter().any(|(_, b)| b.len() != size) {
                return Err(Error::corrupt("the area for checkpoints is too small"));
            }
            new[..=before_end].rotate_left(1);
        }
        let mut next = 0;
        for (entry, mut b) in new {
            put_le64(&mut b, 16, xid);
            let no = le64(&head, DATA_BASE) + u64::from(places[next]);
            let mut e = entry.cloned().unwrap_or_else(|| vec![0; ENTRY]);
            e[..8].copy_from_slice(&b[TYPES..HEADER]);
            put_le32(&mut e, 8, b.len() as u32);
            put_le64(&mut e, 24, le64(&b, 8));
            put_le64(&mut e, 32, no);
            entries.push(e);
            next += b.len() / size;
            writes.extend((no..).zip(sealed(b).chunks(size).map(<[u8]>::to_vec)));
        }
        put_le32(&mut head, DATA_INDEX, places[0]);
        put_le32(&mut head, DATA_LEN, count as u32);
        put_le32(&mut head, DATA_NEXT, places[count]);

        let lists: Vec<&[Vec<u8>]> = entries.chunks((size - ENTRY) / ENTRY).collect();
        let places = ring(&head, LIST_BLOCKS, LIST_NEXT, LIST_LEN, lists.len() + 1)?;
        for (i, part) in lists.iter().enumerate() {
            let no = le64(&head, LIST_BASE) + u64::from(places[i]);
            let mut b = vec![0; size];
            put_le64(&mut b, 8, no);
            put_le64(&mut b, 16, xid);
            put_le32(&mut b, TYPES, 0x4000_0000 | u32::from(kind::CHECKPOINT_MAP));
            put_le32(&mut b, HEADER, if i + 1 == lists.len() { LAST } else { 0 });
            put_le32(&mut b, HEADER + 4, part.len() as u32);
            for (e, at) in part.iter().zip((ENTRY..).step_by(ENTRY)) {
                b[at..at + ENTRY].copy_from_slice(e);
            }
            writes.push((no, sealed(b)));
        }
        put_le32(&mut head, LIST_INDEX, places[0]);
        put_le32(&mut head, LIST_LEN, lists.len() as u32 + 1);
        put_le32(&mut head, LIST_NEXT, places[lists.len() + 1]);
        let superblock = le64(&head, LIST_BASE) + u64::from(places[lists.len()]);

        self.write(writes)?;
        let head = sealed(head);
        self.write(vec![(superblock, head.clone())])?;

        self.head = head;
        self.map = Arc::new(map);
        self.space.saved();
        self.xid += 1;
        self.changed = false;
        self.start_is_old = true;
        Ok(())
    }

    /// Writes blocks and waits until they are on the disk.
    fn write(&self, mut list: Written) -> Result<()> {
        list.sort_unstable_by_key(|(no, _)| *no);
        let (dev, size) = (self.blocks.device(), self.blocks.size() as usize);
        for run in list.chunk_by(|a, b| a.0 + 1 == b.0) {
            for part in run.chunks(PIECE / size) {
                let data: Vec<u8> = part.iter().flat_map(|(_, b)| b.iter().copied()).collect();
                dev.write_at(part[0].0 * size as u64, &data)?;
            }
        }
        dev.flush()?;
        for (no, b) in list {
            self.blocks.has_written(no, b);
        }
        Ok(())
    }

    /// Brings the copy of the superblock at the beginning up to date, as a Mac does when a drive is
    /// ejected. Nothing depends on it.
    pub fn finish(&mut self) -> Result<()> {
        if self.start_is_old && !self.changed {
            self.write(vec![(0, sealed(self.head.clone()))])?;
            self.start_is_old = false;
        }
        Ok(())
    }
}

/// Property of the map with the volumes of a container.
const KEPT_BY_HAND: u32 = 1;

/// Whether a map of objects can be changed: there are no snapshots, and nothing is going on with it. `usual`
/// are the properties it may have.
pub(super) fn check_map(map: &[u8], usual: u32) -> Result<()> {
    if le32(map, 32) & !usual != 0 {
        return unsupported("a map of objects has unknown properties");
    }
    let busy = le64(map, 72) != 0 || le64(map, 80) != 0;
    if le32(map, 36) != 0 || busy { unsupported("there are snapshots") } else { Ok(()) }
}
