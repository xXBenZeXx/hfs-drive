//! The container: finds its newest complete state, and the volumes in it.

use super::blocks::{Block, Blocks, HEADER, kind};
use super::characters::Characters;
use super::keybag::Keybag;
use super::tree::ObjectMap;
use super::volume::Volume;
use super::writer::Writer;
use crate::bytes::*;
use crate::crypt::{Id, Key};
use crate::describe::{Known, outcome};
use crate::device::{BlockDevice, SameDisk};
use crate::error::{Error, Result};
use crate::rescue::MANY;
use std::ops::Range;
use std::sync::Arc;

const MAGIC: &[u8] = b"NXSB";
const VOLUME_MAGIC: &[u8] = b"APSB";
const MAX_VOLUMES: usize = 100;
/// The area with the checkpoints is much smaller, even on the largest disks.
const MAX_AREA: u32 = 0x10000;
/// An area with more blocks than this is too large to be kept in memory.
const MOST_WATCHED: u64 = 4096;

/// Formats of the container this program knows.
const VERSION_2: u64 = 2;
/// The container is spread over a hard disk and an SSD.
const FUSION: u64 = 0x100;

// What a volume is for. Everything a Mac keeps for itself has a role of its own.
const RECOVERY: u16 = 0x04;
const VIRTUAL_MEMORY: u16 = 0x08;
const PREBOOT: u16 = 0x10;
const BASEBAND: u16 = 0x80;
const UPDATE: u16 = 0xC0;
const XART: u16 = 0x100;
const HARDWARE: u16 = 0x140;
/// Backups of Time Machine.
const BACKUP: u16 = 0x180;

// How a volume is encrypted.
pub(super) const UNENCRYPTED: u64 = 0x1;
/// There is one key for everything. Otherwise every file has its own, as on an iPhone.
pub(super) const ONE_KEY: u64 = 0x8;

/// Steps of 100 nanoseconds since 1601, from nanoseconds since 1970. 0 means that there is no date.
pub(super) fn date(nanoseconds: u64) -> u64 {
    const BETWEEN: i64 = 116_444_736_000_000_000;
    match nanoseconds as i64 {
        0 => 0,
        n => (n.div_euclid(100) + BETWEEN) as u64,
    }
}

/// The superblock of a volume.
#[derive(Clone)]
pub struct Header(pub(super) Block);

impl Header {
    pub(super) fn new(b: Block) -> Result<Header> {
        if &b[32..36] != VOLUME_MAGIC || b.kind() != kind::VOLUME {
            return Err(Error::corrupt("a volume has no superblock"));
        }
        Ok(Header(b))
    }
    pub fn label(&self) -> String {
        let raw = &self.0[704..960];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        String::from_utf8_lossy(&raw[..end]).into_owned()
    }
    /// The number macOS uses to recognise the volume.
    pub fn id(&self) -> u128 {
        u128::from(be64(&self.0, 240)) << 64 | u128::from(be64(&self.0, 248))
    }
    pub(super) fn uuid(&self) -> Id {
        self.0[240..256].try_into().unwrap()
    }
    pub fn is_encrypted(&self) -> bool {
        le64(&self.0, 264) & UNENCRYPTED == 0
    }
    pub(super) fn has_one_key(&self) -> bool {
        le64(&self.0, 264) & ONE_KEY != 0
    }
    /// A Mac has not finished to encrypt or decrypt the volume.
    pub(super) fn is_half_encrypted(&self) -> bool {
        le64(&self.0, 976) != 0
    }
    /// Helps to start or repair a Mac. macOS does not show such volumes either.
    pub fn is_internal(&self) -> bool {
        let role = le16(&self.0, 964);
        matches!(role, RECOVERY | VIRTUAL_MEMORY | PREBOOT | BASEBAND | UPDATE | XART | HARDWARE)
    }
    pub fn is_for_backups(&self) -> bool {
        le16(&self.0, 964) == BACKUP
    }
    /// Volumes that a user has created are for nothing in particular.
    pub(super) fn has_role(&self) -> bool {
        le16(&self.0, 964) != 0
    }
    /// Date of formatting.
    pub fn created(&self) -> u64 {
        date(le64(&self.0, 304))
    }
    /// The most the volume may take up, 0 if there is no limit.
    pub fn quota(&self) -> u64 {
        le64(&self.0, 80)
    }
}

pub struct Container {
    pub(super) blocks: Arc<Blocks>,
    pub(super) head: Block,
    pub(super) map: Arc<ObjectMap>,
    /// There is no later state, not even an incomplete one.
    pub(super) is_newest: bool,
    /// Number of the latest change on the disk, even if it is not complete.
    pub(super) newest: u64,
    /// This is not the latest state, because that one cannot be read. Or nobody can tell whether there was a later one.
    pub(super) is_behind: bool,
}

/// Whether there can be a later state than this one, of which some part cannot be read. `places` are the blocks of the area for
/// checkpoints with the numbers of their changes, and nothing for the ones that cannot be read. The area is used again from
/// the beginning when it is full.
fn is_next_unreadable(head: &Block, places: &[Option<u64>]) -> bool {
    let next = le32(head, 128) as usize;
    let behind = (0..places.len()).map(|i| places[(next + i) % places.len()]);
    // A later state would be right behind this one. After it, there are only old ones.
    behind.take_while(|p| p.is_none_or(|xid| xid > head.xid())).any(|p| p.is_none())
}

impl Container {
    /// The size of a block, and the area with the superblocks of the latest checkpoints. The first block
    /// has one as well, but that can be old.
    fn layout(dev: &dyn BlockDevice) -> Result<(u32, Range<u64>)> {
        let mut first = [0u8; 4096];
        dev.read_at(0, &mut first)?;
        let size = le32(&first, 36);
        if &first[32..36] != MAGIC || !size.is_power_of_two() || !(4096..=65536).contains(&size) {
            return Err(Error::corrupt("the container has no start"));
        }
        let (count, base) = (le32(&first, 104), le64(&first, 112));
        if count >> 31 != 0 {
            return Err(Error::Unsupported("the list of checkpoints is in pieces".into()));
        }
        let end = base.saturating_add(count.min(MAX_AREA).into()).min(dev.size() / u64::from(size));
        Ok((size, base.min(end)..end))
    }

    /// The disk below a container that is going to stay open for a while.
    pub(crate) fn watch(dev: Arc<dyn BlockDevice>) -> Result<Arc<SameDisk>> {
        let (size, area) = Self::layout(&*dev)?;
        let (size, count) = (u64::from(size), area.end - area.start);
        // Nobody can change anything without a new checkpoint. Without any place to look at, the container
        // has to be opened again after every sleep.
        let places = [(0, size), (area.start * size, count * size)];
        Ok(Arc::new(SameDisk::new(dev, if count > MOST_WATCHED { &[] } else { &places })))
    }

    pub fn open(dev: Arc<dyn BlockDevice>) -> Result<Container> {
        Self::open_for(dev, None)
    }

    /// The same for somebody who has the key of a volume. Only with the key, it shows whether the latest state
    /// of an encrypted volume is complete.
    pub fn open_for(dev: Arc<dyn BlockDevice>, known: Option<(usize, &Key)>) -> Result<Container> {
        let (size, area) = Self::layout(&*dev)?;
        let blocks = Arc::new(Blocks::new(dev, size));
        let numbers = || std::iter::once(0).chain(area.clone());
        let mut read: Vec<Result<Block>> = numbers().map(|no| blocks.raw(no)).collect();
        if read.iter().filter(|b| b.is_err()).count() <= MANY {
            // Some disks only have trouble for a moment.
            read.iter_mut().zip(numbers()).filter(|(b, _)| b.is_err()).for_each(|(b, no)| *b = blocks.raw(no));
        }
        // The latest one may be on a bad spot. Then it is not certain that there is nothing newer.
        let all_read = read.iter().all(|b| b.is_ok());
        let change = |b: &Result<Block>| b.as_ref().ok().map(|b| if b.is_intact() { b.xid() } else { 0 });
        let places: Vec<Option<u64>> = read[1..].iter().map(change).collect();
        // Without any superblock, a bad place or a silent disk says more than that there is none.
        let unreadable = read.iter().position(|b| b.is_err()).and_then(|i| read.swap_remove(i).err());
        let mut heads: Vec<Block> = read
            .into_iter()
            .flatten()
            .filter(|b| &b[32..36] == MAGIC && b.kind() == kind::CONTAINER && le32(b, 36) == size && b.is_intact())
            .collect();
        heads.sort_by_key(|b| std::cmp::Reverse(b.xid()));
        let newest = heads.first().map_or(0, |b| b.xid());

        // After a power failure, parts of the latest state may be missing. The one before is
        // complete then. If it is not, the disk has bad spots, and the latest state is the best.
        let nowhere = || Error::corrupt("the container has no valid superblock");
        let (mut best, mut error) = (None, unreadable.unwrap_or_else(nowhere));
        for (i, head) in heads.into_iter().enumerate() {
            let is_behind = head.xid() < newest || is_next_unreadable(&head, &places);
            let attempt = || Self::with(&blocks, head.clone()).map(|c| { let r = c.check(known); (c, r) });
            let mut state = attempt();
            if i == 0 && matches!(state, Err(Error::Io(_)) | Ok((_, Err(Error::Io(_))))) {
                // It must not look incomplete only because the disk had trouble for a moment.
                state = attempt();
            }
            match state {
                Ok((c, Ok(()))) => return Ok(Container { is_newest: i == 0 && all_read, newest, is_behind, ..c }),
                Ok((c, Err(_))) => best = best.or(Some(Container { newest, is_behind, ..c })),
                Err(e) if i == 0 => error = e,
                Err(_) => {}
            }
        }
        best.ok_or(error)
    }

    fn with(blocks: &Arc<Blocks>, head: Block) -> Result<Container> {
        let features = le64(&head, 64);
        if features & FUSION != 0 {
            return Err(Error::Unsupported("it is one part of a Fusion Drive".into()));
        }
        if features != VERSION_2 {
            return Err(Error::Unsupported(format!("container with unknown features ({features:#x})")));
        }
        let map = Arc::new(ObjectMap::open(blocks, le64(&head, 160), head.xid(), None)?);
        Ok(Container { blocks: blocks.clone(), head, map, is_newest: false, newest: 0, is_behind: false })
    }

    /// See [`describe`](crate::describe).
    pub(crate) fn describe(dev: Arc<dyn BlockDevice>, known: &dyn Fn(Option<usize>) -> Known) -> Vec<String> {
        let mut b = [0u8; 4096];
        let mut out = vec![match dev.read_at(0, &mut b) {
            Err(e) => format!("start: {e}"),
            Ok(()) => format!(
                "start: signature {}, {} blocks of {}, features {:#x} {:#x} {:#x}, change {}, checkpoints {:#x} at {}",
                b[32..36].escape_ascii(), le64(&b, 40), le32(&b, 36), le64(&b, 48), le64(&b, 56), le64(&b, 64), le64(&b, 16),
                le32(&b, 104), le64(&b, 112)
            ),
        }];
        let container = Container::open(dev);
        out.push(outcome(&container));
        let Ok(c) = container else { return out };
        let keys = c.keybag();
        let free = c.free().map_or("unknown".into(), |n| n.to_string());
        out.push(format!("newest change {}, complete: {}, free bytes: {free}", c.xid(), c.check(None).is_ok()));
        out.push(format!("writing: {}", outcome(&Writer::open(&c))));
        for (i, volume) in c.volumes() {
            let head = match volume {
                Ok(h) => h,
                Err(e) => {
                    out.push(format!("volume {i}: {e}"));
                    continue;
                }
            };
            let h = &head.0;
            out.push(format!(
                "volume {i}: role {:#x}, features {:#x} {:#x} {:#x}, flags {:#x}, encryption is changing: {}, {} snapshots, {}",
                le16(h, 964), le64(h, 40), le64(h, 48), le64(h, 56), le64(h, 264), head.is_half_encrypted(), le64(h, 216),
                outcome(&Volume::open(&c, i, known(Some(i)).key.as_ref()))
            ));
            if head.is_encrypted() {
                let keys = keys.as_ref().map_or_else(Error::to_string, |k| k.kinds(&head.uuid()));
                let map = c.blocks.at(le64(h, 128), kind::OBJECT_MAP).map_or_else(|e| e.to_string(), |m| format!("{:#x}", le32(&m, 32)));
                out.push(format!("volume {i}: keys {keys}, object map {map}"));
            }
        }
        out
    }

    /// Fails if something is missing in this state.
    fn check(&self, known: Option<(usize, &Key)>) -> Result<()> {
        self.volumes().into_iter().try_for_each(|(i, v)| {
            let (head, key) = (v?, known.filter(|k| k.0 == i).map(|k| k.1));
            Volume::check_list_of_snapshots(&self.blocks, &head)?;
            match Volume::new(&self.blocks, self.xid(), head, key) {
                // Not being able to read a volume is no reason to go back to an older state. While a Mac encrypts a
                // volume, the contents of its files change where they are, so an older state would be garbage.
                Err(Error::Encrypted | Error::HalfEncrypted | Error::Unsupported(_)) => Ok(()),
                r => r.map(|_| ()),
            }
        })
    }

    pub fn id(&self) -> u128 {
        u128::from(be64(&self.head, 72)) << 64 | u128::from(be64(&self.head, 80))
    }

    /// Whether a disk still holds this container. Somebody may have formatted it.
    pub fn is_on(&self, dev: &dyn BlockDevice) -> Result<bool> {
        let mut b = [0u8; 4096];
        dev.read_at(0, &mut b)?;
        Ok(&b[32..36] == MAGIC && b[72..88] == self.head[72..88])
    }

    /// Which characters names in this container may have.
    pub(super) fn characters(&self) -> Characters {
        Characters::of(le64(&self.head, 1384))
    }

    /// The state of the container is that after this change.
    pub fn xid(&self) -> u64 {
        self.head.xid()
    }

    /// All volumes with their numbers. They may be damaged one by one.
    pub fn volumes(&self) -> Vec<(usize, Result<Header>)> {
        let used = |i: &usize| le64(&self.head, 184 + i * 8) != 0;
        (0..MAX_VOLUMES).filter(used).map(|i| (i, self.volume(i))).collect()
    }

    /// The number of the superblock of a volume. It stays the same for as long as the volume exists.
    pub(super) fn volume_oid(&self, index: usize) -> Result<u64> {
        match if index < MAX_VOLUMES { le64(&self.head, 184 + index * 8) } else { 0 } {
            0 => Err(Error::NotFound),
            oid => Ok(oid),
        }
    }

    pub fn volume(&self, index: usize) -> Result<Header> {
        Header::new(self.map.load(self.volume_oid(index)?)?)
    }

    pub(super) fn keybag(&self) -> Result<Keybag> {
        let id = self.head[72..88].try_into().unwrap();
        Keybag::open(&self.blocks, (le64(&self.head, 1296), le64(&self.head, 1304)), &id)
    }

    /// Finds the key of an encrypted volume with a password or a recovery key.
    pub fn unlock(&self, index: usize, password: &str) -> Result<Key> {
        let head = self.volume(index)?;
        let key = self.keybag()?.unlock(&head.uuid(), password)?;
        match Volume::new(&self.blocks, self.xid(), head, Some(&key)) {
            // The key is right, and the state before the latest one can still be complete.
            Ok(_) | Err(Error::Corrupt(_)) => Ok(key),
            Err(e) => Err(e),
        }
    }

    /// What the owner of a volume has written down to remember the password. Often empty.
    pub fn password_hint(&self, index: usize) -> String {
        let hint = || Ok::<_, Error>(self.keybag()?.hint(&self.volume(index)?.uuid()));
        hint().unwrap_or_default()
    }

    /// Size in bytes, shared by all volumes.
    pub fn size(&self) -> u64 {
        le64(&self.head, 40).min(self.blocks.count()) * u64::from(self.blocks.size())
    }

    /// Unused bytes, shared by all volumes. `None` if the disk does not say.
    pub fn free(&self) -> Option<u64> {
        let manager = self.find_space_manager()?;
        // The numbers of the main device follow four general ones.
        let (count, free) = (le64(&manager, HEADER + 16), le64(&manager, HEADER + 40));
        (count == le64(&self.head, 40) && free <= count).then(|| free * u64::from(self.blocks.size()))
    }

    /// Objects that change all the time are only written once per checkpoint. Lists in front of
    /// the superblock tell where they are.
    pub(super) fn lists(&self) -> Vec<Result<Block>> {
        let h = &self.head;
        let (area, base, start, len) = (le32(h, 104), le64(h, 112), le32(h, 136), le32(h, 140));
        let places = (1..len.min(area)).map(|i| (u64::from(start) + u64::from(i) - 1) % u64::from(area));
        places.map(|i| self.blocks.at(base.saturating_add(i), kind::CHECKPOINT_MAP)).collect()
    }

    /// The entries of such a list. They have the type of an object in front, and end with its
    /// number and its place.
    pub(super) fn entries(list: &Block) -> impl Iterator<Item = &[u8]> {
        let count = (le32(list, 36) as usize).min((list.len() - 40) / 40);
        list[40..].chunks_exact(40).take(count)
    }

    fn find_space_manager(&self) -> Option<Block> {
        let oid = le64(&self.head, 152);
        let is_wanted = |e: &&[u8]| le64(e, 24) == oid && le32(e, 0) as u16 == kind::SPACE_MANAGER;
        let place = self.lists().iter().flatten().find_map(|l| Self::entries(l).find(is_wanted).map(|e| le64(e, 32)))?;
        self.blocks.raw(place).ok().filter(|b| b.oid() == oid && b.kind() == kind::SPACE_MANAGER)
    }
}
