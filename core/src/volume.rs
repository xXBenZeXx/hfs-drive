//! An opened HFS+ volume: finding files and folders and reading their contents.

use crate::btree::{AttrKey, BTree, CatalogKey, ExtentKey, ForkMap, Node, expected_blocks};
use crate::bytes::*;
use crate::cache::{MetaCache, PAGE};
use crate::decmpfs::Fork;
use crate::device::{BlockDevice, SameDisk};
use crate::error::{Error, Result};
use crate::format::*;
use crate::journal::Journal;
use crate::pieces::Pieces;
use crate::rescue::{Ask, LOST, MOST_ALARMS, Rescue, Searching, Trouble, Troubles};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// Memory for metadata pages per volume.
const CACHE_BYTES: usize = 48 * 1024 * 1024;

const JOURNAL_IN_VOLUME: u32 = 1;
const JOURNAL_ON_OTHER_DISK: u32 = 2;
const JOURNAL_NEEDS_INIT: u32 = 4;

/// Why a volume can only be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnly {
    /// Nobody asked for write access.
    Requested,
    /// It was unplugged while something was being written, and there is no journal to repair it.
    NotEjected,
    /// It has a journal that cannot be used. Nothing should have been waiting in it.
    JournalUnusable,
    /// The place for the last changes cannot be read, so this is how the volume was before them.
    ChangesLost,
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
    /// The list of files is damaged, and some of them could be missing. Everything that is left of it can be read.
    ListDamaged,
}

/// The journal as found on the volume.
pub(crate) enum JournalState {
    None,
    Ready(Journal),
    /// It cannot be read, or contradicts itself.
    Unusable,
    /// It is on another drive.
    Elsewhere,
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
    /// Why nothing at all can be written.
    pub(crate) read_only: Option<ReadOnly>,
    /// The list of files turned out to be damaged. Files that were open before still get their contents, and nothing else
    /// is changed.
    pub(crate) damage: Option<ReadOnly>,
    /// The next Mac will know about it.
    pub(crate) is_announced: bool,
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
    /// Nobody knows for sure which blocks are free, so writing anything could destroy other files.
    pub(crate) is_space_wrong: bool,
    /// The volume is marked as "in use" on disk.
    pub(crate) in_use: bool,
    /// Places of the backup copies of the volume header.
    pub(crate) backups: Vec<u64>,
    /// Folder with Time Machine backups. Its contents are linked with each other.
    pub(crate) backup_folder: Option<u32>,

    /// Something in the lists could not be read, see [`Self::begin_search`].
    trouble: Troubles,
    rescue: Option<Rescue>,
    /// What is left of the list of pieces, if it is damaged. Files that have changed since then are not in it any more.
    pub(crate) pieces: Option<Pieces>,
    pub(crate) changed_since: HashSet<u32>,
    /// How often the list of pieces was changed.
    pub(crate) changes_to_pieces: u64,
    /// The header is not older than the lists.
    is_up_to_date: bool,
    /// How often there was trouble without any damage.
    false_alarms: u32,
}

/// Everything that is needed to look for what is left of damaged lists.
pub(crate) struct Search {
    files: Option<(Trouble, BTree)>,
    pieces: Option<(Trouble, BTree)>,
    case_sensitive: bool,
    /// The first number that no file or folder has ever had.
    unused: u32,
    blocks: u32,
    dev: Arc<SameDisk>,
    header_at: u64,
}

/// What a search has found. Nothing means that the list is in order.
pub(crate) struct Found {
    pub files: Option<Rescue>,
    pub pieces: Option<Pieces>,
}

/// If the disk only had no answer for a moment, a complete list is in order.
fn is_damage(trouble: Trouble, is_complete: bool, has_bad_places: bool) -> bool {
    trouble == Trouble::Damage || !is_complete || has_bad_places
}

pub(crate) fn disk_answers(dev: &dyn BlockDevice, header_at: u64) -> bool {
    dev.read_at(header_at, &mut [0; VOLUME_HEADER_SIZE]).is_ok()
}

impl Search {
    /// Fails if the disk does not answer.
    pub fn run(&self, cache: &mut MetaCache, searching: &Searching) -> Result<Found> {
        let ask = Ask { answers: &|| disk_answers(&*self.dev, self.header_at), searching };
        let mut found = Found { files: None, pieces: None };
        if let Some((trouble, tree)) = &self.files {
            let r = Rescue::new(tree, cache, self.case_sensitive, self.unused, &ask)?;
            found.files = Some(r).filter(|r| is_damage(*trouble, r.is_complete, r.has_bad_places));
        }
        if let Some((trouble, tree)) = &self.pieces {
            let p = Pieces::new(tree, cache, self.blocks, self.unused, &ask)?;
            found.pieces = Some(p).filter(|p| is_damage(*trouble, p.is_complete, p.has_bad_places));
        }
        Ok(found)
    }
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

impl Item {
    /// A folder of which only the number is known.
    pub(crate) fn folder(id: u32) -> Item {
        Item { parent: 0, name: Vec::new(), rec: Record::new(true, id, 0), link: None }
    }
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
    let read = |at: u64| {
        let mut b = [0u8; VOLUME_HEADER_SIZE];
        dev.read_at(base + at, &mut b)?;
        VolumeHeader::parse(&b, len)
    };
    let problem = match read(VOLUME_HEADER_OFFSET) {
        Ok(h) => return Ok((h, true)),
        Err(e) => e,
    };
    // The second to last sector holds a backup.
    let backup = len.checked_sub(1024).ok_or_else(|| Error::corrupt("the volume is too small"))?;
    let copy = read(backup);
    // The backup does not know what happened last. So if the disk only had trouble for a moment, the first one is better.
    for _ in 0..if let Error::Io(_) = problem { 2 } else { 0 } {
        if let Ok(h) = read(VOLUME_HEADER_OFFSET) {
            return Ok((h, true));
        }
    }
    copy.map(|h| (h, false)).map_err(|_| problem)
}

/// The first number that no file or folder has ever had, if anybody knows that.
fn unused_number(vh: &VolumeHeader, is_up_to_date: bool) -> u32 {
    if is_up_to_date && !vh.has(ATTR_IDS_REUSED) { vh.next_catalog_id() } else { u32::MAX }
}

/// Tries something twice, because some disks only have trouble for a moment. Nothing if it is on a bad place. It fails if the
/// whole disk does not answer, or for any other reason.
pub(crate) fn on_good_place<T>(answers: &dyn Fn() -> Result<()>, mut read: impl FnMut() -> Result<T>) -> Result<Option<T>> {
    for _ in 0..2 {
        match read() {
            Err(Error::Io(_)) => answers()?,
            r => return r.map(Some),
        }
    }
    Ok(None)
}

/// What became of the changes that were waiting in a journal.
enum Replay {
    /// They count, and new ones can follow.
    Done(Journal),
    /// They count, but the disk does not let anybody write them to their places.
    NotWritten,
    /// Some of them are lost.
    Incomplete,
    /// Nobody can tell whether there were any.
    Unknown,
}

impl Volume {
    /// Opens the volume on a partition. With `write` it becomes writable if that is safe,
    /// see [`Self::read_only`]. Without it, not a single byte is written.
    pub fn open(dev: Arc<dyn BlockDevice>, write: bool) -> Result<Self> {
        Volume::open_with(dev, write, &Searching::default())
    }

    /// The same for somebody who wants to know whether it takes longer, because the list of files is damaged.
    pub fn open_with(dev: Arc<dyn BlockDevice>, write: bool, searching: &Searching) -> Result<Self> {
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
        let mark = |vh: &VolumeHeader| {
            let all = [
                (ATTR_INCONSISTENT, ReadOnly::MarkedDamaged),
                (ATTR_SOFTWARE_LOCK, ReadOnly::Locked),
                (ATTR_CONTENT_PROTECTION, ReadOnly::Protected),
            ];
            all.into_iter().find(|(a, _)| vh.has(*a)).map(|(_, reason)| reason)
        };
        let mut read_only = if !write {
            Some(ReadOnly::Requested)
        } else if !header_ok {
            Some(ReadOnly::HeaderDamaged)
        } else if base != 0 {
            Some(ReadOnly::OldWrapper)
        } else {
            mark(&vh)
        };
        let answers = || read_header(&*dev, base, len).map(|_| ());
        let mut cache = MetaCache::new(dev.clone(), CACHE_BYTES);
        let mut journal = JournalState::None;
        // Without a usable journal, only a clean eject guarantees that everything fits together. The backup of the header
        // does not say what happened last, neither about that nor about the journal.
        let is_clean = header_ok && vh.has(ATTR_UNMOUNTED);
        let uses_journal = !header_ok || vh.last_mounted_version() == MOUNTED_JOURNALED;
        let mut consistent = is_clean;
        if vh.has(ATTR_JOURNALED) {
            let info_at = base + u64::from(vh.journal_info_block()) * u64::from(vh.block_size());
            let info = on_good_place(&answers, || Self::journal_info(&*dev, info_at))?;
            let is_possible = |i: &JournalInfo| {
                let end = base.saturating_add(i.offset).saturating_add(i.size);
                i.flags & JOURNAL_IN_VOLUME != 0 && end <= dev.size() && i.size >= 64 * 1024
            };
            let mut is_lost = false;
            match info {
                Some(i) if i.flags & !JOURNAL_NEEDS_INIT == JOURNAL_ON_OTHER_DISK => {
                    read_only.get_or_insert(ReadOnly::ExternalJournal);
                    journal = JournalState::Elsewhere;
                }
                Some(i) if is_possible(&i) => {
                    let (at, init) = (base + i.offset, i.flags & JOURNAL_NEEDS_INIT != 0);
                    if init || !uses_journal {
                        journal = JournalState::Stale { info_at, base: at, size: i.size, init };
                    } else {
                        let mut newer = [0; VOLUME_HEADER_SIZE];
                        let header = (base + VOLUME_HEADER_OFFSET, &mut newer);
                        let changes = Self::use_journal(&*dev, &mut cache, (at, i.size), header, read_only.is_none(), &answers)?;
                        // The header is one of the things that change all the time. A damaged one can be in order again now.
                        if let Ok(newer) = VolumeHeader::parse(&newer, len) {
                            vh = newer;
                            read_only = read_only.or_else(|| mark(&vh));
                        }
                        match changes {
                            Replay::Done(j) => {
                                consistent = true;
                                if j.unit() > PAGE as u64 {
                                    read_only.get_or_insert(ReadOnly::JournalUnusable);
                                }
                                journal = JournalState::Ready(j);
                            }
                            Replay::NotWritten => (consistent, read_only) = (true, Some(ReadOnly::WriteFailed)),
                            Replay::Incomplete => (journal, is_lost) = (JournalState::Unusable, true),
                            Replay::Unknown => journal = JournalState::Unusable,
                        }
                    }
                }
                _ => journal = JournalState::Unusable,
            }
            if let JournalState::Unusable | JournalState::Elsewhere = journal {
                if is_lost || !is_clean {
                    // Whatever else there is, this is what everybody has to know.
                    read_only = Some(ReadOnly::ChangesLost);
                }
                read_only.get_or_insert(ReadOnly::JournalUnusable);
            }
        }
        if !consistent {
            read_only.get_or_insert(ReadOnly::NotEjected);
        }
        if read_only.is_none() && on_good_place(&answers, || cache.read(base + VOLUME_HEADER_OFFSET, &mut b))?.is_none() {
            // It could be read alone, but something next to it is on a bad place, and both are written together.
            read_only = Some(ReadOnly::HeaderDamaged);
        }
        let is_up_to_date = header_ok && consistent && read_only != Some(ReadOnly::ChangesLost);

        let bs = vh.block_size();
        cache.set_unit(write_unit(&*dev, bs, &journal));
        // Without its lists, the volume is still worth something, as long as there are files that can be found.
        let open_tree = |cache: &mut MetaCache, map: &ForkMap| {
            let tree = on_good_place(&answers, || BTree::open(cache, base, bs, map.clone()));
            tree.and_then(|t| t.ok_or_else(|| Error::corrupt("the start of a list cannot be read")))
        };
        let mut is_damaged = false;
        let mut or = |r: Result<BTree>, map: &ForkMap| match r {
            // The disk does not answer at all.
            Err(Error::Io(e)) => Err(Error::Io(e)),
            Ok(t) => Ok(t),
            Err(_) => {
                is_damaged = true;
                Ok(BTree::unusable(base, bs, map.clone()))
            }
        };
        let map = ForkMap::new(&vh.fork(SpecialFile::Extents))?;
        let extents = or(open_tree(&mut cache, &map), &map)?;
        // These lists can be in many pieces themselves.
        let (mut pieces, mut trouble) = (None, Troubles::NONE);
        let mut map_of = |cache: &mut MetaCache, id: u32, file: SpecialFile| {
            let fork = vh.fork(file);
            let map = listed_map(&extents, cache, id, ForkKind::Data, &fork).and_then(|(m, fits)| match fits && m.is_complete() {
                true => Ok(m),
                false => Err(Error::corrupt("pieces of a list are missing")),
            });
            if map.is_ok() {
                return map;
            }
            trouble.pieces.note(&map);
            if pieces.is_none() {
                let ask = Ask { answers: &|| answers().is_ok(), searching };
                pieces = Some(Pieces::new(&extents, cache, vh.total_blocks(), unused_number(&vh, is_up_to_date), &ask)?);
            }
            pieces.as_ref().map_or_else(|| ForkMap::new(&fork), |p| Ok(p.map(id, ForkKind::Data, &fork).0))
        };
        let map = map_of(&mut cache, ID_ATTRIBUTES, SpecialFile::Attributes)?;
        let attributes = if map.size > 0 { Some(or(open_tree(&mut cache, &map), &map)?) } else { None };
        let bitmap = map_of(&mut cache, ID_BITMAP, SpecialFile::Bitmap)?;
        if is_damaged || !bitmap.is_complete() || bitmap.size < u64::from(vh.total_blocks()).div_ceil(8) {
            read_only.get_or_insert(ReadOnly::MarkedDamaged);
        }
        let map = map_of(&mut cache, ID_CATALOG, SpecialFile::Catalog)?;
        let pieces = pieces.filter(|p| is_damage(trouble.pieces, p.is_complete, p.has_bad_places));
        trouble = Troubles::NONE;
        if !map.is_complete() {
            trouble.files = Trouble::Damage;
        }
        let catalog = match open_tree(&mut cache, &map) {
            Ok(t) => t,
            Err(Error::Io(e)) => return Err(e.into()),
            Err(e) => {
                trouble.files = Trouble::Damage;
                cache.remember_bad_pages(true);
                let catalog = BTree::without_header(&mut cache, base, bs, map, vh.signature() == SIG_HFSX);
                cache.remember_bad_pages(false);
                catalog.ok_or(e)?
            }
        };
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
            damage: None,
            is_announced: false,
            private_files: None,
            private_folders: None,
            case_sensitive,
            vh_changed: false,
            special_changed: false,
            freed: BTreeMap::new(),
            freed_now: Vec::new(),
            is_space_wrong: false,
            in_use: false,
            backups: Vec::new(),
            backup_folder: None,
            trouble,
            rescue: None,
            pieces: None,
            changed_since: HashSet::new(),
            changes_to_pieces: 0,
            is_up_to_date,
            false_alarms: 0,
        };
        if pieces.is_some() {
            v.use_found(Found { files: None, pieces });
        }
        let mut found = v.find_usual_folders();
        let trouble = v.take_trouble();
        if trouble != Troubles::NONE {
            if let Some(search) = v.begin_search(trouble)
                && let Ok(rest) = search.run(&mut v.cache, searching)
            {
                v.use_found(rest);
            }
            found = v.find_usual_folders();
        }
        found?;
        // The backup header sits at the end of the partition. If the volume is smaller than
        // that, newer versions of macOS keep another one at the end of the volume.
        for at in [len.saturating_sub(1024), v.vh.volume_size().saturating_sub(1024)] {
            let known = v.backups.contains(&at) || at <= VOLUME_HEADER_OFFSET;
            // Some disks only have trouble for a moment, and then it would not get any changes from now on.
            let is_read = !known && (0..2).any(|_| v.dev.read_at(base + at, &mut b).is_ok());
            if is_read && VolumeHeader::parse(&b, len).is_ok() {
                v.backups.push(at);
            }
        }
        Ok(v)
    }

    fn find_usual_folders(&mut self) -> Result<()> {
        if self.item(ID_ROOT)?.is_none() {
            return self.noted(Err(Error::corrupt("the top folder is missing")));
        }
        let folder = |i: Option<Item>| i.filter(|i| i.rec.is_folder()).map(|i| i.rec.id());
        self.private_files = folder(self.find_text(ID_ROOT, PRIVATE_FILES)?);
        self.private_folders = folder(self.find_text(ID_ROOT, PRIVATE_FOLDERS)?);
        self.backup_folder = folder(self.find_text(ID_ROOT, "Backups.backupdb")?);
        Ok(())
    }

    fn journal_info(dev: &dyn BlockDevice, at: u64) -> Result<JournalInfo> {
        let mut b = [0u8; 52];
        dev.read_at(at, &mut b)?;
        Ok(JournalInfo { flags: be32(&b, 0), offset: be64(&b, 36), size: be64(&b, 44) })
    }

    /// Applies changes that are still waiting in the journal: on disk if we may write,
    /// otherwise only in memory. If a part of it is bad, those in front of that part still count. If the header of the volume
    /// changes, its new contents are put into `header`, because the disk may have no answer when somebody asks for them again.
    fn use_journal(
        dev: &dyn BlockDevice,
        cache: &mut MetaCache,
        (at, size): (u64, u64),
        header: (u64, &mut [u8; VOLUME_HEADER_SIZE]),
        write: bool,
        answers: &dyn Fn() -> Result<()>,
    ) -> Result<Replay> {
        let mut j = match on_good_place(answers, || Journal::load(dev, at, size)) {
            Ok(Some(j)) => j,
            Ok(None) | Err(Error::Corrupt(_)) => return Ok(Replay::Unknown),
            Err(e) => return Err(e),
        };
        let mut pending = j.pending(dev);
        if let Some(Error::Io(_)) = pending.problem {
            answers()?;
            pending = j.pending(dev);
        }
        pending.apply(|off, data| {
            let new = header.0.checked_sub(off).and_then(|from| data.get(from as usize..)?.first_chunk());
            new.into_iter().for_each(|new| *header.1 = *new);
            Ok(())
        })?;
        // Whatever goes wrong, it does no harm to apply the changes again.
        let twice = |f: &mut dyn FnMut() -> Result<()>| match f() {
            Err(_) => answers().map(|()| f()),
            r => Ok(r),
        };
        if write && pending.problem.is_none() {
            let written = twice(&mut || {
                if !j.is_empty() {
                    pending.apply(|off, data| Ok(dev.write_at(off, data)?))?;
                    dev.flush()?;
                    j.mark_replayed(dev, &pending)?;
                }
                Ok(())
            });
            if written?.is_ok() {
                return Ok(Replay::Done(j));
            }
        }
        for _ in 0..2 {
            let mut has_all = true;
            cache.begin_overlay();
            pending.apply(|off, data| match cache.overlay(off, data) {
                // This change is there. Whoever needs what is around it finds out that this cannot be read.
                Err(Error::Io(_)) => {
                    has_all = false;
                    Ok(())
                }
                r => r,
            })?;
            if has_all {
                break;
            }
            answers()?;
        }
        Ok(match pending.problem {
            Some(_) => Replay::Incomplete,
            None if write => Replay::NotWritten,
            None => Replay::Done(j),
        })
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
        self.read_only.or(self.damage)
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
        if let Some(t) = self.thread(ID_ROOT)? {
            return Ok(t.name);
        }
        // The other record of the top folder has it as well.
        let list = if self.is_rescued() { self.list(ID_ROOT_PARENT)?.0 } else { Vec::new() };
        Ok(list.into_iter().find(|i| i.rec.id() == ID_ROOT).map(|i| i.name).unwrap_or_default())
    }

    /// Whether the disk is there. If it is not, an error says nothing about the place that somebody wanted to read.
    pub(crate) fn has_answer(&self) -> bool {
        disk_answers(&*self.dev, self.base + VOLUME_HEADER_OFFSET)
    }

    // ---- when the list of files is damaged ----

    fn noted<T>(&mut self, r: Result<T>) -> Result<T> {
        if self.rescue.is_none() {
            self.trouble.files.note(&r);
        }
        r
    }

    pub(crate) fn has_trouble(&self) -> bool {
        self.trouble != Troubles::NONE
    }

    /// What went wrong in the lists since the last call.
    pub(crate) fn take_trouble(&mut self) -> Troubles {
        std::mem::replace(&mut self.trouble, Troubles::NONE)
    }

    pub(crate) fn is_rescued(&self) -> bool {
        self.rescue.is_some()
    }

    /// What was left of damaged lists, for the log.
    pub(crate) fn damage(&self) -> Option<String> {
        let all = [self.rescue.as_ref().map(|r| &*r.summary), self.pieces.as_ref().map(|p| &*p.summary)];
        let all: Vec<&str> = all.into_iter().flatten().collect();
        (!all.is_empty()).then(|| all.join("; "))
    }

    /// The leaves that are left of a damaged list of files, in the order in which they are on the disk, and all items without
    /// a proper record in them. Files that have the number 0 there only have a name.
    pub(crate) fn rest_of_files(&self) -> Option<(Vec<u32>, Vec<Item>)> {
        self.rescue.as_ref().map(|r| r.rest(&self.catalog))
    }

    /// One of the leaves of the list of files.
    pub(crate) fn leaf_of_files(&mut self, num: u32) -> Result<Node> {
        match &self.rescue {
            Some(r) => r.node(&self.catalog, &mut self.cache, num),
            None => self.catalog.read_node(&mut self.cache, num),
        }
    }

    /// If something in the lists could not be read, this prepares the search for everything that is left. Nothing if somebody
    /// has done that already, or if it makes no sense.
    pub(crate) fn begin_search(&self, trouble: Troubles) -> Option<Search> {
        let (dev, header_at) = (self.dev.clone(), self.base + VOLUME_HEADER_OFFSET);
        let is_needed = |t: Trouble| match t {
            Trouble::None => false,
            // If the disk is gone, nothing is damaged. Some disks also only have trouble for a moment, again and again.
            Trouble::NoAnswer => self.false_alarms < MOST_ALARMS && disk_answers(&*dev, header_at),
            Trouble::Damage => true,
        };
        let files = (self.rescue.is_none() && is_needed(trouble.files)).then(|| (trouble.files, self.catalog.clone()));
        let pieces = (self.pieces.is_none() && is_needed(trouble.pieces)).then(|| (trouble.pieces, self.extents.clone()));
        let (case_sensitive, blocks) = (self.case_sensitive, self.vh.total_blocks());
        let unused = unused_number(&self.vh, self.is_up_to_date);
        (files.is_some() || pieces.is_some()).then(|| Search { files, pieces, case_sensitive, unused, blocks, dev, header_at })
    }

    /// From now on, what is left takes the place of the damaged lists, and no items can come or go any more.
    pub(crate) fn use_found(&mut self, found: Found) {
        if found.files.is_none() && found.pieces.is_none() {
            // There was trouble, but nothing is wrong with the lists.
            self.false_alarms += 1;
        }
        if let Some(r) = found.files {
            self.stop_because_of_damage(r.is_complete);
            self.rescue = Some(r);
        }
        if let Some(p) = found.pieces {
            self.stop_because_of_damage(p.is_complete);
            self.pieces = Some(p);
        }
    }

    /// Nothing new can be written from now on. If the lists are not complete, it is more important to know that than any other
    /// reason.
    fn stop_because_of_damage(&mut self, is_complete: bool) {
        let reason = if is_complete { ReadOnly::MarkedDamaged } else { ReadOnly::ListDamaged };
        let is_known = |r: ReadOnly| r != ReadOnly::Requested && (is_complete || r == ReadOnly::WriteFailed);
        match self.read_only {
            None => {
                self.announce_damage();
                self.damage = self.damage.filter(|_| is_complete).or(Some(reason));
            }
            Some(r) if is_known(r) => {}
            Some(_) => self.read_only = Some(reason),
        }
    }

    /// The same after a check has found something. That must not change anything on the disk, so there is no mark for the next Mac
    /// unless something else turns up as well.
    pub(crate) fn stop_after_check(&mut self) {
        if self.read_only.is_none() {
            self.damage.get_or_insert(ReadOnly::MarkedDamaged);
        }
    }

    // ---- finding things ----

    pub(crate) fn key(&self, parent: u32, name: &[u16]) -> CatalogKey {
        CatalogKey::new(parent, name, self.case_sensitive)
    }

    fn look_up(&mut self, key: &CatalogKey) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        match &self.rescue {
            Some(r) => r.get(&self.catalog, &mut self.cache, key),
            None => self.catalog.get_with_key(&mut self.cache, key),
        }
    }

    pub(crate) fn thread(&mut self, id: u32) -> Result<Option<Thread>> {
        let found = self.look_up(&CatalogKey::thread(id));
        self.noted(found.and_then(|f| f.map(|(_, d)| Thread::parse(&d)).transpose()))
    }

    /// The number of the folder that a folder is in. Fails if nobody knows it any more.
    pub(crate) fn above(&mut self, folder: u32) -> Result<u32> {
        match self.thread(folder)? {
            Some(t) => Ok(t.parent),
            None if folder == ID_ROOT => Ok(ID_ROOT_PARENT),
            None => self.noted(Err(Error::corrupt("nobody knows where a folder is"))),
        }
    }

    /// Looks up a name (as stored on disk) in a folder. Links are not followed.
    pub fn find(&mut self, parent: u32, name: &[u16]) -> Result<Option<Item>> {
        if name.is_empty() || name.len() > crate::names::MAX_NAME {
            return Ok(None);
        }
        let key = self.key(parent, name);
        if key.is_like_thread() {
            // No file can have such a name, because it counts as empty.
            return Ok(None);
        }
        let item = |(key, data): (Vec<u8>, Vec<u8>)| {
            let (parent, name) = CatalogKey::parse(&key)?;
            Ok(Item { parent, name, rec: Record::parse(&data)?, link: None })
        };
        let found = self.look_up(&key).and_then(|f| f.map(item).transpose());
        let other = self.rescue.as_ref().filter(|_| !matches!(found, Ok(Some(_)))).and_then(|r| r.other(&key));
        if other.is_some() { Ok(other) } else { self.noted(found) }
    }

    pub fn find_text(&mut self, parent: u32, name: &str) -> Result<Option<Item>> {
        self.find(parent, &name.encode_utf16().collect::<Vec<_>>())
    }

    /// Looks up a file or folder by its number.
    pub fn item(&mut self, id: u32) -> Result<Option<Item>> {
        let thread = self.thread(id);
        let name = thread.as_ref().ok().and_then(|t| t.as_ref()).map_or(Vec::new(), |t| t.name.clone());
        let item = match thread {
            Ok(Some(t)) => self.find(t.parent, &t.name).map(|i| i.filter(|i| i.rec.id() == id)),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        if id == ID_ROOT && self.rescue.is_some() && !matches!(item, Ok(Some(_))) {
            // Everybody knows where the top folder is, even if the list does not.
            return Ok(Some(Item { parent: ID_ROOT_PARENT, name, ..Item::folder(ID_ROOT) }));
        }
        item
    }

    /// Everything in a folder, as [`Self::children`] does it. If the list of files is damaged, it is everything that
    /// is left. The second part is false if something is missing.
    pub fn list(&mut self, folder: u32) -> Result<(Vec<Item>, bool)> {
        let Some(r) = &self.rescue else { return Ok((self.children(folder)?, true)) };
        let (list, is_whole) = r.list(&self.catalog, &mut self.cache, folder);
        // Every folder knows how many items it has. The one for lost folders is not one of them.
        let count = list.iter().filter(|i| i.rec.id() != LOST).count();
        let is_whole = is_whole || self.count_in(folder).is_some_and(|n| count >= n as usize);
        Ok((list, is_whole))
    }

    /// How many items there should be in a folder, if that is still known.
    fn count_in(&mut self, folder: u32) -> Option<u32> {
        let thread = self.thread(folder).ok()??;
        let (_, data) = self.look_up(&self.key(thread.parent, &thread.name)).ok()??;
        Record::parse(&data).ok().filter(|r| r.is_folder() && r.id() == folder).map(|r| r.valence())
    }

    /// All items in a folder in the order of the catalog. Links are not followed. Fails if one of them is
    /// missing.
    pub fn children(&mut self, folder: u32) -> Result<Vec<Item>> {
        let list = self.try_children(folder);
        // The other record of the same item may still be good.
        if list.as_ref().is_ok_and(|l| l.iter().any(|i| i.rec.id() == 0)) {
            self.trouble.files = Trouble::Damage;
        }
        self.noted(list)
    }

    fn try_children(&mut self, folder: u32) -> Result<Vec<Item>> {
        let mut out = Vec::new();
        self.catalog.scan(&mut self.cache, &CatalogKey::thread(folder), |k, data| {
            let (parent, name) = CatalogKey::parse(k)?;
            if parent != folder {
                return Ok(false);
            }
            // The first record is the one that leads back to the folder itself.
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
        // Otherwise it would look like an empty file.
        let nowhere = || Error::corrupt("a hard link leads nowhere");
        let Some(dir) = dir else { return if self.rescue.is_some() { Err(nowhere()) } else { Ok(item) } };
        let target = self.find_text(dir, &name)?.filter(|t| t.rec.id() != 0).ok_or_else(nowhere)?;
        Ok(Item { rec: target.rec, link: Some(item.rec), ..item })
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

    /// All pieces of a file. Fails if something is wrong with the list of them. If there are only not enough of them, the numbers
    /// of this file are wrong. That happens on drives that are fine apart from that, and nothing else could help.
    pub(crate) fn map(&mut self, id: u32, kind: ForkKind, d: &ForkData) -> Result<ForkMap> {
        let blocks = self.vh.total_blocks();
        let map = listed_map(&self.extents, &mut self.cache, id, kind, d).and_then(|(m, fits)| match fits && m.is_within(blocks) {
            true => Ok(m),
            false => Err(Error::corrupt("the pieces of a file do not fit together")),
        });
        if self.pieces.is_none() {
            self.trouble.pieces.note(&map);
        }
        map
    }

    /// The same for somebody who wants the contents. If the list is damaged, this is everything that is left of it.
    pub(crate) fn known_map(&mut self, id: u32, kind: ForkKind, d: &ForkData) -> Result<ForkMap> {
        // What is left does not know about files that have changed since the search.
        let left = self.pieces.as_ref().filter(|_| !self.changed_since.contains(&id));
        let Some(p) = left else { return self.map(id, kind, d) };
        let ((left, fits), has_bad_places) = (p.map(id, kind, d), p.has_bad_places);
        // If the list itself still knows all about this file, that is even better. But nobody has to wait for bad places again
        // and again, unless files can still change.
        if (self.read_only.is_none() || !has_bad_places)
            && let Ok(m) = self.map(id, kind, d)
            && m.is_complete()
        {
            return Ok(m);
        }
        if !fits {
            self.stop_because_of_damage(false);
        }
        if left.runs.is_empty() && d.size > 0 { Err(Error::corrupt("nothing is left of a file")) } else { Ok(left) }
    }

    /// A reader for the contents of a file that works independently of this volume.
    pub fn reader(&mut self, rec: &Record, kind: ForkKind) -> Result<ForkReader> {
        let map = self.known_map(rec.id(), kind, &rec.fork(kind))?;
        Ok(ForkReader { dev: self.dev.clone(), base: self.base, bs: self.bs, map })
    }

    /// Reads a small file completely. Uses the metadata cache, because macOS puts the targets
    /// of symbolic links into the journal.
    pub fn read_small(&mut self, rec: &Record, limit: u64) -> Result<Vec<u8>> {
        let map = self.known_map(rec.id(), ForkKind::Data, &rec.fork(ForkKind::Data))?;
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

/// Collects the pieces of a file. Up to eight are in its record, the rest in the extents tree. The second part is false if
/// something in there does not fit to the others.
fn listed_map(extents: &BTree, cache: &mut MetaCache, id: u32, kind: ForkKind, d: &ForkData) -> Result<(ForkMap, bool)> {
    let mut m = ForkMap::new(d)?;
    let (least, most) = expected_blocks(d, extents.block_size());
    if m.runs.len() < EXTENTS_PER_RECORD || m.mapped() >= most {
        return Ok((m, true));
    }
    let from = ExtentKey { kind, file: id, at: m.mapped() };
    let mut fits = true;
    extents.scan(cache, &from, |k, v| {
        let k = ExtentKey::parse(k)?;
        if k.file != id || k.kind != kind {
            return Ok(false);
        }
        if k.at != m.mapped() || v.len() < EXTENT_RECORD_SIZE {
            fits = false;
            return Ok(false);
        }
        for e in parse_extents(v).into_iter().take_while(|e| e.count != 0) {
            m.push_raw(e)?;
        }
        Ok(m.mapped() < most)
    })?;
    // Garbage can look like a piece that is large enough for all the rest of a file.
    fits &= (least..=most).contains(&m.mapped());
    // If only the number of blocks is too small, it gets right with the next change.
    m.blocks = m.blocks.max(m.mapped());
    Ok((m, fits))
}
