//! Paths, open files and Windows names on top of a volume. This is what a drive in Explorer
//! needs, but without any dependency on Windows.
//!
//! Locks are always taken in the order volume, then file. Reading file contents only needs
//! the lock of that file, so copying does not block browsing.

use crate::apple_double::AppleDouble;
use crate::btree::ForkMap;
use crate::bytes::{be16, be32, be64};
use crate::cache::PAGE;
use crate::decmpfs::{self, Compressed, Fork};
use crate::device::{BlockDevice, SameDisk, Still};
use crate::error::{Error, Result};
use crate::format::*;
use crate::names;
use crate::rescue::{Searching, Trouble, Troubles};
use crate::unicode;
use crate::volume::{Item, ReadOnly, Volume};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

/// Longest time a finished change waits in memory.
const COMMIT_AFTER: Duration = Duration::from_secs(4);
/// After this pause the volume is marked as cleanly ejected, so that unplugging does no harm.
const CLEAN_AFTER: Duration = Duration::from_secs(2);
/// Files that grow step by step get at most this much additional space in advance.
const ADVANCE_BYTES: u64 = 16 * 1024 * 1024;
/// How many zeros are written before others get their turn.
const PIECE: u64 = 1024 * 1024;
pub(crate) const MAX_LINK_DEPTH: u32 = 16;
pub(crate) const BACKSLASH: u16 = b'\\' as u16;

/// What Windows wants to know about a file or folder. Dates are counted like Windows does, in
/// steps of 100 nanoseconds since 1601. 0 means that a date was never set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub id: u64,
    pub folder: bool,
    pub size: u64,
    pub allocated: u64,
    pub created: u64,
    pub modified: u64,
    pub changed: u64,
    pub accessed: u64,
    pub hidden: bool,
    pub read_only: bool,
    /// Only a placeholder. The contents are somewhere else and cannot be read.
    pub offline: bool,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: Vec<u16>,
    pub info: Info,
}

/// Everything in a folder.
#[derive(Clone, Debug)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// Nothing is missing. That can only be different if the volume is damaged.
    pub is_whole: bool,
}

/// Values to change, `None` leaves a value as it is. Dates are counted as in [`Info`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Basics {
    pub hidden: Option<bool>,
    pub read_only: Option<bool>,
    pub created: Option<u64>,
    pub modified: Option<u64>,
    pub changed: Option<u64>,
    pub accessed: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct VolumeInfo {
    pub total: u64,
    pub free: u64,
    pub label: Vec<u16>,
}

enum Source {
    Plain,
    Compressed(Compressed),
    /// A symbolic link that cannot be followed shows where it points to.
    Text(Vec<u8>),
}

struct Body {
    /// Part of a Time Machine backup, must not be changed.
    backup: bool,
    rec: Record,
    /// Location on disk. Its size is the one recorded there, which may lag behind.
    map: ForkMap,
    size: u64,
    /// Nothing was written beyond this position yet. The disk still holds old garbage there,
    /// so it reads as zeros and the recorded size never goes further.
    valid: u64,
    source: Source,
    deleted: bool,
}

struct File {
    id: u32,
    folder: bool,
    /// It was opened when the volume was already known to be damaged, so nothing about it changes.
    is_late: bool,
    body: RwLock<Body>,
}

impl File {
    fn read(&self) -> RwLockReadGuard<'_, Body> {
        self.body.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write(&self) -> RwLockWriteGuard<'_, Body> {
        self.body.write().unwrap_or_else(|e| e.into_inner())
    }
    /// A program has said how long the file is going to be, but not all of it was written yet.
    fn is_incomplete(&self) -> bool {
        self.body.try_read().map_or(true, |b| !b.deleted && b.valid < b.size)
    }
}

/// All that is needed to read contents of files from the disk.
#[derive(Clone)]
struct Contents {
    dev: Arc<SameDisk>,
    bs: u32,
    /// Volumes inside an old wrapper do not start at the beginning of the partition.
    base: u64,
    /// Newer ones from the journal of a volume that may not be written to.
    overlay: Arc<[(u64, Box<[u8]>)]>,
}

impl Contents {
    fn read(&self, map: &ForkMap, off: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        for (pos, len) in map.locate(self.bs, off, buf.len() as u64)? {
            let piece = &mut buf[done..done + len as usize];
            self.dev.read_at(self.base + pos, piece)?;
            self.apply_overlay(self.base + pos, piece);
            done += len as usize;
        }
        Ok(())
    }

    /// Corrects contents read from disk where the journal knows better.
    fn apply_overlay(&self, off: u64, buf: &mut [u8]) {
        let end = off + buf.len() as u64;
        let first = self.overlay.partition_point(|(at, page)| at + page.len() as u64 <= off);
        for (at, page) in self.overlay[first..].iter().take_while(|(at, _)| *at < end) {
            let (from, to) = (off.max(*at), end.min(at + page.len() as u64));
            buf[(from - off) as usize..(to - off) as usize]
                .copy_from_slice(&page[(from - at) as usize..(to - at) as usize]);
        }
    }
}

/// The resource fork of an open file.
struct ResourceFork {
    file: Arc<File>,
    map: ForkMap,
    contents: Contents,
}

impl Fork for ResourceFork {
    fn size(&self) -> u64 {
        self.map.size
    }
    fn read(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        // As long as this is locked, nobody can delete the file, so nothing else gets its place on the disk.
        let b = self.file.read();
        if b.deleted { Err(Error::NotFound) } else { self.contents.read(&self.map, at, buf) }
    }
}

/// An open file or folder.
pub struct Handle {
    file: Arc<File>,
    /// Names with a leading dot count as hidden.
    dot: bool,
    /// Path as it is written on the drive.
    pub path: Vec<u16>,
    /// Reached through a link, so the same contents can be open under different names.
    pub linked: bool,
}

struct State {
    vol: Volume,
    /// Open files by number, with the number of handles.
    open: HashMap<u32, (Arc<File>, usize)>,
    last_change: Instant,
    last_commit: Instant,
    /// The computer sleeps. Nothing may be changed until it is certain that the disk is still the same.
    asleep: bool,
    /// The list of files is being searched, because something in it is damaged. Items must not come or go meanwhile.
    is_searching: bool,
}

pub struct FileSystem {
    dev: Arc<SameDisk>,
    bs: u32,
    base: u64,
    contents: Contents,
    /// The header on the disk when the volume was opened.
    first_header: Option<[u8; VOLUME_HEADER_SIZE]>,
    state: Mutex<State>,
    awake: Condvar,
    /// If that is no longer possible, something may be lost.
    was_writable: bool,
    /// File contents were written since the last commit.
    data_written: AtomicBool,
    /// Only one at a time can search the list of files.
    turn: Mutex<()>,
    searching: Searching,
}

struct Found {
    /// The entry in its folder, which is what gets renamed or deleted.
    entry: Item,
    /// What it stands for once links are followed.
    rec: Record,
    /// Target of a symbolic link that cannot be followed.
    text: Option<Vec<u8>>,
    path: Vec<u16>,
}

fn header_on_disk(dev: &dyn BlockDevice, base: u64) -> Result<[u8; VOLUME_HEADER_SIZE]> {
    let mut b = [0; VOLUME_HEADER_SIZE];
    dev.read_at(base + VOLUME_HEADER_OFFSET, &mut b)?;
    Ok(b)
}

/// A number that is practically never the same for different contents.
pub(crate) fn number_of(b: &[u8]) -> u64 {
    b.iter().fold(0xCBF2_9CE4_8422_2325, |n, &b| (n ^ u64::from(b)).wrapping_mul(0x100_0000_01B3))
}

fn starts_with_dot(name: &[u16]) -> bool {
    name.first() == Some(&(b'.' as u16))
}

pub(crate) fn split(path: &[u16]) -> impl DoubleEndedIterator<Item = &[u16]> {
    path.split(|&c| c == BACKSLASH).filter(|p| !p.is_empty())
}

impl State {
    fn blocks_for(&self, size: u64) -> Result<u32> {
        let blocks = size.div_ceil(u64::from(self.vol.block_size()));
        u32::try_from(blocks).ok().filter(|&b| b <= self.vol.header().total_blocks()).ok_or(Error::NoSpace)
    }

    fn info(&mut self, rec: &Record, name: &[u16], text: Option<&[u8]>) -> Info {
        let mut info = basic_info(rec, starts_with_dot(name));
        if let Some(t) = text {
            info.size = t.len() as u64;
        } else if rec.is_compressed() {
            info.size = decmpfs::size(&mut self.vol, rec).unwrap_or(0);
            info.allocated = self.bytes(rec.fork(ForkKind::Resource).blocks);
        } else if !rec.is_folder() {
            let fork = rec.fork(ForkKind::Data);
            (info.size, info.allocated) = (fork.size, self.bytes(fork.blocks));
        }
        // An open file may be ahead of its record. If it is busy right now, the record has to do.
        if let Some((f, _)) = self.open.get(&rec.id())
            && let Ok(b) = f.body.try_read()
            && !f.folder
        {
            (info.size, info.allocated) = (b.size, self.bytes(b.map.blocks).max(info.allocated));
        }
        info
    }

    fn bytes(&self, blocks: u32) -> u64 {
        u64::from(blocks) * u64::from(self.vol.block_size())
    }

    /// Names that look the same on Windows, for comparisons.
    fn name_key(&self, name: &[u16]) -> Vec<u16> {
        if self.vol.is_case_sensitive() { name.to_vec() } else { unicode::fold(&unicode::decompose(name)) }
    }

    /// Everything in a folder with the names Windows gets to see. Those are always unique. The second part is
    /// false if something is missing.
    fn entries(&mut self, folder: u32) -> Result<(Vec<(Item, Vec<u16>)>, bool)> {
        let (mut items, is_whole) = self.vol.list(folder)?;
        items.retain(|i| !self.vol.is_internal(i));
        let mut list: Vec<(Item, Vec<u16>)> =
            items.into_iter().map(|i| { let shown = names::to_windows(&i.name); (i, shown) }).collect();
        // Names without replaced characters keep precedence, because they are looked up first.
        names::make_unique(&mut list, |i, shown| unicode::decompose(shown) == i.name, |n| self.name_key(n));
        Ok((list, is_whole))
    }

    /// Finds the item Windows means by a name, and the name in its proper spelling.
    fn child(&mut self, folder: u32, name: &[u16]) -> Result<Option<(Item, Vec<u16>)>> {
        for c in names::candidates(name) {
            if let Some(i) = self.vol.find(folder, &c)?
                && !self.vol.is_internal(&i)
            {
                let shown = names::to_windows(&i.name);
                return Ok(Some((i, shown)));
            }
        }
        if names::needs_folder_scan(name) {
            let wanted = self.name_key(name);
            let (list, _) = self.entries(folder)?;
            return Ok(list.into_iter().find(|(_, shown)| self.name_key(shown) == wanted));
        }
        Ok(None)
    }

    /// Finds the entry for a path without following a link at its end.
    fn locate(&mut self, path: &[u16]) -> Result<(Item, Vec<u16>)> {
        let mut cur = self.vol.item(ID_ROOT)?.ok_or(Error::NotFound)?;
        let mut proper = Vec::with_capacity(path.len());
        let mut parts = split(path).peekable();
        while let Some(part) = parts.next() {
            let missing = || if parts.peek().is_some() { Error::PathNotFound } else { Error::NotFound };
            let folder = self.vol.follow_hard_link(cur)?;
            if !folder.rec.is_folder() {
                return Err(Error::PathNotFound);
            }
            let (item, shown) = self.child(folder.rec.id(), part)?.ok_or_else(missing)?;
            proper.push(BACKSLASH);
            proper.extend(shown);
            cur = item;
        }
        if proper.is_empty() {
            proper.push(BACKSLASH);
        }
        Ok((cur, proper))
    }

    fn resolve(&mut self, path: &[u16]) -> Result<Found> {
        let (entry, path) = self.locate(path)?;
        let (rec, text) = self.follow(&entry)?;
        Ok(Found { entry, rec, text, path })
    }

    /// Follows a link to a file. Links to folders are not followed, because copying a folder
    /// would never end if one of them leads back to it.
    fn follow(&mut self, entry: &Item) -> Result<(Record, Option<Vec<u8>>)> {
        if entry.rec.id() == 0 {
            return Err(Error::corrupt("an entry in a folder is unreadable"));
        }
        if !entry.rec.is_symlink() {
            return Ok((self.vol.follow_hard_link(entry.clone())?.rec, None));
        }
        let text = self.vol.read_small(&entry.rec, 4096)?;
        match self.walk(entry.parent, &String::from_utf8_lossy(&text), 0)? {
            Some(target) if !target.rec.is_folder() => Ok((target.rec, None)),
            _ => Ok((entry.rec.clone(), Some(text))),
        }
    }

    /// Follows a Unix path from a folder. `None` if it leads nowhere on this volume.
    fn walk(&mut self, folder: u32, path: &str, depth: u32) -> Result<Option<Item>> {
        if depth > MAX_LINK_DEPTH {
            return Ok(None);
        }
        // Only the number of a folder is needed. Nothing else about it has to be readable.
        let mut cur = Some(Item::folder(folder));
        let mut rest = path;
        if path.starts_with('/') {
            cur = Some(Item::folder(ID_ROOT));
            // On a Mac, the volume itself is a folder below /Volumes.
            let label = String::from_utf16_lossy(&self.vol.label()?).replace('/', ":");
            if label.is_empty() && self.vol.is_rescued() && path.starts_with("/Volumes/") {
                return Err(Error::corrupt("the name of the volume is lost"));
            }
            if let Some(inside) = path.strip_prefix("/Volumes/").and_then(|p| p.strip_prefix(label.as_str()))
                && (inside.is_empty() || inside.starts_with('/'))
            {
                rest = inside;
            }
        }
        for part in rest.split('/').filter(|p| !p.is_empty() && *p != ".") {
            let Some(folder) = cur.filter(|i| i.rec.is_folder()) else { return Ok(None) };
            if part == ".." {
                let parent = self.vol.above(folder.rec.id())?;
                cur = (parent != ID_ROOT_PARENT).then(|| Item::folder(parent));
                continue;
            }
            let name: Vec<u16> = part.encode_utf16().map(|c| if c == b':' as u16 { b'/' as u16 } else { c }).collect();
            let Some(item) = self.vol.find(folder.rec.id(), &unicode::decompose(&name))? else { return Ok(None) };
            if item.rec.id() == 0 {
                // The link must not look like a short text then.
                return Err(Error::corrupt("the target of a link is unreadable"));
            }
            cur = if item.rec.is_symlink() {
                let text = self.vol.read_small(&item.rec, 4096)?;
                self.walk(item.parent, &String::from_utf8_lossy(&text), depth + 1)?
            } else {
                Some(self.vol.follow_hard_link(item)?)
            };
        }
        Ok(cur)
    }

    /// What is needed to open a file or folder. Nothing if it is already open.
    fn body_of(&mut self, found: &Found) -> Result<Option<Body>> {
        let (rec, id) = (found.rec.clone(), found.rec.id());
        if self.open.contains_key(&id) {
            return Ok(None);
        }
        let backup = matches!(self.vol.check_backup(id), Err(Error::Denied(_)));
        let (mut map, mut source, mut size) = (ForkMap::default(), Source::Plain, 0);
        if let Some(t) = found.text.clone() {
            size = t.len() as u64;
            source = Source::Text(t);
        } else if rec.is_compressed() {
            let packed = Compressed::open(&mut self.vol, &rec)?;
            size = packed.size;
            source = Source::Compressed(packed);
        } else if !rec.is_folder() {
            let fork = rec.fork(ForkKind::Data);
            size = fork.size;
            map = self.vol.known_map(id, ForkKind::Data, &fork)?;
        }
        Ok(Some(Body { backup, rec, map, size, valid: size, source, deleted: false }))
    }

    fn open_found(&mut self, found: Found, body: Option<Body>) -> (Handle, Info) {
        let Found { entry, rec, text, path } = found;
        let id = rec.id();
        let is_late = self.vol.read_only().is_some();
        let new = body.map(|b| Arc::new(File { id, folder: rec.is_folder(), is_late, body: RwLock::new(b) }));
        let known = self.open.get(&id).map(|(f, _)| f.clone());
        let file = known.or(new).expect("it is already open, or this is what it needs");
        self.open.entry(id).or_insert_with(|| (file.clone(), 0)).1 += 1;
        let info = self.info(&rec, &entry.name, text.as_deref());
        let handle = Handle { file, dot: starts_with_dot(&entry.name), path, linked: id != entry.rec.id() };
        (handle, info)
    }

    /// Splits a path into its folder and the last name.
    fn parent_of<'a>(&mut self, path: &'a [u16]) -> Result<(u32, &'a [u16])> {
        let name = split(path).next_back().ok_or(Error::InvalidName)?;
        let end = path.len() - path.iter().rev().take_while(|&&c| c == BACKSLASH).count() - name.len();
        let folder = self.locate(&path[..end]).map_err(|e| match e {
            Error::NotFound => Error::PathNotFound,
            e => e,
        })?;
        let folder = self.vol.follow_hard_link(folder.0)?;
        if folder.rec.is_folder() { Ok((folder.rec.id(), name)) } else { Err(Error::PathNotFound) }
    }

    /// Records the size of an open file, as far as its contents are on disk. This does not count
    /// as a change. Windows closes files seconds after the last program did, and the volume would
    /// stay open for longer than necessary.
    fn save(&mut self, file: &File, b: &mut Body) -> Result<()> {
        let size = b.size.min(b.valid);
        if file.folder || b.deleted || b.map.size == size || !matches!(b.source, Source::Plain) {
            return Ok(());
        }
        b.rec = self.vol.edit(file.id, |r| {
            let mut fork = r.fork(ForkKind::Data);
            fork.size = size;
            r.set_fork(ForkKind::Data, &fork);
        })?;
        b.map.size = size;
        Ok(())
    }

    fn commit(&mut self, wait: bool) -> Result<()> {
        let files: Vec<Arc<File>> = self.open.values().map(|(f, _)| f.clone()).collect();
        // Even if one of them cannot be saved, the others can.
        let mut saved = Ok(());
        for f in files {
            let body = if wait { Some(f.write()) } else { f.body.try_write().ok() };
            if let Some(mut b) = body {
                saved = saved.and(self.save(&f, &mut b));
            }
        }
        self.last_commit = Instant::now();
        self.vol.commit().and(saved)
    }

    /// Contents of a deleted file are gone, even if it is still open somewhere.
    fn forget_deleted(&mut self, id: u32) -> Result<()> {
        if self.vol.thread(id)?.is_none()
            && let Some((f, _)) = self.open.get(&id)
        {
            let mut b = f.write();
            b.deleted = true;
            b.map = ForkMap::default();
            b.source = Source::Text(Vec::new());
            (b.size, b.valid) = (0, 0);
        }
        Ok(())
    }
}

fn basic_info(rec: &Record, dot: bool) -> Info {
    Info {
        id: rec.id().into(),
        folder: rec.is_folder(),
        size: 0,
        allocated: 0,
        created: windows_date(rec.create_date()),
        modified: windows_date(rec.content_date()),
        changed: windows_date(rec.attribute_date()),
        accessed: windows_date(rec.access_date()),
        hidden: dot || rec.is_hidden(),
        // Windows uses this mark on folders for something else entirely.
        read_only: !rec.is_folder() && rec.is_locked(),
        offline: false,
    }
}

impl FileSystem {
    pub fn new(vol: Volume) -> Self {
        let (dev, bs, base) = (vol.dev.clone(), vol.block_size(), vol.base);
        FileSystem {
            first_header: header_on_disk(&*vol.dev, vol.base).ok(),
            contents: Contents { dev: dev.clone(), bs, base, overlay: vol.cache.overlay_pages().into() },
            dev,
            bs,
            base,
            was_writable: vol.read_only().is_none(),
            state: Mutex::new(State {
                vol,
                open: HashMap::new(),
                last_change: Instant::now(),
                last_commit: Instant::now(),
                asleep: false,
                is_searching: false,
            }),
            awake: Condvar::new(),
            data_written: AtomicBool::new(false),
            turn: Mutex::default(),
            searching: Searching::default(),
        }
    }

    /// If an unexpected error has ended a change in the middle, it must never get to the disk.
    fn usable<'a>(state: LockResult<MutexGuard<'a, State>>) -> MutexGuard<'a, State> {
        state.unwrap_or_else(|e| {
            let mut s = e.into_inner();
            s.vol.read_only = Some(ReadOnly::WriteFailed);
            s
        })
    }

    fn lock_even_asleep(&self) -> MutexGuard<'_, State> {
        Self::usable(self.state.lock())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let s = self.lock_even_asleep();
        Self::usable(self.awake.wait_while(s, |s| s.asleep))
    }

    /// For everything that adds, moves or removes items.
    fn lock_list(&self) -> MutexGuard<'_, State> {
        let s = self.lock_even_asleep();
        Self::usable(self.awake.wait_while(s, |s| s.asleep || s.is_searching))
    }

    /// Runs something that only reads. If one of the lists turns out to be damaged, everything that is left of
    /// it is found first, and then it runs again.
    fn reading<T>(&self, f: impl Fn(&mut State) -> Result<T>) -> (MutexGuard<'_, State>, Result<T>) {
        let mut s = self.lock();
        let first = f(&mut s);
        let trouble = s.vol.take_trouble();
        if trouble == Troubles::NONE || s.vol.begin_search(trouble).is_none() {
            return (s, first);
        }
        // From here on, others can change something whenever this one waits. So nothing of the first attempt may be used, even
        // if nobody finds anything.
        drop((s, first));
        // If somebody else is already searching, it is enough to wait for that.
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        s = self.search(trouble);
        let again = f(&mut s);
        s.vol.take_trouble();
        (s, again)
    }

    /// Finds everything that is left of the lists with this trouble, unless that is already known or the disk is gone.
    fn search(&self, trouble: Troubles) -> MutexGuard<'_, State> {
        let mut s = self.lock();
        let Some(search) = s.vol.begin_search(trouble) else { return s };
        // Whatever was changed up to now gets to the disk at once, because the search can take minutes.
        // If only a single file cannot be saved, whoever is writing to it hears about it later.
        if s.vol.is_in_use() || self.data_written.load(Ordering::Relaxed) {
            let _ = s.commit(true);
        }
        if s.vol.read_only == Some(ReadOnly::WriteFailed) || s.vol.cache.dirty_bytes() > 0 {
            return s;
        }
        let (mut cache, changes) = (s.vol.cache.twin(), s.vol.changes_to_pieces);
        s.is_searching = true;
        drop(s);
        // Everybody else can go on, except for those who add or remove something.
        let unexpected_end = Done(self);
        let mut found = search.run(&mut cache, &self.searching);
        s = self.lock();
        // They have to wait until the result is in use as well. Otherwise it would not know about what they do.
        std::mem::forget(unexpected_end);
        s.is_searching = false;
        self.awake.notify_all();
        if let Ok(found) = &mut found
            && trouble.pieces != Trouble::None
            && s.vol.changes_to_pieces != changes
        {
            // Files have grown meanwhile, and the list of their pieces is a different one now. The bad places are known, so it does
            // not take long to read the others once more.
            s.vol.cache.know_bad_pages_of(&mut cache);
            let again = s.vol.begin_search(Troubles { pieces: trouble.pieces, ..Troubles::NONE });
            let Some(Ok(new)) = again.map(|search| search.run(&mut s.vol.cache, &self.searching)) else { return s };
            found.pieces = new.pieces;
        }
        if let Ok(found) = found {
            s.vol.use_found(found);
        }
        s
    }

    /// What was left of a damaged list of files, for the log.
    pub fn describe_damage(&self) -> Option<String> {
        self.lock_even_asleep().vol.damage()
    }

    /// Whether the list of files is being searched, because it is damaged.
    pub fn searching(&self) -> &Searching {
        &self.searching
    }

    /// Prepares a check of the whole volume: everything that was changed up to now gets to the disk, and the result shows the disk
    /// as it is then.
    pub fn begin_check(&self) -> Still {
        let mut s = self.lock();
        // If that is not possible, the disk is still in order as it is.
        let _ = s.commit(true);
        self.dev.still()
    }

    /// A check has found something, so nothing new is written from now on.
    pub fn stop_because_of_damage(&self) {
        self.lock().vol.stop_after_check();
    }

    fn small_blocks(&self) -> bool {
        (self.bs as usize) < PAGE
    }

    // ---- about the volume ----

    pub fn volume_info(&self) -> Result<VolumeInfo> {
        let mut s = self.lock();
        let label = names::to_windows(&s.vol.label()?);
        Ok(VolumeInfo { total: s.vol.header().volume_size(), free: s.vol.free_bytes(), label })
    }

    pub fn set_label(&self, label: &[u16]) -> Result<()> {
        let mut s = self.lock_list();
        let old = s.vol.label()?;
        let new = names::for_renamed_item(&old, label)?;
        s.last_change = Instant::now();
        s.vol.set_label(&new)
    }

    pub fn is_case_sensitive(&self) -> bool {
        self.lock().vol.is_case_sensitive()
    }

    /// Why nothing can be written, if that is the case.
    pub fn read_only(&self) -> Option<ReadOnly> {
        self.lock_even_asleep().vol.read_only()
    }

    pub fn block_size(&self) -> u32 {
        self.bs
    }

    /// Date of formatting, as in [`Info`].
    pub fn created(&self) -> u64 {
        windows_date(self.lock().vol.header().create_date())
    }

    /// Identifies the volume, as far as HFS+ allows that.
    pub fn serial(&self) -> u32 {
        let s = self.lock();
        let h = s.vol.header();
        h.create_date() ^ h.total_blocks().rotate_left(16)
    }

    /// The number macOS uses to recognise the volume. 0 if no Mac has given it one yet.
    pub fn mac_id(&self) -> u64 {
        const IN_FINDER_INFO: usize = 80 + 24;
        be64(self.lock().vol.header().raw(), IN_FINDER_INFO)
    }

    // ---- finding and opening ----

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        self.reading(|s| {
            let f = s.resolve(path)?;
            Ok(s.info(&f.rec, &f.entry.name, f.text.as_deref()))
        })
        .1
    }

    pub fn open(&self, path: &[u16]) -> Result<(Handle, Info)> {
        let (mut s, found) = self.reading(|s| {
            let found = s.resolve(path)?;
            let body = s.body_of(&found)?;
            Ok((found, body))
        });
        let (found, body) = found?;
        Ok(s.open_found(found, body))
    }

    /// Must be called once for every handle. Brings the file into its final state.
    pub fn close(&self, h: Handle) -> Result<()> {
        let filled = self.fill_gap(&h.file);
        let mut s = self.lock();
        let id = h.file.id;
        let last = match s.open.get_mut(&id) {
            Some((f, n)) if Arc::ptr_eq(f, &h.file) => {
                *n -= 1;
                *n == 0
            }
            _ => false,
        };
        if !last {
            return filled;
        }
        s.open.remove(&id);
        let mut b = h.file.write();
        let mut result = filled;
        let is_plain = !h.file.folder && !h.file.is_late && !b.deleted && matches!(b.source, Source::Plain);
        if is_plain && s.vol.read_only.is_some() && b.map.size != b.size {
            result = result.and(Err(Error::unsaved()));
        } else if is_plain && s.vol.read_only.is_none() {
            let needed = b.size.div_ceil(u64::from(self.bs)) as u32;
            if b.map.blocks > needed && b.size <= b.valid {
                // Space reserved in advance.
                result = result.and(s.vol.resize(id, ForkKind::Data, &mut b.map, needed));
            }
            result = result.and(s.save(&h.file, &mut b));
        }
        result
    }

    pub fn info(&self, h: &Handle) -> Info {
        let b = h.file.read();
        self.body_info(&h.file, &b, h.dot)
    }

    fn body_info(&self, f: &File, b: &Body, dot: bool) -> Info {
        let mut info = basic_info(&b.rec, dot);
        info.folder = f.folder;
        info.size = if f.folder { 0 } else { b.size };
        let kind = if matches!(b.source, Source::Compressed(_)) { ForkKind::Resource } else { ForkKind::Data };
        let blocks = if kind == ForkKind::Data { b.map.blocks } else { b.rec.fork(kind).blocks };
        info.allocated = u64::from(blocks) * u64::from(self.bs);
        info
    }

    pub fn list(&self, h: &Handle) -> Result<Listing> {
        if !h.file.folder {
            return Err(Error::NotADirectory);
        }
        self.reading(|s| {
            let (list, is_whole) = s.entries(h.file.id)?;
            let mut entries = Vec::new();
            for (item, name) in list {
                // An unreadable link must not hide the rest of the folder. After the first one, everything is done again
                // anyway, and every further look at a bad place could take many seconds.
                let followed = if s.vol.has_trouble() { None } else { s.follow(&item).ok() };
                let (rec, text) = followed.unwrap_or_else(|| (item.rec.clone(), None));
                entries.push(Entry { info: s.info(&rec, &item.name, text.as_deref()), name });
            }
            Ok(Listing { entries, is_whole })
        })
        .1
    }

    /// One entry of an open folder, with its name in the proper spelling.
    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        if !h.file.folder {
            return Err(Error::NotADirectory);
        }
        self.reading(|s| {
            let (item, name) = s.child(h.file.id, name)?.ok_or(Error::NotFound)?;
            let (rec, text) = s.follow(&item).unwrap_or_else(|_| (item.rec.clone(), None));
            Ok(Entry { info: s.info(&rec, &item.name, text.as_deref()), name })
        })
        .1
    }

    /// Info about the folder above, for the entry "..".
    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        self.reading(|s| {
            let parent = s.vol.thread(h.file.id)?.map_or(ID_ROOT, |t| t.parent.max(ID_ROOT));
            let item = s.vol.item(parent)?.ok_or(Error::NotFound)?;
            Ok(s.info(&item.rec, &item.name, None))
        })
        .1
    }

    // ---- resource forks ----

    /// Names of the files in a folder that have a resource fork, and the size of the file it becomes. No size means that
    /// something is wrong with the file. Then only an attempt can tell whether there is one.
    pub fn resource_forks(&self, h: &Handle) -> Result<Vec<(Vec<u16>, Option<u64>)>> {
        if !h.file.folder {
            return Err(Error::NotADirectory);
        }
        self.reading(|s| {
            let mut out = Vec::new();
            for (item, name) in s.entries(h.file.id)?.0 {
                match s.follow(&item).map(|(rec, _)| rec.resource_size()) {
                    Ok(0) => {}
                    Ok(size) => out.push((name, AppleDouble::size_with(size))),
                    // Nobody may think that this is all.
                    Err(Error::Io(e)) if !s.vol.has_answer() => return Err(Error::Io(e)),
                    // Only this file is damaged, or the place of a link.
                    Err(_) => out.push((name, None)),
                }
            }
            Ok(out)
        })
        .1
    }

    /// The resource fork of a file, if it has one.
    pub fn resource_fork(&self, h: &Handle) -> Result<Option<AppleDouble>> {
        self.reading(|s| {
            let rec = h.file.read().rec.clone();
            if rec.resource_size() == 0 {
                return Ok(None);
            }
            let map = s.vol.known_map(rec.id(), ForkKind::Resource, &rec.fork(ForkKind::Resource))?;
            let fork = ResourceFork { file: h.file.clone(), map, contents: self.contents.clone() };
            AppleDouble::new(&rec.finder_info(), Box::new(fork)).map(Some)
        })
        .1
    }

    // ---- contents ----

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        if h.file.folder {
            return Err(Error::IsADirectory);
        }
        let b = h.file.read();
        let n = b.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..n];
        match &b.source {
            Source::Compressed(c) => c.read(off, buf)?,
            Source::Text(t) => buf.copy_from_slice(&t[off as usize..off as usize + n]),
            Source::Plain => {
                let known = b.valid.saturating_sub(off).min(n as u64) as usize;
                self.contents.read(&b.map, off, &mut buf[..known])?;
                buf[known..].fill(0);
            }
        }
        Ok(n)
    }

    /// Writes contents to blocks the file already has. `vol` is needed for small blocks.
    fn put(&self, vol: Option<&mut Volume>, map: &ForkMap, off: u64, data: &[u8]) -> Result<()> {
        let mut done = 0;
        let mut vol = vol;
        for (pos, len) in map.locate(self.bs, off, data.len() as u64)? {
            let piece = &data[done..done + len as usize];
            self.dev.write_contents(self.base + pos, piece)?;
            if let Some(v) = vol.as_deref_mut() {
                v.cache.written_directly(self.base + pos, piece);
            }
            done += len as usize;
        }
        self.data_written.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Writes zeros behind the contents, up to a position, but only a certain number of them at once.
    fn put_zeros(&self, vol: Option<&mut Volume>, b: &mut Body, until: u64) -> Result<()> {
        let n = (until - b.valid).min(PIECE);
        self.put(vol, &b.map, b.valid, &vec![0; n as usize])?;
        b.valid += n;
        Ok(())
    }

    /// Fills the part of a file that was reserved but never written with zeros. That can take minutes, so
    /// nothing stays locked for all of it. Otherwise the computer would not wait before it sleeps.
    fn fill_gap(&self, f: &File) -> Result<()> {
        if f.folder || { let b = f.read(); b.valid >= b.size } {
            return Ok(());
        }
        loop {
            let s = self.lock();
            if s.vol.read_only.is_some() {
                return Err(Error::ReadOnly);
            }
            let mut b = f.write();
            if b.valid >= b.size || !matches!(b.source, Source::Plain) {
                return Ok(());
            }
            let mut s = self.small_blocks().then_some(s);
            let until = b.size;
            self.put_zeros(s.as_mut().map(|s| &mut s.vol), &mut b, until)?;
        }
    }

    /// Gives a file room for `size` bytes, with something extra if it grows step by step.
    fn make_room(&self, s: &mut State, f: &File, b: &mut Body, size: u64, ahead: bool) -> Result<()> {
        let needed = s.blocks_for(size)?;
        if needed <= b.map.blocks {
            return Ok(());
        }
        let extra = if ahead { b.map.blocks.min((ADVANCE_BYTES / u64::from(self.bs)) as u32) } else { 0 };
        let generous = needed.saturating_add(extra);
        s.last_change = Instant::now();
        if extra > 0 && u64::from(generous) * u64::from(self.bs) < s.vol.free_bytes() {
            match s.vol.resize(f.id, ForkKind::Data, &mut b.map, generous) {
                Err(Error::NoSpace) => {}
                r => return r,
            }
        }
        s.vol.resize(f.id, ForkKind::Data, &mut b.map, needed)
    }

    fn check_writable(&self, s: &State, f: &File) -> Result<()> {
        if s.vol.read_only.is_some() || f.is_late {
            Err(Error::ReadOnly)
        } else if f.folder {
            Err(Error::IsADirectory)
        } else if f.read().backup {
            Err(Error::Denied("Time Machine backups cannot be changed"))
        } else {
            Ok(())
        }
    }

    /// Before the first change to a compressed file it becomes an ordinary one.
    fn unpack(&self, s: &mut State, f: &File, b: &mut Body) -> Result<()> {
        match &b.source {
            Source::Plain => return Ok(()),
            Source::Text(_) => return Err(Error::Denied("this link leads to a folder or to nowhere")),
            Source::Compressed(_) => {}
        }
        let Source::Compressed(packed) = std::mem::replace(&mut b.source, Source::Plain) else { return Ok(()) };
        let mut map = ForkMap::default();
        let blocks = s.blocks_for(packed.size)?;
        let mut copy = || -> Result<()> {
            s.vol.resize(f.id, ForkKind::Data, &mut map, blocks)?;
            let mut buf = vec![0u8; 1 << 20];
            let mut pos = 0;
            while pos < packed.size {
                let n = (packed.size - pos).min(buf.len() as u64) as usize;
                packed.read(pos, &mut buf[..n])?;
                self.put(self.small_blocks().then_some(&mut s.vol), &map, pos, &buf[..n])?;
                pos += n as u64;
            }
            Ok(())
        };
        if let Err(e) = copy() {
            let _ = s.vol.resize(f.id, ForkKind::Data, &mut map, 0);
            b.source = Source::Compressed(packed);
            return Err(e);
        }
        b.rec = s.vol.drop_compression(f.id)?;
        b.map = map;
        (b.size, b.valid) = (packed.size, packed.size);
        s.save(f, b)
    }

    /// Writes at a position, or at the end without one. A `constrained` write never makes the
    /// file longer: Windows writes back whole memory pages that way.
    pub fn write(&self, h: &Handle, off: Option<u64>, data: &[u8], constrained: bool) -> Result<(usize, Info)> {
        let f = &h.file;
        loop {
            let mut s = self.lock();
            self.check_writable(&s, f)?;
            let mut b = f.write();
            if b.deleted {
                return Ok((data.len(), self.body_info(f, &b, h.dot)));
            }
            let off = off.unwrap_or(b.size);
            let len = if constrained { b.size.saturating_sub(off).min(data.len() as u64) as usize } else { data.len() };
            if len == 0 {
                return Ok((0, self.body_info(f, &b, h.dot)));
            }
            let end = off.checked_add(len as u64).ok_or(Error::NoSpace)?;
            self.unpack(&mut s, f, &mut b)?;
            self.make_room(&mut s, f, &mut b, end, true)?;
            s.last_change = Instant::now();
            // With small blocks, the metadata cache has to hear about the new contents.
            let mut s = self.small_blocks().then_some(s);
            let mut vol = s.as_mut().map(|s| &mut s.vol);
            // A long gap is filled step by step, see `fill_gap`.
            let mut r = if off > b.valid { self.put_zeros(vol.as_deref_mut(), &mut b, off) } else { Ok(()) };
            if r.is_ok() && off > b.valid {
                continue;
            }
            r = r.and_then(|()| self.put(vol, &b.map, off, &data[..len]));
            if let Err(e) = r {
                // Nobody knows what is behind the end of the file now.
                b.valid = b.valid.min(b.size);
                return Err(e);
            }
            b.valid = b.valid.max(end);
            b.size = b.size.max(end);
            return Ok((len, self.body_info(f, &b, h.dot)));
        }
    }

    /// Makes a file shorter or longer.
    pub fn set_size(&self, h: &Handle, size: u64) -> Result<Info> {
        let f = &h.file;
        let mut s = self.lock();
        self.check_writable(&s, f)?;
        let mut b = f.write();
        if !b.deleted && size != b.size {
            if size == 0 && matches!(b.source, Source::Compressed(_)) {
                b.rec = s.vol.drop_compression(f.id)?;
                b.source = Source::Plain;
                (b.size, b.valid) = (0, 0);
            }
            self.unpack(&mut s, f, &mut b)?;
            if size > b.size {
                self.make_room(&mut s, f, &mut b, size, false)?;
            } else {
                let needed = s.blocks_for(size)?;
                b.valid = b.valid.min(size);
                b.size = size;
                s.save(f, &mut b)?;
                if needed < b.map.blocks {
                    s.vol.resize(f.id, ForkKind::Data, &mut b.map, needed)?;
                }
            }
            b.size = size;
            s.last_change = Instant::now();
        }
        Ok(self.body_info(f, &b, h.dot))
    }

    /// Reserves space without changing the size, unless the file is longer than that.
    pub fn set_allocation(&self, h: &Handle, bytes: u64) -> Result<Info> {
        if bytes < h.file.read().size {
            return self.set_size(h, bytes);
        }
        let f = &h.file;
        let mut s = self.lock();
        self.check_writable(&s, f)?;
        let mut b = f.write();
        if !b.deleted && matches!(b.source, Source::Plain) {
            self.make_room(&mut s, f, &mut b, bytes, false)?;
        }
        Ok(self.body_info(f, &b, h.dot))
    }

    // ---- changing the tree ----

    pub fn create(&self, path: &[u16], folder: bool, basics: &Basics) -> Result<(Handle, Info)> {
        let mut s = self.lock_list();
        let (parent, name) = s.parent_of(path)?;
        if s.child(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let raw = names::for_new_item(name)?;
        s.last_change = Instant::now();
        let mut item = s.vol.create(parent, &raw, folder)?;
        if basics.hidden == Some(true) || basics.read_only == Some(true) {
            item.rec = s.vol.edit(item.rec.id(), |r| apply(r, basics, starts_with_dot(&raw)))?;
        }
        let path = s.locate(path)?.1;
        let found = Found { rec: item.rec.clone(), entry: item, text: None, path };
        let body = s.body_of(&found)?;
        Ok(s.open_found(found, body))
    }

    /// Empties an existing file, because it is about to get new contents.
    pub fn overwrite(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        self.set_size(h, 0)?;
        self.set_basics(h, &Basics { modified: Some(windows_now()), ..*basics })
    }

    pub fn set_basics(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        let mut s = self.lock();
        if s.vol.read_only.is_some() || h.file.is_late {
            return Err(Error::ReadOnly);
        }
        let mut b = h.file.write();
        if b.backup {
            return Err(Error::Denied("Time Machine backups cannot be changed"));
        }
        if !b.deleted {
            b.rec = s.vol.edit(h.file.id, |r| apply(r, basics, h.dot))?;
            s.last_change = Instant::now();
        }
        Ok(self.body_info(&h.file, &b, h.dot))
    }

    /// Whether [`Self::delete`] would work.
    pub fn can_delete(&self, path: &[u16]) -> Result<()> {
        let mut s = self.lock_list();
        if s.vol.read_only().is_some() {
            return Err(Error::ReadOnly);
        }
        let (entry, _) = s.locate(path)?;
        if entry.rec.id() == ID_ROOT {
            return Err(Error::Denied("this is the volume itself"));
        }
        s.vol.check_place(entry.parent)?;
        if entry.rec.is_folder_hard_link() {
            return Err(Error::Denied("Time Machine backups cannot be changed"));
        }
        if entry.rec.is_folder() && !s.vol.children(entry.rec.id())?.is_empty() {
            return Err(Error::NotEmpty);
        }
        Ok(())
    }

    pub fn delete(&self, path: &[u16]) -> Result<()> {
        let mut s = self.lock_list();
        let (entry, _) = s.locate(path)?;
        if entry.rec.id() == ID_ROOT {
            return Err(Error::Denied("this is the volume itself"));
        }
        let content = s.vol.follow_hard_link(entry.clone())?.rec.id();
        s.last_change = Instant::now();
        s.vol.remove(entry.parent, &entry.name)?;
        s.forget_deleted(content)
    }

    pub fn rename(&self, path: &[u16], new_path: &[u16], replace: bool) -> Result<()> {
        let mut s = self.lock_list();
        let (entry, _) = s.locate(path)?;
        if entry.rec.id() == ID_ROOT {
            return Err(Error::Denied("this is the volume itself"));
        }
        let (folder, name) = s.parent_of(new_path)?;
        let mut raw = names::for_renamed_item(&entry.name, name)?;
        let mut replaced = None;
        if let Some((target, _)) = s.child(folder, name)?
            && target.rec.id() != entry.rec.id()
        {
            if !replace {
                return Err(Error::Exists);
            }
            replaced = Some(s.vol.follow_hard_link(target.clone())?.rec.id());
            if s.vol.find(folder, &raw)?.is_none() {
                raw = target.name;
            }
        }
        s.last_change = Instant::now();
        s.vol.rename((entry.parent, &entry.name), (folder, &raw), replace)?;
        // The date of the change is part of what open handles report.
        if let Some((f, _)) = s.open.get(&entry.rec.id()).cloned()
            && let Some(item) = s.vol.item(entry.rec.id())?
        {
            f.write().rec = item.rec;
        }
        replaced.map_or(Ok(()), |id| s.forget_deleted(id))
    }

    // ---- keeping the disk up to date ----

    pub fn flush_file(&self, h: &Handle) -> Result<()> {
        self.flush(Some(h))
    }

    /// Brings one file, or everything, safely to disk.
    pub fn flush(&self, h: Option<&Handle>) -> Result<()> {
        if let Some(h) = h {
            self.fill_gap(&h.file)?;
        }
        self.save_all(&mut self.lock())
    }

    fn save_all(&self, s: &mut State) -> Result<()> {
        if s.vol.read_only.is_some() {
            return if self.was_writable { Err(Error::unsaved()) } else { Ok(()) };
        }
        self.data_written.store(false, Ordering::Relaxed);
        s.commit(true)
    }

    /// Has to be called about once per second.
    pub fn tick(&self) -> Result<()> {
        let Ok(mut s) = self.state.try_lock() else { return Ok(()) };
        let data = self.data_written.load(Ordering::Relaxed);
        if s.asleep || s.vol.read_only.is_some() || !(data || s.vol.is_in_use()) {
            return Ok(());
        }
        let idle = s.last_change.elapsed() >= CLEAN_AFTER;
        if idle || s.last_commit.elapsed() >= COMMIT_AFTER {
            self.data_written.store(false, Ordering::Relaxed);
            s.commit(false)?;
            if idle {
                s.vol.close_cleanly()?;
            }
        }
        Ok(())
    }

    /// Whether pulling out the drive right now would interrupt something.
    pub fn is_unfinished(&self) -> bool {
        let s = self.lock_even_asleep();
        let is_waiting = self.data_written.load(Ordering::Relaxed) || s.vol.is_in_use();
        s.vol.read_only.is_none() && (is_waiting || s.open.values().any(|(f, _)| f.is_incomplete()))
    }

    /// Whether anything can still be written. If the list of files is damaged, that is only what belongs to files that were
    /// open before.
    pub fn is_open_for_writing(&self) -> bool {
        self.lock_even_asleep().vol.read_only.is_none()
    }

    /// Finishes everything before the drive goes away.
    pub fn unmount(&self) -> Result<()> {
        let files: Vec<Arc<File>> = self.lock().open.values().map(|(f, _)| f.clone()).collect();
        // Even if one of them cannot be finished, the others can.
        let mut filled = Ok(());
        for f in &files {
            filled = filled.and(self.fill_gap(f));
        }
        let mut s = self.lock();
        filled.and(self.save_all(&mut s).and_then(|()| s.vol.close_cleanly()))
    }

    /// Finishes everything before the computer sleeps. Changes have to wait until [`Self::wake_up`].
    pub fn fall_asleep(&self) -> Result<()> {
        let mut s = self.lock_even_asleep();
        if s.asleep {
            return Ok(());
        }
        // What is just being written still arrives, and nobody can start with anything new.
        let files: Vec<Arc<File>> = s.open.values().map(|(f, _)| f.clone()).collect();
        files.iter().for_each(|f| drop(f.write()));
        // Windows only waits for some seconds, so gaps in files stay for now. What is on the disk never
        // counts them as contents.
        let r = self.save_all(&mut s).and_then(|()| s.vol.close_cleanly());
        s.asleep = true;
        r
    }

    /// The computer is awake again. In the meantime the drive may have been used on a Mac.
    /// Then this returns `false`, and nothing is written any more, because everything in memory
    /// is outdated. With an error the disk does not answer yet and all changes keep waiting.
    pub fn wake_up(&self) -> Result<bool> {
        let mut s = self.lock_even_asleep();
        if !self.dev.is_same()? {
            s.vol.read_only = Some(ReadOnly::WriteFailed);
        }
        s.asleep = false;
        self.awake.notify_all();
        Ok(s.vol.read_only() != Some(ReadOnly::WriteFailed))
    }

    /// Somebody else has used the disk while the computer slept, and [`Self::wake_up`] was not called yet.
    pub fn is_outdated(&self) -> bool {
        self.dev.is_outdated()
    }

    /// Whether the disk still holds this volume. Somebody may have formatted it.
    pub fn is_still_there(&self) -> Result<bool> {
        let now = header_on_disk(&**self.dev.below(), self.base)?;
        // Signature, date of formatting and size stay the same for as long as the volume exists.
        let lasting = |h: &[u8]| (be16(h, 0), be32(h, 16), be32(h, 44));
        Ok(self.first_header.is_none_or(|h| lasting(&h) == lasting(&now)))
    }

    /// Every use of the volume changes its header.
    pub fn stamp(&self) -> Result<u64> {
        Ok(number_of(&header_on_disk(&**self.dev.below(), self.base)?))
    }

    /// Whether somebody else has written to the volume since it was opened for reading.
    pub fn has_changed(&self) -> Result<bool> {
        let now = header_on_disk(&**self.dev.below(), self.base)?;
        Ok(self.first_header.is_some_and(|h| h != now))
    }

    /// Something went badly wrong, or the drive is gone. Nothing more is written from here on.
    pub fn give_up(&self) {
        self.dev.close();
        let mut s = self.lock_even_asleep();
        s.vol.read_only = Some(ReadOnly::WriteFailed);
        s.asleep = false;
        self.awake.notify_all();
    }
}

/// Whatever happens during a search, others can go on afterwards.
struct Done<'a>(&'a FileSystem);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.lock_even_asleep().is_searching = false;
        self.0.awake.notify_all();
    }
}

fn apply(r: &mut Record, b: &Basics, dot: bool) {
    if let Some(on) = b.hidden.filter(|_| !dot) {
        let f = r.finder_flags();
        r.set_finder_flags(if on { f | FINDER_INVISIBLE } else { f & !FINDER_INVISIBLE });
    }
    if let Some(on) = b.read_only.filter(|_| !r.is_folder()) {
        let (o, f) = (r.owner_flags(), r.flags());
        r.set_owner_flags(if on { o | BSD_IMMUTABLE } else { o & !BSD_IMMUTABLE });
        r.set_flags(if on { f | FLAG_LOCKED } else { f & !FLAG_LOCKED });
    }
    if let Some(d) = b.created {
        r.set_create_date(mac_date(d));
    }
    if let Some(d) = b.modified {
        r.set_content_date(mac_date(d));
    }
    if let Some(d) = b.accessed {
        r.set_access_date(mac_date(d));
    }
    r.set_attribute_date(b.changed.map_or_else(mac_now, mac_date));
}
