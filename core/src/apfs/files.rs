//! Paths and open files on an APFS volume, the way Windows sees them.
//!
//! If the volume cannot change while it is open here, everything that was read once stays valid.
//! Otherwise there is a lock that all volumes of a container share, see [`Shared`]. The functions
//! that change something are in [`write`](super::write).
//!
//! On a drive of Time Machine, the volume itself only holds the latest backup. The older ones are
//! snapshots, and each of them appears here as a folder with its date, like in the Finder.

use super::blocks::{Vault, lock};
use super::container::Container;
use super::names::{folded, shown};
use super::shared::{Shared, State};
use super::volume::{Child, Inode, Snapshot, Stream, Volume};
use crate::crypt::Key;
use crate::decmpfs::Compressed;
use crate::device::{Claim, SameDisk};
use crate::error::{Error, Result};
use crate::fs::{BACKSLASH, Entry, Info, MAX_LINK_DEPTH, VolumeInfo, split};
use crate::names;
use crate::recent::Recent;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use unicode_normalization::UnicodeNormalization;

/// Number of names that stay in memory for sure. It can be twice as much.
const NAMES: usize = 50_000;
/// Number of backups that stay open for sure.
const OPEN_BACKUPS: usize = 16;
/// Marks the number of a backup in a folder. Those of files only have 60 bits.
const BACKUP: u64 = 1 << 63;

/// Contents of a folder, with the names Windows gets to see. Those are always unique.
#[derive(Clone)]
pub(super) struct Folder {
    items: Vec<(Child, Vec<u16>)>,
    index: HashMap<Vec<u16>, usize>,
    /// Some names only got a number because others look the same.
    has_numbers: bool,
}

pub(super) enum Contents {
    Plain(Stream),
    Compressed(Compressed),
    /// A symbolic link that cannot be followed shows where it points to.
    Text(Vec<u8>),
}

/// The volume at a certain time.
#[derive(Clone)]
pub(super) struct Moment {
    pub vol: Volume,
    /// 0 for the current state, otherwise the number of the backup.
    pub nth: u64,
    /// The folder that is shown as the top one.
    pub top: u64,
}

/// The volume as it is now. For as long as this exists, nothing changes.
struct Now<'a> {
    moment: Arc<Moment>,
    _lock: Option<MutexGuard<'a, State>>,
}

impl Deref for Now<'_> {
    type Target = Arc<Moment>;
    fn deref(&self) -> &Arc<Moment> {
        &self.moment
    }
}

/// What a path leads to, before links are followed.
pub(super) struct Located {
    pub moment: Arc<Moment>,
    pub inode: Inode,
    /// Name on the Mac, and the number of the folder it is in.
    pub name: String,
    pub folder: u64,
    /// The path in its proper spelling.
    pub path: Vec<u16>,
}

/// What all handles of a file share.
pub(super) struct Body {
    /// As it was when the file was opened, or after the last change that was made through a handle.
    pub inode: Inode,
    pub size: u64,
    /// Nothing was written beyond this position yet. It reads as zeros, and the size on the disk never
    /// goes further.
    pub valid: u64,
    /// Many files are only opened to look at their properties, so this waits for the first read.
    pub contents: OnceLock<Contents>,
    /// The contents do not belong to a copy of the file, too.
    pub is_own: bool,
    pub deleted: bool,
}

pub(super) struct File {
    pub id: u64,
    pub folder: bool,
    /// Only a placeholder, the contents are in iCloud.
    pub offline: bool,
    /// The volume when the file was opened. Only backups stay like that.
    moment: Arc<Moment>,
    body: RwLock<Body>,
}

impl File {
    pub fn read(&self) -> RwLockReadGuard<'_, Body> {
        self.body.read().unwrap_or_else(|e| e.into_inner())
    }
    pub fn write(&self) -> RwLockWriteGuard<'_, Body> {
        self.body.write().unwrap_or_else(|e| e.into_inner())
    }
    /// A program has said how long the file is going to be, but not all of it was written yet.
    pub fn is_incomplete(&self) -> bool {
        self.body.try_read().map_or(true, |b| !b.deleted && b.valid < b.size)
    }
}

/// An open file or folder.
pub struct Handle {
    pub(super) file: Arc<File>,
    /// What was known when it was opened.
    info: Info,
    /// Names with a leading dot count as hidden.
    pub(super) dot: bool,
    /// Path as it is written on the drive.
    pub path: Vec<u16>,
    /// The same contents can be open under different names.
    pub linked: bool,
}

pub struct FileSystem {
    dev: Arc<SameDisk>,
    container: Arc<Container>,
    /// The state when the volume was opened, and the one it has now if it can change.
    first: Arc<Moment>,
    pub(super) shared: Option<Arc<Shared>>,
    pub(super) number: usize,
    /// Why nothing can be written.
    refused: Option<String>,
    /// Open files by number, with the number of handles. Only needed if they can change.
    pub(super) open: Mutex<HashMap<u64, (Arc<File>, usize)>>,
    /// Older backups of Time Machine, with their dates as names.
    backups: Vec<Snapshot>,
    opened: Mutex<Recent<Arc<Moment>>>,
    free: u64,
    /// Folders by the time and their number.
    folders: Mutex<Recent<Arc<Folder>, (u64, u64)>>,
    warning: Option<String>,
    /// This is not the latest state of the volume, because that one is not complete.
    older: Option<Claim>,
}

/// The backups on a volume, with their dates as names. On other volumes, snapshots are only kept
/// for some hours, and macOS does not show them either.
fn backups(vol: &Volume) -> Result<Vec<Snapshot>> {
    let mut list = vol.snapshots()?;
    list.retain_mut(|s| {
        let date = s.name.strip_prefix("com.apple.TimeMachine.").and_then(|n| n.strip_suffix(".backup"));
        match date.map(String::from) {
            Some(date) => s.name = date,
            None => return vol.header().is_for_backups(),
        }
        true
    });
    Ok(list)
}

/// What a file system knows about an inode before links are followed.
pub(super) fn info(m: &Moment, inode: &Inode, dot: bool) -> Info {
    Info {
        // Windows takes files with the same number for the same file, but in every backup they can
        // have other contents.
        id: inode.id.wrapping_add(m.nth << 48),
        folder: inode.is_folder(),
        size: if inode.is_folder() { 0 } else { inode.size },
        allocated: inode.allocated,
        created: inode.created,
        modified: inode.modified,
        changed: inode.changed,
        accessed: inode.accessed,
        hidden: dot || inode.is_hidden(),
        // Windows uses this mark on folders for something else entirely.
        read_only: !inode.is_folder() && inode.is_locked(),
        offline: inode.is_dataless(),
    }
}

impl FileSystem {
    /// Opens the volume with this number, see [`Container::volumes`]. The key is only needed if
    /// it is encrypted.
    pub fn open_volume(dev: Arc<SameDisk>, index: usize, key: Option<&Key>) -> Result<FileSystem> {
        let container = Arc::new(Container::open_for(dev.clone(), key.map(|k| (index, k)))?);
        let vol = Volume::open(&container, index, key)?;
        let is_older = container.xid() != container.newest;
        let older = is_older.then(|| dev.claim(false).ok_or_else(|| Error::corrupt("the latest state is not complete")));
        let older = older.transpose()?;
        let mut fs = FileSystem::new(dev, container, vol, index, None, None)?;
        fs.older = older;
        Ok(fs)
    }

    /// The same for a volume that can change. If something about it is too special for that, it can
    /// still be read, see [`refused`](Self::refused).
    pub fn open_shared(shared: &Arc<Shared>, index: usize, key: Option<&Key>) -> Result<FileSystem> {
        let (vol, refused) = shared.open_volume(index, key)?;
        // There is something left to read, and meanwhile nobody may write to the same places.
        let _nobody = shared.lock_even_asleep();
        FileSystem::new(shared.dev.clone(), shared.container.clone(), vol, index, Some(shared.clone()), refused)
    }

    fn new(
        dev: Arc<SameDisk>,
        container: Arc<Container>,
        vol: Volume,
        number: usize,
        shared: Option<Arc<Shared>>,
        refused: Option<String>,
    ) -> Result<FileSystem> {
        // Without a usable number, nothing is free. Nobody can write anyway.
        let free = container.free().unwrap_or(0);
        // The latest backup is still worth something if the others cannot be found.
        let (backups, warning) = match backups(&vol) {
            Ok(list) => (list, None),
            Err(e) => (Vec::new(), Some(format!("the snapshots could not be read: {e}"))),
        };
        Ok(FileSystem {
            dev,
            container,
            first: Arc::new(Moment { top: vol.root, vol, nth: 0 }),
            shared,
            number,
            refused,
            open: Mutex::default(),
            backups,
            opened: Mutex::new(Recent::new(OPEN_BACKUPS)),
            free,
            folders: Mutex::new(Recent::new(NAMES)),
            warning,
            older: None,
        })
    }

    fn now(&self) -> Now<'_> {
        let lock = self.shared.as_ref().map(|s| s.lock());
        let moment = lock.as_ref().and_then(|s| s.volume(self.number).ok());
        Now { moment: moment.unwrap_or(&self.first).clone(), _lock: lock }
    }

    // ---- about the volume ----

    pub fn volume_info(&self) -> VolumeInfo {
        let now = self.now();
        let head = now.vol.header();
        let total = self.container.size();
        // A limit counts as the size of the volume.
        let limit = u64::from(self.block_size()).saturating_mul(head.quota());
        let total = if limit > 0 { total.min(limit) } else { total };
        let changing = now._lock.as_ref().map(|s| s.free(self.number).saturating_mul(self.block_size().into()));
        VolumeInfo { total, free: changing.unwrap_or(self.free).min(total), label: shown(&head.label()) }
    }

    /// Why this volume cannot be changed although others in the container can.
    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    /// Whether it would make sense to open the volume for writing.
    pub fn could_change(&self) -> bool {
        self.older.is_none() && self.first.vol.check_for_changes().is_ok()
    }

    pub fn is_case_sensitive(&self) -> bool {
        self.first.vol.is_case_sensitive()
    }

    pub fn block_size(&self) -> u32 {
        self.container.blocks.size()
    }

    /// Encrypts and decrypts the contents, if they are encrypted.
    pub(super) fn vault(&self) -> Option<&Vault> {
        self.first.vol.vault.as_deref()
    }

    /// Date of formatting.
    pub fn created(&self) -> u64 {
        self.first.vol.header().created()
    }

    /// The number macOS uses to recognise the volume.
    pub fn id(&self) -> u128 {
        self.first.vol.header().id()
    }

    /// Something that could not be read when the volume was opened.
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn with_warning(mut self, warning: String) -> FileSystem {
        self.warning = Some(warning);
        self
    }

    /// Whether the disk still is in the same state as when it was opened.
    fn is_unchanged(&self) -> Result<bool> {
        let now = Container::open(self.dev.below().clone())?;
        Ok(now.id() == self.container.id() && now.newest == self.container.newest)
    }

    /// Whether the disk still holds this volume. Somebody may have formatted it.
    pub fn is_still_there(&self) -> Result<bool> {
        // It does not have to be in the same state. Another volume of the container can have changed.
        self.container.is_on(&**self.dev.below())
    }

    /// Whether the disk is the same after the computer slept.
    pub fn wake_up(&self) -> Result<bool> {
        self.shared.as_ref().map_or_else(|| Ok(self.dev.is_same()?), |s| s.wake_up())
    }

    /// Somebody else has used the disk while the computer slept, and [`Self::wake_up`] was not called yet.
    pub fn is_outdated(&self) -> bool {
        self.dev.is_outdated()
    }

    /// Whether somebody else has written to the volume since it was opened for reading.
    pub fn has_changed(&self) -> Result<bool> {
        if self.shared.is_some() { Ok(false) } else { self.is_unchanged().map(|same| !same) }
    }

    // ---- finding and opening ----

    /// Names that are the same for the volume, for comparisons.
    pub(super) fn key(&self, name: &[u16]) -> Vec<u16> {
        match String::from_utf16(name) {
            Ok(n) => folded(&n, !self.is_case_sensitive()).encode_utf16().collect(),
            // Such a name cannot exist.
            Err(_) => name.to_vec(),
        }
    }

    /// The volume as it was for a backup. They count from 1.
    fn backup(&self, nth: u64) -> Result<Arc<Moment>> {
        if let Some(m) = lock(&self.opened).get(nth) {
            return Ok(m);
        }
        let snapshot = (nth as usize).checked_sub(1).and_then(|i| self.backups.get(i));
        let vol = self.first.vol.at(snapshot.ok_or_else(|| Error::corrupt("there is no such backup"))?)?;
        // Everything is in one folder, whose name also is the date.
        let mut folders = vol.children(vol.root)?.into_iter().filter(|c| c.folder && c.name.ends_with(".backup"));
        let top = match (folders.next(), folders.next()) {
            (Some(only), None) => only.id,
            _ => vol.root,
        };
        let m = Arc::new(Moment { vol, nth, top });
        lock(&self.opened).put(nth, m.clone(), 1);
        Ok(m)
    }

    fn has_backup(&self, date: &str) -> bool {
        self.backups.iter().any(|b| b.name == date)
    }

    fn backup_info(&self, nth: u64) -> Info {
        let date = (nth as usize).checked_sub(1).and_then(|i| self.backups.get(i)).map_or(0, |b| b.created);
        Info { id: BACKUP | nth, folder: true, created: date, modified: date, changed: date, accessed: date, ..Info::default() }
    }

    pub(super) fn folder(&self, m: &Moment, id: u64) -> Result<Arc<Folder>> {
        if let Some(f) = lock(&self.folders).get((m.nth, id)) {
            return Ok(f);
        }
        let mut children = m.vol.children(id)?;
        if m.nth == 0 && id == m.top {
            let backups = self.backups.iter().zip(1..);
            children.extend(backups.map(|(b, nth)| Child { name: b.name.clone(), id: BACKUP | nth, folder: true }));
        }
        let mut items: Vec<(Child, Vec<u16>)> =
            children.into_iter().map(|c| { let name = shown(&c.name); (c, name) }).collect();
        // Names without replaced characters keep precedence.
        let exact = |c: &Child, shown: &[u16]| c.name.nfc().eq(char::decode_utf16(shown.iter().copied()).flatten());
        let has_numbers = names::make_unique(&mut items, exact, |n| self.key(n));
        let index = items.iter().enumerate().map(|(i, (_, name))| (self.key(name), i)).collect();
        let folder = Arc::new(Folder { items, index, has_numbers });
        lock(&self.folders).put((m.nth, id), folder.clone(), folder.items.len() + 1);
        Ok(folder)
    }

    /// Something was added to a folder, or removed from it.
    pub(super) fn update_folder(&self, id: u64, removed: Option<&str>, added: Option<Child>) {
        let mut folders = lock(&self.folders);
        let Some(mut folder) = folders.get((0, id)) else { return };
        folders.remove((0, id));
        // Without the one, others may not need their numbers any more.
        if folder.has_numbers {
            return;
        }
        let f = Arc::make_mut(&mut folder);
        if let Some(name) = removed {
            let key = self.key(&shown(name));
            let Some(i) = f.index.remove(&key).filter(|&i| f.items[i].0.name == name) else { return };
            f.items.swap_remove(i);
            if let Some((_, moved)) = f.items.get(i) {
                f.index.insert(self.key(moved), i);
            }
        }
        if let Some(child) = added {
            let shown = shown(&child.name);
            if f.index.insert(self.key(&shown), f.items.len()).is_some() {
                return;
            }
            f.items.push((child, shown));
        }
        let len = folder.items.len() + 1;
        folders.put((0, id), folder, len);
    }

    /// Finds the entry for a path without following a link at its end.
    pub(super) fn locate(&self, now: &Arc<Moment>, path: &[u16]) -> Result<Located> {
        let now = now.clone();
        let inode = self.inode(&now, now.top)?;
        let mut at = Located { folder: now.top, moment: now, inode, name: String::new(), path: Vec::with_capacity(path.len()) };
        let mut parts = split(path).peekable();
        while let Some(part) = parts.next() {
            let missing = || if parts.peek().is_some() { Error::PathNotFound } else { Error::NotFound };
            if !at.inode.is_folder() {
                return Err(Error::PathNotFound);
            }
            let folder = self.folder(&at.moment, at.inode.id)?;
            let (child, shown) = folder.find(&self.key(part)).ok_or_else(missing)?;
            at.folder = at.inode.id;
            let mut id = child.id;
            if id & BACKUP != 0 {
                at.moment = self.backup(id & !BACKUP)?;
                id = at.moment.top;
            }
            at.inode = self.inode(&at.moment, id)?;
            at.name.clone_from(&child.name);
            at.path.push(BACKSLASH);
            at.path.extend(shown);
        }
        if at.path.is_empty() {
            at.path.push(BACKSLASH);
        }
        Ok(at)
    }

    pub(super) fn inode(&self, m: &Moment, id: u64) -> Result<Inode> {
        m.vol.inode(id).map_err(|e| match e {
            Error::NotFound => Error::Corrupt(format!("file {id} is missing")),
            e => e,
        })
    }

    /// Follows a link to a file. Links to folders are not followed, because copying a folder
    /// would never end if one of them leads back to it. Then the target is returned as text.
    fn follow(&self, m: &Moment, inode: Inode, folder: u64) -> Result<(Inode, Option<String>)> {
        if !inode.is_link() {
            return Ok((inode, None));
        }
        let target = m.vol.link_target(inode.id)?;
        match self.walk(m, folder, &target, 0) {
            Ok(Some(i)) if !i.is_folder() => Ok((i, None)),
            Err(Error::Io(e)) => Err(e.into()),
            _ => Ok((inode, Some(target))),
        }
    }

    /// Follows a Unix path from a folder. `None` if it leads nowhere on this volume.
    fn walk(&self, m: &Moment, folder: u64, path: &str, depth: u32) -> Result<Option<Inode>> {
        if depth > MAX_LINK_DEPTH {
            return Ok(None);
        }
        let mut rest = path;
        let mut cur = Some(self.inode(m, if path.starts_with('/') { m.vol.root } else { folder })?);
        // On a Mac, the volume itself is a folder below /Volumes.
        let label = m.vol.header().label().replace('/', ":");
        if let Some(inside) = path.strip_prefix("/Volumes/").and_then(|p| p.strip_prefix(label.as_str()))
            && (inside.is_empty() || inside.starts_with('/'))
        {
            rest = inside;
        }
        for part in rest.split('/').filter(|p| !p.is_empty() && *p != ".") {
            let Some(folder) = cur.filter(Inode::is_folder) else { return Ok(None) };
            if part == ".." {
                cur = if folder.id == m.vol.root { None } else { Some(self.inode(m, folder.parent)?) };
                continue;
            }
            let wanted: Vec<u16> = part.encode_utf16().collect();
            let list = self.folder(m, folder.id)?;
            let Some(child) = list.find_original(&self.key(&wanted), |n| self.key(n)) else { return Ok(None) };
            let inode = self.inode(m, child.id)?;
            cur = if inode.is_link() {
                self.walk(m, folder.id, &m.vol.link_target(inode.id)?, depth + 1)?
            } else {
                Some(inode)
            };
        }
        Ok(cur)
    }

    /// Everything Windows wants to know about an item, and what is behind it if it is a link.
    fn describe(&self, m: &Moment, name: &str, inode: Inode, folder: u64) -> Result<(Inode, Info, Option<String>)> {
        if m.nth != 0 && inode.id == m.top {
            return Ok((inode, self.backup_info(m.nth), None));
        }
        let (inode, target) = self.follow(m, inode, folder)?;
        let mut info = info(m, &inode, name.starts_with('.'));
        // Time Machine keeps the latest backup outside of its snapshot as well.
        let is_latest = m.nth == 0 && folder == m.top && name.strip_suffix(".previous").is_some_and(|d| self.has_backup(d));
        info.hidden |= is_latest;
        if let Some(t) = &target {
            (info.size, info.allocated) = (t.len() as u64, 0);
        } else if inode.is_compressed() {
            info.size = m.vol.unpacked_size(&inode)?;
        }
        // An open file may be ahead of what is on the disk. If it is busy right now, that has to do.
        if self.shared.is_some()
            && let Some((f, _)) = lock(&self.open).get(&inode.id)
            && let Ok(b) = f.body.try_read()
            && !f.folder
        {
            info.size = b.size;
        }
        Ok((inode, info, target))
    }

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        let now = self.now();
        let at = self.locate(&now, path)?;
        Ok(self.describe(&at.moment, &at.name, at.inode, at.folder)?.1)
    }

    pub fn open(&self, path: &[u16]) -> Result<(Handle, Info)> {
        self.open_at(&self.now(), path)
    }

    pub(super) fn open_at(&self, now: &Arc<Moment>, path: &[u16]) -> Result<(Handle, Info)> {
        let Located { moment, inode, name, folder, path } = self.locate(now, path)?;
        let entry = inode.id;
        let (inode, info, target) = self.describe(&moment, &name, inode, folder)?;
        let linked = inode.id != entry || inode.has_several_names();
        let id = inode.id;
        let new = || {
            let contents = target.map_or_else(OnceLock::new, |t| Contents::Text(t.into_bytes()).into());
            let body = Body { inode, size: info.size, valid: info.size, contents, is_own: false, deleted: false };
            Arc::new(File { id, folder: info.folder, offline: info.offline, moment, body: RwLock::new(body) })
        };
        let file = if self.shared.is_some() {
            let mut open = lock(&self.open);
            let entry = open.entry(id).or_insert_with(|| (new(), 0));
            entry.1 += 1;
            entry.0.clone()
        } else {
            new()
        };
        Ok((Handle { file, info: info.clone(), dot: name.starts_with('.'), path, linked }, info))
    }

    pub fn info(&self, h: &Handle) -> Info {
        if self.shared.is_none() {
            return h.info.clone();
        }
        let b = h.file.read();
        // Another name or folder also counts as a change.
        let inode = if b.deleted { None } else { self.now().vol.inode(h.file.id).ok() };
        self.info_of(h, &b, inode.as_ref().unwrap_or(&b.inode))
    }

    pub(super) fn info_of(&self, h: &Handle, b: &Body, inode: &Inode) -> Info {
        let mut info = info(&h.file.moment, inode, h.dot);
        info.size = if info.folder { 0 } else { b.size };
        if let Some(Contents::Text(_)) = b.contents.get() {
            info.allocated = 0;
        }
        info
    }

    /// The volume a file belongs to.
    fn moment(&self, f: &File) -> Now<'_> {
        let now = self.now();
        if f.moment.nth == 0 { now } else { Now { moment: f.moment.clone(), ..now } }
    }

    /// One entry of a folder. Something unreadable must not hide the rest of the folder.
    fn entry_for(&self, m: &Moment, folder: u64, child: &Child, name: &[u16]) -> Entry {
        if child.id & BACKUP != 0 {
            // There can be hundreds of them, so they are only opened when somebody looks inside.
            return Entry { name: name.to_vec(), info: self.backup_info(child.id & !BACKUP) };
        }
        let info = self.inode(m, child.id).and_then(|i| self.describe(m, &child.name, i, folder)).map(|(_, info, _)| info);
        let unknown = || Info {
            id: child.id.wrapping_add(m.nth << 48),
            folder: child.folder,
            hidden: child.name.starts_with('.'),
            ..Info::default()
        };
        Entry { name: name.to_vec(), info: info.unwrap_or_else(|_| unknown()) }
    }

    pub fn list(&self, h: &Handle) -> Result<Vec<Entry>> {
        if !h.info.folder {
            return Err(Error::NotADirectory);
        }
        let m = self.moment(&h.file);
        let folder = self.folder(&m, h.file.id)?;
        // Files with neighbouring numbers are close to each other on the disk.
        let mut items: Vec<&(Child, Vec<u16>)> = folder.items.iter().collect();
        items.sort_unstable_by_key(|(c, _)| c.id);
        Ok(items.into_iter().map(|(c, name)| self.entry_for(&m, h.file.id, c, name)).collect())
    }

    /// One entry of an open folder, with its name in the proper spelling.
    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        if !h.info.folder {
            return Err(Error::NotADirectory);
        }
        let m = self.moment(&h.file);
        let folder = self.folder(&m, h.file.id)?;
        let (child, shown) = folder.find(&self.key(name)).ok_or(Error::NotFound)?;
        Ok(self.entry_for(&m, h.file.id, child, shown))
    }

    /// Info about the folder above, for the entry "..".
    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        // Above a backup is the volume as it is now.
        let is_top = h.file.id == h.file.moment.top;
        let m = if is_top { self.now() } else { self.moment(&h.file) };
        let id = if is_top { m.top } else { self.inode(&m, h.file.id)?.parent };
        if m.nth != 0 && id == m.top {
            return Ok(self.backup_info(m.nth));
        }
        Ok(info(&m, &self.inode(&m, id)?, false))
    }

    // ---- contents ----

    pub(super) fn contents<'b>(&self, f: &File, b: &'b Body) -> Result<&'b Contents> {
        if let Some(c) = b.contents.get() {
            return Ok(c);
        }
        if f.offline {
            return Err(Error::OnlyInCloud);
        }
        let m = self.moment(f);
        let c = if b.inode.is_compressed() {
            Contents::Compressed(m.vol.unpacked(&b.inode)?)
        } else {
            Contents::Plain(m.vol.contents(&b.inode)?)
        };
        Ok(b.contents.get_or_init(|| c))
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        if h.info.folder {
            return Err(Error::IsADirectory);
        }
        let b = h.file.read();
        let n = b.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..n];
        match self.contents(&h.file, &b)? {
            Contents::Plain(s) => {
                let known = b.valid.saturating_sub(off).min(n as u64) as usize;
                s.read(off, &mut buf[..known])?;
                buf[known..].fill(0);
            }
            Contents::Compressed(c) => c.read(off, buf)?,
            Contents::Text(t) => buf.copy_from_slice(&t[off as usize..][..n]),
        }
        Ok(n)
    }
}

impl Folder {
    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(super) fn find(&self, key: &[u16]) -> Option<(&Child, &[u16])> {
        let (child, shown) = &self.items[*self.index.get(key)?];
        Some((child, shown))
    }

    /// Finds an item by the name it has on the Mac, which can differ from the one shown here.
    fn find_original(&self, wanted: &[u16], key: impl Fn(&[u16]) -> Vec<u16>) -> Option<&Child> {
        let same = |c: &Child| key(&c.name.encode_utf16().collect::<Vec<u16>>()) == wanted;
        let likely = self.find(wanted).map(|(c, _)| c).filter(|c| same(c));
        likely.or_else(|| self.items.iter().map(|(c, _)| c).find(|c| same(c)))
    }
}
