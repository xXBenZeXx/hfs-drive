//! The structures HFS+ keeps on disk, as described in Apple's Technical Note TN1150.
//!
//! Records are kept as raw bytes with accessors on top. That way fields this program
//! does not know survive a change untouched.

use crate::apple_double::FinderInfo;
use crate::bytes::*;
use crate::error::{Error, Result};

// Fixed file numbers.
pub const ID_ROOT_PARENT: u32 = 1;
pub const ID_ROOT: u32 = 2;
pub const ID_EXTENTS: u32 = 3;
pub const ID_CATALOG: u32 = 4;
pub const ID_BITMAP: u32 = 6;
pub const ID_ATTRIBUTES: u32 = 8;
pub const ID_FIRST_USER: u32 = 16;

/// Seconds between 1904-01-01 (Mac) and 1970-01-01.
pub const MAC_EPOCH_TO_UNIX: i64 = 2_082_844_800;
/// Seconds between 1601-01-01 (Windows) and 1904-01-01.
const WINDOWS_TO_MAC_EPOCH: u64 = 9_561_628_800;

/// A date in the steps Windows uses: 100 nanoseconds since 1601. 0 means that it was never set.
pub fn windows_date(mac: u32) -> u64 {
    if mac == 0 { 0 } else { (u64::from(mac) + WINDOWS_TO_MAC_EPOCH) * 10_000_000 }
}

/// The opposite of [`windows_date`]. Dates that HFS+ cannot store become the closest one it can.
pub fn mac_date(windows: u64) -> u32 {
    u32::try_from((windows / 10_000_000).saturating_sub(WINDOWS_TO_MAC_EPOCH)).unwrap_or(u32::MAX)
}

/// Now, in the steps Windows uses.
pub fn windows_now() -> u64 {
    const UNIX_EPOCH: u64 = 116_444_736_000_000_000;
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    UNIX_EPOCH + unix.map_or(0, |d| d.as_nanos() as u64 / 100)
}

/// Now, in the seconds HFS+ counts. Those run out in February 2040.
pub fn mac_now() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    (unix + MAC_EPOCH_TO_UNIX).clamp(0, i64::from(u32::MAX)) as u32
}

/// A contiguous piece of a file on disk, in allocation blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extent {
    pub start: u32,
    pub count: u32,
}

pub const EXTENTS_PER_RECORD: usize = 8;
pub type ExtentRecord = [Extent; EXTENTS_PER_RECORD];
pub const EXTENT_RECORD_SIZE: usize = 64;

pub fn parse_extents(b: &[u8]) -> ExtentRecord {
    std::array::from_fn(|i| Extent { start: be32(b, i * 8), count: be32(b, i * 8 + 4) })
}

pub fn write_extents(b: &mut [u8], e: &ExtentRecord) {
    for (i, x) in e.iter().enumerate() {
        put_be32(b, i * 8, x.start);
        put_be32(b, i * 8 + 4, x.count);
    }
}

/// Size and location of one file content, as stored in catalog and volume header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkData {
    pub size: u64,
    pub clump: u32,
    pub blocks: u32,
    pub extents: ExtentRecord,
}

pub const FORK_SIZE: usize = 80;

impl ForkData {
    pub fn parse(b: &[u8]) -> Self {
        ForkData { size: be64(b, 0), clump: be32(b, 8), blocks: be32(b, 12), extents: parse_extents(&b[16..80]) }
    }
    pub fn write(&self, b: &mut [u8]) {
        put_be64(b, 0, self.size);
        put_be32(b, 8, self.clump);
        put_be32(b, 12, self.blocks);
        write_extents(&mut b[16..80], &self.extents);
    }
}

// ---------------------------------------------------------------------------------------
// Volume header

pub const VOLUME_HEADER_OFFSET: u64 = 1024;
pub const VOLUME_HEADER_SIZE: usize = 512;

pub const SIG_HFS_PLUS: u16 = 0x482B; // "H+"
pub const SIG_HFSX: u16 = 0x4858; // "HX"
pub const SIG_HFS_STANDARD: u16 = 0x4244; // "BD"

pub const ATTR_UNMOUNTED: u32 = 1 << 8;
pub const ATTR_INCONSISTENT: u32 = 1 << 11;
pub const ATTR_IDS_REUSED: u32 = 1 << 12;
pub const ATTR_JOURNALED: u32 = 1 << 13;
pub const ATTR_SOFTWARE_LOCK: u32 = 1 << 15;
pub const ATTR_CONTENT_PROTECTION: u32 = 1 << 30;

/// `last_mounted_version` of systems that honour the journal.
pub const MOUNTED_JOURNALED: u32 = 0x4846_534A; // "HFSJ"
/// What this program writes on volumes without a journal.
pub const MOUNTED_BY_US: u32 = 0x4844_7276; // "HDrv"

/// Where the header keeps the location of the special files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialFile {
    Bitmap = 112,
    Extents = 192,
    Catalog = 272,
    Attributes = 352,
    /// Only for computers that cannot read the format when they start.
    Startup = 432,
}

#[derive(Clone)]
pub struct VolumeHeader {
    raw: [u8; VOLUME_HEADER_SIZE],
}

impl VolumeHeader {
    /// Checks that the bytes describe a plausible HFS+ volume on a device of `device_size` bytes.
    pub fn parse(b: &[u8], device_size: u64) -> Result<Self> {
        let raw: [u8; VOLUME_HEADER_SIZE] =
            b.try_into().map_err(|_| Error::corrupt("volume header has the wrong length"))?;
        let h = VolumeHeader { raw };
        match (h.signature(), be16(&raw, 2)) {
            (SIG_HFS_PLUS, 4) | (SIG_HFSX, 5) => {}
            (sig, ver) => return Err(Error::Corrupt(format!("no HFS+ volume header (signature {sig:04X}, version {ver})"))),
        }
        let bs = h.block_size();
        if !bs.is_power_of_two() || !(512..=1 << 24).contains(&bs) {
            return Err(Error::Corrupt(format!("impossible block size {bs}")));
        }
        if h.total_blocks() == 0 || h.volume_size() > device_size {
            return Err(Error::Corrupt(format!(
                "the volume claims {} bytes, but there are only {device_size}",
                h.volume_size()
            )));
        }
        if h.free_blocks() > h.total_blocks() {
            return Err(Error::corrupt("more free blocks than blocks"));
        }
        Ok(h)
    }

    pub fn raw(&self) -> &[u8; VOLUME_HEADER_SIZE] {
        &self.raw
    }
    pub fn signature(&self) -> u16 {
        be16(&self.raw, 0)
    }
    pub fn attributes(&self) -> u32 {
        be32(&self.raw, 4)
    }
    pub fn set_attributes(&mut self, v: u32) {
        put_be32(&mut self.raw, 4, v)
    }
    pub fn has(&self, attribute: u32) -> bool {
        self.attributes() & attribute != 0
    }
    pub fn last_mounted_version(&self) -> u32 {
        be32(&self.raw, 8)
    }
    pub fn set_last_mounted_version(&mut self, v: u32) {
        put_be32(&mut self.raw, 8, v)
    }
    pub fn journal_info_block(&self) -> u32 {
        be32(&self.raw, 12)
    }
    /// Unlike all other dates this one is in local time.
    pub fn create_date(&self) -> u32 {
        be32(&self.raw, 16)
    }
    pub fn set_modify_date(&mut self, v: u32) {
        put_be32(&mut self.raw, 20, v)
    }
    pub fn file_count(&self) -> u32 {
        be32(&self.raw, 32)
    }
    pub fn set_file_count(&mut self, v: u32) {
        put_be32(&mut self.raw, 32, v)
    }
    pub fn folder_count(&self) -> u32 {
        be32(&self.raw, 36)
    }
    pub fn set_folder_count(&mut self, v: u32) {
        put_be32(&mut self.raw, 36, v)
    }
    pub fn block_size(&self) -> u32 {
        be32(&self.raw, 40)
    }
    pub fn total_blocks(&self) -> u32 {
        be32(&self.raw, 44)
    }
    pub fn volume_size(&self) -> u64 {
        u64::from(self.block_size()) * u64::from(self.total_blocks())
    }
    pub fn free_blocks(&self) -> u32 {
        be32(&self.raw, 48)
    }
    pub fn set_free_blocks(&mut self, v: u32) {
        put_be32(&mut self.raw, 48, v)
    }
    pub fn next_allocation(&self) -> u32 {
        be32(&self.raw, 52)
    }
    pub fn set_next_allocation(&mut self, v: u32) {
        put_be32(&mut self.raw, 52, v)
    }
    pub fn next_catalog_id(&self) -> u32 {
        be32(&self.raw, 64)
    }
    pub fn set_next_catalog_id(&mut self, v: u32) {
        put_be32(&mut self.raw, 64, v)
    }
    pub fn bump_write_count(&mut self) {
        let v = be32(&self.raw, 68).wrapping_add(1);
        put_be32(&mut self.raw, 68, v)
    }
    pub fn fork(&self, f: SpecialFile) -> ForkData {
        let o = f as usize;
        ForkData::parse(&self.raw[o..o + FORK_SIZE])
    }
    pub fn set_fork(&mut self, f: SpecialFile, d: &ForkData) {
        let o = f as usize;
        d.write(&mut self.raw[o..o + FORK_SIZE])
    }
}

// ---------------------------------------------------------------------------------------
// Catalog records

pub const REC_FOLDER: u16 = 1;
pub const REC_FILE: u16 = 2;
pub const REC_FOLDER_THREAD: u16 = 3;
pub const REC_FILE_THREAD: u16 = 4;

pub const FOLDER_RECORD_SIZE: usize = 88;
pub const FILE_RECORD_SIZE: usize = 248;

pub const FLAG_LOCKED: u16 = 0x0001;
pub const FLAG_THREAD_EXISTS: u16 = 0x0002;
pub const FLAG_HAS_ATTRIBUTES: u16 = 0x0004;
/// One of the attributes has access rights in it.
pub const FLAG_HAS_RIGHTS: u16 = 0x0008;
pub const FLAG_HAS_FOLDER_COUNT: u16 = 0x0010;
pub const FLAG_HAS_LINK_CHAIN: u16 = 0x0020;

/// Owner "unknown": on a Mac, such files belong to whoever is looking at them.
pub const UNKNOWN_OWNER: u32 = 99;

pub const MODE_TYPE_MASK: u16 = 0o170000;
pub const MODE_DIR: u16 = 0o040000;
pub const MODE_FILE: u16 = 0o100000;
pub const MODE_SYMLINK: u16 = 0o120000;

pub const BSD_IMMUTABLE: u8 = 0x02;
pub const BSD_COMPRESSED: u8 = 0x20;

pub const FINDER_INVISIBLE: u16 = 0x4000;

pub const TYPE_HARD_LINK: u32 = 0x686C_6E6B; // "hlnk"
pub const CREATOR_HARD_LINK: u32 = 0x6866_732B; // "hfs+"
pub const TYPE_FOLDER_ALIAS: u32 = 0x6664_7270; // "fdrp"
pub const CREATOR_FOLDER_ALIAS: u32 = 0x4D41_4353; // "MACS"
pub const TYPE_SYMLINK: u32 = 0x736C_6E6B; // "slnk"
pub const CREATOR_SYMLINK: u32 = 0x7268_6170; // "rhap"

/// Folder that holds the contents of hard-linked files.
pub const PRIVATE_FILES: &str = "\0\0\0\0HFS+ Private Data";
/// Folder that holds hard-linked folders (Time Machine).
pub const PRIVATE_FOLDERS: &str = ".HFS+ Private Directory Data\r";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkKind {
    Data,
    Resource,
}

/// A file or folder record. Most fields sit at the same place in both.
#[derive(Clone, PartialEq, Eq)]
pub struct Record {
    raw: Vec<u8>,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} #{}", if self.is_folder() { "folder" } else { "file" }, self.id())
    }
}

impl Record {
    pub fn parse(b: &[u8]) -> Result<Self> {
        let len = match b.get(..2).map(|t| be16(t, 0)) {
            Some(REC_FOLDER) => FOLDER_RECORD_SIZE,
            Some(REC_FILE) => FILE_RECORD_SIZE,
            other => return Err(Error::Corrupt(format!("unexpected catalog record type {other:?}"))),
        };
        let raw = b.get(..len).ok_or_else(|| Error::corrupt("catalog record is cut off"))?.to_vec();
        Ok(Record { raw })
    }

    /// A new, empty item as macOS would create it.
    pub fn new(folder: bool, id: u32, now: u32) -> Self {
        let mut r = Record { raw: vec![0; if folder { FOLDER_RECORD_SIZE } else { FILE_RECORD_SIZE }] };
        put_be16(&mut r.raw, 0, if folder { REC_FOLDER } else { REC_FILE });
        r.set_flags(if folder { 0 } else { FLAG_THREAD_EXISTS });
        put_be32(&mut r.raw, 8, id);
        for o in [12, 16, 20, 24] {
            put_be32(&mut r.raw, o, now);
        }
        put_be32(&mut r.raw, 32, UNKNOWN_OWNER);
        put_be32(&mut r.raw, 36, UNKNOWN_OWNER);
        put_be16(&mut r.raw, 42, if folder { MODE_DIR | 0o755 } else { MODE_FILE | 0o644 });
        r.set_special(1);
        r
    }

    pub fn raw(&self) -> &[u8] {
        &self.raw
    }
    pub fn is_folder(&self) -> bool {
        be16(&self.raw, 0) == REC_FOLDER
    }
    pub fn flags(&self) -> u16 {
        be16(&self.raw, 2)
    }
    pub fn set_flags(&mut self, v: u16) {
        put_be16(&mut self.raw, 2, v)
    }
    /// Number of items in a folder.
    pub fn valence(&self) -> u32 {
        be32(&self.raw, 4)
    }
    pub fn set_valence(&mut self, v: u32) {
        put_be32(&mut self.raw, 4, v)
    }
    pub fn id(&self) -> u32 {
        be32(&self.raw, 8)
    }
    pub fn create_date(&self) -> u32 {
        be32(&self.raw, 12)
    }
    pub fn set_create_date(&mut self, v: u32) {
        put_be32(&mut self.raw, 12, v)
    }
    pub fn content_date(&self) -> u32 {
        be32(&self.raw, 16)
    }
    pub fn set_content_date(&mut self, v: u32) {
        put_be32(&mut self.raw, 16, v)
    }
    pub fn attribute_date(&self) -> u32 {
        be32(&self.raw, 20)
    }
    pub fn set_attribute_date(&mut self, v: u32) {
        put_be32(&mut self.raw, 20, v)
    }
    pub fn access_date(&self) -> u32 {
        be32(&self.raw, 24)
    }
    pub fn set_access_date(&mut self, v: u32) {
        put_be32(&mut self.raw, 24, v)
    }
    /// Previous link in a chain of hard links (shares its place with the owner).
    pub fn link_prev(&self) -> u32 {
        be32(&self.raw, 32)
    }
    pub fn set_link_prev(&mut self, v: u32) {
        put_be32(&mut self.raw, 32, v)
    }
    pub fn link_next(&self) -> u32 {
        be32(&self.raw, 36)
    }
    pub fn set_link_next(&mut self, v: u32) {
        put_be32(&mut self.raw, 36, v)
    }
    /// First link of the chain, only in the shared content of hard links.
    pub fn link_first(&self) -> u32 {
        be32(&self.raw, 4)
    }
    pub fn set_link_first(&mut self, v: u32) {
        put_be32(&mut self.raw, 4, v)
    }
    pub fn owner_flags(&self) -> u8 {
        self.raw[41]
    }
    pub fn set_owner_flags(&mut self, v: u8) {
        self.raw[41] = v
    }
    pub fn mode(&self) -> u16 {
        be16(&self.raw, 42)
    }
    pub fn set_mode(&mut self, v: u16) {
        put_be16(&mut self.raw, 42, v)
    }
    /// Link number for hard links, number of links for their shared content.
    pub fn special(&self) -> u32 {
        be32(&self.raw, 44)
    }
    pub fn set_special(&mut self, v: u32) {
        put_be32(&mut self.raw, 44, v)
    }
    pub fn finder_type(&self) -> u32 {
        be32(&self.raw, 48)
    }
    pub fn finder_creator(&self) -> u32 {
        be32(&self.raw, 52)
    }
    pub fn set_finder_type(&mut self, kind: u32, creator: u32) {
        put_be32(&mut self.raw, 48, kind);
        put_be32(&mut self.raw, 52, creator);
    }
    pub fn finder_flags(&self) -> u16 {
        be16(&self.raw, 56)
    }
    pub fn set_finder_flags(&mut self, v: u16) {
        put_be16(&mut self.raw, 56, v)
    }
    pub fn finder_info(&self) -> FinderInfo {
        std::array::from_fn(|i| self.raw[48 + i])
    }
    /// Number of subfolders, only kept if [`FLAG_HAS_FOLDER_COUNT`] is set.
    pub fn folder_count(&self) -> u32 {
        be32(&self.raw, 84)
    }
    pub fn set_folder_count(&mut self, v: u32) {
        put_be32(&mut self.raw, 84, v)
    }
    pub fn fork(&self, kind: ForkKind) -> ForkData {
        if self.is_folder() {
            return ForkData::default();
        }
        let o = fork_offset(kind);
        ForkData::parse(&self.raw[o..o + FORK_SIZE])
    }
    pub fn set_fork(&mut self, kind: ForkKind, d: &ForkData) {
        let o = fork_offset(kind);
        d.write(&mut self.raw[o..o + FORK_SIZE])
    }

    /// Size of the resource fork. macOS also puts the contents of compressed files there, but that is not one.
    pub fn resource_size(&self) -> u64 {
        if self.is_compressed() { 0 } else { self.fork(ForkKind::Resource).size }
    }

    pub fn is_hidden(&self) -> bool {
        self.finder_flags() & FINDER_INVISIBLE != 0
    }
    pub fn is_locked(&self) -> bool {
        self.owner_flags() & BSD_IMMUTABLE != 0 || (!self.is_folder() && self.flags() & FLAG_LOCKED != 0)
    }
    pub fn is_compressed(&self) -> bool {
        !self.is_folder() && self.owner_flags() & BSD_COMPRESSED != 0
    }
    pub fn is_symlink(&self) -> bool {
        !self.is_folder() && self.mode() & MODE_TYPE_MASK == MODE_SYMLINK
    }
    pub fn is_file_hard_link(&self) -> bool {
        !self.is_folder() && self.finder_type() == TYPE_HARD_LINK && self.finder_creator() == CREATOR_HARD_LINK
    }
    /// Time Machine links whole folders. Ordinary Finder aliases look similar but have no link chain.
    pub fn is_folder_hard_link(&self) -> bool {
        !self.is_folder()
            && self.finder_type() == TYPE_FOLDER_ALIAS
            && self.finder_creator() == CREATOR_FOLDER_ALIAS
            && self.flags() & FLAG_HAS_LINK_CHAIN != 0
    }
}

fn fork_offset(kind: ForkKind) -> usize {
    match kind {
        ForkKind::Data => 88,
        ForkKind::Resource => 168,
    }
}

/// Every item has a second record that leads from its number back to its folder and name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub folder: bool,
    pub parent: u32,
    pub name: Vec<u16>,
}

impl Thread {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 10 {
            return Err(Error::corrupt("thread record is cut off"));
        }
        let folder = match be16(b, 0) {
            REC_FOLDER_THREAD => true,
            REC_FILE_THREAD => false,
            t => return Err(Error::Corrupt(format!("expected a thread record, found type {t}"))),
        };
        let len = be16(b, 8) as usize;
        let name = b.get(10..10 + len * 2).ok_or_else(|| Error::corrupt("thread record is cut off"))?;
        Ok(Thread { folder, parent: be32(b, 4), name: name.chunks_exact(2).map(|c| be16(c, 0)).collect() })
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0u8; 10];
        put_be16(&mut out, 0, if self.folder { REC_FOLDER_THREAD } else { REC_FILE_THREAD });
        put_be32(&mut out, 4, self.parent);
        put_be16(&mut out, 8, self.name.len() as u16);
        out.extend(self.name.iter().flat_map(|c| c.to_be_bytes()));
        out
    }
}
