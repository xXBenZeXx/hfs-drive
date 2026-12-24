//! Paths and open files on an APFS volume, the way Windows sees them.
//!
//! The volume does not change while it is open here, so everything that was read once stays valid.
//!
//! On a drive of Time Machine, the volume itself only holds the latest backup. The older ones are
//! snapshots, and each of them appears here as a folder with its date, like in the Finder.

use super::blocks::lock;
use super::container::Container;
use super::volume::{Child, Inode, Snapshot, Stream, Volume};
use crate::crypt::Key;
use crate::decmpfs::Compressed;
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::fs::{BACKSLASH, Entry, Info, MAX_LINK_DEPTH, VolumeInfo, split};
use crate::names;
use crate::recent::Recent;
use crate::unicode;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use unicode_normalization::UnicodeNormalization;

/// Number of names that stay in memory for sure. It can be twice as much.
const NAMES: usize = 50_000;
/// Number of backups that stay open for sure.
const OPEN_BACKUPS: usize = 16;
/// Marks the number of a backup in a folder. Those of files only have 60 bits.
const BACKUP: u64 = 1 << 63;

/// Contents of a folder, with the names Windows gets to see. Those are always unique.
struct Folder {
    items: Vec<(Child, Vec<u16>)>,
    index: HashMap<Vec<u16>, usize>,
}

enum Contents {
    Plain(Stream),
    Compressed(Compressed),
    /// A symbolic link that cannot be followed shows where it points to.
    Text(Vec<u8>),
}

/// The volume at a certain time.
struct Moment {
    vol: Volume,
    /// 0 for the current state, otherwise the number of the backup.
    nth: u64,
    /// The folder that is shown as the top one.
    top: u64,
}

/// What a path leads to, before links are followed.
struct Located {
    moment: Arc<Moment>,
    inode: Inode,
    /// Name on the Mac, and the number of the folder it is in.
    name: String,
    folder: u64,
    /// The path in its proper spelling.
    path: Vec<u16>,
}

/// An open file or folder.
pub struct Handle {
    moment: Arc<Moment>,
    inode: Inode,
    info: Info,
    /// Many files are only opened to look at their properties, so this waits for the first read.
    contents: Mutex<Option<Arc<Contents>>>,
    /// Path as it is written on the drive.
    pub path: Vec<u16>,
}

pub struct FileSystem {
    container: Container,
    now: Arc<Moment>,
    /// Older backups of Time Machine, with their dates as names.
    backups: Vec<Snapshot>,
    opened: Mutex<Recent<Arc<Moment>>>,
    free: u64,
    /// Folders by the time and their number.
    folders: Mutex<Recent<Arc<Folder>, (u64, u64)>>,
    warning: Option<String>,
}

/// The name in the form Windows programs expect.
fn shown(name: &str) -> Vec<u16> {
    // The Finder shows a colon as a slash, and HFS+ stores it like that.
    let name: String = name.nfc().map(|c| if c == ':' { '/' } else { c }).collect();
    names::shortened(names::allowed(name.encode_utf16().collect()))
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
fn info(m: &Moment, inode: &Inode, name: &str) -> Info {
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
        hidden: name.starts_with('.') || inode.is_hidden(),
        // Windows uses this mark on folders for something else entirely.
        read_only: !inode.is_folder() && inode.is_locked(),
        offline: inode.is_dataless(),
    }
}

impl FileSystem {
    /// Opens the volume with this number, see [`Container::volumes`]. The key is only needed if
    /// it is encrypted.
    pub fn open_volume(dev: Arc<dyn BlockDevice>, index: usize, key: Option<&Key>) -> Result<FileSystem> {
        let container = Container::open(dev)?;
        let vol = Volume::open(&container, index, key)?;
        // Without a usable number, nothing is free. Nobody can write anyway.
        let free = container.free().unwrap_or(0);
        // The latest backup is still worth something if the others cannot be found.
        let (backups, warning) = match backups(&vol) {
            Ok(list) => (list, None),
            Err(e) => (Vec::new(), Some(format!("the snapshots could not be read: {e}"))),
        };
        Ok(FileSystem {
            container,
            now: Arc::new(Moment { top: vol.root, vol, nth: 0 }),
            backups,
            opened: Mutex::new(Recent::new(OPEN_BACKUPS)),
            free,
            folders: Mutex::new(Recent::new(NAMES)),
            warning,
        })
    }

    // ---- about the volume ----

    pub fn volume_info(&self) -> VolumeInfo {
        let head = self.now.vol.header();
        let total = self.container.size();
        // A limit counts as the size of the volume.
        let limit = u64::from(self.block_size()).saturating_mul(head.quota());
        let total = if limit > 0 { total.min(limit) } else { total };
        VolumeInfo { total, free: self.free.min(total), label: shown(&head.label()) }
    }

    pub fn is_case_sensitive(&self) -> bool {
        self.now.vol.is_case_sensitive()
    }

    pub fn block_size(&self) -> u32 {
        self.container.blocks.size()
    }

    /// Date of formatting.
    pub fn created(&self) -> u64 {
        self.now.vol.header().created()
    }

    /// The number macOS uses to recognise the volume.
    pub fn id(&self) -> u128 {
        self.now.vol.header().id()
    }

    /// Something that could not be read when the volume was opened.
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// Whether the disk still is in the same state as when it was opened.
    pub fn is_unchanged(&self, dev: Arc<dyn BlockDevice>) -> Result<bool> {
        let now = Container::open(dev)?;
        Ok(now.id() == self.container.id() && now.xid() == self.container.xid())
    }

    // ---- finding and opening ----

    /// Names that are the same for the volume, for comparisons.
    fn key(&self, name: &[u16]) -> Vec<u16> {
        let name = unicode::decompose(name);
        if self.is_case_sensitive() { name } else { unicode::fold(&name) }
    }

    /// The volume as it was for a backup. They count from 1.
    fn backup(&self, nth: u64) -> Result<Arc<Moment>> {
        if let Some(m) = lock(&self.opened).get(nth) {
            return Ok(m);
        }
        let snapshot = (nth as usize).checked_sub(1).and_then(|i| self.backups.get(i));
        let vol = self.now.vol.at(snapshot.ok_or_else(|| Error::corrupt("there is no such backup"))?)?;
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

    fn folder(&self, m: &Moment, id: u64) -> Result<Arc<Folder>> {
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
        names::make_unique(&mut items, exact, |n| self.key(n));
        let index = items.iter().enumerate().map(|(i, (_, name))| (self.key(name), i)).collect();
        let folder = Arc::new(Folder { items, index });
        lock(&self.folders).put((m.nth, id), folder.clone(), folder.items.len() + 1);
        Ok(folder)
    }

    /// Finds the entry for a path without following a link at its end.
    fn locate(&self, path: &[u16]) -> Result<Located> {
        let now = self.now.clone();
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

    fn inode(&self, m: &Moment, id: u64) -> Result<Inode> {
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
        let mut info = info(m, &inode, name);
        // Time Machine keeps the latest backup outside of its snapshot as well.
        let is_latest = m.nth == 0 && folder == m.top && name.strip_suffix(".previous").is_some_and(|d| self.has_backup(d));
        info.hidden |= is_latest;
        if let Some(t) = &target {
            (info.size, info.allocated) = (t.len() as u64, 0);
        } else if inode.is_compressed() {
            info.size = m.vol.unpacked_size(&inode)?;
        }
        Ok((inode, info, target))
    }

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        let at = self.locate(path)?;
        Ok(self.describe(&at.moment, &at.name, at.inode, at.folder)?.1)
    }

    pub fn open(&self, path: &[u16]) -> Result<(Handle, Info)> {
        let Located { moment, inode, name, folder, path } = self.locate(path)?;
        let (inode, info, target) = self.describe(&moment, &name, inode, folder)?;
        let contents = Mutex::new(target.map(|t| Arc::new(Contents::Text(t.into_bytes()))));
        Ok((Handle { moment, inode, info: info.clone(), contents, path }, info))
    }

    pub fn info(&self, h: &Handle) -> Info {
        h.info.clone()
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
        let folder = self.folder(&h.moment, h.inode.id)?;
        // Files with neighbouring numbers are close to each other on the disk.
        let mut items: Vec<&(Child, Vec<u16>)> = folder.items.iter().collect();
        items.sort_unstable_by_key(|(c, _)| c.id);
        Ok(items.into_iter().map(|(c, name)| self.entry_for(&h.moment, h.inode.id, c, name)).collect())
    }

    /// One entry of an open folder, with its name in the proper spelling.
    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        if !h.info.folder {
            return Err(Error::NotADirectory);
        }
        let folder = self.folder(&h.moment, h.inode.id)?;
        let (child, shown) = folder.find(&self.key(name)).ok_or(Error::NotFound)?;
        Ok(self.entry_for(&h.moment, h.inode.id, child, shown))
    }

    /// Info about the folder above, for the entry "..".
    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        // Above a backup is the volume as it is now.
        let m = if h.inode.id == h.moment.top { &self.now } else { &h.moment };
        let id = if h.inode.id == h.moment.top { m.top } else { h.inode.parent };
        if m.nth != 0 && id == m.top {
            return Ok(self.backup_info(m.nth));
        }
        Ok(info(m, &self.inode(m, id)?, ""))
    }

    // ---- contents ----

    fn contents(&self, h: &Handle) -> Result<Arc<Contents>> {
        let mut known = lock(&h.contents);
        if let Some(c) = &*known {
            return Ok(c.clone());
        }
        if h.info.offline {
            return Err(Error::OnlyInCloud);
        }
        let c = Arc::new(if h.inode.is_compressed() {
            Contents::Compressed(h.moment.vol.unpacked(&h.inode)?)
        } else {
            Contents::Plain(h.moment.vol.contents(&h.inode)?)
        });
        *known = Some(c.clone());
        Ok(c)
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        if h.info.folder {
            return Err(Error::IsADirectory);
        }
        let n = h.info.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..n];
        match &*self.contents(h)? {
            Contents::Plain(s) => s.read(off, buf)?,
            Contents::Compressed(c) => c.read(off, buf)?,
            Contents::Text(t) => buf.copy_from_slice(&t[off as usize..][..n]),
        }
        Ok(n)
    }
}

impl Folder {
    fn find(&self, key: &[u16]) -> Option<(&Child, &[u16])> {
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
