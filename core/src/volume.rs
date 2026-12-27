//! An opened HFS+ volume: finding files and folders and reading their contents.

use crate::btree::{AttrKey, BTree, CatalogKey, ExtentKey, ForkMap};
use crate::bytes::*;
use crate::cache::{MetaCache, PAGE};
use crate::decmpfs::Fork;
use crate::device::{BlockDevice, SameDisk};
use crate::error::{Error, Result};
use crate::format::*;
use crate::journal::Journal;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Memory for metadata pages per volume.
const CACHE_BYTES: usize = 48 * 1024 * 1024;

const JOURNAL_IN_VOLUME: u32 = 1;
const JOURNAL_NEEDS_INIT: u32 = 4;

/// Why a volume can only be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnly {
    /// Nobody asked for write access.
    Requested,
    /// It was unplugged while something was being written, and there is no journal to repair it.
    NotEjected,
    /// It has a journal that cannot be used, so pending changes may be missing.
    JournalUnusable,
    /// macOS found errors on it.
    MarkedDamaged,
    /// The main header is unreadable, the backup copy is in use.
    HeaderDamaged,
    /// Locked in software on the Mac.
    Locked,
    /// The journal is on a different drive.
    ExternalJournal,
    /// HFS+ inside an old HFS volume (Mac OS 8 and 9).
    OldWrapper,
    /// Files are individually encrypted.
    Protected,
    /// Writing failed earlier, so nothing more is written.
    WriteFailed,
    /// Writing to APFS was not switched on.
    Apfs,
    /// Something about an APFS volume needs more care than this program can give.
    ApfsSpecial,
    /// On an encrypted volume, it is not certain enough where everything belongs.
    Unconfirmed,
    /// The format from before 1998. This program only reads it.
    OldFormat,
    /// The same, and something in its list of files is damaged, so some of them may be missing.
    OldDamaged,
}

/// The journal as found on the volume.
pub(crate) enum JournalState {
    None,
    Ready(Journal),
    /// Freshly formatted, or changed by a system that ignores journals: must be set up before use.
    Stale { info_at: u64, base: u64, size: u64, init: bool },
}

pub struct Volume {
    pub(crate) dev: Arc<SameDisk>,
    /// Offset of the volume on its partition, not 0 only for wrapped volumes.
    pub(crate) base: u64,
    pub(crate) bs: u32,
    pub(crate) vh: VolumeHeader,
    pub(crate) cache: MetaCache,
    pub(crate) journal: JournalState,
    pub(crate) catalog: BTree,
    pub(crate) extents: BTree,
    pub(crate) attributes: Option<BTree>,
    pub(crate) bitmap: ForkMap,
    pub(crate) read_only: Option<ReadOnly>,
    pub(crate) private_files: Option<u32>,
    pub(crate) private_folders: Option<u32>,
    case_sensitive: bool,

    // State for writing, see modify.rs and space.rs.
    pub(crate) vh_changed: bool,
    /// The backup header must be updated because a special file moved or grew.
    pub(crate) special_changed: bool,
    /// Blocks freed since the last commit (start, end). Reusing them earlier could destroy
    /// files that come back after a power loss.
    pub(crate) freed: BTreeMap<u32, u32>,
    pub(crate) freed_now: Vec<Extent>,
    /// The volume is marked as "in use" on disk.
    pub(crate) in_use: bool,
    /// Places of the backup copies of the volume header.
    pub(crate) backups: Vec<u64>,
    /// Folder with Time Machine backups. Its contents are linked with each other.
    pub(crate) backup_folder: Option<u32>,
}

/// A file or folder with its place in the tree.
#[derive(Clone, Debug)]
pub struct Item {
    pub parent: u32,
    /// Name as stored on disk.
    pub name: Vec<u16>,
    pub rec: Record,
    /// For hard links: the link itself. `rec` is the shared content then.
    pub link: Option<Record>,
}

/// Reads the contents of one file without needing the volume.
#[derive(Clone)]
pub struct ForkReader {
    dev: Arc<dyn BlockDevice>,
    base: u64,
    bs: u32,
    pub map: ForkMap,
}

impl Fork for ForkReader {
    fn size(&self) -> u64 {
        self.map.size
    }
    fn read(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0usize;
        for (pos, len) in self.map.locate(self.bs, off, buf.len() as u64)? {
            self.dev.read_at(self.base + pos, &mut buf[done..done + len as usize])?;
            done += len as usize;
        }
        Ok(())
    }
}

struct JournalInfo {
    flags: u32,
    offset: u64,
    size: u64,
}

fn read_header(dev: &dyn BlockDevice, base: u64, len: u64) -> Result<(VolumeHeader, bool)> {
    let mut b = [0u8; VOLUME_HEADER_SIZE];
    let main = dev.read_at(base + VOLUME_HEADER_OFFSET, &mut b).map_err(Error::from).and_then(|_| VolumeHeader::parse(&b, len));
    let problem = match main {
        Ok(h) => return Ok((h, true)),
        Err(e) => e,
    };
    // The second to last sector holds a backup.
    let backup = len.checked_sub(1024).ok_or_else(|| Error::corrupt("the volume is too small"))?;
    if dev.read_at(base + backup, &mut b).is_ok()
        && let Ok(h) = VolumeHeader::parse(&b, len)
    {
        return Ok((h, false));
    }
    Err(problem)
}

impl Volume {
    /// Opens the volume on a partition. With `write` it becomes writable if that is safe,
    /// see [`Self::read_only`]. Without it, not a single byte is written.
    pub fn open(dev: Arc<dyn BlockDevice>, write: bool) -> Result<Self> {
        let mut b = [0u8; 512];
        dev.read_at(VOLUME_HEADER_OFFSET, &mut b)?;
        let (mut base, mut len) = (0u64, dev.size());
        if be16(&b, 0) == SIG_HFS_STANDARD {
            if be16(&b, 124) != SIG_HFS_PLUS {
                return Err(Error::Unsupported("this is the old HFS format from before 1998".into()));
            }
            let unit = u64::from(be32(&b, 20));
            base = u64::from(be16(&b, 28)) * 512 + u64::from(be16(&b, 126)) * unit;
            len = (u64::from(be16(&b, 128)) * unit).min(dev.size().saturating_sub(base));
        }
        // The header changes with every use.
        let dev = Arc::new(SameDisk::new(dev, &[(base + VOLUME_HEADER_OFFSET, VOLUME_HEADER_SIZE as u64)]));
        let (mut vh, header_ok) = read_header(&*dev, base, len)?;
        let mut read_only = if !write {
            Some(ReadOnly::Requested)
        } else if !header_ok {
            Some(ReadOnly::HeaderDamaged)
        } else if base != 0 {
            Some(ReadOnly::OldWrapper)
        } else if vh.has(ATTR_INCONSISTENT) {
            Some(ReadOnly::MarkedDamaged)
        } else if vh.has(ATTR_SOFTWARE_LOCK) {
            Some(ReadOnly::Locked)
        } else if vh.has(ATTR_CONTENT_PROTECTION) {
            Some(ReadOnly::Protected)
        } else {
            None
        };
        let mut cache = MetaCache::new(dev.clone(), CACHE_BYTES);
        let mut journal = JournalState::None;
        // Without a usable journal, only a clean eject guarantees that everything fits together.
        let mut consistent = vh.has(ATTR_UNMOUNTED);
        if vh.has(ATTR_JOURNALED) {
            let info_at = base + u64::from(vh.journal_info_block()) * u64::from(vh.block_size());
            let info = Self::journal_info(&*dev, info_at)?;
            let at = base.saturating_add(info.offset);
            if info.flags & JOURNAL_IN_VOLUME == 0 {
                read_only.get_or_insert(ReadOnly::ExternalJournal);
            } else if at.saturating_add(info.size) > dev.size() || info.size < 64 * 1024 {
                read_only.get_or_insert(ReadOnly::JournalUnusable);
            } else if info.flags & JOURNAL_NEEDS_INIT != 0 || vh.last_mounted_version() != MOUNTED_JOURNALED {
                let init = info.flags & JOURNAL_NEEDS_INIT != 0;
                journal = JournalState::Stale { info_at, base: at, size: info.size, init };
            } else {
                match Self::use_journal(&*dev, &mut cache, at, info.size, read_only.is_none()) {
                    Ok(j) => {
                        consistent = true;
                        if j.unit() > PAGE as u64 {
                            read_only.get_or_insert(ReadOnly::JournalUnusable);
                        }
                        journal = JournalState::Ready(j);
                    }
                    Err(Error::Io(e)) => return Err(e.into()),
                    Err(_) => {
                        read_only.get_or_insert(ReadOnly::JournalUnusable);
                    }
                }
                if header_ok {
                    cache.read(base + VOLUME_HEADER_OFFSET, &mut b)?;
                    vh = VolumeHeader::parse(&b, len)?;
                }
            }
        }
        if !consistent {
            read_only.get_or_insert(ReadOnly::NotEjected);
        }

        let bs = vh.block_size();
        cache.set_unit(write_unit(&*dev, bs, &journal));
        let extents = BTree::open(&mut cache, base, bs, ForkMap::new(&vh.fork(SpecialFile::Extents))?)?;
        let map = complete_map(&extents, &mut cache, ID_CATALOG, ForkKind::Data, &vh.fork(SpecialFile::Catalog))?;
        let catalog = BTree::open(&mut cache, base, bs, map)?;
        let map = complete_map(&extents, &mut cache, ID_ATTRIBUTES, ForkKind::Data, &vh.fork(SpecialFile::Attributes))?;
        let attributes = if map.size == 0 { None } else { Some(BTree::open(&mut cache, base, bs, map)?) };
        let bitmap = complete_map(&extents, &mut cache, ID_BITMAP, ForkKind::Data, &vh.fork(SpecialFile::Bitmap))?;
        if bitmap.size < u64::from(vh.total_blocks()).div_ceil(8) {
            return Err(Error::corrupt("the free space map is too small"));
        }
        let case_sensitive = vh.signature() == SIG_HFSX && catalog.is_binary();
        let mut v = Volume {
            dev,
            base,
            bs,
            vh,
            cache,
            journal,
            catalog,
            extents,
            attributes,
            bitmap,
            read_only,
            private_files: None,
            private_folders: None,
            case_sensitive,
            vh_changed: false,
            special_changed: false,
            freed: BTreeMap::new(),
            freed_now: Vec::new(),
            in_use: false,
            backups: Vec::new(),
            backup_folder: None,
        };
        if v.item(ID_ROOT)?.is_none() {
            return Err(Error::corrupt("the top folder is missing"));
        }
        let folder = |i: Option<Item>| i.filter(|i| i.rec.is_folder()).map(|i| i.rec.id());
        v.private_files = folder(v.find_text(ID_ROOT, PRIVATE_FILES)?);
        v.private_folders = folder(v.find_text(ID_ROOT, PRIVATE_FOLDERS)?);
        v.backup_folder = folder(v.find_text(ID_ROOT, "Backups.backupdb")?);
        // The backup header sits at the end of the partition. If the volume is smaller than
        // that, newer versions of macOS keep another one at the end of the volume.
        for at in [len.saturating_sub(1024), v.vh.volume_size().saturating_sub(1024)] {
            let known = v.backups.contains(&at) || at <= VOLUME_HEADER_OFFSET;
            if !known && v.dev.read_at(base + at, &mut b).is_ok() && VolumeHeader::parse(&b, len).is_ok() {
                v.backups.push(at);
            }
        }
        Ok(v)
    }

    fn journal_info(dev: &dyn BlockDevice, at: u64) -> Result<JournalInfo> {
        let mut b = [0u8; 52];
        dev.read_at(at, &mut b)?;
        Ok(JournalInfo { flags: be32(&b, 0), offset: be64(&b, 36), size: be64(&b, 44) })
    }

    /// Applies changes that are still waiting in the journal: on disk if we may write,
    /// otherwise only in memory.
    fn use_journal(dev: &dyn BlockDevice, cache: &mut MetaCache, at: u64, size: u64, write: bool) -> Result<Journal> {
        let mut j = Journal::load(dev, at, size)?;
        let pending = j.pending(dev)?;
        if pending.damaged || !write {
            j.replay(dev, &pending, |off, data| cache.overlay(off, data))?;
            if pending.damaged {
                return Err(Error::corrupt("the journal is damaged"));
            }
        } else if !j.is_empty() {
            j.replay(dev, &pending, |off, data| Ok(dev.write_at(off, data)?))?;
            dev.flush()?;
            j.mark_replayed(dev, &pending)?;
        }
        Ok(j)
    }

    pub(crate) fn clear_journal_init_flag(dev: &dyn BlockDevice, info_at: u64) -> Result<()> {
        let mut b = [0u8; 4];
        dev.read_at(info_at, &mut b)?;
        dev.write_at(info_at, &(be32(&b, 0) & !JOURNAL_NEEDS_INIT).to_be_bytes())?;
        Ok(())
    }

    // ---- about the volume ----

    /// `None` if the volume can be written to.
    pub fn read_only(&self) -> Option<ReadOnly> {
        self.read_only
    }
    pub fn header(&self) -> &VolumeHeader {
        &self.vh
    }
    pub fn block_size(&self) -> u32 {
        self.bs
    }
    pub fn is_case_sensitive(&self) -> bool {
        self.case_sensitive
    }
    pub fn is_journaled(&self) -> bool {
        self.vh.has(ATTR_JOURNALED)
    }
    pub fn free_bytes(&self) -> u64 {
        u64::from(self.vh.free_blocks()) * u64::from(self.bs)
    }
    /// Name of the volume: it is the name of the top folder.
    pub fn label(&mut self) -> Result<Vec<u16>> {
        Ok(self.thread(ID_ROOT)?.map(|t| t.name).unwrap_or_default())
    }

    // ---- finding things ----

    pub(crate) fn key(&self, parent: u32, name: &[u16]) -> CatalogKey {
        CatalogKey::new(parent, name, self.case_sensitive)
    }

    pub(crate) fn thread(&mut self, id: u32) -> Result<Option<Thread>> {
        self.catalog.get(&mut self.cache, &CatalogKey::thread(id))?.map(|d| Thread::parse(&d)).transpose()
    }

    /// Looks up a name (as stored on disk) in a folder. Links are not followed.
    pub fn find(&mut self, parent: u32, name: &[u16]) -> Result<Option<Item>> {
        if name.is_empty() || name.len() > crate::names::MAX_NAME {
            return Ok(None);
        }
        let key = self.key(parent, name);
        let Some((raw_key, data)) = self.catalog.get_with_key(&mut self.cache, &key)? else { return Ok(None) };
        let (parent, name) = CatalogKey::parse(&raw_key)?;
        Ok(Some(Item { parent, name, rec: Record::parse(&data)?, link: None }))
    }

    pub fn find_text(&mut self, parent: u32, name: &str) -> Result<Option<Item>> {
        self.find(parent, &name.encode_utf16().collect::<Vec<_>>())
    }

    /// Looks up a file or folder by its number.
    pub fn item(&mut self, id: u32) -> Result<Option<Item>> {
        match self.thread(id)? {
            Some(t) => Ok(self.find(t.parent, &t.name)?.filter(|i| i.rec.id() == id)),
            None => Ok(None),
        }
    }

    /// All items in a folder in the order of the catalog. Links are not followed.
    pub fn children(&mut self, folder: u32) -> Result<Vec<Item>> {
        let mut out = Vec::new();
        self.catalog.scan(&mut self.cache, &CatalogKey::thread(folder), |k, data| {
            let (parent, name) = CatalogKey::parse(k)?;
            if parent != folder {
                return Ok(false);
            }
            if !name.is_empty() {
                // One unreadable entry must not hide the rest of the folder, but it must not be missing without
                // a word either. No real file has the number 0.
                let rec = Record::parse(data).unwrap_or_else(|_| Record::new(false, 0, 0));
                out.push(Item { parent, name, rec, link: None });
            }
            Ok(true)
        })?;
        Ok(out)
    }

    /// Replaces a hard link by the file or folder it stands for.
    pub fn follow_hard_link(&mut self, item: Item) -> Result<Item> {
        let (dir, name) = if item.rec.is_file_hard_link() {
            (self.private_files, format!("iNode{}", item.rec.special()))
        } else if item.rec.is_folder_hard_link() {
            (self.private_folders, format!("dir_{}", item.rec.special()))
        } else {
            return Ok(item);
        };
        let Some(dir) = dir else { return Ok(item) };
        match self.find_text(dir, &name)? {
            Some(target) => Ok(Item { rec: target.rec, link: Some(item.rec), ..item }),
            // Otherwise it would look like an empty file.
            None => Err(Error::corrupt("a hard link leads nowhere")),
        }
    }

    /// Folders and files HFS+ keeps for itself. macOS does not show them either.
    pub fn is_internal(&self, item: &Item) -> bool {
        if item.parent != ID_ROOT {
            return false;
        }
        let id = item.rec.id();
        if item.rec.is_folder() {
            return Some(id) == self.private_files || Some(id) == self.private_folders;
        }
        let is = |s: &str| item.name.iter().copied().eq(s.encode_utf16());
        is(".journal") || is(".journal_info_block")
    }

    // ---- contents ----

    pub(crate) fn map(&mut self, id: u32, kind: ForkKind, d: &ForkData) -> Result<ForkMap> {
        complete_map(&self.extents, &mut self.cache, id, kind, d)
    }

    /// A reader for the contents of a file that works independently of this volume.
    pub fn reader(&mut self, rec: &Record, kind: ForkKind) -> Result<ForkReader> {
        let map = self.map(rec.id(), kind, &rec.fork(kind))?;
        Ok(ForkReader { dev: self.dev.clone(), base: self.base, bs: self.bs, map })
    }

    /// Reads a small file completely. Uses the metadata cache, because macOS puts the targets
    /// of symbolic links into the journal.
    pub fn read_small(&mut self, rec: &Record, limit: u64) -> Result<Vec<u8>> {
        let map = self.map(rec.id(), ForkKind::Data, &rec.fork(ForkKind::Data))?;
        let mut out = vec![0u8; map.size.min(limit) as usize];
        let mut done = 0;
        for (pos, len) in map.locate(self.bs, 0, out.len() as u64)? {
            self.cache.read(self.base + pos, &mut out[done..done + len as usize])?;
            done += len as usize;
        }
        Ok(out)
    }

    /// Value of an extended attribute, if it is small enough to be stored inline.
    pub fn attribute(&mut self, id: u32, name: &str) -> Result<Option<Vec<u8>>> {
        const INLINE: u32 = 0x10;
        let Some(t) = &self.attributes else { return Ok(None) };
        let Some(d) = t.get(&mut self.cache, &AttrKey::new(id, name))? else { return Ok(None) };
        if d.len() < 16 || be32(&d, 0) != INLINE {
            return Ok(None);
        }
        let len = be32(&d, 12) as usize;
        let value = d.get(16..16usize.saturating_add(len)).ok_or_else(|| Error::corrupt("attribute is cut off"))?;
        Ok(Some(value.to_vec()))
    }
}

/// Size of the pieces in which metadata is written. Never less than a block belongs to one
/// owner, and the journal has its own smallest unit.
pub(crate) fn write_unit(dev: &dyn BlockDevice, block_size: u32, journal: &JournalState) -> usize {
    let journal = if let JournalState::Ready(j) = journal { j.unit() } else { 0 };
    u64::from(block_size.max(dev.sector_size())).max(journal).min(PAGE as u64) as usize
}

/// Collects all pieces of a file. Up to eight are in its record, the rest in the extents tree.
fn complete_map(extents: &BTree, cache: &mut MetaCache, id: u32, kind: ForkKind, d: &ForkData) -> Result<ForkMap> {
    let mut m = ForkMap::new(d)?;
    if m.runs.len() < EXTENTS_PER_RECORD || m.mapped() >= d.blocks {
        return Ok(m);
    }
    let from = ExtentKey { kind, file: id, at: m.mapped() };
    extents.scan(cache, &from, |k, v| {
        let k = ExtentKey::parse(k)?;
        if k.file != id || k.kind != kind || k.at != m.mapped() || v.len() < EXTENT_RECORD_SIZE {
            return Ok(false);
        }
        for e in parse_extents(v).into_iter().take_while(|e| e.count != 0) {
            m.push_raw(e)?;
        }
        Ok(m.mapped() < d.blocks)
    })?;
    Ok(m)
}
