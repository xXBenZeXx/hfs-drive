//! Copies everything from a Mac drive into a folder. Every copy is read again from the disk and compared
//! with what came from the drive. Something that cannot be read is noted, and the rest goes on.
//!
//! As long as it is not done, the folder has another name. A file only gets its own name after it was
//! compared, so whatever is in there is right, and the next attempt can go on from there.
//!
//! A drive that is failing may not last much longer. Files that are hard to read therefore have to wait
//! until all the others are safe. Their copies have a mark in their names, and each attempt adds what it can
//! read.
//!
//! The resource fork of a file becomes a file of its own next to the copy, see [`forks`]. Everything is done with them as
//! with any other file, but not before all files are safe. Until then, nothing is read from the drive because of them.

use crate::forks::{self, Forks};
use crate::win::{self, same_name, wide};
use crate::{log, t, text};
use hfsplus::apple_double::AppleDouble;
use hfsplus::names;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};

/// So much is read at once. Windows wants everything in pages if it is not to go through its memory.
const CHUNK: usize = 1 << 20;
const PIECE: usize = 1 << 16;
const PAGE: usize = 4096;
/// So many failures in a row mean that a bad place is a large one.
const ENOUGH: usize = 4;
/// After so many lost parts in a row, more and more of the following ones are left out.
const MANY: u64 = 16;
/// The usual value for [`Job::segment`].
pub const SEGMENT: u64 = 64 << 20;
/// If the drive has disappeared so many times with the same file, that one is left out.
const MOST_LOSSES: usize = 3;
/// So many files show whether the drive is the problem, and not only a file.
const SAMPLES: usize = 32;
/// Deeper folders only exist on damaged drives.
const DEEPEST: usize = 250;
/// Besides its contents, a file takes about as much time as this number of bytes.
const PER_FILE: u64 = 500_000;
const SECOND: u64 = 10_000_000;
const DAY: u64 = 86_400 * SECOND;
/// Some file systems only store every second second.
const SAME_TIME: u64 = 2 * SECOND;
/// The second of January 1980. FAT cannot store much older dates.
const OLDEST: u64 = 119_600_928_000_000_000;
/// What macOS makes for itself on every drive: the index for its search, and notes about changes.
const LEFT_OUT: [&str; 2] = [".Spotlight-V100", ".fseventsd"];
/// Folders without a place are shown in this one.
const LOST: &str = "lost+found";
/// Marks a folder that is not complete, in every language of this program.
const UNFINISHED: [&str; 2] = ["unfinished", "nicht fertig"];
/// Marks a copy in which something is missing, because it could not be read or not yet.
const INCOMPLETE: [&str; 2] = [" (incomplete)", " (unvollständig)"];
/// Files for resource forks have the names of the others with this in front, because macOS looks for them there.
const FORK: &str = "._";
/// If such a name is not possible, this is a part of it instead. Then it cannot be next to a file it does not belong to.
const FORK_MARK: [&str; 2] = [" (resource fork)", " (Resource Fork)"];

pub struct Job {
    /// The root of a drive, or a folder on it.
    pub from: PathBuf,
    /// What [`identity`] says about it. Another drive may get the same letter later.
    pub identity: u32,
    /// Name for the folder with the copies.
    pub name: String,
    /// The folder the user has chosen.
    pub to: PathBuf,
    /// Something on the drive that the user does not want.
    pub without: Option<String>,
    /// Something the user should know about the copy.
    pub remark: Option<String>,
    /// Files with which the drive has disappeared in earlier attempts.
    pub dangerous: Vec<String>,
    /// How long the Mac drive may be away. Some drives lose their connection for a moment at a bad place.
    pub patience: Duration,
    /// After so many bytes of a file, the copy is read again and compared. From then on, that part is safe. Has to
    /// be a multiple of 1 MB.
    pub segment: u64,
}

/// How far it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// It is not known yet how much there is.
    pub counting: bool,
    pub files: u64,
    /// Resource forks that are there. They do not count as files.
    pub forks: u64,
    pub bytes: u64,
    pub all_files: u64,
    pub all_forks: u64,
    pub all_bytes: u64,
    /// Files and folders that could not be copied as they are.
    pub problems: u64,
    /// The file or folder it is working on, without the drive.
    pub current: String,
    /// So many bytes of this file are copied. They are not part of `bytes` yet.
    pub part: u64,
    /// Now it is about what had to wait until everything else was done.
    pub again: bool,
    /// The Mac drive does not answer at the moment.
    pub waiting: bool,
    /// Work that is done, and all of it. This also counts reading the copies again.
    pub done: u64,
    pub all: u64,
}

/// Connects the work with the window that shows it.
#[derive(Default)]
pub struct Progress {
    stop: AtomicBool,
    status: Mutex<Status>,
    doubt: Mutex<Option<String>>,
}

impl Progress {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn now(&self) -> Status {
        self.status().clone()
    }
    /// Ends the work after the part it is at. It can go on later.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    /// Notes why something may be missing or wrong, although all of it can be read.
    pub fn doubt(&self, why: String) {
        *self.doubt.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    }
    pub fn why_doubt(&self) -> Option<String> {
        self.doubt.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// How it ended.
#[derive(Debug)]
pub enum End {
    Done,
    /// The user wanted it.
    Stopped,
    /// The Mac drive does not answer any more.
    SourceGone,
    /// The other drive does not answer any more.
    TargetGone,
    /// There is no space left on the other drive.
    Full,
    /// It was clear from the start that there is not enough space.
    NoRoom { needed: u64, free: u64 },
    /// The copies would become part of what is copied.
    Inside,
    /// Nothing can be written into the folder.
    Refused(io::Error),
    /// The drive cannot be read at all.
    Unreadable(io::Error),
}

/// Why something was not copied as it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Reason {
    /// A Windows error code for a file or a folder on the Mac drive.
    Unreadable(u32),
    /// A part could not be read. The rest is in a file with this name.
    Incomplete { missing: u64, size: u64, saved_as: String },
    /// A Windows error code for the copy.
    NotWritten(u32),
    /// Too large for the format of the other drive.
    TooLarge,
    /// The list of files is damaged, so something in this folder can be missing.
    Gaps,
    /// The copy was wrong twice.
    Different,
    /// It had to wait until the others were done, and then it stopped.
    Waiting,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub path: String,
    pub folder: bool,
    pub reason: Reason,
}

#[derive(Debug)]
pub struct Outcome {
    pub end: End,
    /// The folder with the copies.
    pub folder: PathBuf,
    /// The text file about it, if every file has had its turn.
    pub report: Option<PathBuf>,
    /// Why something may be missing or wrong, although all of it could be read.
    pub doubt: Option<String>,
    /// Files that are complete, also from earlier attempts.
    pub files: u64,
    /// The same for resource forks. Nothing if nobody knows whether there are any.
    pub forks: Option<u64>,
    pub bytes: u64,
    pub problems: Vec<Problem>,
}

impl Outcome {
    /// It ended before anything was copied.
    pub fn new(end: End, folder: PathBuf) -> Outcome {
        Outcome { end, folder, report: None, doubt: None, files: 0, forks: None, bytes: 0, problems: Vec::new() }
    }
}

/// The computer must not fall asleep over this.
pub(crate) struct Awake;

impl Awake {
    pub fn new() -> Awake {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        Awake
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

/// The same path in a form without the usual limits for length and names.
fn long(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or(path.into());
    let Some(Component::Prefix(p)) = path.components().next() else { return path };
    let all: Vec<u16> = path.as_os_str().encode_wide().collect();
    let (start, rest) = match p.kind() {
        Prefix::Disk(_) => ("\\\\?\\", &all[..]),
        Prefix::UNC(..) => ("\\\\?\\UNC\\", &all[2..]),
        _ => return path,
    };
    let mut out = OsString::from(start);
    out.push(OsString::from_wide(rest));
    out.into()
}

/// The path as people know it.
fn short(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        return format!("\\\\{rest}").into();
    }
    text.strip_prefix("\\\\?\\").map_or(path.into(), PathBuf::from)
}

fn code(e: &io::Error) -> u32 {
    e.raw_os_error().map_or(ERROR_GEN_FAILURE, |c| c as u32)
}

/// Tells one Mac drive from another, and also one folder on it from another. 0 if that is not possible.
pub fn identity(from: &Path) -> u32 {
    let serial = serial(from);
    let folder: PathBuf = from.components().skip(2).collect();
    if serial == 0 || folder.as_os_str().is_empty() {
        return serial;
    }
    let sum = Sha256::digest(folder.to_string_lossy().as_bytes());
    serial ^ u32::from_le_bytes([sum[0], sum[1], sum[2], sum[3]])
}

/// The number of the drive a path is on. 0 if it has none.
fn serial(path: &Path) -> u32 {
    // GetVolumePathNameW finds wrong roots on the drives of WinFsp.
    let root: PathBuf = path.components().take(2).collect();
    let mut serial = 0;
    unsafe { GetVolumeInformationW(wide(root).as_ptr(), null_mut(), 0, &mut serial, null_mut(), null_mut(), null_mut(), 0) };
    serial
}

/// Free space for this user, and the unit in which files get it.
fn space(folder: &Path) -> Option<(u64, u64)> {
    // This function wants a backslash at the end.
    let path = wide(folder.join(""));
    let (mut free, mut per_cluster, mut sector) = (0u64, 0, 0);
    unsafe {
        win::ok(GetDiskFreeSpaceExW(path.as_ptr(), &mut free, null_mut(), null_mut())).ok()?;
        // The drive can also be a folder on another one.
        let mut root = vec![0u16; 1024];
        let (mut a, mut b) = (0, 0);
        let is_known = GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetDiskFreeSpaceW(root.as_ptr(), &mut per_cluster, &mut sector, &mut a, &mut b) != 0;
        if !is_known {
            (per_cluster, sector) = (8, 512);
        }
    }
    Some((free, (u64::from(per_cluster) * u64::from(sector)).max(1)))
}

/// Something in a folder on the PC.
struct Found {
    /// It has another name, but Windows takes it for the same one.
    is_other: bool,
    folder: bool,
    size: u64,
    modified: u64,
}

impl Found {
    fn has_date(&self, date: u64) -> bool {
        // An older date may have been impossible to store, and dates on FAT depend on the time zone.
        self.modified.abs_diff(date) <= SAME_TIME || date < OLDEST && self.modified.abs_diff(OLDEST) <= DAY
    }
}

fn joined(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

fn time(t: &FILETIME) -> u64 {
    joined(t.dwHighDateTime, t.dwLowDateTime)
}

fn until_zero(text: &[u16]) -> Vec<u16> {
    text[..text.iter().position(|&c| c == 0).unwrap_or(text.len())].to_vec()
}

/// Looks for a name in a folder.
fn find(path: &Path, name: &[u16]) -> Option<Found> {
    let mut d: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    unsafe {
        let h = FindFirstFileW(wide(path).as_ptr(), &mut d);
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        FindClose(h);
    }
    let there = until_zero(&d.cFileName);
    Some(Found {
        // Windows does not tell "a" from "A", and it gives long names a second, short one such as "LONGNA~1.TXT".
        is_other: there != name && (same_name(&there, name) || same_name(&until_zero(&d.cAlternateFileName), name)),
        folder: d.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
        size: joined(d.nFileSizeHigh, d.nFileSizeLow),
        modified: time(&d.ftLastWriteTime),
    })
}

/// Where a copy goes.
struct Place {
    path: PathBuf,
    name: Vec<u16>,
    /// There is something from an earlier attempt.
    exists: bool,
    /// Its size and date are those of the original.
    is_same: bool,
}

/// What is known about the folder for all copies.
#[derive(Clone, Copy)]
struct Target {
    /// Files in it keep the dates they get.
    keeps_dates: bool,
    /// When it was made. A later date comes from the original, or from somebody who has changed a copy.
    since: u64,
    /// Names that begin like those of macOS for resource forks are possible.
    takes_forks: bool,
}

/// A folder on the PC.
struct Folder {
    path: PathBuf,
    target: Target,
    /// The dates that belong to it: when it was made and changed.
    dates: Option<(u64, u64)>,
    /// The names of everything in the folder on the Mac drive. Each of them is only for its own copy.
    originals: HashSet<Vec<u16>>,
    /// The names that copies have got this time, and the names of their originals. Nothing else may take them.
    taken: RefCell<HashMap<Vec<u16>, Vec<u16>>>,
    /// No original is missing in the list.
    is_whole: bool,
}

impl Folder {
    fn new(path: &Path, target: Target, dates: Option<(u64, u64)>, list: &[Item], is_whole: bool) -> Folder {
        let originals = list.iter().map(|i| i.name.clone()).collect();
        Folder { path: path.into(), target, dates, originals, taken: RefCell::default(), is_whole }
    }

    fn take(&self, name: Vec<u16>, original: &[u16]) {
        self.taken.borrow_mut().insert(name, original.to_vec());
    }

    /// The names for the copy of something, the best one first. `mark` becomes a part of them.
    fn names(&self, item: &Item, mark: &str) -> impl Iterator<Item = Vec<u16>> + use<> {
        let marked = |mark: &str| names::marked(&item.name, &mark.encode_utf16().collect::<Vec<_>>());
        let (mut first, mut usual) = (None, marked(mark));
        if item.is_fork {
            let is_possible = self.target.takes_forks && usual.len() + FORK.len() <= names::MAX_NAME;
            // It would be next to that file then.
            let is_next_to_another = !mark.is_empty() && self.originals.contains(&usual);
            first = (is_possible && !is_next_to_another).then(|| FORK.encode_utf16().chain(usual).collect());
            usual = marked(&format!("{}{mark}", FORK_MARK[usize::from(text::german())]));
        }
        first.into_iter().chain((1..).map(move |n| if n == 1 { usual.clone() } else { names::numbered(&usual, n) }))
    }

    /// The place for the copy of something. `mark` becomes a part of the new name. `file` has the size and the date
    /// of a file, without them it is a folder. If something else has the name, the copy gets a number: "a⁽2⁾.txt".
    fn place(&self, item: &Item, mark: &str, file: Option<(u64, u64)>) -> Place {
        for name in self.names(item, mark) {
            if name != item.name && self.originals.contains(&name) || self.taken.borrow().get(&name).is_some_and(|o| *o != item.name) {
                continue;
            }
            let path = self.path.join(OsString::from_wide(&name));
            let Some(f) = find(&path, &name) else { return Place { path, name, exists: false, is_same: false } };
            if f.is_other || f.folder != file.is_none() {
                continue;
            }
            let Some((size, date)) = file else { return Place { path, name, exists: true, is_same: true } };
            // Nobody may know the size of a resource fork. Then the date has to be enough.
            let is_right_size = f.size == size || item.is_fork && size == 0;
            let is_same = is_right_size && (f.has_date(date) || !self.target.keeps_dates);
            // Somebody may have changed a copy in the meantime and wants to keep that.
            let is_changed = !self.target.keeps_dates || !f.has_date(date) && (f.modified > date || f.modified > self.target.since);
            if is_same || !is_changed && (!item.is_fork || self.is_ours(&path)) {
                return Place { path, name, exists: true, is_same };
            }
        }
        unreachable!("there are enough numbers")
    }

    /// Whether this is a resource fork from an earlier attempt. If something is missing in the list, it can also be the copy of a
    /// file that looks the same, and nobody knows whether that file can be read again.
    fn is_ours(&self, path: &Path) -> bool {
        let mut start = [0; AppleDouble::BEGINNING];
        self.is_whole && File::open(path).and_then(|f| f.seek_read(&mut start, 0)).is_ok_and(|n| AppleDouble::is_from_here(&start[..n]))
    }

    /// If a file had a resource fork in an earlier attempt and has none any more, the old one must not stay next to the new copy.
    /// All files have their places when this is called.
    fn drop_old_fork(&self, item: &Item) {
        let path = |name: &[u16]| self.path.join(OsString::from_wide(name));
        let is_there = find(&path(&item.name), &item.name).is_some_and(|f| !f.is_other && f.has_date(item.modified));
        // One with the same date belongs to this version of the file. A later one is from somebody else.
        let is_old = |f: Found| !f.is_other && !f.folder && !f.has_date(item.modified) && f.modified <= self.target.since;
        for name in self.names(item, "").take(2).filter(|_| is_there) {
            let is_free = !self.taken.borrow().contains_key(&name);
            let path = path(&name);
            if is_free && find(&path, &name).is_some_and(is_old) && self.is_ours(&path) {
                log!("a file has no resource fork any more");
                set_attributes(&path, 0);
                let _ = fs::remove_file(&path);
            }
        }
    }

    /// Every new file in it changes the date, so this comes last.
    fn set_dates(&self) {
        let mut options = OpenOptions::new();
        options.access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        if let Some((created, modified)) = self.dates
            && let Ok(f) = options.open(&self.path)
        {
            set_dates(&f, created, modified);
        }
    }
}

/// Files from all over the drive.
struct Samples {
    list: Vec<PathBuf>,
    seen: u64,
    /// One of so many files is in the list.
    every: u64,
}

impl Samples {
    fn new() -> Samples {
        Samples { list: Vec::new(), seen: 0, every: 1 }
    }

    fn add(&mut self, path: &Path) {
        if self.seen.is_multiple_of(self.every) {
            if self.list.len() == SAMPLES {
                let mut n = 0;
                self.list.retain(|_| {
                    n += 1;
                    n % 2 == 1
                });
                self.every *= 2;
            }
            self.list.push(path.into());
        }
        self.seen += 1;
    }
}

/// Something in a folder on the Mac drive.
struct Item {
    path: PathBuf,
    /// What its copy should be called. For a resource fork, this is the name of the copy of the file.
    name: Vec<u16>,
    folder: bool,
    /// This is not about the file itself, but about its resource fork. For a folder, it means those of all files in it.
    is_fork: bool,
    /// For a resource fork, the size of the file for it, or 0 if nobody knows that.
    size: u64,
    modified: u64,
    created: u64,
    attributes: u32,
}

impl Item {
    fn is_offline(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_OFFLINE != 0
    }

    /// The size and date that a complete copy has.
    fn file(&self) -> (u64, u64) {
        (self.size, self.modified)
    }

    /// The resource fork of this file. `copy` is the name of the copy of the file, because both belong together.
    fn fork(self, copy: Vec<u16>, size: u64) -> Item {
        Item { name: copy, is_fork: true, size, ..self }
    }

    /// The resource forks of all files in a folder.
    fn all_forks(folder: &Path) -> Item {
        let (path, name) = (folder.into(), Vec::new());
        Item { path, name, folder: true, is_fork: true, size: 0, modified: 0, created: 0, attributes: 0 }
    }
}

/// Lists a folder. After an error, the list has what came before it.
fn items(folder: &Path, list: &mut Vec<Item>) -> io::Result<()> {
    struct Search(HANDLE);
    impl Drop for Search {
        fn drop(&mut self) {
            unsafe { FindClose(self.0) };
        }
    }
    list.clear();
    let mut d: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let all = wide(folder.join("*"));
    let h = unsafe {
        FindFirstFileExW(all.as_ptr(), FindExInfoBasic, (&raw mut d).cast(), FindExSearchNameMatch, null(), FIND_FIRST_EX_LARGE_FETCH)
    };
    if h == INVALID_HANDLE_VALUE {
        let e = io::Error::last_os_error();
        // Every folder has at least the entries "." and "..". Only the top folder of a drive can have none.
        return if code(&e) == ERROR_FILE_NOT_FOUND && folder.parent().is_none() { Ok(()) } else { Err(e) };
    }
    let search = Search(h);
    loop {
        let name = until_zero(&d.cFileName);
        if !is(&name, ".") && !is(&name, "..") {
            list.push(Item {
                path: folder.join(OsString::from_wide(&name)),
                name,
                folder: d.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                is_fork: false,
                size: joined(d.nFileSizeHigh, d.nFileSizeLow),
                modified: time(&d.ftLastWriteTime),
                created: time(&d.ftCreationTime),
                attributes: d.dwFileAttributes,
            });
        }
        if unsafe { FindNextFileW(search.0, &mut d) } == 0 {
            let e = io::Error::last_os_error();
            return if code(&e) == ERROR_NO_MORE_FILES { Ok(()) } else { Err(e) };
        }
    }
}

/// The folder for everything that has lost its place. It appears as soon as damage to a drive turns out, which can be in the
/// middle of a copy. And Windows remembers for some seconds what was in the top folder before.
fn lost_folders(top: &Path) -> Option<Item> {
    let path = top.join(LOST);
    let about = fs::metadata(&path).ok().filter(|m| m.is_dir() && top.parent().is_none())?;
    let (created, modified) = (about.creation_time(), about.last_write_time());
    let name = LOST.encode_utf16().collect();
    Some(Item { path, name, folder: true, is_fork: false, size: 0, modified, created, attributes: about.file_attributes() })
}

fn has_lost_folders(list: &[Item]) -> bool {
    list.iter().any(|i| i.folder && is(&i.name, LOST))
}

fn is(name: &[u16], text: &str) -> bool {
    text.encode_utf16().eq(name.iter().copied())
}

/// The size of the drive a path is on.
fn capacity(path: &Path) -> u64 {
    let mut total = u64::MAX;
    unsafe { GetDiskFreeSpaceExW(wide(path.join("")).as_ptr(), null_mut(), &mut total, null_mut()) };
    // Small enough for sums.
    total.min(u64::MAX / 4)
}

/// Sets the dates of a file or folder. Zero means that there is none. After this, Windows does not change them
/// any more as long as the file is open.
fn set_dates(f: &File, created: u64, modified: u64) {
    let time = |t: u64| FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let set = |created: *const FILETIME, modified: *const FILETIME| unsafe {
        SetFileTime(f.as_raw_handle(), created, null(), modified) != 0
    };
    // One after the other, because one that cannot be stored would spoil the other one.
    if created != 0 {
        set(&time(created), null());
    }
    if modified == 0 || !set(null(), &time(modified)) {
        set(null(), &time(OLDEST));
    }
}

fn set_attributes(path: &Path, attributes: u32) {
    let wanted = attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY);
    unsafe { SetFileAttributesW(wide(path).as_ptr(), if wanted == 0 { FILE_ATTRIBUTE_NORMAL } else { wanted }) };
}

/// Opens a file for reading without the memory of Windows in between, so that everything really comes
/// from the disk.
fn open_direct(path: &Path) -> io::Result<File> {
    let open = |flags| OpenOptions::new().read(true).custom_flags(flags).open(path);
    match open(FILE_FLAG_NO_BUFFERING | FILE_FLAG_SEQUENTIAL_SCAN) {
        Err(e) if code(&e) == ERROR_INVALID_PARAMETER => open(FILE_FLAG_SEQUENTIAL_SCAN),
        r => r,
    }
}

/// Fills the buffer as far as the file goes.
fn read_direct(f: &File, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let n = match f.seek_read(&mut buf[done..], pos + done as u64) {
            Ok(n) => n,
            Err(e) if code(&e) == ERROR_HANDLE_EOF => 0,
            Err(e) => return Err(e),
        };
        done += n;
        // The next part would not start at a page any more, so this was the end.
        if n == 0 || n % PAGE != 0 {
            break;
        }
    }
    Ok(done)
}

/// What the copy of a file gets from it besides its contents.
#[derive(Clone)]
struct About {
    size: u64,
    modified: u64,
    created: u64,
    attributes: u32,
    /// The number of the drive it is on.
    drive: u32,
}

/// An open file on the Mac drive, or its resource fork.
struct Original {
    path: PathBuf,
    is_fork: bool,
    file: File,
    about: About,
}

impl Original {
    fn open(path: &Path, is_fork: bool) -> io::Result<Original> {
        let file = open_direct(path)?;
        let about = Original::about(&file, is_fork)?;
        Ok(Original { path: path.into(), is_fork, file, about })
    }

    fn about(file: &File, is_fork: bool) -> io::Result<About> {
        let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        win::ok(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut i) })?;
        let (mut size, mut attributes) = (joined(i.nFileSizeHigh, i.nFileSizeLow), i.dwFileAttributes);
        if is_fork {
            (size, attributes) = (forks::size(file)?, FILE_ATTRIBUTE_HIDDEN);
        }
        let (modified, created) = (time(&i.ftLastWriteTime), time(&i.ftCreationTime));
        Ok(About { size, modified, created, attributes, drive: i.dwVolumeSerialNumber })
    }

    /// If this is different, it is another file or another version of it. Other drives can have a file with the same path.
    fn state(about: &About) -> (u64, u64, u32) {
        (about.size, about.modified, about.drive)
    }

    fn read_once(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.is_fork { forks::read(&self.file, pos, buf) } else { read_direct(&self.file, pos, buf) }
    }

    /// Fills the buffer as far as the file goes.
    fn read(&mut self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let e = match self.read_once(pos, buf) {
            Err(e) if is_away(code(&e)) => e,
            r => return r,
        };
        // If the drive was away and is back, only a file that is opened again works.
        let new = Original::open(&self.path, self.is_fork)?;
        if Original::state(&new.about) != Original::state(&self.about) {
            return Err(e);
        }
        *self = new;
        self.read_once(pos, buf)
    }

    /// Somebody has written to it since it was opened, so what was read may not fit together.
    fn has_changed(&self) -> bool {
        Original::about(&self.file, self.is_fork).is_ok_and(|now| Original::state(&now) != Original::state(&self.about))
    }
}

#[derive(Clone)]
#[repr(align(4096))]
struct Page(#[allow(dead_code)] [u8; PAGE]);

/// Memory in which every page starts where Windows wants it.
struct Buffer(Vec<Page>);

impl Buffer {
    fn new(size: usize) -> Buffer {
        Buffer(vec![Page([0; PAGE]); size / PAGE])
    }
    fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast(), self.0.len() * PAGE) }
    }
}

/// These errors are about the whole file and not about a place on the disk.
fn is_about_the_file(code: u32) -> bool {
    matches!(
        code,
        ERROR_FILE_OFFLINE | ERROR_FILE_ENCRYPTED | ERROR_NOT_SUPPORTED | ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION
    )
}

/// Such an error only comes from a drive that is there. If nobody knows where a part of a file is, there can be thousands of
/// them in a row.
fn is_an_answer(code: u32) -> bool {
    is_about_the_file(code) || code == ERROR_FILE_CORRUPT
}

/// With these errors, the drive is not there at the moment, or the connection to it.
fn is_away(code: u32) -> bool {
    matches!(
        code,
        ERROR_NO_SUCH_DEVICE | ERROR_NOT_READY | ERROR_DEVICE_NOT_CONNECTED | ERROR_DEV_NOT_EXIST
        // For files that were open when the drive disappeared, this never ends.
        | ERROR_OPERATION_ABORTED
    )
}

fn is_full(code: u32) -> bool {
    matches!(code, ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL | ERROR_DISK_QUOTA_EXCEEDED)
}

fn is_empty(page: &[u8]) -> bool {
    page.iter().all(|b| *b == 0)
}

/// How copying the contents of a file has ended.
enum How {
    Complete,
    /// A Windows error code for the original.
    Unreadable(u32),
    NotWritten(io::Error),
    /// The copy was wrong twice.
    Different,
    End(End),
}

/// What has become of something on the Mac drive.
enum Tried {
    /// It was copied, or there is a problem, and that is noted.
    Done,
    /// Its copy was there already.
    Known,
    /// It has to wait until the others are safe. So much of its copy is right.
    Later(u64),
}

/// Something that has to wait until the others are safe.
struct Late {
    item: Item,
    to: Rc<Folder>,
    depth: usize,
    known: u64,
}

/// A folder whose files had their turn. What is left are their resource forks.
struct Seen {
    from: PathBuf,
    to: PathBuf,
    dates: Option<(u64, u64)>,
    /// All of its files could be listed.
    is_whole: bool,
}

struct Copier<'a> {
    job: &'a Job,
    progress: &'a Progress,
    from: PathBuf,
    to: PathBuf,
    /// Every copy starts in this file.
    draft: PathBuf,
    /// The size of the Mac drive. A larger file is mostly empty, or its size is wrong.
    capacity: u64,
    target: Target,
    buffer: Buffer,
    /// The last file that could be read, and others from all over the drive. They show whether it still answers.
    good: Option<PathBuf>,
    samples: Samples,
    /// Files below 64 KB. They can come from memory, so they only count if there are no others.
    small: Samples,
    /// Space for a look at them.
    page: Buffer,
    /// What went wrong last while reading.
    last_error: u32,
    late: Vec<Late>,
    problems: Vec<Problem>,
    left_out: bool,
    /// Nothing in the folder for the copies is from an earlier attempt.
    is_new: bool,
    /// What the drive knows about resource forks.
    forks: Forks,
    /// Folders with files, as long as nobody has asked about their resource forks.
    seen: Vec<Seen>,
}

type Step = Result<(), End>;

impl Copier<'_> {
    fn go_on(&self) -> Step {
        if self.progress.is_stopped() { Err(End::Stopped) } else { Ok(()) }
    }

    /// The work for a file of this size: copying it, and reading it again.
    fn work(&self, size: u64) -> u64 {
        if size > self.capacity { PER_FILE } else { size * 2 + PER_FILE }
    }

    fn has_done(&self, bytes: usize) {
        self.progress.status().done += bytes as u64;
    }

    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.from).unwrap_or(path).to_string_lossy().into_owned()
    }

    /// What the user knows it as.
    fn name_of(&self, item: &Item) -> String {
        let path = self.shown(&item.path);
        match (item.is_fork, item.folder) {
            (false, _) => path,
            (true, false) => path + FORK_MARK[usize::from(text::german())],
            (true, true) => t!("{path} (resource forks)", "{path} (Resource Forks)").trim_start().into(),
        }
    }

    fn add(&mut self, p: Problem) {
        self.problems.push(p);
        self.progress.status().problems += 1;
    }

    fn note(&mut self, item: &Item, reason: Reason) -> Tried {
        // If nobody knows whether a file has a resource fork, it is enough to hear once that the file cannot be read.
        let is_unknown = item.is_fork && !item.folder && item.size == 0;
        let file = self.shown(&item.path);
        let is_same = |p: &Problem| p.path == file && matches!(p.reason, Reason::Unreadable(_));
        if !is_unknown || !self.problems.iter().any(is_same) {
            self.add(Problem { path: self.name_of(item), folder: item.folder, reason });
        }
        Tried::Done
    }

    /// How often the drive has disappeared with this file or folder.
    fn losses(&self, path: &str) -> usize {
        self.job.dangerous.iter().filter(|d| *d == path).count()
    }

    // ---- the two drives ----

    /// Does something with the Mac drive. As long as the drive is away, it is repeated for a while. An error
    /// that is left is only about this place on the drive.
    fn ask<T>(&mut self, mut f: impl FnMut() -> io::Result<T>) -> Result<io::Result<T>, End> {
        let first = f();
        self.ask_again(first, f)
    }

    /// The same for reading from an open file. That stays on its drive, so there is nothing to check if it works.
    fn read(&mut self, from: &mut Original, pos: u64, buf: &mut [u8]) -> Result<io::Result<usize>, End> {
        match from.read(pos, buf) {
            Ok(n) => Ok(Ok(n)),
            e => self.ask_again(e, || from.read(pos, buf)),
        }
    }

    fn ask_again<T>(&mut self, first: io::Result<T>, f: impl FnMut() -> io::Result<T>) -> Result<io::Result<T>, End> {
        if let Some(answer) = self.check(first, true)? {
            return Ok(answer);
        }
        self.progress.status().waiting = true;
        let result = self.wait_for(f);
        self.progress.status().waiting = false;
        result
    }

    fn wait_for<T>(&mut self, mut f: impl FnMut() -> io::Result<T>) -> Result<io::Result<T>, End> {
        let (start, mut pause) = (Instant::now(), Duration::from_millis(250));
        while start.elapsed() < self.job.patience {
            std::thread::sleep(pause);
            self.go_on()?;
            pause = (pause * 2).min(Duration::from_secs(4));
            if let Some(answer) = self.check(f(), false)? {
                return Ok(answer);
            }
        }
        Err(End::SourceGone)
    }

    /// Returns an answer if it counts. If not, the drive is not there. Another one can get its letter while the copier is busy with
    /// something else, and then nothing but this tells that the answer comes from there.
    fn check<T>(&mut self, answer: io::Result<T>, everywhere: bool) -> Result<Option<io::Result<T>>, End> {
        if identity(&self.job.from) != self.job.identity {
            return Ok(None);
        }
        Ok(match answer {
            Err(e) if !is_an_answer(code(&e)) && (is_away(code(&e)) || !self.something_works(everywhere)?) => None,
            answer => Some(answer),
        })
    }

    /// Whether anything on the Mac drive can be read.
    fn something_works(&mut self, everywhere: bool) -> Result<bool, End> {
        let samples = if self.samples.list.is_empty() { &self.small.list } else { &self.samples.list };
        let some = self.good.iter().chain(samples).take(if everywhere { usize::MAX } else { 1 });
        let some: Vec<PathBuf> = some.cloned().collect();
        if some.is_empty() {
            return Ok(fs::read_dir(&self.from).is_ok());
        }
        for path in some {
            self.go_on()?;
            let page = self.page.bytes();
            if open_direct(&path).and_then(|f| read_direct(&f, 0, page)).is_ok() {
                self.good = Some(path);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Finds out what an error on the other drive means for the rest.
    fn check_target(&self, code: u32, wanted: u64) -> Step {
        if fs::metadata(&self.to).is_err() {
            return Err(End::TargetGone);
        }
        // Drives with FAT32 say this as well if a file is too large for them.
        let is_enough = || space(&self.to).is_some_and(|(free, unit)| free > wanted.next_multiple_of(unit));
        if is_full(code) && !is_enough() { Err(End::Full) } else { Ok(()) }
    }

    /// Notes that a copy cannot be stored, unless that is true for all of them.
    fn not_written(&mut self, item: &Item, size: u64, e: &io::Error) -> Result<Tried, End> {
        let mut reason = Reason::NotWritten(code(e));
        if size > self.capacity {
            // The others need much less space.
            self.check_target(ERROR_DISK_FULL, 0)?;
            reason = Reason::NotWritten(ERROR_DISK_FULL);
        } else {
            self.check_target(code(e), size)?;
            if is_full(code(e)) || code(e) == ERROR_FILE_TOO_LARGE {
                reason = Reason::TooLarge;
            }
        }
        Ok(self.note(item, reason))
    }

    /// Finds out whether files can be stored in the folder for the copies, and whether they keep their dates.
    fn prepare(&mut self) -> Step {
        let date = OLDEST + 9000 * DAY;
        let f = patiently(|| File::create(&self.draft)).map_err(End::Refused)?;
        set_dates(&f, date, date);
        drop(f);
        let name: Vec<u16> = self.draft.file_name().unwrap_or_default().encode_wide().collect();
        self.target.keeps_dates = find(&self.draft, &name).is_some_and(|f| f.has_date(date));
        self.target.since = fs::metadata(&self.to).map_or(u64::MAX, |m| m.creation_time());
        if self.forks != Forks::Unknown {
            // Many NAS keep such names to themselves, because they use them for the resource forks of Macs.
            let test = self.to.join(OsString::from_wide(&FORK.encode_utf16().chain(name).collect::<Vec<_>>()));
            let is_there = patiently(|| fs::rename(&self.draft, &test)).is_ok() && fs::metadata(&test).is_ok();
            self.target.takes_forks = is_there && patiently(|| fs::rename(&test, &self.draft)).is_ok();
            if !self.target.takes_forks {
                let _ = fs::remove_file(&test);
            }
        }
        Ok(())
    }

    // ---- counting ----

    /// Whether something in the top folder is not copied.
    fn is_unwanted(&self, name: &[u16]) -> bool {
        LEFT_OUT.into_iter().chain(self.job.without.as_deref()).any(|n| is(name, n))
    }

    /// Adds up what is in a folder. `to` is where its copies are if there was an earlier attempt. Returns the
    /// space that is still needed.
    fn count(&mut self, from: &Path, to: Option<&Path>, unit: u64, depth: usize) -> Result<u64, End> {
        let path = self.shown(from);
        if depth > DEEPEST || self.losses(&path) > 0 {
            return Ok(0);
        }
        self.progress.status().current = path;
        let (mut needed, mut list) = (0u64, Vec::new());
        // What cannot be listed is noted later.
        let is_whole = self.ask(|| items(from, &mut list))?.is_ok();
        let to = to.map(|t| Folder::new(t, self.target, None, &list, is_whole));
        let mut forks = HashMap::new();
        if self.forks == Forks::Listed && list.iter().any(|i| !i.folder) && self.losses(&self.question(from)) == 0 {
            forks = self.forks_in(from)?.unwrap_or_default();
        }
        let is_known = depth > 0 || has_lost_folders(&list);
        for item in list {
            self.go_on()?;
            if depth == 0 && self.is_unwanted(&item.name) {
                continue;
            }
            if item.folder {
                let there = to.as_ref().map(|t| t.place(&item, "", None)).filter(|p| p.exists);
                needed = needed.saturating_add(self.count(&item.path, there.as_ref().map(|p| &*p.path), unit, depth + 1)?);
                continue;
            }
            if item.size > 0 && !item.is_offline() {
                let samples = if item.size < PIECE as u64 { &mut self.small } else { &mut self.samples };
                samples.add(&item.path);
            }
            let (copy, space) = self.expect(&item, to.as_ref(), unit);
            needed = needed.saturating_add(space);
            if let Some(&size) = forks.get(&item.name) {
                needed = needed.saturating_add(self.expect(&item.fork(copy, size), to.as_ref(), unit).1);
            }
        }
        if let Some(folder) = if is_known { None } else { lost_folders(from) } {
            let there = to.as_ref().map(|t| t.place(&folder, "", None)).filter(|p| p.exists);
            needed = needed.saturating_add(self.count(&folder.path, there.as_ref().map(|p| &*p.path), unit, 1)?);
        }
        Ok(needed)
    }

    /// Adds a file to what there is to do. Returns the name of its copy and the space it still needs.
    fn expect(&self, item: &Item, to: Option<&Folder>, unit: u64) -> (Vec<u16>, u64) {
        let there = to.map(|t| t.place(item, "", Some(item.file())));
        let is_done = there.as_ref().is_some_and(|p| p.is_same);
        let has_space = is_done || to.is_some_and(|t| self.incomplete(item, t, item.file()).is_some());
        // One wrong size must not look as if there was no space for all the others.
        let size = if item.size > self.capacity { 0 } else { item.size };
        let work = if is_done { 0 } else { self.work(item.size) };
        let mut s = self.progress.status();
        *if item.is_fork { &mut s.all_forks } else { &mut s.all_files } += 1;
        s.all_bytes = s.all_bytes.saturating_add(size);
        s.all = s.all.saturating_add(work);
        (there.map_or(item.name.clone(), |p| p.name), if has_space { 0 } else { size.next_multiple_of(unit) })
    }

    // ---- folders ----

    fn folder(&self, path: &Path, dates: Option<(u64, u64)>, list: &[Item], is_whole: bool) -> Rc<Folder> {
        let folder = Folder::new(path, self.target, dates, list, is_whole);
        if *path == self.to {
            folder.take(self.draft.file_name().unwrap_or_default().encode_wide().collect(), &[]);
        }
        Rc::new(folder)
    }

    fn copy_folder(&mut self, from: &Path, to: &Path, dates: Option<(u64, u64)>, depth: usize) -> Step {
        let (mut list, mut is_whole) = (Vec::new(), true);
        if let Err(e) = self.ask(|| items(from, &mut list))? {
            is_whole = false;
            if depth == 0 && list.is_empty() {
                return Err(End::Unreadable(e));
            }
            let has_gaps = code(&e) == ERROR_FILE_CORRUPT && !list.is_empty();
            let reason = if has_gaps { Reason::Gaps } else { Reason::Unreadable(code(&e)) };
            self.add(Problem { path: self.shown(from), folder: true, reason });
        }
        if self.forks != Forks::Unknown && list.iter().any(|i| !i.folder) {
            self.seen.push(Seen { from: from.into(), to: to.into(), dates, is_whole });
        }
        let to = self.folder(to, dates, &list, is_whole);
        let is_known = depth > 0 || has_lost_folders(&list);
        for item in list {
            self.go_on()?;
            if depth == 0 && self.is_unwanted(&item.name) {
                self.left_out |= LEFT_OUT.iter().any(|n| is(&item.name, n));
                continue;
            }
            let tried = if item.folder { self.copy_inside(&item, &to, depth + 1, false)? } else { self.copy_file(&item, &to, None)? };
            if let Tried::Later(known) = tried {
                self.late.push(Late { item, to: to.clone(), depth: depth + 1, known });
            }
        }
        if let Some(folder) = if is_known { None } else { lost_folders(from) } {
            self.copy_inside(&folder, &to, 1, false)?;
        }
        to.set_dates();
        Ok(())
    }

    fn copy_inside(&mut self, item: &Item, to: &Folder, depth: usize, again: bool) -> Result<Tried, End> {
        let path = self.shown(&item.path);
        let losses = self.losses(&path);
        if depth > DEEPEST || losses >= MOST_LOSSES {
            return Ok(self.note(item, Reason::Unreadable(if depth > DEEPEST { ERROR_FILE_CORRUPT } else { ERROR_NO_SUCH_DEVICE })));
        }
        if losses > 0 && !again {
            return Ok(Tried::Later(0));
        }
        self.progress.status().current = path;
        let place = to.place(item, "", None);
        if !place.exists
            && let Err(e) = fs::create_dir(&place.path)
        {
            self.check_target(code(&e), 0)?;
            return Ok(self.note(item, Reason::NotWritten(code(&e))));
        }
        to.take(place.name, &item.name);
        // What is in such a folder is only in iCloud, so it looks empty.
        if item.is_offline() {
            self.note(item, Reason::Unreadable(ERROR_FILE_OFFLINE));
        }
        self.copy_folder(&item.path, &place.path, Some((item.created, item.modified)), depth)?;
        if item.attributes & FILE_ATTRIBUTE_HIDDEN != 0 {
            unsafe { SetFileAttributesW(wide(&place.path).as_ptr(), FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN) };
        }
        Ok(Tried::Done)
    }

    /// Everything else is safe now, so there is time for the rest.
    fn copy_late_ones(&mut self) -> Step {
        let mut result: Step = Ok(());
        // A folder can bring up more of them.
        while !self.late.is_empty() {
            self.progress.status().again = true;
            let mut late = std::mem::take(&mut self.late);
            // The huge ones could take all the space.
            late.sort_by_key(|l| (l.item.size > self.capacity, l.item.folder));
            for Late { item, to, depth, known } in late {
                if result.is_ok() {
                    result = self.go_on();
                }
                if result.is_ok() {
                    let tried = match item.folder {
                        true => self.copy_inside(&item, &to, depth, true),
                        false => self.copy_file(&item, &to, Some(known)),
                    };
                    result = tried.map(|_| ());
                    to.set_dates();
                }
                if result.is_err() {
                    self.note(&item, Reason::Waiting);
                }
            }
        }
        result
    }

    // ---- files ----

    /// Copies a file from its beginning to its end. If that does not work, it has to wait. When it is its turn
    /// again, `known` says how much of its copy is right, and everything is tried to read the rest.
    fn copy_file(&mut self, item: &Item, to: &Folder, known: Option<u64>) -> Result<Tried, End> {
        let path = self.name_of(item);
        let losses = self.losses(&path);
        let before = {
            let mut s = self.progress.status();
            s.current = path;
            s.done
        };
        let there = to.place(item, "", Some(item.file()));
        let tried = if there.is_same {
            // It was compared when it got its name.
            to.take(there.name, &item.name);
            self.count_file(item, item.size);
            Tried::Known
        } else if losses >= MOST_LOSSES {
            self.unreadable(item, to, ERROR_NO_SUCH_DEVICE)?
        } else if let Some(known) = known {
            self.complete(item, to, known)?
        } else if losses > 0 || item.size > self.capacity || self.incomplete(item, to, item.file()).is_some() {
            Tried::Later(0)
        } else {
            self.copy_through(item, to)?
        };
        // Whatever has happened to it, that much of the work is behind us.
        let work = if let Tried::Done = tried { self.work(item.size) } else { 0 };
        let mut s = self.progress.status();
        (s.done, s.part) = (before.saturating_add(work), 0);
        drop(s);
        Ok(tried)
    }

    fn count_file(&self, item: &Item, size: u64) {
        let mut s = self.progress.status();
        *if item.is_fork { &mut s.forks } else { &mut s.files } += 1;
        (s.bytes, s.part) = (s.bytes + size, 0);
    }

    /// What earlier attempts could read of a file.
    fn incomplete(&self, item: &Item, to: &Folder, file: (u64, u64)) -> Option<Place> {
        INCOMPLETE.iter().map(|mark| to.place(item, mark, Some(file))).find(|p| p.is_same)
    }

    /// Notes that a file cannot be read any more.
    fn unreadable(&mut self, item: &Item, to: &Folder, code: u32) -> Result<Tried, End> {
        let Some(copy) = self.incomplete(item, to, item.file()) else {
            return Ok(self.note(item, Reason::Unreadable(code)));
        };
        let f = File::open(&copy.path);
        // It has the size of the original, also if nobody knows that any more.
        let size = f.as_ref().ok().and_then(|f| f.metadata().ok()).map_or(item.size, |m| m.len());
        let (mut pos, mut missing) = (0, 0);
        while pos < size {
            self.go_on()?;
            let buf = self.buffer.bytes();
            let n = f.as_ref().map_or(0, |f| read_direct(f, pos, buf).unwrap_or(0));
            if n == 0 {
                missing += size - pos;
                break;
            }
            missing += buf[..n].chunks(PAGE).filter(|p| is_empty(p)).map(|p| p.len() as u64).sum::<u64>();
            pos += n as u64;
        }
        drop(f);
        if missing == size {
            let _ = patiently(|| fs::remove_file(&copy.path));
            return Ok(self.note(item, Reason::Unreadable(code)));
        }
        let saved_as = String::from_utf16_lossy(&copy.name);
        to.take(copy.name, &item.name);
        Ok(self.note(item, Reason::Incomplete { missing, size, saved_as }))
    }

    /// Moves a copy to its place, which may have an older one.
    fn put(&self, item: &Item, old: &Path, place: Place, to: &Folder) -> io::Result<()> {
        if place.exists {
            set_attributes(&place.path, 0);
        }
        let flags = if place.exists { MOVEFILE_REPLACE_EXISTING } else { 0 };
        let (from, new) = (wide(old), wide(&place.path));
        patiently(|| win::ok(unsafe { MoveFileExW(from.as_ptr(), new.as_ptr(), flags) }))?;
        to.take(place.name, &item.name);
        Ok(())
    }

    /// Gives a copy its final name. Returns whether that worked.
    fn rename(&mut self, item: &Item, old: &Path, about: &About, place: Place, to: &Folder) -> Result<bool, End> {
        let path = place.path.clone();
        if let Err(e) = self.put(item, old, place, to) {
            self.check_target(code(&e), 0)?;
            self.note(item, Reason::NotWritten(code(&e)));
            return Ok(false);
        }
        if about.attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY) != 0 {
            set_attributes(&path, about.attributes);
        }
        Ok(true)
    }

    fn copy_through(&mut self, item: &Item, to: &Folder) -> Result<Tried, End> {
        // Damaged files appear in their folder as well, so only opening them tells the truth.
        let mut original = match self.ask(|| Original::open(&item.path, item.is_fork))? {
            Ok(o) => o,
            // Another attempt would not change this.
            Err(e) if is_about_the_file(code(&e)) || code(&e) == ERROR_FILE_CORRUPT => return self.unreadable(item, to, code(&e)),
            Err(_) => return Ok(Tried::Later(0)),
        };
        let about = original.about.clone();
        let (size, date) = (about.size, about.modified);
        if item.is_fork && size == 0 {
            // There is none, or not any more.
            to.drop_old_fork(item);
            return Ok(Tried::Done);
        }
        let draft = match patiently(|| File::create(&self.draft)).and_then(|f| f.set_len(size).map(|()| f)) {
            Ok(f) => f,
            Err(e) => return self.not_written(item, size, &e),
        };
        let mut buffer = std::mem::replace(&mut self.buffer, Buffer::new(0));
        let (right, how) = self.transfer(&mut original, &draft, buffer.bytes());
        self.buffer = buffer;
        let mut is_kept = false;
        if right > 0 && matches!(how, How::Unreadable(_) | How::End(End::SourceGone | End::Stopped)) {
            // Only what was compared may stay. The rest becomes zeros.
            is_kept = draft.set_len(right).and_then(|()| draft.set_len(size)).is_ok();
        }
        set_dates(&draft, about.created, date);
        drop(draft);
        let draft = self.draft.clone();
        if is_kept {
            let place = to.place(item, INCOMPLETE[usize::from(text::german())], Some((size, date)));
            is_kept = self.put(item, &draft, place, to).is_ok();
        }
        match how {
            How::Complete if original.has_changed() => return Ok(Tried::Later(0)),
            How::Complete => {}
            How::Unreadable(e) if is_about_the_file(e) => return self.unreadable(item, to, e),
            How::Unreadable(_) => return Ok(Tried::Later(if is_kept { right } else { 0 })),
            How::NotWritten(e) => return self.not_written(item, size, &e),
            How::Different => return Ok(self.note(item, Reason::Different)),
            How::End(end) => return Err(end),
        }
        let place = to.place(item, "", Some((size, date)));
        if self.rename(item, &draft, &about, place, to)? {
            if !item.is_fork && (size >= PIECE as u64 || self.samples.list.is_empty() && size > 0) {
                self.good = Some(item.path.clone());
            }
            self.count_file(item, size);
        }
        Ok(Tried::Done)
    }

    /// Copies the contents into the draft and reads them again, one segment after the other. Also returns how much
    /// was compared.
    fn transfer(&mut self, from: &mut Original, to: &File, buffer: &mut [u8]) -> (u64, How) {
        let (size, mut right, mut is_second) = (from.about.size, 0, false);
        let check = match open_direct(&self.draft) {
            Ok(f) => f,
            Err(e) => return (0, How::NotWritten(e)),
        };
        while right < size {
            let end = size.min(right + self.job.segment);
            let (mut sum, mut pos) = (Sha256::new(), right);
            while pos < end {
                if let Err(end) = self.go_on() {
                    return (right, How::End(end));
                }
                let wanted = (end - pos).min(CHUNK as u64) as usize;
                let buf = &mut buffer[..wanted.next_multiple_of(PAGE)];
                match self.read(from, pos, buf) {
                    Ok(Ok(n)) if n >= wanted => {}
                    // It is damaged, or somebody has made it shorter.
                    Ok(Ok(_)) => return (right, How::Unreadable(ERROR_FILE_CORRUPT)),
                    Ok(Err(e)) => return (right, How::Unreadable(code(&e))),
                    Err(end) => return (right, How::End(end)),
                }
                sum.update(&buf[..wanted]);
                if let Err(e) = write_all(to, pos, &buf[..wanted]) {
                    return (right, How::NotWritten(e));
                }
                pos += wanted as u64;
                self.has_done(wanted);
                self.progress.status().part = pos;
            }
            // Reading would do that as well, but only bit by bit. For small files, it would take longer than all the rest.
            if end - right > 8 * CHUNK as u64 {
                let _ = to.sync_data();
            }
            let (mut now, mut pos) = (Sha256::new(), right);
            while pos < end {
                if let Err(end) = self.go_on() {
                    return (right, How::End(end));
                }
                let wanted = (end - pos).min(CHUNK as u64) as usize;
                let buf = &mut buffer[..wanted.next_multiple_of(PAGE)];
                match read_direct(&check, pos, buf) {
                    Ok(n) => now.update(&buf[..n.min(wanted)]),
                    Err(e) => return (right, How::NotWritten(e)),
                }
                pos += wanted as u64;
                self.has_done(wanted);
            }
            if now.finalize() == sum.finalize() {
                (right, is_second) = (end, false);
            } else if is_second {
                return (right, How::Different);
            } else {
                log!("a copy was different from its original");
                is_second = true;
            }
        }
        (size, How::Complete)
    }

    /// Reads what is missing in the copy of a file. It has a mark in its name until it is complete, and at any
    /// time everything is in it that could be read so far.
    fn complete(&mut self, item: &Item, to: &Folder, known: u64) -> Result<Tried, End> {
        let mut original = match self.ask(|| Original::open(&item.path, item.is_fork))? {
            Ok(o) => o,
            Err(e) => return self.unreadable(item, to, code(&e)),
        };
        let about = original.about.clone();
        let (size, date) = (about.size, about.modified);
        if item.is_fork && size == 0 {
            to.drop_old_fork(item);
            return Ok(Tried::Done);
        }
        let mark = INCOMPLETE[usize::from(text::german())];
        let copy = self.incomplete(item, to, (size, date)).unwrap_or_else(|| to.place(item, mark, Some((size, date))));
        to.take(copy.name.clone(), &item.name);
        if copy.exists {
            set_attributes(&copy.path, 0);
        }
        let open = || {
            let f = OpenOptions::new().read(true).write(true).create(true).truncate(!copy.is_same).open(&copy.path)?;
            f.set_len(size).map(|()| f)
        };
        let f = match patiently(open) {
            Ok(f) => f,
            Err(e) => {
                if !copy.is_same {
                    let _ = fs::remove_file(&copy.path);
                }
                return self.not_written(item, size, &e);
            }
        };
        set_dates(&f, about.created, date);
        let mut missing = 0;
        let mut buffers = [Buffer::new(CHUNK), Buffer::new(CHUNK)];
        let how = self.patch(&mut original, &f, &copy.path, if copy.is_same { known } else { 0 }, &mut missing, &mut buffers);
        set_dates(&f, about.created, date);
        drop(f);
        let reason = match how {
            How::End(end) => return Err(end),
            How::NotWritten(e) => return self.not_written(item, CHUNK as u64, &e),
            How::Unreadable(e) => return self.unreadable(item, to, e),
            How::Different => Reason::Different,
            How::Complete if original.has_changed() => Reason::Unreadable(ERROR_SHARING_VIOLATION),
            How::Complete if missing == size && size > 0 => Reason::Unreadable(self.last_error),
            How::Complete if missing > 0 => {
                set_attributes(&copy.path, about.attributes);
                let saved_as = String::from_utf16_lossy(&copy.name);
                return Ok(self.note(item, Reason::Incomplete { missing, size, saved_as }));
            }
            How::Complete => {
                let place = to.place(item, "", Some((size, date)));
                if self.rename(item, &copy.path, &about, place, to)? {
                    self.count_file(item, size);
                }
                return Ok(Tried::Done);
            }
        };
        let _ = patiently(|| fs::remove_file(&copy.path));
        Ok(self.note(item, reason))
    }

    /// Fills the gaps in the copy of a file. What is missing in it is zeros.
    fn patch(&mut self, from: &mut Original, to: &File, path: &Path, known: u64, missing: &mut u64, buffers: &mut [Buffer; 2]) -> How {
        let (size, mut pos) = (from.about.size, known);
        // Parts in a row of which nothing could be read, how many of them are really on bad places, and how many are left out
        // because of that. If nobody knows where a part of the file is, that is certain at once. Only bad places take long.
        let (mut lost, mut slow, mut left_out) = (0u64, 0u64, 0u64);
        let [there, new] = buffers;
        let check = match open_direct(path) {
            Ok(f) => f,
            Err(e) => return How::NotWritten(e),
        };
        while pos < size {
            if let Err(end) = self.go_on() {
                return How::End(end);
            }
            let wanted = (size - pos).min(CHUNK as u64) as usize;
            let (there, new) = (&mut there.bytes()[..wanted.next_multiple_of(PAGE)], &mut new.bytes()[..wanted.next_multiple_of(PAGE)]);
            match read_direct(&check, pos, there) {
                Ok(n) => there[n..].fill(0),
                Err(e) => return How::NotWritten(e),
            }
            if there[..wanted].chunks(PAGE).any(is_empty) {
                let mut is_read = [false; CHUNK / PAGE];
                let is_read = &mut is_read[..new.len() / PAGE];
                new.fill(0);
                if left_out > 0 {
                    left_out -= 1;
                } else {
                    // After a lost part, a look at the end of the next one shows whether it is worth more.
                    let end = new.len().saturating_sub(PIECE);
                    let is_lost = match slow {
                        0 => Ok(false),
                        _ => self.read(from, pos + end as u64, &mut new[end..]).map(|r| r.is_err_and(|e| code(&e) != ERROR_FILE_CORRUPT)),
                    };
                    let result = match is_lost {
                        Ok(true) => {
                            new.fill(0);
                            Ok(Ok(()))
                        }
                        Ok(false) => self.read_part(from, pos, new, is_read),
                        Err(end) => Err(end),
                    };
                    match result {
                        Err(end) => return How::End(end),
                        Ok(Err(e)) => return How::Unreadable(code(&e)),
                        Ok(Ok(())) => {}
                    }
                    lost = if is_read.contains(&true) { 0 } else { lost + 1 };
                    slow = if lost == 0 || self.last_error == ERROR_FILE_CORRUPT { 0 } else { slow + 1 };
                    left_out = slow.saturating_sub(MANY);
                }
                // Nobody knows how much of such a size is real.
                if lost > 0 && size > self.capacity {
                    *missing += size - pos;
                    let _ = to.set_len(pos);
                    break;
                }
                for ((new, there), is_read) in new[..wanted].chunks_mut(PAGE).zip(there[..wanted].chunks(PAGE)).zip(&*is_read) {
                    if !*is_read && !is_empty(there) {
                        new.copy_from_slice(there);
                    } else if !*is_read {
                        *missing += new.len() as u64;
                    }
                }
                if is_read.contains(&true)
                    && let Err(how) = store(to, &check, pos, &new[..wanted], there)
                {
                    return how;
                }
            }
            pos += wanted as u64;
            self.has_done(2 * wanted);
            self.progress.status().part = pos;
        }
        How::Complete
    }

    /// Reads a part of a file and notes which pages could be read. If there is a bad place in it, smaller and
    /// smaller parts are tried. What cannot be read becomes zeros.
    fn read_part(&mut self, from: &mut Original, pos: u64, buf: &mut [u8], is_read: &mut [bool]) -> Result<io::Result<()>, End> {
        let rest = (from.about.size - pos).min(buf.len() as u64) as usize;
        let e = match self.read(from, pos, buf)? {
            Ok(n) if n >= rest => {
                is_read.fill(true);
                return Ok(Ok(()));
            }
            Ok(n) => {
                // The file is damaged, and this is all there is of it.
                self.last_error = ERROR_FILE_CORRUPT;
                buf[n..].fill(0);
                is_read[..n / PAGE].fill(true);
                return Ok(Ok(()));
            }
            Err(e) => e,
        };
        self.last_error = code(&e);
        buf.fill(0);
        if is_about_the_file(code(&e)) {
            return Ok(Err(e));
        }
        if buf.len() <= PAGE {
            return Ok(Ok(()));
        }
        let step = if buf.len() > PIECE { PIECE } else { PAGE };
        let mut parts: VecDeque<_> = buf.chunks_mut(step).zip(is_read.chunks_mut(step / PAGE)).enumerate().take(rest.div_ceil(step)).collect();
        let mut lost = 0;
        // Each attempt at a bad place takes seconds. After some of them, it goes on from the other end, until the
        // bad place begins there as well.
        while let Some((i, (part, is_read))) = if lost < ENOUGH { parts.pop_front() } else { parts.pop_back() } {
            self.go_on()?;
            if let Err(e) = self.read_part(from, pos + (i * step) as u64, part, is_read)? {
                return Ok(Err(e));
            }
            lost = match is_read.contains(&true) {
                false if self.last_error == ERROR_FILE_CORRUPT => lost,
                false if lost >= ENOUGH => break,
                false => lost + 1,
                true if lost >= ENOUGH => lost,
                true => 0,
            };
        }
        Ok(Ok(()))
    }
}

/// Everything about resource forks. This comes after the files, because nothing is as important as the files themselves.
impl Copier<'_> {
    /// What it is called if the drive disappears over the question which files in a folder have a resource fork.
    fn question(&self, folder: &Path) -> String {
        self.name_of(&Item::all_forks(folder))
    }

    /// Asks that question. The answer also says how large the files for the resource forks are, or 0 if nobody knows that.
    fn forks_in(&mut self, folder: &Path) -> Result<io::Result<HashMap<Vec<u16>, u64>>, End> {
        self.progress.status().current = self.question(folder);
        Ok(self.ask(|| forks::list(folder))?.map(|list| list.into_iter().collect()))
    }

    /// Copies the resource forks of all files.
    fn copy_forks(&mut self) -> Step {
        let seen = std::mem::take(&mut self.seen);
        // If the drive has disappeared over such a question before, it has to wait again.
        let is_dangerous = |f: &Seen| self.losses(&self.question(&f.from)) > 0;
        let (last, first): (Vec<_>, Vec<_>) = seen.into_iter().partition(is_dangerous);
        for list in [first, last] {
            for folder in list {
                self.go_on()?;
                self.copy_forks_in(&folder)?;
            }
            self.copy_late_ones()?;
        }
        Ok(())
    }

    fn copy_forks_in(&mut self, folder: &Seen) -> Step {
        let all = Item::all_forks(&folder.from);
        if self.losses(&self.question(&folder.from)) >= MOST_LOSSES {
            self.note(&all, Reason::Unreadable(ERROR_NO_SUCH_DEVICE));
            return Ok(());
        }
        let forks = match self.forks_in(&folder.from)? {
            Ok(forks) => forks,
            Err(e) => {
                self.note(&all, Reason::Unreadable(code(&e)));
                return Ok(());
            }
        };
        // Those from an earlier attempt may be out of date.
        let is_there = |names: String| find(&folder.to.join(names), &[]).is_some();
        if forks.is_empty() && (self.is_new || !is_there(format!("{FORK}*")) && !is_there(format!("*{}*", FORK_MARK[0]))) {
            return Ok(());
        }
        let mut list = Vec::new();
        let result = self.ask(|| items(&folder.from, &mut list))?;
        if let Err(e) = &result
            && folder.is_whole
        {
            // Otherwise, there is a note about this folder already.
            self.note(&all, Reason::Unreadable(code(e)));
        }
        let to = self.folder(&folder.to, folder.dates, &list, result.is_ok());
        let mut files = Vec::new();
        // All files have their names now. What is at the place of a file or folder belongs to it.
        for item in list {
            if folder.from == self.from && self.is_unwanted(&item.name) {
                continue;
            }
            let copy = to.place(&item, "", (!item.folder).then(|| item.file())).name;
            to.take(copy.clone(), &item.name);
            if !item.folder {
                files.push((item, copy));
            }
        }
        for (item, copy) in files {
            self.go_on()?;
            let size = forks.get(&item.name).copied();
            let fork = item.fork(copy, size.unwrap_or(0));
            if size.is_none() {
                to.drop_old_fork(&fork);
                continue;
            }
            if self.forks != Forks::Listed {
                self.expect(&fork, Some(&to), 1);
            }
            if let Tried::Later(known) = self.copy_file(&fork, &to, None)? {
                self.late.push(Late { item: fork, to: to.clone(), depth: 0, known });
            }
        }
        to.set_dates();
        Ok(())
    }
}

/// Writes a part of a file and reads it again.
fn store(to: &File, check: &File, pos: u64, data: &[u8], space: &mut [u8]) -> Result<(), How> {
    for _ in 0..2 {
        write_all(to, pos, data).map_err(How::NotWritten)?;
        let n = read_direct(check, pos, space).map_err(How::NotWritten)?;
        if n >= data.len() && space[..data.len()] == *data {
            return Ok(());
        }
        log!("a part of a copy was different from its original");
    }
    Err(How::Different)
}

/// Virus scanners look at every new file and hold on to it for a moment.
fn patiently<T>(f: impl Fn() -> io::Result<T>) -> io::Result<T> {
    for wait in [20, 200, 1000] {
        match f() {
            Err(e) if matches!(code(&e), ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION) => {
                std::thread::sleep(Duration::from_millis(wait));
            }
            r => return r,
        }
    }
    f()
}

fn write_all(f: &File, mut pos: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = f.seek_write(data, pos)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        (pos, data) = (pos + n as u64, &data[n..]);
    }
    Ok(())
}

/// The name for the folder until everything is in it. The number belongs to the Mac drive, so that another
/// one with the same name is not mixed up with it.
fn unfinished(name: &str, identity: u32, word: &str) -> String {
    format!("{name} ({word} {:04X}-{:04X})", identity >> 16, identity & 0xFFFF)
}

/// A name that is not taken yet: "Name", "Name 2", "Name 3". `name` gets the number and puts it in its place.
fn free_name(folder: &Path, name: impl Fn(&str) -> String) -> PathBuf {
    let path = |n: u32| folder.join(name(&if n == 1 { String::new() } else { format!(" {n}") }));
    (1..).map(path).find(|p| fs::symlink_metadata(p).is_err()).expect("there are enough numbers")
}

/// The label of a drive as the name of a folder.
pub fn folder_name(label: &str) -> String {
    let mut name: Vec<u16> = label.trim().encode_utf16().take(100).collect();
    if name.last().is_some_and(|c| (0xD800..0xDC00).contains(c)) {
        name.pop();
    }
    let name = String::from_utf16_lossy(&names::allowed(name));
    if name.trim().is_empty() { t!("Mac drive", "Mac-Laufwerk") } else { name.trim().into() }
}

/// Does all of it, or the rest of it. This can take hours.
pub fn run(job: &Job, progress: &Progress) -> Outcome {
    // Folders in folders in folders need some room.
    std::thread::scope(|s| {
        let work = std::thread::Builder::new().stack_size(16 << 20).spawn_scoped(s, || carry_out(job, progress));
        work.expect("a new thread").join().unwrap_or_else(|e| std::panic::resume_unwind(e))
    })
}

fn carry_out(job: &Job, progress: &Progress) -> Outcome {
    let _awake = Awake::new();
    let began = log::now();
    let (from, mut to) = (long(&job.from), long(&job.to));
    let possible = UNFINISHED.map(|word| unfinished(&job.name, job.identity, word));
    // The user may have chosen the folder of the last attempt itself.
    if to.file_name().is_some_and(|n| possible.iter().any(|p| OsStr::new(p) == n))
        && let Some(above) = to.parent()
    {
        to = above.into();
    }
    // Without a number, nobody knows whether an unfinished folder belongs to the same drive.
    let earlier = possible.iter().map(|p| to.join(p)).find(|p| job.identity != 0 && p.is_dir());
    let is_new = earlier.is_none();
    let folder = earlier.unwrap_or_else(|| free_name(&to, |n| format!("{}{n}", possible[usize::from(text::german())])));
    let mut draft = folder.file_name().unwrap_or_default().to_owned();
    draft.push(".tmp");
    let mut c = Copier {
        job,
        progress,
        from: from.clone(),
        to: folder.clone(),
        draft: folder.join(draft),
        capacity: capacity(&job.from),
        target: Target { keeps_dates: true, since: u64::MAX, takes_forks: true },
        buffer: Buffer::new(CHUNK),
        good: None,
        samples: Samples::new(),
        small: Samples::new(),
        page: Buffer::new(PAGE),
        last_error: 0,
        late: Vec::new(),
        problems: Vec::new(),
        left_out: false,
        is_new,
        forks: Forks::Unknown,
        seen: Vec::new(),
    };
    *progress.status() = Status { counting: true, ..Status::default() };
    let end = if to.starts_with(&from) { End::Inside } else { all_steps(&mut c, &to, is_new).err().unwrap_or(End::Done) };
    let _ = patiently(|| fs::remove_file(&c.draft));
    let (problems, status) = (std::mem::take(&mut c.problems), progress.now());
    let (files, forks) = (status.files, status.forks);
    log!("copied {files} files of {} and {forks} resource forks, {} problems, {end:?}", status.all_files, problems.len());
    let forks = (c.forks != Forks::Unknown).then_some(forks);
    let (doubt, bytes) = (progress.why_doubt(), status.bytes);
    let mut outcome = Outcome { doubt, files, forks, bytes, problems, ..Outcome::new(end, short(&folder)) };
    let is_done = matches!(outcome.end, End::Done);
    let mut name = job.name.clone();
    if is_done {
        let goal = free_name(&to, |n| format!("{}{n}", job.name));
        name = goal.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // Something may still be looking at it, for example a virus scanner.
        for wait in [0, 200, 1000, 3000] {
            std::thread::sleep(Duration::from_millis(wait));
            if fs::rename(&folder, &goal).is_ok() {
                outcome.folder = short(&goal);
                break;
            }
        }
    }
    if is_done || status.again {
        let text = report(&c, &outcome, &status, &began);
        // On the system drive, people may only store files in folders of their own.
        for place in [&to, &long(&outcome.folder)] {
            let file = free_name(place, |n| t!("{name} (report{n}).txt", "{name} (Bericht{n}).txt"));
            match fs::write(&file, &text) {
                Ok(()) => {
                    outcome.report = Some(short(&file));
                    break;
                }
                Err(e) => log!("the report about the copies could not be written: {e}"),
            }
        }
    }
    outcome
}

fn all_steps(c: &mut Copier, to: &Path, is_new: bool) -> Step {
    if identity(&c.from) != c.job.identity {
        return Err(End::SourceGone);
    }
    if let Err(e) = fs::read_dir(&c.from) {
        return Err(End::Unreadable(e));
    }
    let (from, folder) = (c.from.clone(), c.to.clone());
    c.forks = c.ask(|| forks::what_is_known(&from))?.unwrap_or(Forks::Elsewhere);
    if !is_new {
        c.prepare()?;
    }
    let (_, unit) = space(to).unwrap_or((0, PAGE as u64));
    let needed = c.count(&from, (!is_new).then_some(&folder), unit, 0)?;
    if let Some((free, _)) = space(to)
        && needed > free
    {
        return Err(End::NoRoom { needed, free });
    }
    if is_new {
        fs::create_dir(&folder).map_err(End::Refused)?;
        c.prepare().inspect_err(|_| _ = fs::remove_dir(&folder))?;
    }
    {
        let mut s = c.progress.status();
        (s.counting, s.current) = (false, String::new());
    }
    c.copy_folder(&from, &folder, None, 0)?;
    c.copy_late_ones()?;
    c.copy_forks()
}

// ---- the report ----

/// What an error code of Windows means for the user.
fn meaning(code: u32) -> String {
    match code {
        ERROR_CRC | ERROR_IO_DEVICE | ERROR_SECTOR_NOT_FOUND | ERROR_READ_FAULT => {
            t!("the drive cannot read it any more", "das Laufwerk kann es nicht mehr lesen")
        }
        ERROR_FILE_CORRUPT | ERROR_DISK_CORRUPT => t!("it is damaged", "beschädigt"),
        ERROR_FILE_OFFLINE => t!("it is only in iCloud, not on the drive", "liegt nur in iCloud, nicht auf dem Laufwerk"),
        ERROR_FILE_ENCRYPTED => t!("it is encrypted on its own", "einzeln verschlüsselt"),
        ERROR_NOT_SUPPORTED => t!("HFS Drive does not know how it is stored", "HFS Drive kennt die Art nicht, wie es gespeichert ist"),
        ERROR_SHARING_VIOLATION => t!("another program is using it", "ein anderes Programm verwendet es gerade"),
        ERROR_NO_SUCH_DEVICE => t!("the drive stops responding when it is read", "das Laufwerk antwortet dabei nicht mehr"),
        _ => text::error(&io::Error::from_raw_os_error(code as i32)),
    }
}

/// One line about something that was not copied as it is.
pub fn describe(p: &Problem) -> String {
    let path = if p.path.is_empty() { t!("(the drive itself)", "(das Laufwerk selbst)") } else { p.path.clone() };
    let what = match &p.reason {
        Reason::Unreadable(code) if p.folder => {
            let why = meaning(*code);
            t!("folder not copied completely: {why}", "Ordner nicht vollständig kopiert: {why}")
        }
        Reason::Unreadable(code) => {
            let why = meaning(*code);
            t!("not copied: {why}", "nicht kopiert: {why}")
        }
        Reason::Incomplete { missing, size, saved_as } => {
            let (missing, size) = (text::size(*missing), text::size(*size));
            t!(
                "{missing} of {size} could not be read. The rest is in \"{saved_as}\".",
                "{missing} von {size} ließen sich nicht lesen. Der Rest liegt in „{saved_as}“."
            )
        }
        Reason::NotWritten(code) => {
            let why = text::error(&io::Error::from_raw_os_error(*code as i32));
            t!("could not be written on the PC: {why}", "ließ sich auf dem PC nicht speichern: {why}")
        }
        Reason::TooLarge => t!(
            "too large for the format of the drive it was copied to",
            "zu groß für das Format des Laufwerks, auf das kopiert wurde"
        ),
        Reason::Gaps => t!(
            "some files in this folder may be missing, because the list of files is damaged",
            "in diesem Ordner fehlen vielleicht Dateien, weil die Liste der Dateien beschädigt ist"
        ),
        Reason::Different => t!(
            "the copy was different from the original, so it was deleted",
            "die Kopie war anders als das Original und wurde deshalb gelöscht"
        ),
        Reason::Waiting => t!("not finished yet", "noch nicht fertig"),
    };
    format!("{path}: {what}")
}

/// The number of files in words.
pub fn files(n: u64) -> String {
    if n == 1 { t!("1 file", "1 Datei") } else { let n = text::number(n); t!("{n} files", "{n} Dateien") }
}

/// What the user should know about resource forks, if there are any.
fn about_forks(c: &Copier, o: &Outcome, s: &Status) -> String {
    let is_done = matches!(o.end, End::Done);
    let is_about_them = |p: &Problem| p.path.contains(&t!("(resource fork", "(Resource Fork"));
    if c.forks == Forks::Unknown {
        return t!(
            "- The second part of some old Mac files, the resource fork, is not part of the copy.\n",
            "- Der zweite Teil mancher alten Mac-Dateien, der Resource Fork, gehört nicht zur Kopie.\n",
        );
    }
    if s.all_forks.max(s.forks) == 0 && !o.problems.iter().any(is_about_them) {
        // Not every drive knows before the end whether there are any.
        return match c.forks {
            Forks::Elsewhere if !is_done => t!(
                "- Some old Mac files have a second part, the resource fork. If there are any, they come after all the files.\n",
                "- Manche alten Mac-Dateien haben einen zweiten Teil, den Resource Fork. Falls es welche gibt, kommen sie nach allen Dateien.\n",
            ),
            _ => String::new(),
        };
    }
    let n = text::number(s.forks);
    let name = t!("Font", "Schrift");
    let right = format!("{FORK}{name}");
    let (name, hint) = if c.target.takes_forks {
        (right, String::new())
    } else {
        let name = name + FORK_MARK[usize::from(text::german())];
        (name, t!(" macOS only finds it under the name \"{right}\".", " macOS findet ihn nur unter dem Namen „{right}“."))
    };
    let rest = if is_done { String::new() } else { t!(" They come after all the files, so some may still be missing.", " Sie kommen nach allen Dateien, deshalb fehlen vielleicht noch welche.") };
    t!(
        "- Resource forks: {n}.{rest} That is a second part of a file. Old Macs kept a lot in it, for example all of a font. So the file itself can be empty. The resource fork is a hidden file next to the copy. For \"Font\", it is called \"{name}\".{hint} Always keep both together.\n",
        "- Resource Forks: {n}.{rest} Das ist ein zweiter Teil einer Datei. Alte Macs haben viel darin gespeichert, zum Beispiel ganze Schriften. Die Datei selbst kann deshalb leer sein. Der Resource Fork liegt als versteckte Datei neben der Kopie. Bei „Schrift“ heißt sie „{name}“.{hint} Beide gehören immer zusammen.\n",
    )
}

fn report(c: &Copier, o: &Outcome, s: &Status, began: &str) -> String {
    let job = c.job;
    let (from, folder, now) = (job.from.display(), o.folder.display(), log::now());
    let (name, copied, bytes) = (&job.name, files(o.files), text::size(o.bytes));
    let mut out = t!(
        "Copy of {name}\n{began} to {now}\n\nFrom: {from}\nTo: {folder}\n\n{copied}, {bytes}\nEvery copy was read again and compared with what came from the drive. All of them are the same.\n",
        "Sicherung von {name}\n{began} bis {now}\n\nVon: {from}\nNach: {folder}\n\n{copied}, {bytes}\nJede Kopie wurde noch einmal gelesen und mit dem verglichen, was vom Laufwerk kam. Alle stimmen überein.\n",
    );
    if !matches!(o.end, End::Done) {
        let (done, all) = (text::number(o.files), files(s.all_files));
        out += &t!("\nNot finished yet: {done} of {all} are done.\n", "\nNoch nicht abgeschlossen: {done} von {all} sind fertig.\n");
    }
    if let Some(doubt) = &o.doubt {
        out += &t!("\nAttention: {doubt}\n", "\nAchtung: {doubt}\n");
    }
    if o.problems.is_empty() && o.doubt.is_none() {
        out += &t!("\nEverything on the drive could be read.\n", "\nAuf dem Laufwerk ließ sich alles lesen.\n");
    }
    if !o.problems.is_empty() {
        let n = text::number(o.problems.len() as u64);
        out += &t!("\nNot copied, or not completely: {n}\n", "\nNicht oder nicht vollständig kopiert: {n}\n");
        for p in &o.problems {
            out += &format!("- {}\n", describe(p));
        }
    }
    out += &t!("\nGood to know:\n", "\nGut zu wissen:\n");
    if let Some(remark) = &job.remark {
        out += &format!("- {remark}\n");
    }
    out += &about_forks(c, o, s);
    out += &t!(
        "- Owners, permissions and tags of the Mac are not part of the copy.\n",
        "- Besitzer, Rechte und Etiketten vom Mac gehören nicht zur Kopie.\n",
    );
    if o.doubt.is_some() && o.folder.join(LOST).is_dir() {
        out += &t!(
            "- In \"{LOST}\" are folders that have lost their name and their place.\n",
            "- In „{LOST}“ liegen Ordner, die ihren Namen und ihren Platz verloren haben.\n",
        );
    }
    if c.left_out {
        out += &t!(
            "- The index that macOS makes for its search was left out.\n",
            "- Das Verzeichnis, das macOS für seine Suche anlegt, wurde weggelassen.\n",
        );
    }
    // Older versions of Notepad need both signs to recognise lines and umlauts.
    format!("\u{FEFF}{}", out.replace('\n', "\r\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_without_limits() {
        for (path, wanted) in [
            ("C:\\a\\b", "\\\\?\\C:\\a\\b"),
            ("F:\\", "\\\\?\\F:\\"),
            ("\\\\nas\\Daten\\x", "\\\\?\\UNC\\nas\\Daten\\x"),
            ("\\\\?\\C:\\a", "\\\\?\\C:\\a"),
        ] {
            assert_eq!(long(Path::new(path)), Path::new(wanted));
            assert_eq!(long(&short(Path::new(wanted))), Path::new(wanted));
        }
    }

    #[test]
    fn labels_become_names_of_folders() {
        for (label, wanted) in [("MACHFS", "MACHFS"), ("  Fotos 2019 ", "Fotos 2019"), ("a/b: c?", "a／b： c？"), ("nul", "ｎul"), ("Ende.", "Ende．")] {
            assert_eq!(folder_name(label), wanted);
        }
        assert!(["Mac drive", "Mac-Laufwerk"].contains(&folder_name("  ").as_str()));
        assert_eq!(folder_name(&"😀".repeat(80)).chars().count(), 50);
    }

    #[test]
    fn only_the_same_drive_goes_on() {
        assert_eq!(unfinished("Mac", 0x5B32_0098, "nicht fertig"), "Mac (nicht fertig 5B32-0098)");
    }

    /// A name like "Bild (damaged).jpg" can belong to a real file, which may not have been copied yet.
    #[test]
    fn names_of_other_files_are_not_for_us() {
        let item = |name: &str| Item {
            path: name.into(),
            name: name.encode_utf16().collect(),
            folder: false,
            is_fork: false,
            size: 1,
            modified: OLDEST,
            created: 0,
            attributes: 0,
        };
        let list = ["Bild.jpg", "Bild (damaged).jpg", "Bild⁽2⁾.jpg"].map(item);
        let target = Target { keeps_dates: true, since: 0, takes_forks: true };
        let folder = Folder::new(Path::new("C:\\gibt es nicht"), target, None, &list, true);
        let name = |mark: &str| String::from_utf16(&folder.place(&list[0], mark, Some((1, OLDEST))).name).unwrap();
        assert_eq!((name(""), name(" (damaged)"), name(" (x)")), ("Bild.jpg".into(), "Bild (damaged)⁽2⁾.jpg".into(), "Bild (x).jpg".into()));
        // What belongs to one file is not for the next one.
        folder.take("Bild (x).jpg".encode_utf16().collect(), &list[1].name);
        assert_eq!(name(" (x)"), "Bild (x)⁽2⁾.jpg");
    }

    #[test]
    fn samples_come_from_everywhere() {
        let mut s = Samples { list: Vec::new(), seen: 0, every: 1 };
        for i in 0..1000 {
            s.add(Path::new(&i.to_string()));
        }
        let all: Vec<u64> = s.list.iter().map(|p| p.to_str().unwrap().parse().unwrap()).collect();
        assert!((SAMPLES / 2..=SAMPLES).contains(&all.len()), "{all:?}");
        assert!(all[0] == 0 && *all.last().unwrap() > 900 && all.windows(2).all(|w| w[1] - w[0] == s.every), "{all:?}");
    }
}
