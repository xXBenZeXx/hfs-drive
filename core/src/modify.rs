//! Changing a volume: creating, deleting, renaming, and giving files more or less room.
//!
//! Every change happens completely or not at all. It only touches pages in memory first.
//! [`Volume::commit`] then moves everything collected so far to the disk as one step that
//! survives a power loss, provided the volume has a journal.

use crate::btree::{AttrKey, BTree, CatalogKey, ExtentKey, ForkMap};
use crate::bytes::*;
use crate::cache::PAGE;
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::format::*;
use crate::journal::Journal;
use crate::volume::{Item, JournalState, ReadOnly, Volume, write_unit};

/// Changed metadata is written out once this much has piled up.
const COMMIT_BYTES: usize = 16 * 1024 * 1024;
/// Blocks a file gains or loses in one step, so that a change always fits into the journal.
const STEP_BLOCKS: u32 = 1 << 20;
/// Pieces a file loses in one step.
const STEP_RUNS: usize = 512;
/// Largest single extension of an index file.
const MAX_TREE_GROWTH: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tree {
    Extents,
    Catalog,
    Attributes,
}

/// What has to be restored if a change fails halfway.
struct Saved {
    vh: VolumeHeader,
    vh_changed: bool,
    special_changed: bool,
    catalog: BTree,
    extents: BTree,
    attributes: Option<BTree>,
}

impl Volume {
    // ---- beginning, committing, ending ----

    /// Prepares the volume for its first change: from here on it counts as "in use", so that
    /// a Mac checks it if it gets unplugged at the wrong moment.
    fn start_using(&mut self) -> Result<()> {
        if self.read_only.is_some() {
            return Err(Error::ReadOnly);
        }
        if self.in_use {
            return Ok(());
        }
        let r = self.try_start_using();
        if r.is_err() {
            self.read_only = Some(ReadOnly::WriteFailed);
        }
        r
    }

    fn try_start_using(&mut self) -> Result<()> {
        if let JournalState::Stale { info_at, base, size, init } = self.journal {
            let mut old = if init { None } else { Journal::load(&*self.dev, base, size).ok() };
            let journal = match old.take().filter(|j| j.unit() <= PAGE as u64) {
                Some(mut j) => {
                    j.discard(&*self.dev)?;
                    j
                }
                None => Journal::create(&*self.dev, base, size)?,
            };
            if init {
                Volume::clear_journal_init_flag(&*self.dev, info_at)?;
                self.dev.flush()?;
            }
            self.journal = JournalState::Ready(journal);
            self.cache.set_unit(write_unit(&*self.dev, self.bs, &self.journal));
        }
        let journaled = matches!(self.journal, JournalState::Ready(_));
        self.vh.set_attributes(self.vh.attributes() & !ATTR_UNMOUNTED);
        self.vh.set_last_mounted_version(if journaled { MOUNTED_JOURNALED } else { MOUNTED_BY_US });
        self.write_header(false)?;
        self.in_use = true;
        Ok(())
    }

    /// Writes the volume header directly. Only allowed while nothing else is waiting.
    fn write_header(&mut self, with_backups: bool) -> Result<()> {
        let places = if with_backups { self.backups.clone() } else { Vec::new() };
        for at in std::iter::once(VOLUME_HEADER_OFFSET).chain(places) {
            self.dev.write_at(self.base + at, self.vh.raw())?;
            self.cache.written_directly(self.base + at, self.vh.raw());
        }
        self.dev.flush()?;
        Ok(())
    }

    /// Runs a change so that it happens completely or not at all.
    fn change<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        self.start_using()?;
        if self.cache.dirty_bytes() > self.commit_threshold() {
            self.commit()?;
        }
        let mut result = self.attempt(&mut f);
        if matches!(result, Err(Error::NoSpace)) && !self.freed.is_empty() {
            // Space that was freed a moment ago becomes usable with a commit.
            self.commit()?;
            result = self.attempt(&mut f);
        }
        if let Err(Error::Corrupt(_)) = result {
            if self.is_space_wrong {
                self.mark_damaged();
            } else {
                // Other files that are open can still be finished.
                self.announce_damage();
                self.damage.get_or_insert(ReadOnly::MarkedDamaged);
            }
        }
        result
    }

    /// Items can only come and go while the list of files is in order.
    fn check_list(&self) -> Result<()> {
        if self.read_only().is_some() { Err(Error::ReadOnly) } else { Ok(()) }
    }

    fn attempt<T>(&mut self, f: &mut impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        let saved = Saved {
            vh: self.vh.clone(),
            vh_changed: self.vh_changed,
            special_changed: self.special_changed,
            catalog: self.catalog.clone(),
            extents: self.extents.clone(),
            attributes: self.attributes.clone(),
        };
        self.cache.begin();
        let result = f(self);
        let freed = std::mem::take(&mut self.freed_now);
        if result.is_ok() {
            self.cache.accept();
            for e in freed {
                self.freed.insert(e.start, e.start + e.count);
            }
        } else {
            self.cache.take_back();
            self.vh = saved.vh;
            self.vh_changed = saved.vh_changed;
            self.special_changed = saved.special_changed;
            self.catalog = saved.catalog;
            self.extents = saved.extents;
            self.attributes = saved.attributes;
        }
        result
    }

    fn commit_threshold(&self) -> usize {
        match &self.journal {
            JournalState::Ready(j) => ((j.capacity() / 4) as usize).min(COMMIT_BYTES),
            _ => COMMIT_BYTES,
        }
    }

    /// Brings all changes to disk. File contents written before are safe afterwards, too.
    pub fn commit(&mut self) -> Result<()> {
        if self.read_only.is_some() {
            return Ok(());
        }
        let r = self.try_commit();
        if r.is_err() {
            // The disk may be gone. Whatever is in the journal must stay there for the next time.
            self.read_only = Some(ReadOnly::WriteFailed);
        }
        r
    }

    fn try_commit(&mut self) -> Result<()> {
        if !self.vh_changed && self.cache.dirty_bytes() == 0 {
            self.dev.flush()?;
            return Ok(());
        }
        self.catalog.save_header(&mut self.cache)?;
        self.extents.save_header(&mut self.cache)?;
        if let Some(t) = &mut self.attributes {
            t.save_header(&mut self.cache)?;
        }
        if self.special_changed {
            self.vh.set_fork(SpecialFile::Catalog, &self.catalog.fork.to_fork_data());
            self.vh.set_fork(SpecialFile::Extents, &self.extents.fork.to_fork_data());
            if let Some(t) = &self.attributes {
                self.vh.set_fork(SpecialFile::Attributes, &t.fork.to_fork_data());
            }
        }
        self.vh.set_modify_date(mac_now());
        self.vh.bump_write_count();
        self.cache.write(self.base + VOLUME_HEADER_OFFSET, self.vh.raw())?;
        if self.special_changed {
            for at in self.backups.clone() {
                self.cache.write(self.base + at, self.vh.raw())?;
            }
        }
        let runs = self.cache.dirty_runs();
        // File contents first. Otherwise a file could point to blocks that were never written.
        self.dev.flush()?;
        let in_place = |dev: &dyn BlockDevice| -> Result<()> {
            for (off, data) in &runs {
                dev.write_at(*off, data)?;
            }
            dev.flush()?;
            Ok(())
        };
        match &mut self.journal {
            JournalState::Ready(j) => {
                let fits = j.needed(&runs) <= j.capacity();
                let unit = j.unit();
                let aligned = runs.iter().all(|(at, d)| at.is_multiple_of(unit) && (d.len() as u64).is_multiple_of(unit));
                if fits && aligned {
                    j.commit(&*self.dev, &runs)?;
                    in_place(&*self.dev)?;
                    j.applied(&*self.dev)?;
                } else {
                    // Without the journal's protection, a Mac has to check the volume if this fails.
                    self.announce(MOUNTED_BY_US)?;
                    in_place(&*self.dev)?;
                    self.announce(MOUNTED_JOURNALED)?;
                }
            }
            _ => in_place(&*self.dev)?,
        }
        self.cache.mark_written();
        self.freed.clear();
        self.vh_changed = false;
        self.special_changed = false;
        Ok(())
    }

    /// Changes only the "last mounted" field of the header on disk.
    fn announce(&self, version: u32) -> Result<()> {
        self.dev.write_at(self.base + VOLUME_HEADER_OFFSET + 8, &version.to_be_bytes())?;
        self.dev.flush()?;
        Ok(())
    }

    /// Commits and marks the volume as cleanly ejected.
    pub fn close_cleanly(&mut self) -> Result<()> {
        self.commit()?;
        if !self.in_use || self.read_only.is_some() {
            return Ok(());
        }
        self.vh.set_attributes(self.vh.attributes() | ATTR_UNMOUNTED);
        let r = self.write_header(true);
        match r {
            Ok(()) => self.in_use = false,
            Err(_) => self.read_only = Some(ReadOnly::WriteFailed),
        }
        r
    }

    /// The volume contradicts itself: stop writing and ask the next Mac to check it.
    fn mark_damaged(&mut self) {
        if self.commit().is_ok() && self.read_only.is_none() {
            self.vh.set_attributes(self.vh.attributes() | ATTR_INCONSISTENT);
            let _ = self.write_header(false);
            self.read_only = Some(ReadOnly::MarkedDamaged);
        }
    }

    /// The next Mac has to check the volume. If nothing was written up to now, that is no reason to begin with it.
    pub(crate) fn announce_damage(&mut self) {
        if std::mem::replace(&mut self.is_announced, true) {
            return;
        }
        self.vh.set_attributes(self.vh.attributes() | ATTR_INCONSISTENT);
        if self.in_use && self.commit().and_then(|()| self.write_header(false)).is_err() {
            self.read_only = Some(ReadOnly::WriteFailed);
        }
    }

    /// Changes are waiting to be committed, or the volume is still marked as in use.
    pub fn is_in_use(&self) -> bool {
        self.in_use
    }

    // ---- room in the index files ----

    fn tree(&self, which: Tree) -> Option<&BTree> {
        match which {
            Tree::Extents => Some(&self.extents),
            Tree::Catalog => Some(&self.catalog),
            Tree::Attributes => self.attributes.as_ref(),
        }
    }

    /// Makes sure that `operations` records can be added or removed.
    fn reserve(&mut self, which: Tree, operations: u32) -> Result<()> {
        let Some(t) = self.tree(which) else { return Ok(()) };
        let need = t.reserve() * operations;
        if t.hdr.free_nodes < need { self.grow_tree(which, need - t.hdr.free_nodes) } else { Ok(()) }
    }

    /// Like [`Self::reserve`], but for deleting, which must work on a full volume as well and
    /// hardly ever needs additional nodes.
    fn reserve_if_possible(&mut self, which: Tree, operations: u32) -> Result<()> {
        let Some(t) = self.tree(which) else { return Ok(()) };
        // One free node is enough for everything but the rarest of cases.
        if t.hdr.free_nodes > 0 {
            return Ok(());
        }
        self.reserve(which, operations).or_else(|e| if matches!(e, Error::NoSpace) { Ok(()) } else { Err(e) })
    }

    fn grow_tree(&mut self, which: Tree, nodes: u32) -> Result<()> {
        let bs = u64::from(self.bs);
        let Some(mut t) = self.tree(which).cloned() else { return Ok(()) };
        // Nodes must not be torn apart, macOS relies on that for journaled volumes.
        let granule = (t.node_size() as u64 / bs).max(1);
        let least = (u64::from(nodes) * t.node_size() as u64).div_ceil(bs).next_multiple_of(granule);
        let usual = u64::from(t.hdr.clump).min(MAX_TREE_GROWTH) / bs;
        let want = least.max(usual).next_multiple_of(granule) as u32;
        let old = t.fork.clone();
        let mut got = 0;
        while u64::from(got) < least {
            let goal = t.fork.runs.last().map(|r| r.start + r.count);
            let e = self.allocate(goal, want - got, granule as u32)?;
            self.clear_blocks(e)?;
            t.fork.append(e);
            got += e.count;
        }
        if which == Tree::Extents && t.fork.runs.len() > EXTENTS_PER_RECORD {
            // This file cannot list its own additional pieces anywhere.
            return Err(Error::NoSpace);
        }
        t.fork.size = u64::from(t.fork.blocks) * bs;
        t.extended(&mut self.cache)?;
        match which {
            Tree::Extents => self.extents = t,
            Tree::Catalog => {
                self.save_overflow(ID_CATALOG, ForkKind::Data, &old, &t.fork)?;
                self.catalog = t;
            }
            Tree::Attributes => {
                self.save_overflow(ID_ATTRIBUTES, ForkKind::Data, &old, &t.fork)?;
                self.attributes = Some(t);
            }
        }
        self.special_changed = true;
        self.vh_changed = true;
        Ok(())
    }

    /// Fills free blocks with zeros, directly on disk.
    fn clear_blocks(&mut self, e: Extent) -> Result<()> {
        let zero = vec![0u8; 1 << 18];
        let mut at = self.base + u64::from(e.start) * u64::from(self.bs);
        let mut left = u64::from(e.count) * u64::from(self.bs);
        while left > 0 {
            let n = left.min(zero.len() as u64) as usize;
            self.dev.write_at(at, &zero[..n])?;
            self.cache.written_directly(at, &zero[..n]);
            at += n as u64;
            left -= n as u64;
        }
        Ok(())
    }

    // ---- files and their blocks ----

    /// Lists the pieces from the ninth on in the extents tree.
    fn save_overflow(&mut self, id: u32, kind: ForkKind, old: &ForkMap, new: &ForkMap) -> Result<()> {
        type Entry = (u32, ExtentRecord);
        fn entries(m: &ForkMap) -> Vec<Entry> {
            let rest = m.runs.get(EXTENTS_PER_RECORD..).unwrap_or(&[]);
            rest.chunks(EXTENTS_PER_RECORD)
                .map(|c| {
                    let mut e = ExtentRecord::default();
                    for (slot, r) in e.iter_mut().zip(c) {
                        *slot = Extent { start: r.start, count: r.count };
                    }
                    (c[0].at, e)
                })
                .collect()
        }
        let (old, new) = (entries(old), entries(new));
        if !old.is_empty() || !new.is_empty() {
            self.changes_to_pieces += 1;
            if self.pieces.is_some() {
                self.changed_since.insert(id);
            }
        }
        let same = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let (old, new) = (&old[same..], &new[same..]);
        let encode = |e: &ExtentRecord| {
            let mut b = [0u8; EXTENT_RECORD_SIZE];
            write_extents(&mut b, e);
            b
        };
        for (at, _) in old.iter().filter(|(at, _)| !new.iter().any(|(n, _)| n == at)) {
            self.reserve_if_possible(Tree::Extents, 1)?;
            self.extents.remove(&mut self.cache, &ExtentKey { kind, file: id, at: *at })?;
        }
        for (at, e) in new {
            let key = ExtentKey { kind, file: id, at: *at };
            if old.iter().any(|(o, _)| o == at) {
                self.extents.update(&mut self.cache, &key, &encode(e))?;
            } else {
                self.reserve(Tree::Extents, 1)?;
                self.extents.insert(&mut self.cache, &key, &encode(e))?;
            }
        }
        self.vh_changed = true;
        Ok(())
    }

    /// Finds the record of a file or folder by its number.
    fn record(&mut self, id: u32) -> Result<(CatalogKey, Record)> {
        let t = self.thread(id)?.ok_or(Error::NotFound)?;
        let key = self.key(t.parent, &t.name);
        let data = self.catalog.get(&mut self.cache, &key)?.ok_or(Error::NotFound)?;
        let rec = Record::parse(&data)?;
        if rec.id() != id {
            return Err(Error::corrupt("the folder structure contradicts itself"));
        }
        Ok((key, rec))
    }

    fn edit_now(&mut self, id: u32, f: impl Fn(&mut Record)) -> Result<Record> {
        let (key, mut rec) = self.record(id)?;
        f(&mut rec);
        self.catalog.update(&mut self.cache, &key, rec.raw())?;
        self.vh_changed = true;
        Ok(rec)
    }

    /// Changes fields of a file or folder record.
    pub fn edit(&mut self, id: u32, f: impl Fn(&mut Record)) -> Result<Record> {
        self.change(|v| v.edit_now(id, &f))
    }

    /// Gives a file exactly `blocks` blocks. `map` is updated along the way. If the volume is
    /// full, the file keeps what it had.
    pub fn resize(&mut self, id: u32, kind: ForkKind, map: &mut ForkMap, blocks: u32) -> Result<()> {
        let before = map.blocks;
        while map.blocks < blocks {
            let want = (blocks - map.blocks).min(STEP_BLOCKS);
            let old = &*map;
            let step = self.change(|v| {
                let mut new = old.clone();
                let e = v.allocate(new.runs.last().map(|r| r.start + r.count), want, 1)?;
                new.append(e);
                v.save_fork(id, kind, old, &new)?;
                Ok(new)
            });
            match step {
                Ok(new) => *map = new,
                Err(e) => {
                    if matches!(e, Error::NoSpace) {
                        self.shrink(id, kind, map, before)?;
                    }
                    return Err(e);
                }
            }
        }
        self.shrink(id, kind, map, blocks)
    }

    fn shrink(&mut self, id: u32, kind: ForkKind, map: &mut ForkMap, blocks: u32) -> Result<()> {
        while map.blocks > blocks {
            let old = &*map;
            let by_blocks = old.blocks.saturating_sub(STEP_BLOCKS);
            let by_runs = old.runs.len().checked_sub(STEP_RUNS).map_or(0, |i| old.runs[i].at);
            let target = blocks.max(by_blocks).max(by_runs);
            let bs = u64::from(self.bs);
            *map = self.change(|v| {
                let mut new = old.clone();
                for e in new.cut(target) {
                    v.release(e)?;
                }
                new.size = new.size.min(u64::from(target) * bs);
                v.save_fork(id, kind, old, &new)?;
                Ok(new)
            })?;
        }
        Ok(())
    }

    fn save_fork(&mut self, id: u32, kind: ForkKind, old: &ForkMap, new: &ForkMap) -> Result<()> {
        self.save_overflow(id, kind, old, new)?;
        self.edit_now(id, |r| r.set_fork(kind, &new.to_fork_data()))?;
        Ok(())
    }

    // ---- files and folders ----

    /// Refuses changes in locked folders and in Time Machine backups.
    pub fn check_place(&mut self, folder: u32) -> Result<()> {
        if folder != ID_ROOT_PARENT && self.record(folder)?.1.is_locked() {
            return Err(Error::Denied("the folder is locked"));
        }
        self.check_backup(folder)
    }

    /// Refuses changes to a file or folder that belongs to a backup, because several backups
    /// share the same contents.
    pub fn check_backup(&mut self, folder: u32) -> Result<()> {
        if self.private_folders.is_none() && self.backup_folder.is_none() {
            return Ok(());
        }
        let mut id = folder;
        for _ in 0..1000 {
            if Some(id) == self.private_folders || Some(id) == self.backup_folder {
                return Err(Error::Denied("Time Machine backups cannot be changed"));
            }
            if id <= ID_ROOT {
                return Ok(());
            }
            id = self.thread(id)?.ok_or(Error::NotFound)?.parent;
        }
        Err(Error::corrupt("folders contain each other"))
    }

    /// Updates a folder after something in it was added or removed.
    fn touch_folder(&mut self, id: u32, items: i32, folders: i32, now: u32) -> Result<()> {
        if id == ID_ROOT_PARENT {
            return Ok(());
        }
        let folder = self.record(id)?.1;
        let valence = folder.valence().checked_add_signed(items);
        let valence = valence.ok_or_else(|| Error::corrupt("a folder has a wrong number of items"))?;
        self.edit_now(id, |r| {
            r.set_valence(valence);
            if r.flags() & FLAG_HAS_FOLDER_COUNT != 0 {
                r.set_folder_count(r.folder_count().saturating_add_signed(folders));
            }
            r.set_content_date(now);
            r.set_attribute_date(now);
        })?;
        Ok(())
    }

    /// Next unused number for a file or folder.
    fn next_id(&mut self) -> Result<u32> {
        let mut id = self.vh.next_catalog_id().max(ID_FIRST_USER);
        for _ in 0..1_000_000 {
            let next = id.checked_add(1).unwrap_or(ID_FIRST_USER);
            if self.thread(id)?.is_none() {
                self.vh.set_next_catalog_id(next);
                if next == ID_FIRST_USER {
                    self.vh.set_attributes(self.vh.attributes() | ATTR_IDS_REUSED);
                }
                return Ok(id);
            }
            id = next;
        }
        Err(Error::corrupt("no unused file number found"))
    }

    /// Creates an empty file or folder.
    pub fn create(&mut self, parent: u32, name: &[u16], folder: bool) -> Result<Item> {
        self.check_list()?;
        self.check_place(parent)?;
        self.change(|v| {
            if !v.record(parent)?.1.is_folder() {
                return Err(Error::NotADirectory);
            }
            v.reserve(Tree::Catalog, 2)?;
            let (id, now) = (v.next_id()?, mac_now());
            let mut rec = Record::new(folder, id, now);
            if folder && v.vh.signature() == SIG_HFSX {
                rec.set_flags(rec.flags() | FLAG_HAS_FOLDER_COUNT);
            }
            let key = v.key(parent, name);
            v.catalog.insert(&mut v.cache, &key, rec.raw())?;
            let thread = Thread { folder, parent, name: name.to_vec() };
            v.catalog.insert(&mut v.cache, &CatalogKey::thread(id), &thread.encode())?;
            v.touch_folder(parent, 1, i32::from(folder), now)?;
            v.count(folder, 1);
            Ok(Item { parent, name: name.to_vec(), rec, link: None })
        })
    }

    fn count(&mut self, folder: bool, by: i32) {
        if folder {
            self.vh.set_folder_count(self.vh.folder_count().saturating_add_signed(by));
        } else {
            self.vh.set_file_count(self.vh.file_count().saturating_add_signed(by));
        }
        self.vh_changed = true;
    }

    fn is_empty_folder(&mut self, id: u32) -> Result<bool> {
        let mut empty = true;
        self.catalog.scan(&mut self.cache, &CatalogKey::thread(id), |k, _| {
            let (parent, name) = CatalogKey::parse(k)?;
            if parent != id {
                return Ok(false);
            }
            empty = name.is_empty();
            Ok(empty)
        })?;
        Ok(empty)
    }

    /// Deletes a file or an empty folder.
    pub fn remove(&mut self, parent: u32, name: &[u16]) -> Result<()> {
        self.check_list()?;
        self.check_place(parent)?;
        let item = self.find(parent, name)?.ok_or(Error::NotFound)?;
        self.give_back_most(&item)?;
        self.change(|v| v.remove_now(&item))
    }

    /// The contents that would disappear with a file and are so large that freeing them in a single step
    /// might not fit into the journal.
    fn large_contents(&mut self, item: &Item) -> Result<Vec<(u32, ForkKind, ForkMap)>> {
        let mut found = Vec::new();
        if item.rec.is_folder() {
            return Ok(found);
        }
        let target = self.follow_hard_link(item.clone())?;
        if target.link.is_some() && target.rec.special() > 1 {
            return Ok(found);
        }
        for kind in [ForkKind::Data, ForkKind::Resource] {
            let map = self.map(target.rec.id(), kind, &target.rec.fork(kind))?;
            if map.blocks > STEP_BLOCKS || map.runs.len() > STEP_RUNS {
                found.push((target.rec.id(), kind, map));
            }
        }
        Ok(found)
    }

    /// Frees most of a large file in advance and in several steps.
    fn give_back_most(&mut self, item: &Item) -> Result<()> {
        for (id, kind, mut map) in self.large_contents(item)? {
            self.shrink(id, kind, &mut map, 0)?;
        }
        Ok(())
    }

    fn remove_now(&mut self, item: &Item) -> Result<()> {
        let item = self.find(item.parent, &item.name)?.ok_or(Error::NotFound)?;
        if item.rec.is_folder_hard_link() {
            return Err(Error::Denied("Time Machine backups cannot be changed"));
        }
        if item.rec.is_folder() && !self.is_empty_folder(item.rec.id())? {
            return Err(Error::NotEmpty);
        }
        if item.rec.is_file_hard_link() {
            self.unlink(&item)?;
        }
        self.drop_item(&item)
    }

    /// Takes a hard link out of its chain. The last one takes the contents with it.
    fn unlink(&mut self, link: &Item) -> Result<()> {
        let Some(dir) = self.private_files else { return Ok(()) };
        let Some(mut target) = self.find_text(dir, &format!("iNode{}", link.rec.special()))? else { return Ok(()) };
        if link.rec.flags() & FLAG_HAS_LINK_CHAIN != 0 {
            let (prev, next) = (link.rec.link_prev(), link.rec.link_next());
            let ignore_missing = |r: Result<Record>| match r {
                Ok(_) | Err(Error::NotFound) => Ok(()),
                Err(e) => Err(e),
            };
            if prev != 0 {
                ignore_missing(self.edit_now(prev, |r| r.set_link_next(next)))?;
            } else if target.rec.link_first() == link.rec.id() {
                target.rec.set_link_first(next);
            }
            if next != 0 {
                ignore_missing(self.edit_now(next, |r| r.set_link_prev(prev)))?;
            }
        }
        let left = target.rec.special().saturating_sub(1);
        if left == 0 {
            return self.drop_item(&target);
        }
        let first = target.rec.link_first();
        self.edit_now(target.rec.id(), |r| {
            r.set_link_first(first);
            r.set_special(left);
            r.set_attribute_date(mac_now());
        })?;
        Ok(())
    }

    /// Removes everything that belongs to one record.
    fn drop_item(&mut self, item: &Item) -> Result<()> {
        let (id, folder) = (item.rec.id(), item.rec.is_folder());
        if !folder {
            for kind in [ForkKind::Data, ForkKind::Resource] {
                self.drop_fork(id, kind, &item.rec.fork(kind))?;
            }
        }
        self.remove_attributes(id, |_| true)?;
        self.reserve_if_possible(Tree::Catalog, 2)?;
        let key = self.key(item.parent, &item.name);
        self.catalog.remove(&mut self.cache, &key)?;
        self.remove_thread(id)?;
        self.touch_folder(item.parent, -1, -i32::from(folder), mac_now())?;
        self.count(folder, -1);
        Ok(())
    }

    fn drop_fork(&mut self, id: u32, kind: ForkKind, d: &ForkData) -> Result<()> {
        let map = self.map(id, kind, d)?;
        for r in &map.runs {
            self.release(Extent { start: r.start, count: r.count })?;
        }
        self.save_overflow(id, kind, &map, &ForkMap::default())
    }

    fn remove_thread(&mut self, id: u32) -> Result<()> {
        match self.catalog.remove(&mut self.cache, &CatalogKey::thread(id)) {
            Ok(_) | Err(Error::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Removes the extended attributes whose name matches, with the blocks of large ones.
    /// Returns how many are left.
    fn remove_attributes(&mut self, id: u32, matches: impl Fn(&[u16]) -> bool) -> Result<usize> {
        const IN_FORK: u32 = 0x20;
        const MORE_EXTENTS: u32 = 0x30;
        let Some(t) = &self.attributes else { return Ok(0) };
        let (mut keys, mut extents, mut left) = (Vec::new(), Vec::new(), 0);
        t.scan(&mut self.cache, &AttrKey { file: id, name: Vec::new(), at: 0 }, |k, v| {
            let k = AttrKey::parse(k)?;
            if k.file != id {
                return Ok(false);
            }
            if !matches(&k.name) {
                left += 1;
                return Ok(true);
            }
            keys.push(k);
            let at = match v.get(..4).map(|b| be32(b, 0)) {
                Some(IN_FORK) => 8 + 16,
                Some(MORE_EXTENTS) => 8,
                _ => return Ok(true),
            };
            let list = v.get(at..at + EXTENT_RECORD_SIZE).ok_or_else(|| Error::corrupt("attribute is cut off"))?;
            extents.extend(parse_extents(list).into_iter().take_while(|e| e.count != 0));
            Ok(true)
        })?;
        for e in extents {
            self.release(e)?;
        }
        for k in keys {
            self.reserve_if_possible(Tree::Attributes, 1)?;
            if let Some(t) = &mut self.attributes {
                t.remove(&mut self.cache, &k)?;
            }
            self.vh_changed = true;
        }
        Ok(left)
    }

    /// Moves and renames a file or folder. With `replace`, an existing target disappears in
    /// the same step, so there is never a moment without either of them.
    pub fn rename(&mut self, from: (u32, &[u16]), to: (u32, &[u16]), replace: bool) -> Result<()> {
        self.check_list()?;
        self.check_place(from.0)?;
        self.check_place(to.0)?;
        let item = self.find(from.0, from.1)?.ok_or(Error::NotFound)?;
        let id = item.rec.id();
        if item.rec.is_folder_hard_link() {
            return Err(Error::Denied("Time Machine backups cannot be changed"));
        }
        if item.rec.is_folder() {
            let mut up = to.0;
            for _ in 0..1000 {
                if up == id {
                    return Err(Error::Denied("a folder cannot be moved into itself"));
                }
                if up <= ID_ROOT {
                    break;
                }
                up = self.thread(up)?.ok_or(Error::NotFound)?.parent;
            }
        }
        let target = self.find(to.0, to.1)?.filter(|t| t.rec.id() != id);
        let mut aside = None;
        if let Some(t) = &target {
            if !replace {
                return Err(Error::Exists);
            }
            if t.rec.is_folder() != item.rec.is_folder() {
                return Err(if t.rec.is_folder() { Error::IsADirectory } else { Error::NotADirectory });
            }
            if !self.large_contents(t)?.is_empty() {
                // It cannot disappear in the same step, so it only gets out of the way.
                aside = Some(format!(".hfsdrive-replaced-{}", t.rec.id()).encode_utf16().collect::<Vec<u16>>());
            }
        }
        self.change(|v| {
            match (&target, &aside) {
                (Some(t), Some(name)) => v.move_now(t.rec.id(), to, (to.0, name))?,
                (Some(t), None) => v.remove_now(t)?,
                (None, _) => {}
            }
            v.move_now(id, from, to)
        })?;
        if let Some(name) = aside {
            // The new file is there, and that is what counts. At worst, some space stays in use.
            let _ = self.remove(to.0, &name);
        }
        Ok(())
    }

    fn move_now(&mut self, id: u32, from: (u32, &[u16]), to: (u32, &[u16])) -> Result<()> {
        self.reserve(Tree::Catalog, 4)?;
        let now = mac_now();
        let old = self.key(from.0, from.1);
        let mut data = self.catalog.remove(&mut self.cache, &old)?;
        let mut rec = Record::parse(&data)?;
        rec.set_attribute_date(now);
        data[..rec.raw().len()].copy_from_slice(rec.raw());
        let new = self.key(to.0, to.1);
        self.catalog.insert(&mut self.cache, &new, &data)?;
        self.remove_thread(id)?;
        let thread = Thread { folder: rec.is_folder(), parent: to.0, name: to.1.to_vec() };
        self.catalog.insert(&mut self.cache, &CatalogKey::thread(id), &thread.encode())?;
        let folders = i32::from(rec.is_folder());
        if from.0 == to.0 {
            self.touch_folder(to.0, 0, 0, now)
        } else {
            self.touch_folder(from.0, -1, -folders, now)?;
            self.touch_folder(to.0, 1, folders, now)
        }
    }

    /// Renames the volume.
    pub fn set_label(&mut self, name: &[u16]) -> Result<()> {
        let old = self.label()?;
        self.rename((ID_ROOT_PARENT, &old), (ID_ROOT_PARENT, name), false)
    }

    /// Turns a file compressed by macOS into an ordinary empty one.
    pub fn drop_compression(&mut self, id: u32) -> Result<Record> {
        self.change(|v| {
            let rec = v.record(id)?.1;
            v.drop_fork(id, ForkKind::Resource, &rec.fork(ForkKind::Resource))?;
            let ours = |n: &[u16]| n.iter().copied().eq(crate::decmpfs::ATTRIBUTE.encode_utf16());
            let left = v.remove_attributes(id, ours)?;
            v.edit_now(id, |r| {
                r.set_fork(ForkKind::Resource, &ForkData::default());
                r.set_owner_flags(r.owner_flags() & !BSD_COMPRESSED);
                if left == 0 {
                    r.set_flags(r.flags() & !FLAG_HAS_ATTRIBUTES);
                }
            })
        })
    }
}
