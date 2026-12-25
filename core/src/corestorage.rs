//! CoreStorage, the layer below HFS+ with which Macs encrypted drives before there was APFS.
//!
//! A partition starts with a header. It leads to a label, and the label to a log. Everything else
//! is in the log: the volumes, their keys, and where their contents are. Every change is added to
//! it with a number that counts up. From time to time, a map of all objects follows, and then a
//! new label is written.
//!
//! The log is encrypted with a key from the header. That keeps nothing secret, but as soon as
//! the header is erased, everything is worthless.
//!
//! Apple has never described this. What is known comes from the projects libfvde and cryptsetup,
//! and from drives that were made by Macs. This program never changes the log.

use crate::bytes::*;
use crate::crypt::{Cipher, Id, Key, from_password, spellings, unwrap};
use crate::describe::{self, Known, outcome};
use crate::device::{BlockDevice, check_range};
use crate::error::{Error, Result};
use crate::format::{SIG_HFS_PLUS, SIG_HFSX, VOLUME_HEADER_OFFSET};
use crate::fs::FileSystem;
use crate::plist::{Item, Plist};
use crate::volume::{ReadOnly, Volume};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use zeroize::Zeroizing;

/// Size of the blocks in the log. The label has it as well.
const BLOCK: usize = 8192;
/// At the start of every block, there is something about the block itself.
const HEAD: usize = 64;
/// A Mac fills the log in parts of so many blocks.
const PART: u64 = 64;
/// Size of the header of a partition.
const HEADER: usize = 512;
/// The upper bits of a block number tell on which of several disks the block is.
const DISK: u32 = 48;

/// Much more than a Mac uses for the largest disks.
const LARGEST_LOG: u64 = 4 << 30;
const LONGEST_PLIST: usize = 16 << 20;
const MOST_USERS: usize = 64;

/// What a block is.
mod kind {
    /// The header of a partition.
    pub const HEADER: u16 = 0x10;
    pub const LABEL: u16 = 0x11;
    /// Start of a change, with the numbers of the objects in it.
    pub const CHANGE: u16 = 0x13;
    /// The same for what comes in another part of the log.
    pub const CHANGE_MORE: u16 = 0x14;
    /// Where the objects are in the log.
    pub const MAP: u16 = 0x16;
    /// Holds the keys. Every volume belongs to a family.
    pub const FAMILY: u16 = 0x19;
    pub const VOLUME: u16 = 0x1A;
    /// The next part of a list that is too long for one block.
    pub const MORE: u16 = 0x24;
    /// Where the contents of a volume are.
    pub const PIECES: u16 = 0x305;
    /// To what the blocks of the partition belong.
    pub const OWNERS: u16 = 0x405;
    /// From where the pieces are counted, if that is not the start of the partition.
    pub const BASE: u16 = 0x505;
}

/// The checksum CRC-32C, but without turning around the bits at the end.
fn checksum(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let (mut c, mut bit) = (i as u32, 0);
            while bit < 8 {
                c = if c & 1 != 0 { c >> 1 ^ 0x82F6_3B78 } else { c >> 1 };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    data.iter().fold(u32::MAX, |c, &b| TABLE[(c as u8 ^ b) as usize] ^ c >> 8)
}

fn is_intact(data: &[u8]) -> bool {
    le32(data, 4) == u32::MAX && checksum(&data[8..]) == le32(data, 0)
}

/// Whether a partition with these first bytes uses CoreStorage.
pub(crate) fn is_header(b: &[u8; HEADER]) -> bool {
    &b[88..90] == b"CS" && le16(b, 8) == 1 && le16(b, 10) == kind::HEADER && is_intact(b)
}

fn damaged(what: &str) -> Error {
    Error::Corrupt(format!("CoreStorage: {what}"))
}

fn unsupported(what: &str) -> Error {
    Error::Unsupported(format!("CoreStorage: {what}"))
}

/// A block of the log whose checksum is right.
struct Block(Vec<u8>);

impl Block {
    fn new(data: Vec<u8>) -> Option<Block> {
        is_intact(&data).then_some(Block(data))
    }
    fn kind(&self) -> u16 {
        le16(&self.0, 10)
    }
    /// Number of the change it was written with.
    fn change(&self) -> u64 {
        le64(&self.0, 16)
    }
    fn object(&self) -> u64 {
        le64(&self.0, 24)
    }
    fn u32(&self, at: usize) -> u32 {
        le32(&self.0, HEAD + at)
    }
    fn u64(&self, at: usize) -> u64 {
        le64(&self.0, HEAD + at)
    }
    /// The entries of a list. Their number is at `count`, and the first one at `first`.
    fn list(&self, count: usize, first: usize, size: usize) -> Result<impl Iterator<Item = &[u8]>> {
        let count = self.u32(count) as usize;
        let all = self.0[HEAD + first..].chunks_exact(size);
        if count > all.len() {
            return Err(damaged("a list does not fit into its block"));
        }
        Ok(all.take(count))
    }
}

/// A block in the log, without its contents.
struct Place {
    no: u64,
    kind: u16,
    change: u64,
    object: u64,
}

struct Log<'a> {
    dev: &'a dyn BlockDevice,
    cipher: Cipher,
    /// Everything is there twice. Here the copies start.
    copies: Vec<u64>,
    /// Number of blocks in each copy.
    len: u64,
}

impl<'a> Log<'a> {
    /// Finds the log with a label and what is written behind it.
    fn open(dev: &'a dyn BlockDevice, header: &[u8; HEADER], at: u64, label: &Block) -> Result<Log<'a>> {
        let block = u64::from(le32(header, 96));
        let mut group = [0u8; 48];
        dev.read_at(at.saturating_add(u64::from(label.u32(156))), &mut group)?;
        let own_disk = u64::from(le16(&label.0, HEAD + 174));
        let copies = [32, 40].map(|o| le64(&group, o)).into_iter().filter(|&no| no != 0 && no >> DISK == own_disk);
        let copies: Vec<u64> = copies.map(|no| (no & ((1 << DISK) - 1)).saturating_mul(block)).collect();
        if copies.is_empty() {
            return Err(several_disks());
        }
        let len = le64(&group, 8).saturating_mul(block).min(dev.size()).min(LARGEST_LOG) / BLOCK as u64;
        let half = |at| <&[u8; 16]>::try_from(&header[at..at + 16]).unwrap();
        Ok(Log { dev, cipher: Cipher::with(half(176), half(304), BLOCK), copies, len })
    }

    fn block(&self, no: u64) -> Option<Block> {
        self.copies.iter().find_map(|start| {
            let mut data = vec![0u8; BLOCK];
            self.dev.read_at(start.checked_add(no * BLOCK as u64)?, &mut data).ok()?;
            self.cipher.decrypt(no, &mut data);
            Block::new(data)
        })
    }

    /// Looks at one copy up to the part that was never used, and sorts what it finds by change.
    /// `newest` is a change that has to be there.
    fn places(&self, start: u64, newest: u64) -> Result<Vec<Place>> {
        let (mut found, mut is_there) = (Vec::new(), false);
        let mut part = vec![0u8; PART as usize * BLOCK];
        for first in (0..self.len).step_by(PART as usize) {
            let part = &mut part[..PART.min(self.len - first) as usize * BLOCK];
            self.dev.read_at(start.saturating_add(first * BLOCK as u64), part)?;
            if is_there && part.iter().all(|&b| b == 0) {
                break;
            }
            for (no, data) in (first..).zip(part.chunks_exact_mut(BLOCK)) {
                if data.iter().all(|&b| b == 0) {
                    continue;
                }
                self.cipher.decrypt(no, data);
                if is_intact(data) {
                    let change = le64(data, 16);
                    is_there |= change == newest;
                    found.push(Place { no, kind: le16(data, 10), change, object: le64(data, 24) });
                }
            }
        }
        if !is_there {
            return Err(damaged("the last change is not in the log"));
        }
        found.sort_by_key(|p| p.change);
        Ok(found)
    }

    /// The newest version of every object. `newest` is the change for which the label was written.
    fn objects(&self, newest: u64) -> Result<BTreeMap<u64, Block>> {
        let mut found = Err(damaged("there is no log"));
        for &start in &self.copies {
            found = self.places(start, newest);
            if found.is_ok() {
                break;
            }
        }
        let found = found?;
        let upto = |change| &found[..found.partition_point(|p| p.change <= change)];
        let map = upto(newest).iter().rfind(|p| p.kind == kind::MAP).and_then(|p| Some((self.map(p.no)?, p.change)));
        // Without a map, the newest versions count. Objects that were deleted may come back then.
        let (mut places, done) = map.unwrap_or_default();
        // Small changes do not lead to a new label. The last one may be incomplete.
        let mut last = newest;
        while let Some(next) = last.checked_add(1).filter(|&c| self.is_complete(&upto(c)[upto(c - 1).len()..])) {
            last = next;
        }
        let newer = upto(last).iter().filter(|p| p.object != 0 && p.change > done);
        places.extend(newer.map(|p| (p.object, p.no)));
        let block = |(object, no)| self.block(no).filter(|b| b.object() == object).map(|b| (object, b));
        Ok(places.into_iter().filter_map(block).collect())
    }

    fn map(&self, no: u64) -> Option<BTreeMap<u64, u64>> {
        let block = self.block(no)?;
        // The highest bit means something else. Numbers without an object lead nowhere.
        let places = block.list(0, 4, 12).ok()?.map(|e| le64(e, 0) & u64::MAX >> 1);
        Some((0..).zip(places).filter(|&(_, no)| no < self.len).collect())
    }

    /// Whether these blocks of a change are all that belong to it.
    fn is_complete(&self, found: &[Place]) -> bool {
        let is_there = |object| found.iter().any(|p| p.object == object);
        let is_list = |p: &&Place| [kind::CHANGE, kind::CHANGE_MORE].contains(&p.kind);
        let mut lists = found.iter().filter(is_list).map(|p| self.block(p.no));
        found.iter().any(|p| p.kind == kind::CHANGE)
            && lists.all(|b| b.is_some_and(|b| b.list(56, 128, 8).is_ok_and(|mut l| l.all(|e| is_there(le64(e, 0))))))
    }
}

/// A part of a volume that is in one piece on the partition. Everything is counted in blocks at
/// first, and in bytes for reading and writing.
#[derive(Clone, Copy)]
struct Piece {
    /// Place in the volume.
    first: u64,
    /// Place on the partition.
    from: u64,
    len: u64,
}

impl Piece {
    fn end(&self) -> u64 {
        self.first + self.len
    }
}

/// What the log says about a volume.
struct Details {
    id: Id,
    family: Id,
    size: u64,
    pieces: Vec<Piece>,
    /// Why nothing may be written.
    refused: Option<ReadOnly>,
}

/// A partition that uses CoreStorage.
pub struct CoreStorage {
    dev: Arc<dyn BlockDevice>,
    header: [u8; HEADER],
    /// The header or the newest label is damaged, and there was only a copy or an older one.
    is_damaged: bool,
    /// Helper partitions on the same disk.
    boot: Vec<Arc<dyn BlockDevice>>,
    objects: BTreeMap<u64, Block>,
    volumes: Vec<u64>,
}

impl CoreStorage {
    /// If a Mac starts from the disk, the keys are in one of its helper partitions, `boot`.
    pub fn open(dev: Arc<dyn BlockDevice>, boot: Vec<Arc<dyn BlockDevice>>) -> Result<CoreStorage> {
        let (header, mut is_damaged) = read_header(&*dev)?;
        let h = &header;
        let (block, unit) = (le32(h, 96), le32(h, 48));
        let sizes_fit = unit.is_power_of_two() && block.is_power_of_two() && (512..=block).contains(&unit) && block <= 1 << 20;
        // Checksum, length of the key and kind of encryption are always the same.
        if (le32(h, 90), le32(h, 168), le32(h, 172)) != (1, 16, 2) || !sizes_fit {
            return Err(unsupported("unknown variant"));
        }
        // There are several labels. A Mac replaces the oldest one.
        let (mut labels, mut problem) = (Vec::new(), damaged("there is no label"));
        for at in (104..168).step_by(8).map(|o| le64(h, o).saturating_mul(u64::from(block))).filter(|&at| at != 0) {
            let mut data = vec![0u8; BLOCK];
            match dev.read_at(at, &mut data) {
                Ok(()) => labels.extend(Block::new(data).filter(|b| b.kind() == kind::LABEL).map(|b| (at, b))),
                Err(e) => problem = e.into(),
            }
        }
        labels.sort_by_key(|(_, label)| Reverse(label.change()));
        // If the newest one leads nowhere, an older one still leads to the same log.
        let mut objects = None;
        for (i, (at, label)) in labels.iter().enumerate() {
            match Log::open(&*dev, h, *at, label).and_then(|log| log.objects(label.change())) {
                Ok(found) => {
                    objects = Some(found);
                    is_damaged |= i > 0;
                    break;
                }
                Err(e) if i == 0 => problem = e,
                Err(_) => {}
            }
        }
        let objects = objects.ok_or(problem)?;
        let volumes: Vec<u64> = objects.values().filter(|b| b.kind() == kind::VOLUME).map(Block::object).collect();
        if volumes.is_empty() {
            return Err(unsupported("there is no volume"));
        }
        Ok(CoreStorage { dev, header, is_damaged, boot, objects, volumes })
    }

    /// See [`describe`](crate::describe).
    pub(crate) fn describe(
        dev: Arc<dyn BlockDevice>,
        boot: Vec<Arc<dyn BlockDevice>>,
        known: &dyn Fn(Option<usize>) -> Known,
    ) -> Vec<String> {
        let mut out = vec![match read_header(&*dev) {
            Err(e) => format!("header: {e}"),
            Ok((h, is_copy)) => format!(
                "header: is the copy: {is_copy}, blocks of {}, units of {}, variant {} {} {}, labels at {:?}",
                le32(&h, 96), le32(&h, 48), le32(&h, 90), le32(&h, 168), le32(&h, 172),
                (104..136).step_by(8).map(|o| le64(&h, o)).collect::<Vec<_>>()
            ),
        }];
        let helpers = boot.len();
        let opened = CoreStorage::open(dev, boot);
        out.push(format!("{}, {helpers} helper partitions", outcome(&opened)));
        let Ok(c) = opened else { return out };
        let newest = c.objects.values().map(Block::change).max().unwrap_or(0);
        let kinds: Vec<String> = c.objects.iter().map(|(no, b)| format!("{no}:{:x}", b.kind())).collect();
        out.push(format!("log: newest change {newest}, damaged: {}, objects {}", c.is_damaged, kinds.join(" ")));
        for (i, no) in c.volumes.iter().enumerate() {
            let volume = &c.objects[no];
            let lists = [("pieces", volume.u64(8), kind::PIECES, 40), ("base", volume.u64(40), kind::BASE, 16)];
            for (what, no, kind, entry) in lists.into_iter().filter(|l| l.1 != 0) {
                let list = c.object(no, kind).and_then(|b| Ok(b.list(0, 8, entry)?.take(20).map(numbers).collect::<Vec<_>>()));
                out.push(format!("volume {i}: {what} {}", list.map_or_else(|e| e.to_string(), |l| l.join(" | "))));
            }
            let details = c.details(volume).map(|d| format!("{} bytes, writing is refused: {:?}", d.size, d.refused));
            out.push(format!("volume {i}: {}", details.unwrap_or_else(|e| e.to_string())));
            let lock = c.keys(volume).and_then(|list| {
                let lock = list.as_ref().map(Lock::new).transpose()?.flatten();
                Ok(lock.map_or("not encrypted".into(), |l| format!("encrypted, for {} users", l.users.len())))
            });
            out.push(format!("volume {i}: {}", lock.unwrap_or_else(|e| e.to_string())));
            let known = known(Some(i));
            let contents = c.contents(i, known.key.as_ref());
            out.push(format!("volume {i}: {}", outcome(&contents)));
            if let Ok((contents, _)) = contents {
                out.extend(describe::hfs(&contents, known.is_open).iter().map(|l| format!("volume {i}: {l}")));
            }
        }
        out
    }

    /// Number of volumes. Nearly always there is only one.
    pub fn count(&self) -> usize {
        self.volumes.len()
    }

    pub fn name(&self, index: usize) -> Result<String> {
        let list = self.about(self.volume(index)?)?;
        let name = list.top().get("com.apple.corestorage.lv.name").and_then(Item::text);
        Ok(name.unwrap_or_default().to_string())
    }

    /// Finds the key of a volume with a password or a recovery key.
    pub fn unlock(&self, index: usize, password: &str) -> Result<Key> {
        let volume = self.volume(index)?;
        let details = self.details(volume)?;
        let list = self.keys(volume)?;
        let Some(lock) = list.as_ref().map(Lock::new).transpose()?.flatten() else {
            return Err(damaged("the volume is not encrypted"));
        };
        for (spelling, user) in spellings(password).iter().flat_map(|s| lock.users.iter().map(move |u| (s, u))) {
            let Some(with) = open_user_key(user, spelling) else { continue };
            let key = unwrap(&with, lock.volume_key).ok_or_else(|| damaged("the keys do not belong together"))?;
            return Ok(Key::new(&details.id, &key, &details.family));
        }
        Err(Error::WrongPassword)
    }

    /// What the owner of a volume has written down to remember the password. Often empty.
    pub fn password_hint(&self, index: usize) -> String {
        let list = self.volume(index).and_then(|v| self.keys(v)).ok().flatten();
        let lock = list.as_ref().and_then(|l| Lock::new(l).ok().flatten());
        lock.map(|l| l.hint.to_string()).unwrap_or_default()
    }

    /// The contents of a volume, as if it was a partition of its own. The key is only needed if it
    /// is encrypted. Sometimes there is a reason not to write anything.
    pub fn contents(&self, index: usize, key: Option<&Key>) -> Result<(Arc<dyn BlockDevice>, Option<ReadOnly>)> {
        let volume = self.volume(index)?;
        let details = self.details(volume)?;
        let (block, unit) = (self.block_size(), self.unit());
        let in_bytes = |p: &Piece| Piece { first: p.first * block, from: p.from * block, len: p.len * block };
        let pieces = details.pieces.iter().map(in_bytes).collect();
        let (dev, changing) = (self.dev.clone(), RwLock::new(()));
        let mut contents = Contents { dev, size: details.size, pieces, unit, cipher: None, changing };
        let is_encrypted = match self.keys(volume) {
            // Not every volume says that it is not encrypted.
            Err(Error::Unsupported(_)) if contents.has_volume()? => false,
            list => list?.is_some(),
        };
        if is_encrypted {
            let key = key.filter(|k| k.is_for(&details.id)).ok_or(Error::Encrypted)?;
            contents.cipher = Some(Cipher::new(key, unit));
        }
        Ok((Arc::new(contents), details.refused))
    }

    // ---- what is in the log ----

    fn block_size(&self) -> u64 {
        u64::from(le32(&self.header, 96))
    }

    /// So many bytes of the contents are encrypted on their own.
    fn unit(&self) -> usize {
        le32(&self.header, 48) as usize
    }

    fn volume(&self, index: usize) -> Result<&Block> {
        let volume = self.volumes.get(index).and_then(|n| self.objects.get(n));
        volume.ok_or_else(|| damaged("the volume does not exist"))
    }

    fn object(&self, no: u64, kind: u16) -> Result<&Block> {
        self.objects.get(&no).filter(|b| b.kind() == kind).ok_or_else(|| damaged("a part of the log is missing"))
    }

    /// The property list in a block. At `about`, there are its sizes, compressed and not, and
    /// place and length of its first part. `next` is the object with the second part.
    fn plist(&self, b: &Block, about: usize, mut next: u64) -> Result<Plist> {
        let [packed, full, at, len] = [0, 4, 8, 12].map(|o| b.u32(about + o) as usize);
        let mut text = b.0.get(at..at.saturating_add(len)).ok_or_else(|| damaged("a list is cut off"))?.to_vec();
        while next != 0 {
            let more = self.object(next, kind::MORE)?;
            let part = more.0[HEAD + 16..].get(..more.u32(8) as usize).filter(|p| !p.is_empty());
            text.extend_from_slice(part.ok_or_else(|| damaged("a list is cut off"))?);
            if text.len() > LONGEST_PLIST {
                return Err(damaged("a list is too long"));
            }
            next = more.u64(0);
        }
        if packed != full {
            let limit = full.min(LONGEST_PLIST);
            let unpacked = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&text, limit);
            text = unpacked.map_err(|_| damaged("a list cannot be unpacked"))?;
        }
        Plist::parse(&String::from_utf8_lossy(&text)).ok_or_else(|| damaged("a list is not readable"))
    }

    fn about(&self, volume: &Block) -> Result<Plist> {
        self.plist(volume, 56, 0)
    }

    fn details(&self, volume: &Block) -> Result<Details> {
        let list = self.about(volume)?;
        let get = |key: &str| list.top().get(&format!("com.apple.corestorage.lv.{key}"));
        let id = |key| get(key).and_then(Item::text).and_then(parse_id).ok_or_else(|| damaged("a volume has no number"));
        let size = get("size").and_then(Item::number).filter(|&n| n <= self.dev.size());
        let size = size.ok_or_else(|| damaged("a volume has no usable size"))?;
        let pieces = self.pieces(volume)?;
        let refused = if self.is_damaged {
            Some(ReadOnly::HeaderDamaged)
        } else if !self.is_confirmed(volume.u64(0), &pieces, size) {
            Some(ReadOnly::Unconfirmed)
        } else {
            None
        };
        let size = size - size % self.unit() as u64;
        Ok(Details { id: id("uuid")?, family: id("familyUUID")?, size, pieces, refused })
    }

    /// Where the contents of a volume are.
    fn pieces(&self, volume: &Block) -> Result<Vec<Piece>> {
        // If a drive was encrypted later, its blocks are counted from another one.
        let base = [40, 48].iter().find_map(|&o| self.object(volume.u64(o), kind::BASE).ok());
        let base = match base {
            Some(b) => b.list(0, 8, 16)?.next().map_or(0, |e| le64(e, 8)),
            None => 0,
        };
        let (mut pieces, mut marks) = (Vec::new(), Vec::new());
        for e in self.object(volume.u64(8), kind::PIECES)?.list(0, 8, 40)? {
            let (first, len, from) = (le64(e, 8), u64::from(le32(e, 16)), le64(e, 32));
            if (from | base) >> DISK != 0 {
                return Err(several_disks());
            }
            let from = base + from;
            let most = self.dev.size() / self.block_size();
            if from.max(first).checked_add(len).is_none_or(|end| end > most) {
                return Err(damaged("a volume is larger than its partition"));
            }
            if len > 0 {
                pieces.push(Piece { first, from, len });
                marks.push(le32(e, 20));
            }
        }
        // Each piece has a mark for its kind of encryption. A Mac that is about to encrypt a drive
        // changes them one after the other.
        if marks.iter().any(|m| *m != marks[0]) {
            return Err(Error::HalfEncrypted);
        }
        pieces.sort_by_key(|p| p.first);
        if pieces.windows(2).any(|p| p[0].end() > p[1].first) {
            return Err(damaged("parts of a volume overlap"));
        }
        Ok(pieces)
    }

    /// The log also has a list with the owners of all blocks on the partition. Writing is only safe
    /// if both agree about every single block of the volume.
    fn is_confirmed(&self, owner: u64, pieces: &[Piece], size: u64) -> bool {
        let is_whole = pieces.iter().try_fold(0, |end, p| (p.first == end).then_some(p.end()));
        if is_whole.is_none_or(|blocks| blocks.saturating_mul(self.block_size()) < size) {
            return false;
        }
        let lists = self.objects.values().filter(|b| b.kind() == kind::OWNERS);
        let entries: Vec<Piece> = lists
            .flat_map(|b| b.list(0, 8, 48).into_iter().flatten())
            .filter(|e| le64(e, 16) == owner)
            .map(|e| Piece { first: le64(e, 40), from: le64(e, 0), len: le64(e, 8) })
            .collect();
        pieces.iter().all(|p| {
            let mut done = 0;
            while done < p.len {
                let at = p.from + done;
                let Some(e) = entries.iter().find(|e| e.from <= at && at - e.from < e.len) else { return false };
                if e.first.checked_add(at - e.from) != Some(p.first + done) {
                    return false;
                }
                done = done.saturating_add(e.len - (at - e.from));
            }
            true
        })
    }

    /// The list with the keys of a volume. `None` if it is not encrypted.
    fn keys(&self, volume: &Block) -> Result<Option<Plist>> {
        let family = self.object(volume.u64(0), kind::FAMILY);
        let own = family.and_then(|f| self.plist(f, 40, f.u64(32)));
        if let Ok(list) = own {
            let kind = list.top().get("com.apple.corestorage.lvf.encryption.type").and_then(Item::text);
            match Lock::new(&list) {
                Ok(None) => return Ok(None),
                _ if kind == Some("None") => return Ok(None),
                Ok(Some(lock)) if !lock.users.is_empty() => return Ok(Some(list)),
                Err(Error::HalfEncrypted) => return Err(Error::HalfEncrypted),
                _ => {}
            }
        }
        // A Mac needs the keys of its startup disk before it can open it, so they are in a file.
        let files = self.boot.iter().flat_map(|b| self.key_files(b));
        let newest = files.max_by_key(|l| context(l).get("LastUpdateTime").and_then(Item::number));
        let list = newest.ok_or_else(|| unsupported("the drive does not contain its keys"))?;
        Ok(Lock::new(&list)?.is_some().then_some(list))
    }

    /// Key files for this volume on a helper partition.
    fn key_files(&self, boot: &Arc<dyn BlockDevice>) -> Vec<Plist> {
        let Ok(volume) = Volume::open(boot.clone(), false) else { return Vec::new() };
        let fs = FileSystem::new(volume);
        // A Mac uses three folders in turn, so that one of them is always complete.
        let read = |folder| {
            let path = format!("\\com.apple.boot.{folder}\\System\\Library\\Caches\\com.apple.corestorage\\EncryptedRoot.plist.wipekey");
            let (h, info) = fs.open(&path.encode_utf16().collect::<Vec<_>>()).ok()?;
            let mut data = vec![0u8; usize::try_from(info.size).ok().filter(|n| (16..=LONGEST_PLIST).contains(n))?];
            let len = fs.read(&h, 0, &mut data).ok()?;
            let _ = fs.close(h);
            if len != data.len() {
                return None;
            }
            // It is worthless as well once the header of the partition is erased.
            Cipher::with(self.header[176..192].try_into().unwrap(), &[0; 16], len).decrypt(0, &mut data);
            data.starts_with(b"<?xml").then(|| Plist::parse(&String::from_utf8_lossy(&data)))?
        };
        ["P", "R", "S"].into_iter().filter_map(read).collect()
    }
}

/// Reads the header. If it is damaged, there is a copy at the end of the partition.
fn read_header(dev: &dyn BlockDevice) -> Result<([u8; HEADER], bool)> {
    let size = dev.size();
    let copies = [Some(0), size.checked_sub(512), (size - size % 4096).checked_sub(512)];
    let mut problem = damaged("the header is not readable");
    for at in copies.into_iter().flatten() {
        let mut b = [0u8; HEADER];
        match dev.read_at(at, &mut b) {
            Ok(()) if is_header(&b) => return Ok((b, at != 0)),
            Ok(()) => {}
            Err(e) => problem = e.into(),
        }
    }
    Err(problem)
}

/// The numbers in an entry of a list.
fn numbers(entry: &[u8]) -> String {
    entry.chunks_exact(8).map(|n| format!("{:#x}", le64(n, 0))).collect::<Vec<_>>().join(" ")
}

fn several_disks() -> Error {
    unsupported("the volume is spread over several disks")
}

fn parse_id(text: &str) -> Option<Id> {
    let digits: String = text.chars().filter(|c| *c != '-').collect();
    (digits.len() == 32).then_some(u128::from_str_radix(&digits, 16).ok()?.to_be_bytes())
}

/// The part of a list that is about encryption. A key file consists of nothing else.
fn context(list: &Plist) -> Item<'_> {
    list.top().get("com.apple.corestorage.lvf.encryption.context").unwrap_or(list.top())
}

/// What is needed to open a volume with a password.
struct Lock<'a> {
    /// For every user, the key that is closed with the password.
    users: Vec<&'a [u8]>,
    /// The key of the volume, closed with the one of the users.
    volume_key: &'a [u8],
    hint: &'a str,
}

impl Lock<'_> {
    /// `None` if the volume is not encrypted.
    fn new(list: &Plist) -> Result<Option<Lock<'_>>> {
        let context = context(list);
        let conversion = context.get("ConversionInfo");
        let status = conversion.and_then(|c| c.get("ConversionStatus")).and_then(Item::text);
        if !matches!(status, None | Some("Complete" | "NoConversion")) {
            return Err(Error::HalfEncrypted);
        }
        // Encrypting and decrypting adds another key each time. This one is in use.
        let number = list.top().get("DefaultEncryptionContext").or_else(|| conversion?.get("TargetContext"));
        let number = number.and_then(Item::number);
        let mut keys = context.get("WrappedVolumeKeys").into_iter().flat_map(Item::items).zip(0..);
        let key = keys.find(|(k, i)| number == Some(k.get("VolumeKeyIndex").and_then(Item::number).unwrap_or(*i)));
        let Some((key, _)) = key else { return Err(unsupported("no key is in use")) };
        match key.get("BlockAlgorithm").and_then(Item::text) {
            Some("None") => return Ok(None),
            Some("AES-XTS") => {}
            _ => return Err(unsupported("unknown kind of encryption")),
        }
        let closed = key.get("KEKWrappedVolumeKeyStruct").and_then(Item::data).filter(|d| d.len() >= 32 && le32(d, 4) == 24);
        let volume_key = &closed.ok_or_else(|| unsupported("unknown kind of volume key"))?[8..32];
        let users = || context.get("CryptoUsers").into_iter().flat_map(Item::items).take(MOST_USERS);
        let hints = users().filter_map(|u| u.get("PassphraseHint")?.text());
        Ok(Some(Lock {
            users: users().filter_map(|u| u.get("PassphraseWrappedKEKStruct")?.data()).collect(),
            volume_key,
            hint: hints.into_iter().find(|h| !h.is_empty()).unwrap_or_default(),
        }))
    }
}

/// Opens the key of a user. `None` if the password is wrong.
fn open_user_key(data: &[u8], password: &str) -> Option<Zeroizing<Vec<u8>>> {
    // Salt and closed key, both with their kind and their length. The number of rounds follows.
    if data.len() < 172 || [0, 4, 24, 28].map(|at| le32(data, at)) != [3, 16, 16, 24] {
        return None;
    }
    unwrap(&from_password(password, &data[8..24], le32(data, 168), 16)?, &data[32..56])
}

/// The contents of a volume.
struct Contents {
    dev: Arc<dyn BlockDevice>,
    size: u64,
    pieces: Vec<Piece>,
    /// So many bytes are encrypted on their own.
    unit: usize,
    cipher: Option<Cipher>,
    /// A unit that is only changed in part is read, changed and written back. In the meantime,
    /// nothing else may change it.
    changing: RwLock<()>,
}

impl Contents {
    /// Whether the volume can be read the way it is.
    fn has_volume(&self) -> Result<bool> {
        let mut b = [0u8; 2];
        self.read_at(VOLUME_HEADER_OFFSET, &mut b)?;
        Ok([SIG_HFS_PLUS, SIG_HFSX].contains(&be16(&b, 0)))
    }

    /// Calls `f` for every place on the partition, with the part of the data that belongs there.
    fn each(&self, offset: u64, len: usize, mut f: impl FnMut(u64, Range<usize>) -> io::Result<()>) -> io::Result<()> {
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            let piece = self.pieces.get(self.pieces.partition_point(|p| p.end() <= at)).filter(|p| p.first <= at);
            let Some(p) = piece else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "a part of the volume is not on the disk"));
            };
            let n = (p.end() - at).min((len - done) as u64) as usize;
            f(p.from + (at - p.first), done..done + n)?;
            done += n;
        }
        Ok(())
    }

    /// Reads whole units.
    fn read_units(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.each(offset, buf.len(), |at, part| self.dev.read_at(at, &mut buf[part]))?;
        if let Some(c) = &self.cipher {
            c.decrypt(offset / self.unit as u64, buf);
        }
        Ok(())
    }

    /// The whole units around a range.
    fn around(&self, offset: u64, len: usize) -> Range<u64> {
        let unit = if self.cipher.is_some() { self.unit as u64 } else { 1 };
        offset - offset % unit..(offset + len as u64).next_multiple_of(unit)
    }
}

impl BlockDevice for Contents {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        let unit = if self.cipher.is_some() { self.unit as u32 } else { 0 };
        self.dev.sector_size().max(unit)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let whole = self.around(offset, buf.len());
        if whole == (offset..offset + buf.len() as u64) {
            return self.read_units(offset, buf);
        }
        let mut data = vec![0u8; (whole.end - whole.start) as usize];
        self.read_units(whole.start, &mut data)?;
        buf.copy_from_slice(&data[(offset - whole.start) as usize..][..buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let Some(cipher) = &self.cipher else {
            return self.each(offset, buf.len(), |at, part| self.dev.write_at(at, &buf[part]));
        };
        let whole = self.around(offset, buf.len());
        let mut data = vec![0u8; (whole.end - whole.start) as usize];
        let (_shared, _alone);
        if whole == (offset..offset + buf.len() as u64) {
            _shared = self.changing.read().unwrap_or_else(|e| e.into_inner());
        } else {
            _alone = self.changing.write().unwrap_or_else(|e| e.into_inner());
            // Keep the bytes around the change: only the first and the last unit matter.
            let last = data.len() - self.unit;
            self.read_units(whole.start, &mut data[..self.unit])?;
            if last > 0 {
                self.read_units(whole.end - self.unit as u64, &mut data[last..])?;
            }
        }
        data[(offset - whole.start) as usize..][..buf.len()].copy_from_slice(buf);
        cipher.encrypt(whole.start / self.unit as u64, &mut data);
        self.each(whole.start, data.len(), |at, part| self.dev.write_at(at, &data[part]))
    }

    fn flush(&self) -> io::Result<()> {
        self.dev.flush()
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.dev.time_asleep()
    }
}
