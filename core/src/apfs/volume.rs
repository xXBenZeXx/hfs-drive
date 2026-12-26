//! One volume of a container: folders, files and where their contents are.

use super::blocks::{Blocks, Vault, kind};
use super::container::{Container, Header, date};
use super::tree::{ObjectMap, Tree};
use crate::bytes::*;
use crate::crypt::{Key, UNIT};
use crate::decmpfs::{self, Compressed, Fork};
use crate::error::{Error, Result};
use std::sync::Arc;

/// Number of the top folder.
pub(super) const ROOT: u64 = 2;
/// Added to all numbers on a system volume that belongs together with a data volume.
const SYSTEM_NUMBERS: u64 = 0x0800_0000_0000_0000;

// Properties of a volume that change how it has to be read.
pub(super) const CASE_INSENSITIVE: u64 = 0x1;
/// It was encrypted or decrypted at some time. Newer Macs also do that with an encrypted volume that was just
/// created.
pub(super) const ENCRYPTION_HAS_CHANGED: u64 = 0x4;
pub(super) const NORMALIZATION_INSENSITIVE: u64 = 0x8;
const SEALED: u64 = 0x20;
const KNOWN: u64 = 0x7F;

/// The tree is found by position, not by a number.
pub(super) const PHYSICAL: u32 = 0x4000_0000;

// Kinds of records.
const SNAPSHOT: u8 = 1;
pub(super) const INODE: u8 = 3;
pub(super) const ATTRIBUTE: u8 = 4;
pub(super) const EXTENT: u8 = 8;
pub(super) const NAME: u8 = 9;

// Kinds of additional fields of an inode.
pub(super) const FINDER_INFO: u8 = 7;
pub(super) const CONTENTS: u8 = 8;
/// The size a file had before it became longer. A Mac removes this when the new contents are safely on
/// the disk. If it is still there, somebody has pulled out the drive before.
pub(super) const PREVIOUS_SIZE: u8 = 5;
/// The same for a file that became shorter: some of what is behind its end may still be there.
pub(super) const BEING_SHORTENED: u64 = 0x80;

pub(super) const UNCOMPRESSED_SIZE_KNOWN: u64 = 0x40000;

// Marks from the Mac, as in its <sys/stat.h>.
pub(super) const USER_IMMUTABLE: u32 = 0x2;
pub(super) const COMPRESSED: u32 = 0x20;
pub(super) const HIDDEN: u32 = 0x8000;
const SYSTEM_IMMUTABLE: u32 = 0x2_0000;
const DATALESS: u32 = 0x4000_0000;
/// The same as [`HIDDEN`], for the Finder.
pub(super) const INVISIBLE: u16 = 0x4000;

const LINK_TARGET: &str = "com.apple.fs.symlink";
pub(super) const RESOURCE_FORK: &str = "com.apple.ResourceFork";
/// Snapshots without contents, and those that are just being deleted.
const SNAPSHOT_UNUSABLE: u32 = 0x1 | 0x2;
/// Time Machine deletes old ones long before there are so many.
const MOST_SNAPSHOTS: usize = 10_000;
/// Larger attributes would not fit into the tree.
const SMALL: u64 = 0x1_0000;

fn damaged(what: &str) -> Error {
    Error::Corrupt(what.into())
}

/// Number and kind of the record a key belongs to.
pub(super) fn owner(key: &[u8]) -> (u64, u8) {
    let v = le64(key, 0);
    (v & 0x0FFF_FFFF_FFFF_FFFF, (v >> 60) as u8)
}

/// Text on disk may end with a zero.
pub(super) fn text(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// An entry in a folder.
#[derive(Clone, Debug)]
pub struct Child {
    pub name: String,
    pub id: u64,
    pub folder: bool,
}

/// Everything about a file or folder except its name and contents.
#[derive(Clone, Debug)]
pub struct Inode {
    pub id: u64,
    pub parent: u64,
    /// Number under which the contents are found. Copies can share them.
    pub(super) stream: u64,
    pub created: u64,
    pub modified: u64,
    pub changed: u64,
    pub accessed: u64,
    mode: u16,
    marks: u32,
    finder: u16,
    /// Size of the contents, and of the space they take up.
    pub size: u64,
    pub allocated: u64,
    /// A Mac was interrupted while the size changed. Contents behind the end have to go first.
    pub(super) is_unfinished: bool,
    unpacked: Option<u64>,
    /// How many names a file has.
    names: u32,
}

impl Inode {
    pub fn is_folder(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
    /// Neither a folder nor a link, and not one of the special files of Unix: a pipe, a socket or a
    /// device. Those have no contents.
    pub fn is_ordinary_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
    pub fn is_link(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }
    pub fn is_hidden(&self) -> bool {
        self.marks & HIDDEN != 0 || self.finder & INVISIBLE != 0
    }
    /// Must not be changed.
    pub fn is_locked(&self) -> bool {
        self.marks & (USER_IMMUTABLE | SYSTEM_IMMUTABLE) != 0
    }
    /// Only a placeholder, the contents are in iCloud.
    pub fn is_dataless(&self) -> bool {
        self.marks & DATALESS != 0
    }
    pub fn is_compressed(&self) -> bool {
        self.marks & COMPRESSED != 0 && !self.is_folder() && !self.is_dataless()
    }
    pub fn has_several_names(&self) -> bool {
        !self.is_folder() && self.names > 1
    }

    pub(super) fn parse(id: u64, v: &[u8]) -> Result<Inode> {
        if v.len() < 92 {
            return Err(damaged("impossible description of a file"));
        }
        let mut inode = Inode {
            id,
            parent: le64(v, 0),
            stream: le64(v, 8),
            created: date(le64(v, 16)),
            modified: date(le64(v, 24)),
            changed: date(le64(v, 32)),
            accessed: date(le64(v, 40)),
            mode: le16(v, 80),
            marks: le32(v, 68),
            finder: 0,
            size: 0,
            allocated: 0,
            is_unfinished: le64(v, 48) & BEING_SHORTENED != 0,
            unpacked: (le64(v, 48) & UNCOMPRESSED_SIZE_KNOWN != 0).then(|| le64(v, 84)),
            names: le32(v, 56),
        };
        if v.len() < 96 {
            return Ok(inode);
        }
        // A list with kind and size of each field comes first, then the fields.
        let count = usize::from(le16(v, 92));
        let mut at = 96 + count * 4;
        let mut previous = None;
        for i in 0..count {
            let Some(e) = v.get(96 + i * 4..100 + i * 4) else { return Err(damaged("impossible list of fields")) };
            let len = usize::from(le16(e, 2));
            let Some(field) = v.get(at..at + len) else { return Err(damaged("impossible field")) };
            match e[0] {
                CONTENTS if len >= 16 => (inode.size, inode.allocated) = (le64(field, 0), le64(field, 8)),
                FINDER_INFO if len >= 10 => inode.finder = be16(field, 8),
                PREVIOUS_SIZE if len >= 8 => previous = Some(le64(field, 0)),
                _ => {}
            }
            at += len.next_multiple_of(8);
        }
        // A Mac does the same: what came after this size may never have been written.
        if let Some(size) = previous {
            (inode.size, inode.is_unfinished) = (inode.size.min(size), true);
        }
        Ok(inode)
    }
}

/// Property of a part: it is encrypted, and says for which block.
pub(super) const CLOSED: u8 = 1;

/// A part of some contents, as it is in the tree.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Part {
    /// Position in the file.
    pub at: u64,
    pub len: u64,
    /// First block on the disk, 0 for a part that was never written.
    pub block: u64,
    /// The block it was encrypted for. It can have been moved since.
    pub encrypted_at: u64,
    pub properties: u8,
}

impl Part {
    /// What is left of it behind a position.
    pub fn rest(&self, at: u64, block_size: u64) -> Part {
        let skipped = (at - self.at) / block_size;
        let mut p = Part { at, len: self.len - (at - self.at), ..*self };
        if self.block != 0 {
            p.block += skipped;
            p.encrypted_at = self.encrypted_at.wrapping_add(if self.properties & CLOSED != 0 { skipped } else { 0 });
        }
        p
    }
}

/// Where the contents of a file or a large attribute are.
pub struct Stream {
    blocks: Arc<Blocks>,
    pub size: u64,
    parts: Vec<Part>,
    vault: Option<Arc<Vault>>,
}

impl Stream {
    /// Takes over how the parts around a range look now.
    pub(super) fn replace(&mut self, parts: &[Part], size: u64) {
        let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
            (self.parts, self.size) = (Vec::new(), size);
            return;
        };
        let from = self.parts.partition_point(|p| p.at + p.len <= first.at);
        let to = self.parts.partition_point(|p| p.at < last.at + last.len);
        self.parts.splice(from..to, parts.iter().copied());
        self.size = size;
    }

    /// Forgets everything behind a position between two parts.
    pub(super) fn cut(&mut self, end: u64) {
        self.parts.truncate(self.parts.partition_point(|p| p.at < end));
    }

    /// Where the contents end, including the unused rest of the last block.
    pub(super) fn end(&self) -> u64 {
        self.parts.last().map_or(0, |p| p.at + p.len)
    }

    /// The part at a position, from there on.
    pub(super) fn part_at(&self, at: u64) -> Option<Part> {
        let p = self.parts.get(self.parts.partition_point(|p| p.at + p.len <= at)).filter(|p| p.at <= at)?;
        Some(p.rest(at, self.blocks.size().into()))
    }

    pub(super) fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Reads a range that lies inside the stream.
    pub fn read(&self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let i = self.parts.partition_point(|p| p.at + p.len <= off);
            let p = self.parts.get(i).filter(|p| p.at <= off).ok_or_else(|| damaged("parts of a file are missing"))?;
            let n = (p.at + p.len - off).min(buf.len() as u64) as usize;
            let (piece, rest) = std::mem::take(&mut buf).split_at_mut(n);
            if p.block == 0 {
                piece.fill(0);
            } else {
                self.read_part(p, off - p.at, piece)?;
            }
            off += n as u64;
            buf = rest;
        }
        Ok(())
    }

    fn read_part(&self, p: &Part, at: u64, buf: &mut [u8]) -> Result<()> {
        let (place, unit) = (p.block * u64::from(self.blocks.size()), UNIT as u64);
        let Some(vault) = &self.vault else { return Ok(self.blocks.device().read_at(place + at, buf)?) };
        // Only whole units can be decrypted.
        let (from, to) = (at / unit * unit, (at + buf.len() as u64).next_multiple_of(unit));
        if to - from == buf.len() as u64 {
            self.blocks.device().read_at(place + at, buf)?;
            vault.decrypt(p.encrypted_at, from, buf);
        } else {
            let mut whole = vec![0; (to - from) as usize];
            self.blocks.device().read_at(place + from, &mut whole)?;
            vault.decrypt(p.encrypted_at, from, &mut whole);
            buf.copy_from_slice(&whole[(at - from) as usize..][..buf.len()]);
        }
        Ok(())
    }
}

impl Fork for Stream {
    fn size(&self) -> u64 {
        self.size
    }
    fn read(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        Stream::read(self, at, buf)
    }
}

/// Additional data of a file, kept under a name.
pub enum Attribute {
    Small(Vec<u8>),
    Large(Stream),
}

impl Attribute {
    fn bytes(self) -> Result<Vec<u8>> {
        match self {
            Attribute::Small(b) => Ok(b),
            Attribute::Large(s) if s.size <= SMALL => {
                let mut b = vec![0; s.size as usize];
                s.read(0, &mut b)?;
                Ok(b)
            }
            Attribute::Large(_) => Err(damaged("an attribute is too large")),
        }
    }
}

/// The state of a volume at some time. A Mac makes one for every backup of Time Machine.
pub struct Snapshot {
    pub name: String,
    pub created: u64,
    /// The last change that belongs to it.
    xid: u64,
    /// Block with a copy of the superblock.
    superblock: u64,
}

#[derive(Clone)]
pub struct Volume {
    pub(super) blocks: Arc<Blocks>,
    pub(super) head: Header,
    pub(super) map: Arc<ObjectMap>,
    pub(super) tree: Tree,
    /// Which blocks are in use, and by whom. Only needed for changes.
    pub(super) used: Option<Tree>,
    pub(super) changed: bool,
    /// Sealed volumes keep the places of all contents in a separate tree.
    extents: Option<Tree>,
    /// Only if the volume is encrypted.
    pub(super) vault: Option<Arc<Vault>>,
    pub root: u64,
}

impl Volume {
    /// The key is only needed for encrypted volumes, see [`Container::unlock`].
    pub fn open(container: &Container, index: usize, key: Option<&Key>) -> Result<Volume> {
        Volume::new(&container.blocks, container.xid(), container.volume(index)?, key)
    }

    /// `xid` is the number of the last change of the container.
    pub(super) fn new(blocks: &Arc<Blocks>, xid: u64, head: Header, key: Option<&Key>) -> Result<Volume> {
        Volume::check(&head)?;
        let key = key.filter(|k| head.is_encrypted() && k.is_for(&head.uuid()));
        let vault = key.map(|k| Arc::new(Vault::new(k, blocks.size())));
        let map = ObjectMap::open(blocks, le64(&head.0, 128), xid, vault.clone())?;
        if head.is_encrypted() && vault.is_none() {
            // Up to here, everything can be checked without a key.
            return Err(Error::Encrypted);
        }
        Volume::with(blocks, head, map, vault)
    }

    /// Whether somebody with this key may see what is in the volume.
    pub(super) fn is_open_for(&self, key: Option<&Key>) -> bool {
        self.vault.is_none() || key.is_some_and(|k| k.is_for(&self.head.uuid()))
    }

    /// Fails if nobody here could read the volume, not even with a key.
    pub(super) fn check(head: &Header) -> Result<()> {
        let features = le64(&head.0, 56);
        if features & !KNOWN != 0 {
            return Err(Error::Unsupported(format!("volume with unknown features ({features:#x})")));
        }
        if head.is_half_encrypted() {
            return Err(Error::HalfEncrypted);
        }
        if head.is_encrypted() && (!head.has_one_key() || features & SEALED != 0) {
            return Err(Error::Unsupported("unknown kind of encryption".into()));
        }
        Ok(())
    }

    /// `map` has the objects in the versions that belong to the superblock.
    fn with(blocks: &Arc<Blocks>, head: Header, map: ObjectMap, vault: Option<Arc<Vault>>) -> Result<Volume> {
        let map = Arc::new(map);
        let extents = match le64(&head.0, 56) & SEALED {
            0 => None,
            _ => Some(Volume::tree(blocks, &map, le64(&head.0, 1032), le32(&head.0, 1040))?),
        };
        let tree = Volume::tree(blocks, &map, le64(&head.0, 136), le32(&head.0, 116))?;
        let mut v = Volume { blocks: blocks.clone(), head, map, tree, used: None, changed: false, extents, vault, root: ROOT };
        if let Err(Error::NotFound) = v.inode(ROOT) {
            v.root |= SYSTEM_NUMBERS;
            v.inode(v.root).map_err(|_| damaged("the volume has no top folder"))?;
        }
        Ok(v)
    }

    fn tree(blocks: &Arc<Blocks>, map: &Arc<ObjectMap>, oid: u64, kind: u32) -> Result<Tree> {
        if kind & PHYSICAL != 0 { Tree::at(blocks, oid) } else { Tree::open(blocks, map.load(oid)?, Some((map, oid))) }
    }

    /// Whether the list of snapshots is there, even if it is empty.
    pub(super) fn has_list_of_snapshots(blocks: &Arc<Blocks>, head: &Header) -> bool {
        let (oid, kind) = (le64(&head.0, 152), le32(&head.0, 124));
        oid == 0 || kind & PHYSICAL == 0 || Tree::at(blocks, oid).is_ok()
    }

    /// All snapshots, starting with the oldest one.
    pub fn snapshots(&self) -> Result<Vec<Snapshot>> {
        let mut out = Vec::new();
        let oid = le64(&self.head.0, 152);
        if oid == 0 {
            return Ok(out);
        }
        let tree = Volume::tree(&self.blocks, &self.map, oid, le32(&self.head.0, 124))?;
        let mut records = tree.from(|_| false)?;
        while let Some(r) = records.next()? {
            // Behind them, there is a list that is sorted by name.
            let (xid, SNAPSHOT) = owner(r.key()) else { break };
            let v = r.value();
            if v.len() < 50 || out.len() == MOST_SNAPSHOTS {
                return Err(damaged("impossible snapshot"));
            }
            if le32(v, 44) & SNAPSHOT_UNUSABLE == 0 {
                out.push(Snapshot { name: text(&v[50..]), created: date(le64(v, 16)), xid, superblock: le64(v, 8) });
            }
        }
        Ok(out)
    }

    /// The volume as it was at the time of a snapshot.
    pub fn at(&self, snapshot: &Snapshot) -> Result<Volume> {
        let head = Header::new(self.blocks.at(snapshot.superblock, kind::VOLUME)?)?;
        Volume::check(&head)?;
        Volume::with(&self.blocks, head, self.map.as_of(snapshot.xid), self.vault.clone())
    }

    pub fn header(&self) -> &Header {
        &self.head
    }

    fn features(&self) -> u64 {
        le64(&self.head.0, 56)
    }

    pub fn is_case_sensitive(&self) -> bool {
        self.features() & CASE_INSENSITIVE == 0
    }

    /// Goes through all records of one kind that belong to an object.
    pub(super) fn each(&self, id: u64, kind: u8, mut f: impl FnMut(&[u8], &[u8]) -> Result<()>) -> Result<()> {
        let mut records = self.tree.from(|k| owner(k) < (id, kind))?;
        while let Some(r) = records.next()? {
            if owner(r.key()) != (id, kind) {
                break;
            }
            f(r.key(), r.value())?;
        }
        Ok(())
    }

    pub fn inode(&self, id: u64) -> Result<Inode> {
        match self.tree.last(|k| owner(k) <= (id, INODE))? {
            Some(r) if owner(r.key()) == (id, INODE) => Inode::parse(id, r.value()),
            _ => Err(Error::NotFound),
        }
    }

    /// Everything in a folder, in no particular order.
    pub fn children(&self, folder: u64) -> Result<Vec<Child>> {
        const FOLDER: u16 = 4;
        // Volumes that treat some names as equal keep a hash in front of every name.
        let start = if self.features() & (CASE_INSENSITIVE | NORMALIZATION_INSENSITIVE) != 0 { 12 } else { 10 };
        let mut out = Vec::new();
        self.each(folder, NAME, |k, v| {
            if k.len() < start || v.len() < 18 {
                return Err(damaged("impossible entry in a folder"));
            }
            let folder = le16(v, 16) & 0xF == FOLDER;
            out.push(Child { name: text(&k[start..]), id: le64(v, 0), folder });
            Ok(())
        })?;
        Ok(out)
    }

    pub fn attribute(&self, id: u64, name: &str) -> Result<Option<Attribute>> {
        const LARGE: u16 = 1;
        let mut found = None;
        self.each(id, ATTRIBUTE, |k, v| {
            if k.len() < 10 || v.len() < 4 {
                return Err(damaged("impossible attribute"));
            }
            if found.is_none() && text(&k[10..]) == name {
                found = Some((le16(v, 0) & LARGE != 0, v[4..].to_vec()));
            }
            Ok(())
        })?;
        Ok(match found {
            None => None,
            Some((false, data)) => Some(Attribute::Small(data)),
            Some((true, data)) if data.len() >= 16 => {
                Some(Attribute::Large(self.stream(le64(&data, 0), le64(&data, 8))?))
            }
            Some(_) => return Err(damaged("impossible attribute")),
        })
    }

    /// Reads where a part of some contents is.
    pub(super) fn part(&self, at: u64, v: &[u8]) -> Result<Part> {
        if v.len() < 16 {
            return Err(damaged("impossible place of contents"));
        }
        let bytes = u64::from(self.blocks.size());
        let (len, block) = (le64(v, 0) & 0x00FF_FFFF_FFFF_FFFF, le64(v, 8));
        let exists = block == 0 || block.checked_add(len / bytes).is_some_and(|end| end <= self.blocks.count());
        if at.checked_add(len).is_none() || at % bytes != 0 || len % bytes != 0 || !exists {
            return Err(damaged("impossible place of contents"));
        }
        // Without encryption, this does not matter.
        let encrypted_at = if v.len() < 24 { block } else { le64(v, 16) };
        Ok(Part { at, len, block, encrypted_at, properties: v[7] })
    }

    /// Looks up where contents are.
    fn stream(&self, id: u64, size: u64) -> Result<Stream> {
        let mut parts: Vec<Part> = Vec::new();
        let mut add = |at: u64, v: &[u8]| {
            let p = self.part(at, v)?;
            if at < parts.last().map_or(0, |p| p.at + p.len) {
                return Err(damaged("impossible place of contents"));
            }
            parts.push(p);
            Ok(())
        };
        if size == 0 {
            // Nothing to look for.
        } else if let Some(tree) = &self.extents {
            let mut records = tree.from(|k| le64(k, 0) < id)?;
            while let Some(r) = records.next()?.filter(|r| le64(r.key(), 0) == id && r.key().len() >= 16) {
                add(le64(r.key(), 8), r.value())?;
            }
        } else {
            self.each(id, EXTENT, |k, v| {
                if k.len() < 16 { Err(damaged("impossible place of contents")) } else { add(le64(k, 8), v) }
            })?;
        }
        Ok(Stream { blocks: self.blocks.clone(), size, parts, vault: self.vault.clone() })
    }

    pub fn contents(&self, inode: &Inode) -> Result<Stream> {
        self.stream(inode.stream, inode.size)
    }

    /// Where a symbolic link points to.
    pub fn link_target(&self, id: u64) -> Result<String> {
        let target = self.attribute(id, LINK_TARGET)?.ok_or_else(|| damaged("a link has no target"))?;
        Ok(text(&target.bytes()?))
    }

    fn compression(&self, id: u64) -> Result<Vec<u8>> {
        self.attribute(id, decmpfs::ATTRIBUTE)?.ok_or_else(|| damaged("compressed file without a description"))?.bytes()
    }

    pub fn unpacked_size(&self, inode: &Inode) -> Result<u64> {
        match inode.unpacked {
            Some(n) => Ok(n),
            None => decmpfs::unpacked_size(&self.compression(inode.id)?),
        }
    }

    pub fn unpacked(&self, inode: &Inode) -> Result<Compressed> {
        Compressed::new(&self.compression(inode.id)?, || match self.attribute(inode.id, RESOURCE_FORK)? {
            Some(Attribute::Large(s)) => Ok(Box::new(s)),
            Some(Attribute::Small(b)) => Ok(Box::new(b)),
            None => Err(damaged("the contents of a compressed file are missing")),
        })
    }
}
