//! Changing a volume: creating, deleting and renaming, and where contents are.
//!
//! Every function here is one part of a change that happens completely or not at all. If one of them
//! fails, everything since the beginning of the change has to be taken back.

use super::blocks::{Block, kind};
use super::container::{Header, ONE_KEY, UNENCRYPTED};
use super::names;
use super::tree::{GENERATION, Tree};
use super::volume::*;
use super::writer::{Writer, check_map};
use crate::bytes::*;
use crate::decmpfs;
use crate::error::{Error, Result};
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::SystemTime;

#[cfg(test)]
#[path = "crafted.rs"]
mod crafted;

// Positions in the superblock of a volume.
const RO_FEATURES: usize = 48;
const FEATURES: usize = 56;
const UNMOUNTED: usize = 64;
const RESERVED: usize = 72;
const IN_USE: usize = 88;
const TREE_KINDS: usize = 116;
const MAP: usize = 128;
const USED: usize = 144;
const REVERTING: usize = 160;
const NEXT_ID: usize = 176;
/// Numbers of files, folders, links and everything else.
const COUNTERS: usize = 184;
const SNAPSHOTS: usize = 216;
const TAKEN: usize = 224;
const FREED: usize = 232;
const CHANGED: usize = 256;
const FLAGS: usize = 264;
/// Who has changed the volume, the latest one first: a name, a date and the number of the change.
const PROGRAMS: usize = 320;
const PROGRAM: usize = 48;
const PROGRAM_COUNT: usize = 8;
const LABEL: std::ops::Range<usize> = 704..960;
const ROLE: usize = 964;
/// Position in a map of objects.
const LATEST_SNAPSHOT: usize = 64;
/// The last change for which the marks of files that were copied without their contents are right.
const COPIES_KNOWN: usize = 992;

// Kinds of records that are only needed for writing.
const USED_BLOCKS: u8 = 2;
const LINK: u8 = 5;
const STREAM: u8 = 6;
const KEY: u8 = 7;
const LINK_OWNER: u8 = 12;

/// Stands for the key of an encrypted volume. All contents refer to it.
const VOLUME_KEY: u64 = 4;
/// Stands for the key of the file a copy was made from.
const KEY_OF_ORIGINAL: u64 = u64::MAX;
/// How macOS protects files on an encrypted volume. Folders do not have this.
const PROTECTED: u32 = 3;

/// Properties of a file that need more care than this program can give: it belongs to macOS itself, to
/// a folder that counts what is in it, to iCloud, or to a Fusion Drive. Or a Mac is not done with it.
const SPECIAL: u64 = !(0x8 | WAS_CLONED | 0x20 | 0x40 | BEING_SHORTENED | HAS_FINDER_INFO | SPARSE | 0x400 | HAS_RESOURCE_FORK | NO_RESOURCE_FORK | UNCOMPRESSED_SIZE_KNOWN);
const WAS_CLONED: u64 = 0x10;
const HAS_FINDER_INFO: u64 = 0x100;
const SPARSE: u64 = 0x200;
const HAS_RESOURCE_FORK: u64 = 0x4000;
const NO_RESOURCE_FORK: u64 = 0x8000;

// Additional fields of a file, and of an entry in a folder.
const NAME_FIELD: u8 = 4;
const SPARSE_BYTES: u8 = 13;
const LINK_FIELD: u8 = 1;
/// Says something about the contents, so it is wrong as soon as they change.
const ABOUT_CONTENTS: u8 = 0x1;
/// Not copied together with the file, and made by the file system.
const NOT_COPIED: u8 = 0x2;
const BY_SYSTEM: u8 = 0x20;
const TO_CHILDREN: u8 = 0x8;

/// Nobody in particular. macOS uses this on all drives that can be unplugged.
const UNKNOWN_OWNER: u32 = 99;
const NAME_LIMIT: usize = 1022;
/// Windows cannot even name a folder this deep inside of others.
const MOST_LEVELS: u32 = 40_000;

pub(super) fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

fn damaged(what: &str) -> Error {
    Error::Corrupt(what.into())
}

/// In a damaged tree, a record can be found in one way and not in another. Without noticing that, some loops
/// would never end.
fn wrong_order() -> Error {
    damaged("the parts of a file are in the wrong order")
}

fn key(id: u64, kind: u8) -> Vec<u8> {
    (id | u64::from(kind) << 60).to_le_bytes().to_vec()
}

fn key_at(id: u64, kind: u8, at: u64) -> Vec<u8> {
    [key(id, kind), at.to_le_bytes().to_vec()].concat()
}

/// Text on the disk ends with a zero.
fn zero_ended(s: &str) -> Vec<u8> {
    [s.as_bytes(), &[0]].concat()
}

/// The order of all records of a volume. The length of a name does not matter, only its number and
/// then its letters.
fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let number = |k: &[u8]| if k.len() >= 16 { le64(k, 8) } else { 0 };
    let (owner_a, owner_b) = (owner(a), owner(b));
    owner_a.cmp(&owner_b).then_with(|| match owner_a.1 {
        NAME if a.len() >= 12 && b.len() >= 12 => {
            let number = |k: &[u8]| le32(k, 8) >> names::LENGTH_BITS;
            number(a).cmp(&number(b)).then_with(|| a[12..].cmp(&b[12..]))
        }
        NAME | ATTRIBUTE => a.get(10..).cmp(&b.get(10..)),
        _ => number(a).cmp(&number(b)),
    })
}

/// Additional fields: kind, properties and contents.
#[derive(Clone, Default)]
struct Fields(Vec<(u8, u8, Vec<u8>)>);

impl Fields {
    fn parse(b: &[u8]) -> Result<Fields> {
        if b.len() < 4 {
            return Ok(Fields::default());
        }
        let count = usize::from(le16(b, 0));
        let (mut out, mut at) = (Vec::with_capacity(count + 1), 4 + 4 * count);
        for i in 0..count {
            let e = b.get(4 + 4 * i..8 + 4 * i).ok_or_else(|| damaged("impossible list of fields"))?;
            let len = usize::from(le16(e, 2));
            out.push((e[0], e[1], b.get(at..at + len).ok_or_else(|| damaged("impossible field"))?.to_vec()));
            at += len.next_multiple_of(8);
        }
        Ok(Fields(out))
    }

    fn write(&self, out: &mut Vec<u8>) {
        if self.0.is_empty() {
            return;
        }
        let used: usize = self.0.iter().map(|f| f.2.len().next_multiple_of(8)).sum();
        out.extend((self.0.len() as u16).to_le_bytes());
        out.extend((used as u16).to_le_bytes());
        for (kind, properties, b) in &self.0 {
            out.extend([*kind, *properties]);
            out.extend((b.len() as u16).to_le_bytes());
        }
        for (_, _, b) in &self.0 {
            out.extend(b);
            out.resize(out.len() + b.len().next_multiple_of(8) - b.len(), 0);
        }
    }

    fn get(&self, kind: u8) -> Option<&[u8]> {
        self.0.iter().find(|f| f.0 == kind).map(|f| &f.2[..])
    }

    fn set(&mut self, kind: u8, properties: u8, b: Vec<u8>) {
        match self.0.iter_mut().find(|f| f.0 == kind) {
            Some(f) => f.2 = b,
            None => {
                let at = self.0.partition_point(|f| f.0 < kind);
                self.0.insert(at, (kind, properties, b));
            }
        }
    }

    fn remove(&mut self, kind: u8) {
        self.0.retain(|f| f.0 != kind);
    }

    /// The contents have changed.
    fn forget_contents(&mut self) {
        self.0.retain(|f| f.1 & ABOUT_CONTENTS == 0);
    }
}

/// The description of a file or folder as it is on the disk. Everything this program does not know
/// stays as it is.
#[derive(Clone)]
pub(super) struct Description {
    id: u64,
    raw: Vec<u8>,
    fields: Fields,
}

impl Description {
    const SIZE: usize = 92;

    fn parse(id: u64, v: &[u8]) -> Result<Description> {
        let raw = v.get(..Self::SIZE).ok_or_else(|| damaged("impossible description of a file"))?.to_vec();
        let d = Description { id, raw, fields: Fields::parse(&v[Self::SIZE..])? };
        // Otherwise the file would have contents here, but none for somebody who only reads it, or vice versa.
        if d.fields.get(CONTENTS).is_some_and(|f| f.len() < 40) {
            return Err(damaged("impossible size of a file"));
        }
        Ok(d)
    }

    fn new(id: u64, parent: u64, name: &str, folder: bool, protection: u32, now: u64) -> Description {
        let mut raw = vec![0; Self::SIZE];
        put_le64(&mut raw, 0, parent);
        put_le64(&mut raw, 8, id);
        for at in [16, 24, 32, 40] {
            put_le64(&mut raw, at, now);
        }
        put_le64(&mut raw, 48, NO_RESOURCE_FORK);
        put_le32(&mut raw, 56, if folder { 0 } else { 1 });
        put_le32(&mut raw, 60, if folder { 0 } else { protection });
        put_le32(&mut raw, 72, UNKNOWN_OWNER);
        put_le32(&mut raw, 76, UNKNOWN_OWNER);
        put_le16(&mut raw, 80, if folder { 0o040_755 } else { 0o100_644 });
        let mut fields = Fields::default();
        fields.set(NAME_FIELD, NOT_COPIED, zero_ended(name));
        Description { id, raw, fields }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = self.raw.clone();
        self.fields.write(&mut out);
        out
    }

    fn inode(&self) -> Result<Inode> {
        Inode::parse(self.id, &self.bytes())
    }

    fn parent(&self) -> u64 {
        le64(&self.raw, 0)
    }
    fn stream(&self) -> u64 {
        le64(&self.raw, 8)
    }
    fn flags(&self) -> u64 {
        le64(&self.raw, 48)
    }
    fn set_flags(&mut self, off: u64, on: u64) {
        let flags = self.flags() & !off | on;
        put_le64(&mut self.raw, 48, flags);
    }
    /// Items in a folder, or names of a file.
    fn count(&self) -> u32 {
        le32(&self.raw, 56)
    }
    fn marks(&self) -> u32 {
        le32(&self.raw, 68)
    }
    pub fn mark(&mut self, bits: u32, on: bool) {
        let marks = if on { self.marks() | bits } else { self.marks() & !bits };
        put_le32(&mut self.raw, 68, marks);
    }
    fn mode(&self) -> u16 {
        le16(&self.raw, 80)
    }
    pub fn is_folder(&self) -> bool {
        self.mode() & 0o170000 == 0o040000
    }
    fn is_name(&self, parent: u64, name: &str) -> bool {
        self.parent() == parent && self.fields.get(NAME_FIELD) == Some(&zero_ended(name))
    }
    fn set_name(&mut self, parent: u64, name: &str) {
        put_le64(&mut self.raw, 0, parent);
        self.fields.set(NAME_FIELD, NOT_COPIED, zero_ended(name));
    }

    /// Dates of creation, of the last change of the contents and of anything else, and of the last use.
    pub fn set_date(&mut self, nth: usize, date: u64) {
        put_le64(&mut self.raw, 16 + 8 * nth, date);
    }

    /// Marks the file as hidden, or not. The Finder has a mark of its own for that.
    pub fn set_hidden(&mut self, on: bool) {
        self.mark(HIDDEN, on);
        if let Some(info) = self.fields.get(FINDER_INFO).filter(|i| !on && i.len() >= 10) {
            let mut info = info.to_vec();
            let marks = be16(&info, 8) & !INVISIBLE;
            put_be16(&mut info, 8, marks);
            self.fields.set(FINDER_INFO, 0, info);
        }
    }

    /// Size of the contents, and of all blocks that belong to them.
    fn sizes(&self) -> Option<(u64, u64)> {
        self.fields.get(CONTENTS).map(|f| (le64(f, 0), le64(f, 8)))
    }

    /// `written` more bytes came from a program.
    fn set_sizes(&mut self, size: u64, allocated: u64, written: u64) {
        let mut f = self.fields.get(CONTENTS).map_or_else(|| vec![0; 40], <[u8]>::to_vec);
        let before = le64(&f, 24);
        put_le64(&mut f, 0, size);
        put_le64(&mut f, 8, allocated);
        put_le64(&mut f, 24, before.wrapping_add(written));
        self.fields.set(CONTENTS, BY_SYSTEM, f);
        self.fields.forget_contents();
    }

    /// Notes that new contents are encrypted with the key of the volume.
    fn set_volume_key(&mut self) -> Result<()> {
        let mut f = self.fields.get(CONTENTS).map_or_else(|| vec![0; 40], <[u8]>::to_vec);
        if self.sizes().is_some() && ![VOLUME_KEY, KEY_OF_ORIGINAL].contains(&le64(&f, 16)) {
            return Err(Error::Denied("the contents are encrypted in an unknown way"));
        }
        put_le64(&mut f, 16, VOLUME_KEY);
        self.fields.set(CONTENTS, BY_SYSTEM, f);
        Ok(())
    }

    /// Nothing is left of what a Mac could not finish.
    fn finish(&mut self) {
        self.fields.remove(PREVIOUS_SIZE);
        self.set_flags(BEING_SHORTENED, 0);
    }

    /// Something about the file has changed.
    fn count_change(&mut self) {
        let n = le32(&self.raw, 64).wrapping_add(1);
        put_le32(&mut self.raw, 64, n);
    }

    fn check(&self) -> Result<()> {
        if self.flags() & SPECIAL != 0 {
            return Err(Error::Denied("macOS needs this file or folder in a special way"));
        }
        Ok(())
    }
}

/// An entry in a folder.
struct NameEntry {
    key: Vec<u8>,
    value: Vec<u8>,
}

impl NameEntry {
    fn id(&self) -> u64 {
        le64(&self.value, 0)
    }
    /// The number of a hard link.
    fn link(&self) -> Result<Option<u64>> {
        let fields = Fields::parse(&self.value[18..])?;
        Ok(fields.get(LINK_FIELD).filter(|f| f.len() == 8).map(|f| le64(f, 0)))
    }
}

/// Blocks that contents were written to.
#[derive(Clone, Copy, Debug)]
pub(super) struct Piece {
    /// Position in the file.
    pub at: u64,
    pub block: u64,
    pub count: u64,
}

impl Volume {
    /// Fails if there is anything this program does not know well enough for changing the volume.
    pub(super) fn check_for_changes(&self) -> Result<()> {
        let h = &self.head.0;
        let unsupported = |what: &str| Err(Error::Unsupported(what.into()));
        let features = le64(h, FEATURES);
        let flags = if self.vault.is_some() { ONE_KEY } else { UNENCRYPTED };
        if le64(h, FLAGS) != flags || self.head.is_half_encrypted() {
            return unsupported("the volume is encrypted in an unknown way");
        }
        if le16(h, ROLE) != 0 || le64(h, 1008) != 0 || le64(h, 1016) != 0 {
            return unsupported("the volume belongs to a Mac or to Time Machine");
        }
        let (names, known) = (CASE_INSENSITIVE | NORMALIZATION_INSENSITIVE, ENCRYPTION_HAS_CHANGED);
        if le64(h, RO_FEATURES) != 0 || features & !(names | known) != 0 || features & names == 0 {
            return unsupported("the volume has unknown features");
        }
        // Going back to a snapshot, restoring a volume, and hashes over everything.
        if le64(h, SNAPSHOTS) != 0 || le64(h, REVERTING) != 0 || le64(h, REVERTING + 8) != 0 || le64(h, 968) != 0 {
            return unsupported("there are snapshots");
        }
        if le64(h, RESERVED) != 0 || le64(h, 1000) != 0 || le64(h, 1024) != 0 || le64(h, 1032) != 0 {
            return unsupported("the volume has special properties");
        }
        let kinds = [0, 4, 8].map(|i| le32(h, TREE_KINDS + i));
        if kinds != [2, PHYSICAL | 2, PHYSICAL | 2] {
            return unsupported("the volume has unknown trees");
        }
        if self.root != ROOT {
            return unsupported("the volume belongs to a Mac or to Time Machine");
        }
        // A Mac adds this together with the first file.
        if self.vault.is_some() && self.value(&key(VOLUME_KEY, KEY))?.is_none() {
            return unsupported("nothing was ever written to the encrypted volume");
        }
        check_map(&self.blocks.at(le64(h, MAP), kind::OBJECT_MAP)?, GENERATION)
    }

    /// Prepares a volume for changes.
    pub(super) fn make_writable(&mut self, w: &Writer) -> Result<()> {
        self.check_for_changes()?;
        // After a Mac has deleted the last snapshot, some of it may still be there.
        let had_snapshots = le64(&self.blocks.at(le64(&self.head.0, MAP), kind::OBJECT_MAP)?, LATEST_SNAPSHOT) != 0;
        if had_snapshots && self.map.has_old_versions()? {
            return Err(Error::Unsupported("there are remains of snapshots".into()));
        }
        w.map().place(self.head.0.oid())?;
        self.used = Some(Tree::at(&self.blocks, le64(&self.head.0, USED))?);
        Ok(())
    }

    /// There are changes the disk does not know yet.
    pub(super) fn is_changed(&self) -> bool {
        self.changed
    }

    fn edit_head(&mut self, f: impl FnOnce(&mut [u8])) {
        let mut raw = self.head.0.to_vec();
        f(&mut raw);
        self.head = Header(Block::own(raw));
        self.changed = true;
    }

    fn add_to_head(&mut self, at: usize, by: i64) {
        self.edit_head(|h| {
            let n = le64(h, at).saturating_add_signed(by);
            put_le64(h, at, n);
        });
    }

    /// Notes how many blocks more or less are in use after a change.
    pub(super) fn add_blocks(&mut self, by: i64) {
        self.add_to_head(IN_USE, by);
    }

    /// How many blocks more the volume may use.
    pub(super) fn left(&self) -> u64 {
        match self.head.quota() {
            0 => u64::MAX,
            n => n.saturating_sub(le64(&self.head.0, IN_USE)),
        }
    }

    /// How many blocks the next checkpoint needs at most for this volume.
    pub(super) fn needed(&self) -> u64 {
        // Every object that has moved can be in another node of the map, and each of these can be below
        // another one. There are never enough of them for that to happen on the next level, too.
        2 * self.map.moved() as u64 + 8
    }

    /// Enters everything that has moved, and writes a new superblock.
    pub(super) fn save(&mut self, w: &mut Writer) -> Result<()> {
        let before = w.balance;
        let (map, place) = self.map.save(w, le64(&self.head.0, MAP))?;
        let by = w.balance - before;
        self.map = Arc::new(map);
        if let Some((map, _)) = &mut self.tree.map {
            *map = self.map.clone();
        }
        let used = self.used.as_ref().ok_or(Error::ReadOnly)?.root.block.oid();
        let (now, xid) = (now(), w.xid);
        self.edit_head(|h| {
            let blocks = le64(h, IN_USE).saturating_add_signed(by);
            for (at, n) in [(IN_USE, blocks), (MAP, place), (USED, used), (CHANGED, now), (UNMOUNTED, now)] {
                put_le64(h, at, n);
            }
            // Such marks are kept, and nothing is ever shared without one.
            if le64(h, COPIES_KNOWN) == le64(h, PROGRAMS + 40) {
                put_le64(h, COPIES_KNOWN, xid);
            }
            let program = concat!("HFS Drive ", env!("CARGO_PKG_VERSION"));
            if !h[PROGRAMS..].starts_with(&zero_ended(program)) {
                let list = PROGRAMS..PROGRAMS + PROGRAM * (PROGRAM_COUNT - 1);
                h.copy_within(list, PROGRAMS + PROGRAM);
                h[PROGRAMS..PROGRAMS + PROGRAM].fill(0);
                h[PROGRAMS..PROGRAMS + program.len()].copy_from_slice(program.as_bytes());
            }
            put_le64(h, PROGRAMS + 32, now);
            put_le64(h, PROGRAMS + 40, xid);
        });
        let map = w.map().clone();
        self.head = Header::new(w.put_object(&map, Some(self.head.0.oid()), self.head.0.to_vec())?)?;
        self.changed = false;
        Ok(())
    }

    // ---- records ----

    fn put(&mut self, w: &mut Writer, key: &[u8], value: &[u8]) -> Result<()> {
        self.changed = true;
        self.tree.put(w, &|k| compare(k, key), key, value)
    }

    fn remove_record(&mut self, w: &mut Writer, key: &[u8]) -> Result<()> {
        self.changed = true;
        if self.tree.remove(w, &|k| compare(k, key))? { Ok(()) } else { Err(damaged("a record is missing")) }
    }

    fn value(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.tree.get(&|k| compare(k, key))?.map(|r| r.value().to_vec()))
    }

    fn describe(&self, id: u64) -> Result<Description> {
        Description::parse(id, &self.value(&key(id, INODE))?.ok_or(Error::NotFound)?)
    }

    fn save_description(&mut self, w: &mut Writer, d: &Description) -> Result<()> {
        self.put(w, &key(d.id, INODE), &d.bytes())
    }

    /// Changes the description of a file or folder.
    pub(super) fn edit(&mut self, w: &mut Writer, id: u64, f: impl FnOnce(&mut Description)) -> Result<Inode> {
        let mut d = self.describe(id)?;
        d.check()?;
        f(&mut d);
        d.count_change();
        self.save_description(w, &d)?;
        d.inode()
    }

    fn ignores_case(&self) -> bool {
        !self.is_case_sensitive()
    }

    fn name_key(&self, folder: u64, name: &str) -> Vec<u8> {
        let number = names::number(name, self.ignores_case());
        [&key(folder, NAME)[..], &number.to_le_bytes(), &zero_ended(name)].concat()
    }

    /// Finds an entry by its exact name.
    fn entry(&self, folder: u64, name: &str) -> Result<NameEntry> {
        let key = self.name_key(folder, name);
        let value = self.value(&key)?.ok_or(Error::NotFound)?;
        if value.len() < 18 { Err(damaged("impossible entry in a folder")) } else { Ok(NameEntry { key, value }) }
    }

    // ---- files and folders ----

    /// Updates a folder after something in it was added or removed.
    fn touch_folder(&mut self, w: &mut Writer, id: u64, items: i32, now: u64) -> Result<()> {
        let mut d = self.describe(id)?;
        d.check()?;
        if !d.is_folder() {
            return Err(Error::NotADirectory);
        }
        let count = d.count().checked_add_signed(items).ok_or_else(|| damaged("a folder has a wrong number of items"))?;
        put_le32(&mut d.raw, 56, count);
        d.set_date(1, now);
        d.set_date(2, now);
        d.count_change();
        self.save_description(w, &d)
    }

    fn new_id(&mut self) -> u64 {
        let id = le64(&self.head.0, NEXT_ID);
        self.add_to_head(NEXT_ID, 1);
        id
    }

    /// Counts an item of the volume.
    fn count(&mut self, mode: u16, by: i64) {
        let nth = match mode >> 12 {
            0o10 => 0,
            0o04 => 1,
            0o12 => 2,
            _ => 3,
        };
        self.add_to_head(COUNTERS + 8 * nth, by);
    }

    /// Creates an empty file or folder and returns its number.
    pub(super) fn create(&mut self, w: &mut Writer, parent: u64, name: &str, folder: bool) -> Result<u64> {
        if name.len() > NAME_LIMIT {
            return Err(Error::NameTooLong);
        }
        let (id, now) = (self.new_id(), now());
        self.touch_folder(w, parent, 1, now)?;
        let key = self.name_key(parent, name);
        if self.value(&key)?.is_some() {
            return Err(Error::Exists);
        }
        let mut value = [id.to_le_bytes(), now.to_le_bytes()].concat();
        value.extend((if folder { 4u16 } else { 8 }).to_le_bytes());
        self.put(w, &key, &value)?;
        let d = Description::new(id, parent, name, folder, if self.vault.is_some() { PROTECTED } else { 0 }, now);
        self.save_description(w, &d)?;
        self.count(d.mode(), 1);
        Ok(id)
    }

    fn is_empty(&self, folder: u64) -> Result<bool> {
        let first = self.tree.from(|k| owner(k) < (folder, NAME))?.next()?;
        Ok(first.is_none_or(|r| owner(r.key()) != (folder, NAME)))
    }

    /// Fails if there is anything about an item that this program does not know. After it was deleted, that
    /// would belong to nobody. Only the contents can stay, if there are copies that share them. Those still
    /// find them under the number of the first file.
    pub(super) fn check_removal(&self, folder: u64, name: &str) -> Result<()> {
        let entry = self.entry(folder, name)?;
        let (id, mut links) = (entry.id(), usize::from(entry.link()?.is_some()));
        let d = self.describe(id)?;
        d.check()?;
        self.describe(folder)?.check()?;
        if d.is_folder() && !self.is_empty(id)? {
            return Err(Error::NotEmpty);
        }
        if !d.is_folder() && d.count() > 1 {
            // The others stay.
            return Ok(());
        }
        // There can be very many records about where the contents are.
        for first in [(id, 0), (id, EXTENT + 1)] {
            let mut all = self.tree.from(|k| owner(k) < first)?;
            while let Some(r) = all.next()?.filter(|r| owner(r.key()).0 == id && owner(r.key()).1 != EXTENT) {
                match owner(r.key()).1 {
                    INODE | ATTRIBUTE | STREAM => {}
                    LINK if links > 0 => links -= 1,
                    _ => return Err(Error::Denied("this program does not know everything that belongs to the file")),
                }
            }
        }
        Ok(())
    }

    /// Deletes an empty folder or one name of a file. The last name takes the file with it. Returns the
    /// number of what does not exist any more.
    pub(super) fn remove(&mut self, w: &mut Writer, folder: u64, name: &str) -> Result<Option<u64>> {
        self.check_removal(folder, name)?;
        let entry = self.entry(folder, name)?;
        let id = entry.id();
        let mut d = self.describe(id)?;
        let now = now();
        self.remove_record(w, &entry.key)?;
        self.touch_folder(w, folder, -1, now)?;
        if let Some(link) = entry.link()? {
            self.remove_record(w, &key_at(id, LINK, link))?;
            self.remove_record(w, &key(link, LINK_OWNER))?;
        }
        if !d.is_folder() && d.count() > 1 {
            let left = d.count() - 1;
            put_le32(&mut d.raw, 56, left);
            d.set_date(2, now);
            d.count_change();
            if d.is_name(folder, name) {
                // The link with the lowest number of those that are left decides about name and folder.
                let first = self.tree.from(|k| owner(k) < (id, LINK))?.next()?.filter(|r| owner(r.key()) == (id, LINK));
                let v = first.filter(|r| r.value().len() > 10).ok_or_else(|| damaged("a hard link is missing"))?;
                d.set_name(le64(v.value(), 0), &text(&v.value()[10..]));
            }
            self.save_description(w, &d)?;
            return Ok(None);
        }

        if d.sizes().is_some() || self.value(&key(d.stream(), STREAM))?.is_some() {
            self.drop_stream(w, d.stream())?;
        }
        self.remove_attributes(w, id, |_| true)?;
        self.remove_record(w, &key(id, INODE))?;
        self.count(d.mode(), -1);
        Ok(Some(id))
    }

    /// Moves and renames an item, and removes what was there before.
    pub(super) fn rename(&mut self, w: &mut Writer, from: (u64, &str), to: (u64, &str)) -> Result<()> {
        if to.1.len() > NAME_LIMIT {
            return Err(Error::NameTooLong);
        }
        let mut entry = self.entry(from.0, from.1)?;
        let id = entry.id();
        let mut d = self.describe(id)?;
        d.check()?;
        if d.is_folder() {
            let (mut up, mut levels) = (to.0, 0);
            while up > ROOT {
                if up == id {
                    return Err(Error::Denied("a folder cannot be moved into itself"));
                }
                if levels == MOST_LEVELS {
                    return Err(damaged("folders contain each other"));
                }
                (up, levels) = (self.describe(up)?.parent(), levels + 1);
            }
        }
        let now = now();
        self.remove_record(w, &entry.key)?;
        if from.0 == to.0 {
            self.touch_folder(w, to.0, 0, now)?;
        } else {
            self.touch_folder(w, from.0, -1, now)?;
            self.touch_folder(w, to.0, 1, now)?;
            put_le64(&mut entry.value, 8, now);
        }
        let new = self.name_key(to.0, to.1);
        if self.value(&new)?.is_some() {
            return Err(Error::Exists);
        }
        self.put(w, &new, &entry.value)?;
        if let Some(link) = entry.link()? {
            let name = zero_ended(to.1);
            let value = [&to.0.to_le_bytes()[..], &(name.len() as u16).to_le_bytes(), &name].concat();
            self.put(w, &key_at(id, LINK, link), &value)?;
        }
        if d.is_name(from.0, from.1) {
            d.set_name(to.0, to.1);
        }
        d.set_date(2, now);
        d.count_change();
        self.save_description(w, &d)
    }

    /// Renames the volume.
    pub(super) fn set_label(&mut self, name: &str) -> Result<()> {
        if name.len() >= LABEL.len() {
            return Err(Error::NameTooLong);
        }
        self.edit_head(|h| {
            h[LABEL].fill(0);
            h[LABEL][..name.len()].copy_from_slice(name.as_bytes());
        });
        Ok(())
    }

    // ---- who uses which blocks ----

    fn used_blocks(&mut self) -> Result<&mut Tree> {
        self.used.as_mut().ok_or(Error::ReadOnly)
    }

    fn set_owner(&mut self, w: &mut Writer, start: u64, count: u64, owner: u64, users: u32) -> Result<()> {
        const NEW: u64 = 1 << 60;
        let key = key(start, USED_BLOCKS);
        let value = [&(NEW | count).to_le_bytes()[..], &owner.to_le_bytes(), &users.to_le_bytes()].concat();
        self.used_blocks()?.put(w, &|k| le64(k, 0).cmp(&le64(&key, 0)), &key, &value)
    }

    /// The stretch of blocks that ends behind this one or later: start, number, owner and users.
    fn stretch(&self, block: u64) -> Result<(u64, u64, u64, u32)> {
        let wanted = le64(&key(block, USED_BLOCKS), 0);
        let tree = self.used.as_ref().ok_or(Error::ReadOnly)?;
        let found = tree.last(|k| le64(k, 0) <= wanted)?.filter(|r| r.value().len() >= 20);
        let missing = || damaged("nobody knows who uses a block");
        let r = found.ok_or_else(missing)?;
        let (start, count) = (owner(r.key()).0, le64(r.value(), 0) & 0x0FFF_FFFF_FFFF_FFFF);
        if le64(r.value(), 0) >> 60 != 1 {
            return Err(Error::Denied("the contents are stored in an unknown way"));
        }
        if block >= start + count { Err(missing()) } else { Ok((start, count, le64(r.value(), 8), le32(r.value(), 16))) }
    }

    /// Contents start to use blocks, or stop to do so. The last user frees them.
    fn change_users(&mut self, w: &mut Writer, start: u64, count: u64, by: i32) -> Result<()> {
        let (mut at, end) = (start, start + count);
        while at < end {
            let (first, n, owner, users) = self.stretch(at)?;
            let until = end.min(first + n);
            // Only a part of the stretch may be meant. The rest stays as it is.
            if first < at {
                self.set_owner(w, first, at - first, owner, users)?;
            }
            match users.saturating_add_signed(by) {
                0 => {
                    if first == at {
                        let key = key(first, USED_BLOCKS);
                        self.used_blocks()?.remove(w, &|k| le64(k, 0).cmp(&le64(&key, 0)))?;
                    }
                    w.free(at, until)?;
                    self.add_to_head(FREED, (until - at) as i64);
                }
                users => self.set_owner(w, at, until - at, owner, users)?,
            }
            if until < first + n {
                self.set_owner(w, until, first + n - until, owner, users)?;
            }
            at = until;
        }
        Ok(())
    }

    // ---- where contents are ----

    fn block_size(&self) -> u64 {
        self.blocks.size().into()
    }

    /// The last part that starts before a position.
    fn part_before(&self, stream: u64, end: u64) -> Result<Option<Part>> {
        let wanted = key_at(stream, EXTENT, end);
        let r = self.tree.last(|k| compare(k, &wanted).is_lt())?;
        let Some(r) = r.filter(|r| owner(r.key()) == (stream, EXTENT)) else { return Ok(None) };
        let (k, v) = (r.key(), r.value());
        if k.len() < 16 || v.len() < 24 {
            return Err(damaged("impossible place of contents"));
        }
        let p = self.part(le64(k, 8), v)?;
        let usual = if self.vault.is_some() { CLOSED } else { 0 };
        let is_known = match p.block {
            // Nothing is encrypted in a hole.
            0 => p.properties & !usual == 0 && p.encrypted_at == 0,
            _ => p.properties == usual && (usual != 0 || p.encrypted_at == 0),
        };
        if !is_known || p.len == 0 {
            return Err(Error::Denied("the contents are stored in an unknown way"));
        }
        Ok(Some(p))
    }

    fn put_part(&mut self, w: &mut Writer, stream: u64, p: Part) -> Result<()> {
        let value = [p.len | u64::from(p.properties) << 56, p.block, p.encrypted_at].map(u64::to_le_bytes).concat();
        self.put(w, &key_at(stream, EXTENT, p.at), &value)
    }

    /// Says in another way where contents are.
    #[cfg(test)]
    fn clear_part_for_test(&mut self, w: &mut Writer, stream: u64, parts: &[Part]) -> Result<()> {
        self.remove_record(w, &key_at(stream, EXTENT, 0))?;
        parts.iter().try_for_each(|&p| self.put_part(w, stream, p))
    }

    /// New contents. If they are encrypted, then always for the blocks they are in.
    fn new_part(&self, at: u64, len: u64, block: u64) -> Part {
        let (encrypted_at, properties) = if self.vault.is_some() { (block, CLOSED) } else { (0, 0) };
        Part { at, len, block, encrypted_at, properties }
    }

    /// Removes what is stored for a range of a file. Returns how many bytes of it were a hole.
    fn clear(&mut self, w: &mut Writer, stream: u64, from: u64, end: u64) -> Result<u64> {
        let (mut holes, mut before) = (0, u64::MAX);
        while let Some(p) = self.part_before(stream, end)?.filter(|p| p.at + p.len > from) {
            if p.at >= before {
                return Err(wrong_order());
            }
            before = p.at;
            let (first, last) = (p.at.max(from), (p.at + p.len).min(end));
            let (gone, behind) = (p.rest(first, self.block_size()), p.rest(last, self.block_size()));
            if p.at < first {
                self.put_part(w, stream, Part { len: first - p.at, ..p })?;
            } else {
                self.remove_record(w, &key_at(stream, EXTENT, p.at))?;
            }
            if behind.len > 0 {
                self.put_part(w, stream, behind)?;
            }
            if gone.block == 0 {
                holes += last - first;
            } else {
                self.change_users(w, gone.block, (last - first) / self.block_size(), -1)?;
            }
        }
        Ok(holes)
    }

    /// Enters blocks with new contents. Whatever was at this position before is not needed any more.
    fn put_piece(&mut self, w: &mut Writer, stream: u64, p: Piece) -> Result<u64> {
        let len = p.count * self.block_size();
        let holes = self.clear(w, stream, p.at, p.at + len)?;
        w.take(p.block, p.block + p.count)?;
        self.add_to_head(TAKEN, p.count as i64);
        // Together with the part in front of it, it can be a single one.
        let new = self.new_part(p.at, len, p.block);
        let before = self.part_before(stream, p.at)?.filter(|b| b.at + b.len == p.at && b.block != 0);
        if let Some(b) = before.filter(|b| Part { len, ..b.rest(p.at, self.block_size()) } == new) {
            let (first, n, owner, users) = self.stretch(p.block - 1)?;
            if first + n == p.block && owner == stream && users == 1 {
                self.set_owner(w, first, n + p.count, owner, 1)?;
                self.put_part(w, stream, Part { len: b.len + len, ..b })?;
                return Ok(holes);
            }
        }
        self.set_owner(w, p.block, p.count, stream, 1)?;
        self.put_part(w, stream, new)?;
        Ok(holes)
    }

    /// Enters new contents of a file, which now ends at `size` unless it already was longer. All blocks
    /// have to be reserved, and written. Between the pieces and what exists there must not be any gaps.
    pub(super) fn put_contents(&mut self, w: &mut Writer, id: u64, pieces: &[Piece], size: u64, written: u64) -> Result<Inode> {
        let mut d = self.describe(id)?;
        d.check()?;
        let inode = d.inode()?;
        if !inode.is_ordinary_file() {
            return Err(Error::Denied("this is not an ordinary file"));
        }
        if inode.is_unfinished {
            return Err(damaged("contents behind the end of a file are still there"));
        }
        let (old, mut allocated) = d.sizes().unwrap_or((0, 0));
        if self.value(&key(d.stream(), STREAM))?.is_none() {
            self.put(w, &key(d.stream(), STREAM), &1u32.to_le_bytes())?;
        }
        if self.vault.is_some() {
            d.set_volume_key()?;
        }
        let mut holes = 0;
        for &p in pieces {
            if p.at > allocated {
                return Err(damaged("a file would get a gap"));
            }
            holes += self.put_piece(w, d.stream(), p)?;
            allocated = allocated.max(p.at + p.count * self.block_size());
        }
        d.fill_holes(holes);
        if size > allocated {
            return Err(damaged("a file would be longer than its contents"));
        }
        d.set_sizes(size.max(old), allocated, written);
        d.count_change();
        self.save_description(w, &d)?;
        d.inode()
    }

    /// Makes a file shorter. If it is in many parts, only the last ones of them are removed, and the
    /// file ends where they began. Also finishes what a Mac could not, with the size the file has.
    pub(super) fn shorten(&mut self, w: &mut Writer, id: u64, size: u64, most: usize) -> Result<Inode> {
        let mut d = self.describe(id)?;
        d.check()?;
        let (old, allocated) = d.sizes().unwrap_or((0, 0));
        let wanted = size.next_multiple_of(self.block_size()).min(allocated);
        let stream = d.stream();
        let end = self.shorten_stream(w, stream, wanted, most, &mut |holes| d.fill_holes(holes))?;
        let is_done = end == wanted;
        // Until then, an interrupted Mac has already noted where the file has to end.
        if d.sizes().is_some() {
            d.set_sizes(if is_done || d.flags() & BEING_SHORTENED != 0 { size.min(old) } else { end }, end.min(allocated), 0);
        }
        if is_done {
            d.finish();
        }
        d.count_change();
        self.save_description(w, &d)?;
        d.inode()
    }

    /// Removes at most a certain number of parts from the end. Returns where the contents end now.
    fn shorten_stream(&mut self, w: &mut Writer, stream: u64, size: u64, most: usize, holes: &mut dyn FnMut(u64)) -> Result<u64> {
        let mut last = self.part_before(stream, u64::MAX)?;
        for _ in 0..most {
            let Some(p) = last.filter(|p| p.at + p.len > size) else { return Ok(size) };
            holes(self.clear(w, stream, p.at.max(size), p.at + p.len)?);
            last = self.part_before(stream, u64::MAX)?;
            if last.is_some_and(|l| l.at + l.len >= p.at + p.len) {
                return Err(wrong_order());
            }
        }
        Ok(last.map_or(size, |p| (p.at + p.len).max(size)))
    }

    /// How many parts the contents of a file have, up to a certain number.
    pub(super) fn parts(&self, inode: &Inode, most: usize) -> Result<usize> {
        let (mut n, mut end) = (0, u64::MAX);
        while n < most && let Some(p) = self.part_before(inode.stream, end)? {
            (n, end) = (n + 1, p.at);
        }
        Ok(n)
    }

    /// The parts that touch a range.
    pub(super) fn parts_at(&self, inode: &Inode, from: u64, end: u64) -> Result<Vec<Part>> {
        let mut out = Vec::new();
        let mut before = end.saturating_add(1);
        while let Some(p) = self.part_before(inode.stream, before)?.filter(|p| p.at + p.len >= from) {
            out.push(p);
            before = p.at;
        }
        out.reverse();
        Ok(out)
    }

    /// One user less for a stream. The last one takes everything with it.
    fn drop_stream(&mut self, w: &mut Writer, stream: u64) -> Result<()> {
        let key = key(stream, STREAM);
        let users = self.value(&key)?.filter(|v| v.len() >= 4).map_or(1, |v| le32(&v, 0));
        if users > 1 {
            return self.put(w, &key, &(users - 1).to_le_bytes());
        }
        self.clear(w, stream, 0, u64::MAX)?;
        if self.value(&key)?.is_some() { self.remove_record(w, &key) } else { Ok(()) }
    }

    /// Before a copy that shares its contents with another file can change, it needs its own list of
    /// where they are. The blocks themselves stay shared.
    pub(super) fn unshare(&mut self, w: &mut Writer, id: u64) -> Result<()> {
        let mut d = self.describe(id)?;
        d.check()?;
        let old = d.stream();
        let users = self.value(&key(old, STREAM))?.filter(|v| v.len() >= 4).map_or(1, |v| le32(&v, 0));
        if users <= 1 {
            return Ok(());
        }
        let new = self.new_id();
        let mut end = u64::MAX;
        while let Some(p) = self.part_before(old, end)? {
            self.put_part(w, new, p)?;
            if p.block != 0 {
                self.change_users(w, p.block, p.len / self.block_size(), 1)?;
            }
            end = p.at;
        }
        self.put(w, &key(old, STREAM), &(users - 1).to_le_bytes())?;
        self.put(w, &key(new, STREAM), &1u32.to_le_bytes())?;
        put_le64(&mut d.raw, 8, new);
        d.set_flags(WAS_CLONED, 0);
        if self.vault.is_some() {
            d.set_volume_key()?;
        }
        self.save_description(w, &d)
    }

    /// Whether other files share the contents.
    pub(super) fn is_shared(&self, inode: &Inode) -> Result<bool> {
        Ok(self.value(&key(inode.stream, STREAM))?.is_some_and(|v| v.len() >= 4 && le32(&v, 0) > 1))
    }

    // ---- attributes ----

    fn remove_attributes(&mut self, w: &mut Writer, id: u64, matches: impl Fn(&str) -> bool) -> Result<()> {
        const IN_STREAM: u16 = 1;
        let mut found = Vec::new();
        self.each(id, ATTRIBUTE, |k, v| {
            if k.len() < 10 || v.len() < 4 {
                return Err(damaged("impossible attribute"));
            }
            if matches(&text(&k[10..])) {
                found.push((k.to_vec(), (le16(v, 0) & IN_STREAM != 0 && v.len() >= 12).then(|| le64(v, 4))));
            }
            Ok(())
        })?;
        for (key, stream) in found {
            if let Some(s) = stream {
                self.drop_stream(w, s)?;
            }
            self.remove_record(w, &key)?;
        }
        Ok(())
    }

    /// Turns a file compressed by macOS into an ordinary empty one.
    pub(super) fn drop_compression(&mut self, w: &mut Writer, id: u64) -> Result<Inode> {
        self.remove_attributes(w, id, |name| name == decmpfs::ATTRIBUTE || name == RESOURCE_FORK)?;
        let mut d = self.describe(id)?;
        d.check()?;
        d.mark(COMPRESSED, false);
        d.set_flags(UNCOMPRESSED_SIZE_KNOWN | HAS_RESOURCE_FORK, NO_RESOURCE_FORK);
        d.fields.forget_contents();
        d.finish();
        put_le64(&mut d.raw, 84, 0);
        d.count_change();
        self.save_description(w, &d)?;
        d.inode()
    }
}

impl Description {
    /// Parts that were never written got real blocks.
    fn fill_holes(&mut self, bytes: u64) {
        let Some(before) = self.fields.get(SPARSE_BYTES).filter(|f| f.len() == 8).map(|f| le64(f, 0)) else { return };
        match before.saturating_sub(bytes) {
            0 => {
                self.fields.remove(SPARSE_BYTES);
                self.set_flags(SPARSE, 0);
            }
            left => self.fields.set(SPARSE_BYTES, BY_SYSTEM | TO_CHILDREN, left.to_le_bytes().to_vec()),
        }
    }
}

