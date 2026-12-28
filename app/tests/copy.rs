//! Copies everything from drives, also from broken ones and from some that disappear. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::copy::{End, Job, Outcome, Problem, Progress, Reason, SEGMENT, Status, describe, identity, run};
use hfsdrive::drive::Drive;
use hfsdrive::save::backups;
use hfsdrive::win::wide;
use hfsplus::any::FileSystem;
use hfsplus::device::BlockDevice;
use hfsplus::fs::Basics;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::ops::Range;
use std::os::windows::fs::{FileExt, FileTimesExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use support::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;

/// A folder that disappears after the test.
struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Place {
        let folder = std::env::temp_dir().join(format!("hfsdrive-copy-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        Place(folder)
    }
    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.0.join(name);
        fs::create_dir_all(&folder).unwrap();
        folder
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        // Files that can only be read cannot be deleted either.
        for p in tree(&self.0).into_keys().map(|p| self.0.join(p)) {
            unsafe { SetFileAttributesW(wide(long(&p)).as_ptr(), FILE_ATTRIBUTE_NORMAL) };
        }
        let _ = fs::remove_dir_all(long(&self.0));
    }
}

fn long(p: &Path) -> PathBuf {
    if p.starts_with("\\\\?\\") { p.into() } else { format!("\\\\?\\{}", p.display()).into() }
}

/// Everything below a folder. Folders have no contents.
fn tree(folder: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    tree_without(folder, &[])
}

/// The same with some files that cannot be read.
fn tree_without(folder: &Path, unreadable: &[String]) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(top: &Path, folder: &Path, unreadable: &[String], out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in fs::read_dir(folder).unwrap() {
            let p = e.unwrap().path();
            let name = p.strip_prefix(top).unwrap().to_str().unwrap().to_owned();
            if p.is_dir() {
                out.insert(name, None);
                walk(top, &p, unreadable, out);
            } else if !unreadable.contains(&name) {
                out.insert(name, Some(fs::read(&p).unwrap()));
            }
        }
    }
    let (top, mut out) = (long(folder), BTreeMap::new());
    walk(&top, &top, unreadable, &mut out);
    out
}

fn names(folder: &Path) -> Vec<String> {
    let mut all: Vec<String> = fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    all.sort();
    all
}

fn job(from: &Path, to: &Path) -> Job {
    Job {
        from: from.into(),
        identity: identity(from),
        name: "Mac".into(),
        to: to.into(),
        without: None,
        remark: None,
        dangerous: Vec::new(),
        patience: Duration::from_secs(3),
        segment: SEGMENT,
    }
}

fn copy(from: &Path, to: &Path) -> Outcome {
    run(&job(from, to), &Progress::default())
}

/// Copies until `is_time` says so, and then does something.
fn interrupted(from: &Path, to: &Path, is_time: impl Fn(&Progress) -> bool + Sync, then: impl Fn(&Progress) + Sync) -> Outcome {
    interrupted_job(&job(from, to), is_time, then)
}

fn interrupted_job(job: &Job, is_time: impl Fn(&Progress) -> bool + Sync, then: impl Fn(&Progress) + Sync) -> Outcome {
    let progress = Progress::default();
    std::thread::scope(|s| {
        let work = s.spawn(|| run(job, &progress));
        while !work.is_finished() {
            if is_time(&progress) {
                then(&progress);
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        work.join().unwrap()
    })
}

/// Nobody has to wait for something that never happens.
fn wait_until(is_true: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_true() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The number of a file. It stays the same as long as nobody writes it again.
fn number(path: &Path) -> u64 {
    let (f, mut about) = (File::open(path).unwrap(), unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() });
    assert!(unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut about) } != 0);
    u64::from(about.nFileIndexHigh) << 32 | u64::from(about.nFileIndexLow)
}

fn code<T>(r: io::Result<T>) -> u32 {
    r.err().expect("an error").raw_os_error().unwrap() as u32
}

fn contents(size: usize, seed: u64) -> Vec<u8> {
    Rng(seed).bytes(size)
}

/// Whether a copy in which something is missing only has right contents and zeros. Returns how much is missing.
fn missing_in(copy: &[u8], original: &[u8]) -> u64 {
    assert_eq!(copy.len(), original.len());
    let mut missing = 0;
    for (now, right) in copy.chunks(4096).zip(original.chunks(4096)) {
        if now != right {
            assert!(now.iter().all(|b| *b == 0), "wrong contents");
            missing += now.len() as u64;
        }
    }
    missing
}

// ---- drives ----

/// A disk that can have bad places and can be pulled out.
struct Weak {
    dev: Arc<MemDevice>,
    bad: Mutex<Vec<Range<u64>>>,
    gone: AtomicBool,
    /// Bytes that were read.
    read: AtomicU64,
    /// Contents that come back wrong, as from a stick that is broken.
    wrong: Mutex<Vec<u8>>,
    /// The drive disappears when this place is read.
    deadly: Mutex<Range<u64>>,
}

impl BlockDevice for Weak {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.gone.load(Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(ERROR_DEVICE_NOT_CONNECTED as i32));
        }
        let end = offset + buf.len() as u64;
        let deadly = self.deadly.lock().unwrap().clone();
        if offset < deadly.end && end > deadly.start {
            self.gone.store(true, Ordering::Relaxed);
            return Err(io::Error::from_raw_os_error(ERROR_DEVICE_NOT_CONNECTED as i32));
        }
        if self.bad.lock().unwrap().iter().any(|b| offset < b.end && end > b.start) {
            return Err(io::Error::from_raw_os_error(ERROR_CRC as i32));
        }
        self.read.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.dev.read_at(offset, buf)?;
        let wrong = self.wrong.lock().unwrap();
        if !wrong.is_empty()
            && let Some(at) = buf.windows(wrong.len()).position(|x| x == *wrong)
        {
            buf[at] ^= 1;
        }
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.dev.write_at(offset, buf)
    }
}

/// Two tests must not choose the same free letter at the same moment.
static CHOOSING: Mutex<()> = Mutex::new(());

/// A Mac drive with a drive letter.
struct Mac {
    dev: Option<Arc<Weak>>,
    drive: Option<Drive>,
    root: PathBuf,
}

impl Mac {
    fn new(data: Vec<u8>, write: bool) -> Mac {
        let (bad, wrong, deadly) = (Mutex::default(), Mutex::default(), Mutex::new(0..0));
        let dev = MemDevice::new(data);
        let dev = Arc::new(Weak { dev, bad, gone: AtomicBool::new(false), read: AtomicU64::new(0), wrong, deadly });
        Mac::of(FileSystem::open_volume(dev.clone(), write).unwrap(), Some(dev))
    }
    fn of(fs: FileSystem, dev: Option<Arc<Weak>>) -> Mac {
        let mut drive = Drive::new(fs, 512).expect("WinFsp has to be installed");
        let _turn = CHOOSING.lock().unwrap_or_else(|e| e.into_inner());
        let taken = unsafe { GetLogicalDrives() };
        let mut free = ('D'..='Z').rev().filter(|&c| taken >> (c as u32 - 'A' as u32) & 1 == 0);
        let letter = free.find(|&c| drive.assign(c, false).is_ok()).expect("a free drive letter");
        Mac { dev, drive: Some(drive), root: format!("{letter}:\\").into() }
    }
    /// A drive with these files. Names with a backslash at the end are folders.
    fn with(files: &[(&str, &[u8])]) -> Mac {
        Mac::new(volume_with(image("journaled"), files), false)
    }
    fn dev(&self) -> &Weak {
        self.dev.as_ref().unwrap()
    }
    /// Where these contents are on the disk.
    fn place_of(&self, contents: &[u8]) -> Range<u64> {
        let start = &contents[..contents.len().min(64)];
        let data = self.dev().dev.snapshot();
        let at = data.windows(start.len()).position(|x| x == start).expect("it is on the disk") as u64;
        at..at + contents.len() as u64
    }
    /// Makes the place of these contents unreadable.
    fn scratch(&self, contents: &[u8]) -> u64 {
        let place = self.place_of(contents);
        self.dev().bad.lock().unwrap().push(place.clone());
        place.start
    }
    fn heal(&self) {
        self.dev().bad.lock().unwrap().clear();
    }
}

/// Changes something on a disk image, wherever it is.
fn swap(data: &mut [u8], old: &[u8], new: &[u8]) {
    let places: Vec<usize> = data.windows(old.len()).enumerate().filter(|(_, x)| *x == old).map(|(i, _)| i).collect();
    assert!(!places.is_empty() && old.len() == new.len());
    places.into_iter().for_each(|at| data[at..at + new.len()].copy_from_slice(new));
}

/// Text as HFS+ stores it.
fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

fn volume_with(image: Vec<u8>, files: &[(&str, &[u8])]) -> Vec<u8> {
    let (dev, fs) = mount(image, true);
    for (path, data) in files {
        match path.strip_suffix('\\') {
            Some(folder) => fs.mkdir(folder),
            None => fs.put(path, data),
        }
    }
    fs.unmount().unwrap();
    dev.snapshot()
}

/// Gives files on a volume other dates, as days after 1970.
fn dated(volume: Vec<u8>, dates: &[(&str, u64)]) -> Vec<u8> {
    let (dev, fs) = mount(volume, true);
    for (path, day) in dates {
        let (h, modified) = (fs.at(path), Some(116_444_736_000_000_000 + day * 864_000_000_000));
        fs.set_basics(&h, &Basics { modified, ..Basics::default() }).unwrap();
        fs.close(h).unwrap();
    }
    fs.unmount().unwrap();
    dev.snapshot()
}

// ---- the tests ----

#[test]
fn everything_arrives() {
    let place = Place::new("all");
    let (from, to) = (place.folder("from"), place.folder("to"));
    let sizes = [0, 1, 4095, 4096, 4097, (1 << 20) - 1, 1 << 20, (1 << 20) + 1, 3_333_333];
    for (i, size) in sizes.into_iter().enumerate() {
        fs::write(from.join(format!("{size}.bin")), contents(size, i as u64)).unwrap();
    }
    fs::create_dir_all(from.join("Grüße 日本 😀").join("leer")).unwrap();
    fs::write(from.join("Grüße 日本 😀").join("ä.txt"), "Hallo").unwrap();
    let mut deep = long(&from);
    for _ in 0..12 {
        deep.push("ein ziemlich langer Name für einen Ordner");
        fs::create_dir(&deep).unwrap();
    }
    fs::write(deep.join("unten.txt"), "ganz unten").unwrap();
    // Dates and marks.
    let day = |n: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(86_400 * n);
    let f = File::options().write(true).open(from.join("4097.bin")).unwrap();
    f.set_times(fs::FileTimes::new().set_modified(day(9000)).set_created(day(8000))).unwrap();
    drop(f);
    unsafe {
        SetFileAttributesW(wide(from.join("1.bin")).as_ptr(), FILE_ATTRIBUTE_HIDDEN);
        SetFileAttributesW(wide(from.join("4095.bin")).as_ptr(), FILE_ATTRIBUTE_READONLY);
    }

    let o = copy(&from, &to);
    assert!(matches!(o.end, End::Done), "{o:?}");
    assert_eq!((o.files, o.problems.len()), (sizes.len() as u64 + 2, 0));
    assert_eq!(o.bytes, sizes.iter().sum::<usize>() as u64 + 15);
    assert_eq!(o.folder, to.join("Mac"));
    assert!(tree(&o.folder) == tree(&from));
    // Nothing else is left.
    let report = o.report.unwrap();
    assert_eq!(names(&to), ["Mac".into(), report.file_name().unwrap().to_str().unwrap().to_owned()]);
    let text = fs::read_to_string(report).unwrap();
    assert!(text.starts_with("\u{FEFF}") && text.contains(&*o.folder.to_string_lossy()) && !text.contains("\\\\?\\"), "{text}");

    let about = fs::metadata(o.folder.join("4097.bin")).unwrap();
    assert_eq!((about.modified().unwrap(), about.created().unwrap()), (day(9000), day(8000)));
    let marks = |name: &str| fs::metadata(o.folder.join(name)).unwrap().file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY);
    assert_eq!([marks("1.bin"), marks("4095.bin"), marks("4097.bin")], [FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, 0]);
    let folder = "Grüße 日本 😀";
    let date = |p: &Path| fs::metadata(p.join(folder)).unwrap().modified().unwrap();
    assert_eq!(date(&o.folder), date(&from));

    // The next one does not touch it.
    let second = copy(&from, &to);
    assert_eq!(second.folder, to.join("Mac 2"));
    assert!(tree(&second.folder) == tree(&from) && second.report.unwrap() != to.join("Mac"));
    assert_eq!(names(&to).len(), 4);
}

#[test]
fn it_goes_on_where_it_was_stopped() {
    let place = Place::new("stop");
    let (from, to) = (place.folder("from"), place.folder("to"));
    for i in 0..60 {
        fs::write(from.join(format!("{i:02}.bin")), contents(400_000, i)).unwrap();
    }
    let o = interrupted(&from, &to, |p| p.now().files >= 20, Progress::stop);
    assert!(matches!(o.end, End::Stopped) && o.report.is_none(), "{o:?}");
    assert!((20..60).contains(&o.files));
    let [folder] = &names(&to)[..] else { panic!("{:?}", names(&to)) };
    assert!(folder.starts_with("Mac (") && folder.ends_with(')'));
    let half = to.join(folder);
    let done = names(&half);
    assert_eq!(done.len() as u64, o.files);
    for name in &done {
        assert!(fs::read(half.join(name)).unwrap() == fs::read(from.join(name)).unwrap(), "{name}");
    }
    let before: Vec<u64> = done.iter().map(|n| number(&half.join(n))).collect();

    // One of them has changed on the Mac in the meantime, and one is new.
    fs::write(from.join("05.bin"), "neu").unwrap();
    fs::write(from.join("99.bin"), "auch neu").unwrap();
    // The user chooses the folder with the first part this time.
    let progress = Progress::default();
    let o = run(&job(&from, &half), &progress);
    assert!(matches!(o.end, End::Done), "{o:?}");
    assert_eq!((o.files, &o.folder), (61, &to.join("Mac")));
    assert!(tree(&o.folder) == tree(&from));
    let after: Vec<u64> = done.iter().map(|n| number(&o.folder.join(n))).collect();
    assert_eq!(before.iter().zip(&after).filter(|(a, b)| a != b).count(), 1, "only the changed file was copied again");
    let s = progress.now();
    assert_eq!((s.done, s.files, s.bytes), (s.all, s.all_files, s.all_bytes));
}

/// Stopping before anything was copied leaves nothing behind.
#[test]
fn stopped_at_once() {
    let place = Place::new("once");
    let (from, to) = (place.folder("from"), place.folder("to"));
    fs::write(from.join("a"), "a").unwrap();
    let progress = Progress::default();
    progress.stop();
    assert!(matches!(run(&job(&from, &to), &progress).end, End::Stopped));
    assert!(names(&to).is_empty());
}

#[test]
fn places_that_do_not_work() {
    let place = Place::new("places");
    let from = place.folder("from");
    fs::write(from.join("a"), vec![1; 50_000]).unwrap();
    // The copies would be copied again and again.
    let inside = place.folder("from\\tief\\unten");
    assert!(matches!(copy(&from, &inside).end, End::Inside));
    assert!(matches!(copy(&from, &from).end, End::Inside));
    assert!(matches!(copy(&from, &place.0.join("fehlt")).end, End::Refused(_)));
    assert!(matches!(copy(&place.0.join("fehlt"), &place.0).end, End::Unreadable(_)));
    // Not enough space on a small Mac drive.
    let small = Mac::new(image("tiny"), true);
    fs::write(from.join("b"), vec![2; 9_000_000]).unwrap();
    let o = copy(&from, &small.root);
    assert!(matches!(o.end, End::NoRoom { needed: 9_000_000.., free: ..9_000_000 }), "{o:?}");
    assert!(names(&small.root).iter().all(|n| !n.starts_with("Mac (")));
}

/// Another program takes the last space while the copies are being made.
#[test]
fn the_other_drive_fills_up() {
    let place = Place::new("full");
    let from = place.folder("from");
    for i in 0..40 {
        fs::write(from.join(format!("{i:02}")), contents(1_000_000, i)).unwrap();
    }
    let mac = Mac::new(image("plain"), true);
    let filler = mac.root.join("filler");
    let o = interrupted(&from, &mac.root, |p| p.now().files >= 3, |_| {
        let f = File::create(&filler).unwrap();
        let mut size = 60_000_000;
        while size > 4096 {
            if f.set_len(f.metadata().unwrap().len() + size).is_err() {
                size /= 2;
            }
        }
    });
    assert!(matches!(o.end, End::Full), "{o:?}");
    assert!(o.files < 40 && o.problems.is_empty());
    fs::remove_file(&filler).unwrap();
    let o = copy(&from, &mac.root);
    assert!(matches!(o.end, End::Done), "{o:?}");
    assert!(tree(&o.folder) == tree(&from));
    fsck("copies", {
        let Mac { drive, dev, .. } = mac;
        drive.unwrap().eject().unwrap();
        dev.unwrap().dev.snapshot()
    });
}

#[test]
fn a_drive_with_bad_places() {
    let place = Place::new("bad");
    let to = place.folder("to");
    let (photo, lost, text) = (contents(3_000_000, 1), contents(60_000, 2), contents(20_000, 3));
    let mac = Mac::with(&[
        ("\\Fotos\\", b""),
        ("\\Fotos\\Bild.jpg", &photo),
        ("\\Fotos\\weg.jpg", &lost),
        ("\\Fotos\\heil.jpg", &text),
        ("\\Text.txt", &text[..500]),
    ]);
    // One place in the middle of the picture, and the whole second one.
    mac.scratch(&photo[1_500_000..1_500_010]);
    mac.scratch(&lost);
    let o = copy(&mac.root, &to);
    assert!(matches!(o.end, End::Done), "{o:?}");
    let [a, b] = &o.problems[..] else { panic!("{o:?}") };
    let (picture, other) = if a.path.ends_with("Bild.jpg") { (a, b) } else { (b, a) };
    let Reason::Incomplete { missing: 4096, size: 3_000_000, saved_as } = &picture.reason else { panic!("{o:?}") };
    assert_eq!(other, &Problem { path: "Fotos\\weg.jpg".into(), folder: false, reason: Reason::Unreadable(ERROR_CRC) });
    // The picture is there except for that place, under another name.
    let copy_of = fs::read(o.folder.join("Fotos").join(saved_as)).unwrap();
    assert!(saved_as.starts_with("Bild (") && saved_as.ends_with(").jpg"));
    let differences: Vec<usize> = (0..photo.len()).filter(|&i| copy_of[i] != photo[i]).collect();
    assert!(copy_of.len() == photo.len() && !differences.is_empty() && differences.iter().all(|i| i / 4096 == 1_500_000 / 4096));
    let mut there = names(&o.folder.join("Fotos"));
    there.retain(|n| n != saved_as);
    assert_eq!(there, ["heil.jpg"]);
    assert_eq!(fs::read(o.folder.join("Text.txt")).unwrap(), &text[..500]);
    let report = fs::read_to_string(o.report.unwrap()).unwrap();
    for p in [picture, other] {
        assert!(report.contains(&describe(p)), "{report}");
    }
    assert!(report.contains("4.00 KB") || report.contains("4,00 KB"), "{report}");
}

/// The first hundreds of files are lost, and the drive needs a long time for each. The others are still there.
#[test]
fn a_drive_that_begins_badly() {
    let place = Place::new("begins");
    let to = place.folder("to");
    let data: Vec<Vec<u8>> = (0..200).map(|i| contents(3000, 400 + i)).collect();
    let paths: Vec<String> = (0..200).map(|i| format!("\\{i:03}")).collect();
    let files: Vec<(&str, &[u8])> = paths.iter().zip(&data).map(|(p, d)| (p.as_str(), &d[..])).collect();
    let mac = Mac::with(&files);
    // All files are next to each other on the disk.
    let lose = |files: Range<usize>| {
        let (start, end) = (mac.scratch(&data[files.start]), mac.scratch(&data[files.end - 1]));
        assert_eq!(end - start, (files.len() as u64 - 1) * 4096);
        mac.dev().bad.lock().unwrap().push(start..end);
    };
    lose(0..150);
    let o = copy(&mac.root, &to);
    assert!(matches!(o.end, End::Done), "{o:?}");
    assert_eq!((o.files, o.problems.len()), (50, 150));

    // Something that worked in the first attempt is lost in the second one.
    let o = interrupted(&mac.root, &to, |p| p.now().files >= 5, Progress::stop);
    assert!(matches!(o.end, End::Stopped | End::Done), "{o:?}");
    lose(150..155);
    assert!(matches!(copy(&mac.root, &to).end, End::Done));

    // Now nothing is left, and that is not the fault of the files.
    lose(155..200);
    let o = copy(&mac.root, &place.folder("later"));
    assert!(matches!(o.end, End::SourceGone) && o.problems.is_empty(), "{o:?}");
}

/// The list of files says that a file is longer than what is there of it.
#[test]
fn a_file_with_a_wrong_size() {
    let place = Place::new("size");
    let to = place.folder("to");
    let data = contents(20_000, 8);
    let mut volume = volume_with(image("plain"), &[("\\a.bin", &data), ("\\b.bin", b"gut")]);
    // The larger ones must not look as if there was not enough space for the rest.
    let mut old = 20_000u64;
    for size in [90_000, 1 << 50, 1 << 62, u64::MAX] {
        swap(&mut volume, &old.to_be_bytes(), &size.to_be_bytes());
        old = size;
        let mac = Mac::new(volume.clone(), false);
        let o = copy(&mac.root, &to);
        assert!(matches!(o.end, End::Done), "{size}: {o:?}");
        assert_eq!((o.files, o.problems.len(), o.problems[0].path.as_str()), (1, 1, "a.bin"), "{o:?}");
        assert!(!o.folder.join("a.bin").exists());
    }
}

/// Only reading the copy again from the disk can show that the disk has not stored it properly.
#[test]
fn a_disk_that_stores_it_wrong() {
    let place = Place::new("wrong");
    let from = place.folder("from");
    let (good, bad) = (contents(200_000, 6), contents(200_000, 7));
    fs::write(from.join("a.bin"), &good).unwrap();
    fs::write(from.join("b.bin"), &bad).unwrap();
    let mac = Mac::new(image("plain"), true);
    *mac.dev().wrong.lock().unwrap() = bad[70_000..70_016].to_vec();
    let o = copy(&from, &mac.root);
    assert!(matches!(o.end, End::Done), "{o:?}");
    assert_eq!(o.problems, [Problem { path: "b.bin".into(), folder: false, reason: Reason::Different }]);
    assert_eq!((o.files, names(&o.folder)), (1, vec!["a.bin".to_owned()]));
    assert!(fs::read(o.folder.join("a.bin")).unwrap() == good);
}

/// Part of the list of files is damaged. Everything else can still be copied, and the user hears what is missing.
#[test]
fn a_damaged_folder() {
    let place = Place::new("folder");
    let many: Vec<String> = (0..400).map(|i| format!("\\Kaputt\\Datei Nummer {i:03}")).collect();
    let mut files: Vec<(&str, &[u8])> = vec![("\\Anfang.txt", b"A"), ("\\Kaputt\\", b"")];
    files.extend(many.iter().map(|n| (n.as_str(), n.as_bytes())));
    files.extend([("\\Zuletzt\\", &b""[..]), ("\\Zuletzt\\Ende.txt", b"E")]);
    let good = volume_with(image("plain"), &files);
    // The nodes with the entry of this file, and with the way back from its number to its name.
    let name = utf16("Datei Nummer 200");
    let places: Vec<usize> = good.windows(name.len()).enumerate().filter(|(_, x)| *x == name).map(|(i, _)| i).collect();
    let is_entry = |at: usize| good[at + name.len()..][..2] == [0, 2];
    let node = |wanted: bool| places.iter().find(|&&at| is_entry(at) == wanted).unwrap() / 4096 * 4096;
    let (entries, ways_back) = (node(true), node(false));
    let count = |node: usize| usize::from(good[node + 11]);
    let original = tree(&Mac::new(good.clone(), false).root);

    // Only the start of the node is damaged, so nothing is really missing.
    let mut data = good.clone();
    data[entries + 8] = 77;
    let mac = Mac::new(data, false);
    let o = copy(&mac.root, &place.folder("start"));
    assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
    assert!(tree(&o.folder) == original);

    // All entries in the node are gone, but the names are still there.
    let mut data = good.clone();
    data[entries..entries + 4096].fill(0);
    let mac = Mac::new(data.clone(), false);
    let o = copy(&mac.root, &place.folder("names"));
    let lost: Vec<&String> = o.problems.iter().map(|p| &p.path).collect();
    assert_eq!(lost.len(), count(entries), "{lost:?}");
    assert!(o.problems.iter().all(|p| !p.folder && p.reason == Reason::Unreadable(ERROR_FILE_CORRUPT)), "{o:?}");
    let mut rest = original.clone();
    rest.retain(|path, _| !lost.contains(&path));
    assert!(matches!(o.end, End::Done) && tree(&o.folder) == rest && rest.len() + lost.len() == original.len());
    assert!(fs::read_dir(mac.root.join("Kaputt")).unwrap().all(|e| e.is_ok()));

    // Now some of the names are gone as well.
    data[ways_back..ways_back + 4096].fill(0);
    let mac = Mac::new(data, false);
    let o = copy(&mac.root, &place.folder("nothing"));
    let gap = Problem { path: "Kaputt".into(), folder: true, reason: Reason::Gaps };
    assert!(matches!(o.end, End::Done) && o.problems.contains(&gap) && o.problems.len() <= count(entries), "{o:?}");
    assert!(tree(&o.folder) == rest);
    let report = fs::read_to_string(o.report.unwrap()).unwrap();
    assert!(report.contains("- Kaputt: some files in this folder may be missing"), "{report}");
    // Every program gets what is there, and then an error instead of the end.
    let list: Vec<io::Result<fs::DirEntry>> = fs::read_dir(mac.root.join("Kaputt")).unwrap().collect();
    let (last, others) = list.split_last().unwrap();
    assert_eq!(last.as_ref().unwrap_err().raw_os_error(), Some(ERROR_FILE_CORRUPT as i32));
    assert!(others.iter().all(|e| e.is_ok()) && others.len() == rest.keys().filter(|p| p.starts_with("Kaputt\\")).count() + o.problems.len() - 1);
}

/// Files that are hard to read come last. What each attempt can read of them adds up.
#[test]
fn several_attempts_add_up() {
    let place = Place::new("attempts");
    let to = place.folder("to");
    let data: Vec<Vec<u8>> = (0..12).map(|i| contents(if i < 4 { 2_000_000 } else { 300_000 }, 600 + i)).collect();
    let paths: Vec<String> = (0..12).map(|i| format!("\\{i:02}.jpg")).collect();
    let files: Vec<(&str, &[u8])> = paths.iter().zip(&data).map(|(p, d)| (p.as_str(), &d[..])).collect();
    let mac = Mac::with(&files);
    let part = |file: usize, page: usize| &data[file][page * 4096 + 1000..page * 4096 + 1010];
    for file in 0..4 {
        mac.scratch(part(file, 1));
        mac.scratch(part(file, 300));
    }
    let first = interrupted(&mac.root, &to, |p| p.now().problems > 0, Progress::stop);
    assert!(matches!(first.end, End::Stopped) && first.files == 8, "all the others come first: {first:?}");
    // The list of what is missing is there already.
    let report = fs::read_to_string(first.report.as_ref().unwrap()).unwrap();
    assert!((0..4).all(|i| report.contains(&format!("- {i:02}.jpg:"))) && first.problems.len() == 4, "{report}");
    assert!(first.problems.iter().any(|p| p.reason == Reason::Waiting));
    let saved = names(&first.folder);
    assert!(saved.contains(&"00 (incomplete).jpg".to_owned()) && !saved.contains(&"00.jpg".to_owned()), "{saved:?}");

    // Now one of the two places can be read, but there is another one.
    mac.heal();
    mac.scratch(part(0, 300));
    mac.scratch(part(0, 200));
    (1..4).for_each(|file| _ = mac.scratch(part(file, 5)));
    let second = interrupted(&mac.root, &to, |p| p.now().problems > 0, Progress::stop);
    let reason = &second.problems.iter().find(|p| p.path == "00.jpg").unwrap().reason;
    assert_eq!(*reason, Reason::Incomplete { missing: 4096, size: 2_000_000, saved_as: "00 (incomplete).jpg".into() });

    // And now the last one. What was read before is not touched again, which would be the end of the drive.
    mac.heal();
    *mac.dev().deadly.lock().unwrap() = mac.place_of(part(0, 1));
    let third = copy(&mac.root, &to);
    assert!(matches!(third.end, End::Done) && third.problems.is_empty(), "{third:?}");
    assert_eq!(names(&third.folder), paths.iter().map(|p| p[1..].to_owned()).collect::<Vec<_>>());
    assert!(data.iter().zip(&paths).all(|(d, p)| fs::read(third.folder.join(&p[1..])).unwrap() == *d));
}

/// Only what is really lost may be missing, and after a large bad place the rest has to be there.
#[test]
fn many_bad_places() {
    let place = Place::new("many");
    let data = contents(30_000_000, 9);
    let mac = Mac::with(&[("\\film.mov", &data)]);
    let page = |n: usize| n * 4096 + 5..n * 4096 + 6;
    // One in every fourth piece of 64 KB, and also right after a large one of more than 8 MB.
    let pages: Vec<usize> = (0..45).map(|i| i * 64 + 3).chain((0..5).map(|i| 5_700 + i * 250)).collect();
    let zone = 14_000_000..22_500_000;
    let start = mac.place_of(&data).start;
    for p in pages.iter().map(|&n| page(n)).chain([zone.clone()]) {
        mac.dev().bad.lock().unwrap().push(start + p.start as u64..start + p.end as u64);
    }
    let o = copy(&mac.root, &place.folder("to"));
    let [Problem { reason: Reason::Incomplete { missing, saved_as, .. }, .. }] = &o.problems[..] else { panic!("{o:?}") };
    let now = fs::read(o.folder.join(saved_as)).unwrap();
    assert_eq!(now.len(), data.len());
    let lost: Vec<usize> = (0..data.len().div_ceil(4096)).filter(|i| now[i * 4096..data.len().min(i * 4096 + 4096)] != data[i * 4096..data.len().min(i * 4096 + 4096)]).collect();
    assert_eq!(*missing, lost.len() as u64 * 4096);
    let outside: Vec<usize> = lost.into_iter().filter(|i| i * 4096 + 4096 <= zone.start || i * 4096 >= zone.end).collect();
    assert_eq!(outside, pages);
}

/// A large file goes wrong near its end. The next file must not have to wait for it, and what was read
/// already must not be read again.
#[test]
fn a_large_file_with_a_bad_place() {
    let place = Place::new("large");
    let (film, rest) = (contents(90_000_000, 11), contents(3_000_000, 12));
    let mac = Mac::new(volume_with(image("big8k"), &[("\\a film.mov", &film), ("\\b.bin", &rest)]), false);
    mac.scratch(&film[80_000_000..80_000_010]);
    let (progress, job) = (Progress::default(), job(&mac.root, &place.folder("to")));
    let before = mac.dev().read.load(Ordering::Relaxed);
    let (o, first) = std::thread::scope(|s| {
        let work = s.spawn(|| run(&job, &progress));
        while !work.is_finished() && progress.now().files == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let first = progress.now();
        (work.join().unwrap(), first)
    });
    assert_eq!((first.files, first.problems), (1, 0), "the other one comes first");
    let [Problem { reason: Reason::Incomplete { missing: 4096, size: 90_000_000, saved_as }, .. }] = &o.problems[..] else { panic!("{o:?}") };
    let now = fs::read(o.folder.join(saved_as)).unwrap();
    assert!(now[..80_000_000 / 4096 * 4096] == film[..80_000_000 / 4096 * 4096] && now[80_010_000..] == film[80_010_000..]);
    // Only what comes after the last part that was compared.
    let read = mac.dev().read.load(Ordering::Relaxed) - before;
    assert!(read < 90_000_000 + 3_000_000 + (80_000_000 - (64 << 20)) + 2_000_000, "{read} bytes were read");
}

/// The user stops while a difficult file is being read. That has to work at once, and nothing of it may be
/// lost. The other drive has no space for a second copy of it.
#[test]
fn a_stop_keeps_what_was_read() {
    let data = contents(40_000_000, 13);
    let mac = Mac::with(&[("\\a film.mov", &data), ("\\b.txt", b"b")]);
    mac.scratch(&data[5000..5010]);
    let other = Mac::new(image("plain"), true);
    let mut stopped = Instant::now();
    let (progress, job) = (Progress::default(), job(&mac.root, &other.root));
    let o = std::thread::scope(|s| {
        let work = s.spawn(|| run(&job, &progress));
        while !(progress.now().again && progress.now().done > 40_000_000) {
            std::thread::sleep(Duration::from_millis(1));
        }
        progress.stop();
        stopped = Instant::now();
        work.join().unwrap()
    });
    assert!(matches!(o.end, End::Stopped) && o.files == 1, "{o:?}");
    assert!(stopped.elapsed() < Duration::from_secs(2), "{:?}", stopped.elapsed());
    let before = mac.dev().read.load(Ordering::Relaxed);
    let o = copy(&mac.root, &other.root);
    let read = mac.dev().read.load(Ordering::Relaxed) - before;
    let [Problem { reason: Reason::Incomplete { missing: 4096, saved_as, .. }, .. }] = &o.problems[..] else { panic!("{o:?}") };
    let mut now = fs::read(o.folder.join(saved_as)).unwrap();
    now[4096..8192].copy_from_slice(&data[4096..8192]);
    assert!(now == data && read < 28_000_000, "{read}");
}

/// Anything can go wrong at any time, again and again: bad places that come and go, a stop, and a drive that
/// disappears for a moment or until the user plugs it in again. No copy may ever be wrong, nothing may be
/// missing without a word, and in the end everything has to be there.
#[test]
fn whatever_happens() {
    let place = Place::new("whatever");
    // Each of them needs a drive letter.
    let (all, place) = (Mutex::new(runs(8)), &place);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let next = || all.lock().unwrap().next();
                while let Some(n) = next() {
                    a_hard_life(place, n);
                }
            });
        }
    });
}

fn a_hard_life(place: &Place, number: u64) {
    let mut rng = Rng(seed(4711) + number);
    let to = place.folder(&number.to_string());
    let mut originals: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut files: Vec<(String, Vec<u8>)> = (0..4).map(|i| (format!("\\Ordner {i}\\"), vec![])).collect();
    for i in 0..18 {
        let size = [0, 1, 4096, 5000, 70_000, 300_000, 1 << 20, 2_500_000, 5 << 20][rng.below(9)];
        let name = format!("Ordner {}\\{i:02}.bin", rng.below(4));
        originals.insert(name.clone(), rng.bytes(size));
        files.push((format!("\\{name}"), originals[&name].clone()));
    }
    let list: Vec<(&str, &[u8])> = files.iter().map(|(p, d)| (p.as_str(), &d[..])).collect();
    let mac = Mac::with(&list);
    // Most of the trouble is in a few files, so that the attempts have to do with the same ones.
    let places: Vec<Range<u64>> = originals.values().filter(|d| d.len() > 60_000).map(|d| mac.place_of(d)).collect();
    let usual = || Job { patience: Duration::from_millis(400), segment: 1 << 20, ..job(&mac.root, &to) };
    let mut job = usual();
    let mut history = Vec::new();
    // So many times it ends too early, and then it may come to its end.
    let failures = 2 + rng.below(9);
    for attempt in 0.. {
        mac.heal();
        mac.dev().gone.store(false, Ordering::Relaxed);
        *mac.dev().deadly.lock().unwrap() = 0..0;
        let is_last = attempt == failures + 3;
        let mut some_place = |most: usize| {
            let few = if rng.below(4) == 0 { places.len() } else { places.len().min(3) };
            let p = &places[rng.below(few)];
            let start = p.start + rng.below((p.end - p.start) as usize) as u64;
            start..start + 1 + rng.below(most) as u64
        };
        if !is_last {
            let bad: Vec<_> = (0..2 + attempt % 5).map(|i| some_place([10, 10_000, 3_000_000][i % 3])).collect();
            *mac.dev().bad.lock().unwrap() = bad;
            if attempt % 3 == 1 {
                *mac.dev().deadly.lock().unwrap() = some_place(10);
            }
        }
        // After a while, the user closes everything and starts again.
        if is_last || attempt == 6 {
            job = usual();
        }
        let event = match attempt {
            _ if is_last => "nothing",
            a if a < failures => ["stop", "stop", "gone"][rng.below(3)],
            _ => ["away", "nothing"][rng.below(2)],
        };
        // At this part of the work in percent, or while it is still counting.
        let moment = rng.below(105) as f64 - 5.0;
        let progress = Progress::default();
        let o = std::thread::scope(|s| {
            let work = s.spawn(|| run(&job, &progress));
            let is_time = |s: Status| moment < 0.0 || !s.counting && s.done as f64 >= s.all as f64 * moment / 100.0;
            while !work.is_finished() && !is_time(progress.now()) {
                std::thread::yield_now();
            }
            match event {
                "stop" => progress.stop(),
                "gone" => mac.dev().gone.store(true, Ordering::Relaxed),
                "away" => {
                    mac.dev().gone.store(true, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(150));
                    mac.dev().gone.store(false, Ordering::Relaxed);
                }
                _ => {}
            }
            work.join().unwrap()
        });
        history.push(format!("{event} at {moment}: {:?}, {} files, {} problems", o.end, o.files, o.problems.len()));
        if matches!(o.end, End::SourceGone) {
            job.dangerous.push(progress.now().current);
        }
        // Whatever there is has to be right.
        let mut there = if o.folder.exists() { tree(&o.folder) } else { BTreeMap::new() };
        there.retain(|_, data| data.is_some());
        assert!(!there.keys().any(|n| n.ends_with(".tmp")), "{number}: {history:#?}");
        let mut incomplete = BTreeMap::new();
        for (name, data) in &there {
            let data = data.as_ref().unwrap();
            match originals.get(name) {
                Some(original) => assert!(data == original, "{number}, {name}: {history:#?}"),
                None => {
                    let original = name.replace(" (incomplete)", "");
                    incomplete.insert(original.clone(), (name, missing_in(data, &originals[&original])));
                }
            }
        }
        let is_done = matches!(o.end, End::Done);
        if o.report.is_some() {
            // Everything else is mentioned, exactly once.
            for name in originals.keys() {
                let known: Vec<&Problem> = o.problems.iter().filter(|p| p.path == *name).collect();
                assert_eq!(known.len(), usize::from(!there.contains_key(name)), "{number}, {name}: {known:?} {history:#?}");
                if let [Problem { reason: Reason::Incomplete { missing, saved_as, .. }, .. }] = known[..] {
                    let (path, really) = &incomplete[name];
                    assert!(path.ends_with(saved_as) && missing == really, "{number}, {name}: {missing} {really} {history:#?}");
                }
            }
            assert!(!is_done || !o.problems.iter().any(|p| p.reason == Reason::Waiting), "{number}: {history:#?}");
        }
        if is_last {
            assert!(is_done && o.problems.is_empty() && there.len() == originals.len(), "{number}: {o:?} {history:#?}");
        }
        if is_done {
            assert!(o.report.is_some() && names(&to).iter().all(|n| !n.contains("unfinished")), "{number}: {history:#?}");
            break;
        }
    }
}

/// Another program writes to a file while it is being read.
#[test]
fn a_file_that_changes_meanwhile() {
    let place = Place::new("meanwhile");
    // It becomes shorter, or it only has other contents.
    for size in [44_000_000, 45_000_000] {
        let (from, to) = (place.folder(&format!("from {size}")), place.folder(&format!("to {size}")));
        let file = from.join("a.bin");
        let (old, new) = (contents(45_000_000, 14), contents(size, 15));
        fs::write(&file, &old).unwrap();
        let change = |_: &Progress| {
            let f = File::options().write(true).open(&file).unwrap();
            f.set_len(size as u64).unwrap();
            f.seek_write(&new, 0).unwrap();
        };
        let o = interrupted(&from, &to, |p| p.now().done > 10_000_000, change);
        assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
        assert!(fs::read(o.folder.join("a.bin")).unwrap() == new, "{size}");
        assert_eq!(names(&o.folder), ["a.bin"]);
    }
}

/// The drive loses its connection for a moment, or Windows even takes it for a new one.
#[test]
fn a_drive_that_comes_back() {
    let place = Place::new("back");
    let data: Vec<Vec<u8>> = (0..24).map(|i| contents(1_500_000, 700 + i)).collect();
    let paths: Vec<String> = (0..24).map(|i| format!("\\{}\\{i:02}.bin", i / 2)).collect();
    let folders: Vec<String> = (0..12).map(|i| format!("\\{i}\\")).collect();
    let mut files: Vec<(&str, &[u8])> = folders.iter().map(|f| (f.as_str(), &b""[..])).collect();
    files.extend(paths.iter().zip(&data).map(|(p, d)| (p.as_str(), &d[..])));
    let mut mac = Mac::with(&files);
    let all = tree(&mac.root);
    let (root, dev, drive) = (mac.root.clone(), mac.dev.clone().unwrap(), Mutex::new(mac.drive.take()));
    let o = interrupted(&root, &place.folder("short"), |p| p.now().files >= 6, |p| {
        dev.gone.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(p.now().waiting);
        dev.gone.store(false, Ordering::Relaxed);
    });
    assert!(matches!(o.end, End::Done) && o.problems.is_empty() && tree(&o.folder) == all, "{o:?}");

    let letter = root.to_str().unwrap().chars().next().unwrap();
    let o = interrupted(&root, &place.folder("new"), |p| p.now().files >= 6, |_| {
        // Nobody else may take the letter meanwhile.
        let _turn = CHOOSING.lock().unwrap_or_else(|e| e.into_inner());
        let mut drive = drive.lock().unwrap();
        drop(drive.take());
        std::thread::sleep(Duration::from_millis(500));
        let mut new = Drive::new(FileSystem::open_volume(dev.clone(), false).unwrap(), 512).unwrap();
        new.assign(letter, false).unwrap();
        *drive = Some(new);
    });
    assert!(matches!(o.end, End::Done) && o.problems.is_empty() && tree(&o.folder) == all, "{o:?}");
}

/// The same in the middle of a file. Windows never lets anybody read on in a file that was open.
#[test]
fn a_drive_that_comes_back_within_a_file() {
    let place = Place::new("within");
    let data = contents(45_000_000, 10);
    let mut mac = Mac::with(&[("\\film.mov", &data)]);
    let (letter, dev, mut drive) = (mac.root.to_str().unwrap().chars().next().unwrap(), mac.dev.clone().unwrap(), mac.drive.take());
    let (progress, job) = (Progress::default(), job(&mac.root, &place.folder("to")));
    let o = std::thread::scope(|s| {
        let work = s.spawn(|| run(&job, &progress));
        while progress.now().done < 10_000_000 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let _turn = CHOOSING.lock().unwrap_or_else(|e| e.into_inner());
        drop(drive.take());
        assert!(progress.now().files == 0);
        let mut new = Drive::new(FileSystem::open_volume(dev.clone(), false).unwrap(), 512).unwrap();
        new.assign(letter, false).unwrap();
        drive = Some(new);
        work.join().unwrap()
    });
    assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
    assert!(!progress.now().again, "nothing was hard to read");
    assert!(fs::read(o.folder.join("film.mov")).unwrap() == data);
}

/// The user pulls the drive out and plugs in another one, which gets the same letter. It has the same files, but
/// with other contents.
#[test]
fn another_drive_comes_instead() {
    let place = Place::new("instead");
    let data = |n: u64| (0..30).map(|i| contents(1_500_000, n + i)).collect::<Vec<_>>();
    let (right, wrong) = (data(1000), data(1100));
    let paths: Vec<String> = (0..30).map(|i| format!("\\{i:02}.bin")).collect();
    let volume = |data: &[Vec<u8>], image: &str| {
        let files: Vec<(&str, &[u8])> = paths.iter().zip(data).map(|(p, d)| (p.as_str(), &d[..])).collect();
        let mut volume = volume_with(support::image(image), &files);
        volume[1024 + 19] ^= image.len() as u8;
        volume
    };
    let mut mac = Mac::new(volume(&right, "journaled"), false);
    let (root, dev, drive) = (mac.root.clone(), mac.dev.clone().unwrap(), Mutex::new(mac.drive.take()));
    let letter = root.to_str().unwrap().chars().next().unwrap();
    let other = MemDevice::new(volume(&wrong, "plain"));
    let o = interrupted(&root, &place.folder("to"), |p| p.now().files >= 3, |_| {
        dev.gone.store(true, Ordering::Relaxed);
        let _turn = CHOOSING.lock().unwrap_or_else(|e| e.into_inner());
        let mut drive = drive.lock().unwrap();
        drop(drive.take());
        let mut new = Drive::new(FileSystem::open_volume(other.clone(), false).unwrap(), 512).unwrap();
        new.assign(letter, false).unwrap();
        *drive = Some(new);
    });
    for (name, data) in tree(&o.folder) {
        assert!(data.unwrap() == right[name[..2].parse::<usize>().unwrap()], "{name}");
    }
    assert!(matches!(o.end, End::SourceGone) && (3..30).contains(&o.files), "{o:?}");
}

/// A letter that leads to one drive and from one moment to the next to another one. No error tells anybody about that.
struct Letter {
    name: Vec<u16>,
    root: PathBuf,
    target: Mutex<Vec<u16>>,
}

impl Letter {
    fn new(mac: &Mac) -> Letter {
        let _turn = CHOOSING.lock().unwrap_or_else(|e| e.into_inner());
        let taken = unsafe { GetLogicalDrives() };
        let letter = ('D'..='Z').rev().find(|&c| taken >> (c as u32 - 'A' as u32) & 1 == 0).expect("a free drive letter");
        let l = Letter { name: wide(format!("{letter}:")), root: format!("{letter}:\\").into(), target: Mutex::default() };
        l.lead_to(mac);
        l
    }

    fn lead_to(&self, mac: &Mac) {
        let (letter, mut target) = (wide(mac.root.to_str().unwrap().trim_end_matches('\\')), vec![0; 200]);
        let mut old = self.target.lock().unwrap();
        unsafe {
            assert_ne!(QueryDosDeviceW(letter.as_ptr(), target.as_mut_ptr(), target.len() as u32), 0);
            // The last one counts, and the others are still below it.
            assert_ne!(DefineDosDeviceW(DDD_RAW_TARGET_PATH, self.name.as_ptr(), target.as_ptr()), 0);
        }
        self.forget(&std::mem::replace(&mut *old, target));
    }

    fn forget(&self, target: &[u16]) {
        if !target.is_empty() {
            unsafe { DefineDosDeviceW(DDD_RAW_TARGET_PATH | DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE, self.name.as_ptr(), target.as_ptr()) };
        }
    }
}

impl Drop for Letter {
    fn drop(&mut self) {
        self.forget(&self.target.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

/// Drives with these files, all with the same date. Only their numbers and what is on them tell them apart.
fn drives<const N: usize>(kind: &str, lists: [&[(String, Vec<u8>)]; N]) -> [Mac; N] {
    let mut number = 0;
    let macs = lists.map(|files| {
        let list: Vec<(&str, &[u8])> = files.iter().map(|(p, d)| (p.as_str(), &d[..])).collect();
        let dates: Vec<(&str, u64)> = list.iter().filter(|f| !f.0.ends_with('\\')).map(|f| (f.0, 10_000)).collect();
        let mut volume = dated(volume_with(image(kind), &list), &dates);
        volume[1024 + 19] ^= number;
        number += 1;
        Mac::new(volume, false)
    });
    assert!(macs[1..].iter().all(|m| identity(&m.root) != identity(&macs[0].root)));
    macs
}

/// Another drive gets the letter while the copier is busy with something else, so no error tells it about that. It must not go
/// on with that drive, whether that has the same files or not. If the right one comes back in time, everything has to arrive.
#[test]
fn another_drive_gets_the_letter() {
    let place = Place::new("swapped");
    let files = |seed: u64| -> Vec<(String, Vec<u8>)> {
        let folders = (0..5).map(|i| (format!("\\{i}\\"), Vec::new()));
        folders.chain((0..300).map(|i| (format!("\\{}\\{i:03}.bin", i / 60), contents(3000, seed + i)))).collect()
    };
    let [right, same, fewer] = drives("journaled", [&files(2000), &files(3000), &files(4000)[..45]]);
    let all = tree(&right.root);
    for (n, (other, comes_back)) in [(&same, false), (&same, true), (&fewer, true)].into_iter().enumerate() {
        let letter = Letter::new(&right);
        let o = interrupted(&letter.root, &place.folder(&n.to_string()), |p| p.now().files >= 50, |p| {
            letter.lead_to(other);
            if comes_back {
                wait_until(|| p.now().waiting);
                letter.lead_to(&right);
            }
        });
        let there = tree(&o.folder);
        assert!(there.iter().all(|(name, data)| all[name] == *data), "{n}: something is from the wrong drive");
        match comes_back {
            false => assert!(matches!(o.end, End::SourceGone) && (50..300).contains(&o.files), "{o:?}"),
            true => assert!(matches!(o.end, End::Done) && o.problems.is_empty() && there == all, "{o:?}"),
        }
    }
}

/// The same in the middle of a file that is on both drives, with the same size and date.
#[test]
fn another_drive_gets_the_letter_within_a_file() {
    let place = Place::new("letter within");
    let film = contents(60_000_000, 21);
    let [right, wrong] = [21, 22].map(|seed| [("\\film.mov".to_owned(), contents(60_000_000, seed))]);
    let [right, wrong] = drives("big8k", [&right, &wrong]);
    for comes_back in [false, true] {
        let letter = Letter::new(&right);
        let job = Job { segment: 1 << 20, ..job(&letter.root, &place.folder(&comes_back.to_string())) };
        let o = interrupted_job(&job, |p| p.now().part > 5_000_000, |p| {
            letter.lead_to(&wrong);
            right.dev().gone.store(true, Ordering::Relaxed);
            if comes_back {
                wait_until(|| p.now().waiting);
                // Whatever was opened on the other drive still works.
                right.dev().gone.store(false, Ordering::Relaxed);
                letter.lead_to(&right);
            }
        });
        right.dev().gone.store(false, Ordering::Relaxed);
        match comes_back {
            false => {
                assert!(matches!(o.end, End::SourceGone) && names(&o.folder) == ["film (incomplete).mov"], "{o:?} {:?}", names(&o.folder));
                assert!(missing_in(&fs::read(o.folder.join("film (incomplete).mov")).unwrap(), &film) > 0);
            }
            true => {
                assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
                assert!(fs::read(o.folder.join("film.mov")).unwrap() == film, "something is from the wrong drive");
            }
        }
    }
}

/// Some broken drives disappear whenever a certain place is read. That must not keep the others from
/// being copied, and in the end there has to be a result.
#[test]
fn a_file_that_makes_the_drive_disappear() {
    let place = Place::new("deadly");
    let to = place.folder("to");
    let data: Vec<Vec<u8>> = (0..6).map(|i| contents(if i == 1 { 5_000_000 } else { 500_000 }, 800 + i)).collect();
    let paths: Vec<String> = (0..6).map(|i| format!("\\{i}.bin")).collect();
    let files: Vec<(&str, &[u8])> = paths.iter().zip(&data).map(|(p, d)| (p.as_str(), &d[..])).collect();
    let mac = Mac::with(&files);
    *mac.dev().deadly.lock().unwrap() = mac.place_of(&data[1][3_000_000..3_000_100]);
    let mut job = Job { patience: Duration::from_millis(300), ..job(&mac.root, &to) };
    let mut ends = Vec::new();
    loop {
        let progress = Progress::default();
        let o = run(&job, &progress);
        ends.push((o.files, o.report.is_some()));
        if matches!(o.end, End::Done) {
            // What comes before that place is there.
            let (missing, saved_as) = (5_000_000 - (2 << 20), "1 (incomplete).bin".to_owned());
            assert!(fs::read(o.folder.join(&saved_as)).unwrap()[..2 << 20] == data[1][..2 << 20]);
            let reason = Reason::Incomplete { missing, size: 5_000_000, saved_as };
            assert_eq!(o.problems, [Problem { path: "1.bin".into(), folder: false, reason }]);
            assert!([0, 2, 3, 4, 5].into_iter().all(|i| fs::read(o.folder.join(format!("{i}.bin"))).unwrap() == data[i]));
            break;
        }
        assert!(matches!(o.end, End::SourceGone), "{o:?}");
        job.dangerous.push(progress.now().current);
        // The user plugs it in again.
        mac.dev().gone.store(false, Ordering::Relaxed);
    }
    // From the second attempt on, only this file is missing.
    assert_eq!(ends, [(1, false), (5, true), (5, true), (5, true)]);
}

/// The same with the list of what is in a folder. This happens before anything was copied.
#[test]
fn a_folder_that_makes_the_drive_disappear() {
    let place = Place::new("deadly folder");
    let to = place.folder("to");
    let many: Vec<String> = (0..400).map(|i| format!("\\Kaputt\\Datei Nummer {i:03}")).collect();
    let mut files: Vec<(&str, &[u8])> = vec![("\\Anfang.txt", b"A"), ("\\Kaputt\\", b"")];
    files.extend(many.iter().map(|n| (n.as_str(), &b"x"[..])));
    files.extend([("\\Zuletzt\\", &b""[..]), ("\\Zuletzt\\Ende.txt", b"E")]);
    // Without a journal, every entry is only in one place.
    let mac = Mac::new(volume_with(image("plain"), &files), false);
    let node = mac.place_of(&[utf16("Datei Nummer 200"), vec![0, 2]].concat()).start / 4096 * 4096;
    *mac.dev().deadly.lock().unwrap() = node..node + 4096;
    let mut job = Job { patience: Duration::from_millis(300), ..job(&mac.root, &to) };
    let mut ends = Vec::new();
    loop {
        let progress = Progress::default();
        let o = run(&job, &progress);
        ends.push((o.files, o.report.is_some()));
        if matches!(o.end, End::Done) {
            assert_eq!(o.problems, [Problem { path: "Kaputt".into(), folder: true, reason: Reason::Unreadable(ERROR_NO_SUCH_DEVICE) }]);
            assert_eq!(names(&o.folder), ["Anfang.txt", "Kaputt", "Zuletzt"]);
            break;
        }
        assert!(matches!(o.end, End::SourceGone) && ends.len() < 6, "{o:?}");
        job.dangerous.push(progress.now().current);
        mac.dev().gone.store(false, Ordering::Relaxed);
    }
    assert_eq!(ends, [(0, false), (2, true), (2, true), (2, true)]);
}

/// The user opens a finished copy while the rest is still missing, and changes it.
#[test]
fn a_changed_copy_stays() {
    let place = Place::new("changed");
    let (from, to) = (place.folder("from"), place.folder("to"));
    for i in 0..40 {
        fs::write(from.join(format!("{i:02}.txt")), contents(500_000, 900 + i)).unwrap();
    }
    // A Mac with a wrong clock.
    let f = File::options().write(true).open(from.join("03.txt")).unwrap();
    f.set_times(fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(400 * 86_400))).unwrap();
    drop(f);
    let o = interrupted(&from, &to, |p| p.now().files >= 5, Progress::stop);
    assert!(matches!(o.end, End::Stopped), "{o:?}");
    std::thread::sleep(Duration::from_millis(2100));
    fs::write(o.folder.join("02.txt"), "meine Fassung").unwrap();
    fs::write(o.folder.join("03.txt"), "auch meine").unwrap();
    for _ in 0..2 {
        // The second time, everything is there already.
        let o = interrupted(&from, &to, |p| p.now().files >= 30, Progress::stop);
        assert_eq!(fs::read(o.folder.join("02.txt")).unwrap(), b"meine Fassung");
        assert!(fs::read(o.folder.join("02⁽2⁾.txt")).unwrap() == contents(500_000, 902));
        assert!(!o.folder.join("02⁽3⁾.txt").exists());
        assert_eq!(fs::read(o.folder.join("03.txt")).unwrap(), b"auch meine");
        assert!(fs::read(o.folder.join("03⁽2⁾.txt")).unwrap() == contents(500_000, 903));
    }
}

/// On the system drive, people may create folders at the top, but no files.
#[test]
fn a_place_for_folders_only() {
    let place = Place::new("rights");
    let (from, to) = (place.folder("from"), place.folder("to"));
    fs::write(from.join("a.txt"), "a").unwrap();
    let rights = |change: &[&str]| {
        let o = std::process::Command::new("icacls").arg(&to).args(change).output().unwrap();
        assert!(o.status.success(), "{o:?}");
    };
    rights(&["/deny", "*S-1-1-0:(WD)"]);
    assert_eq!(code(fs::write(to.join("x"), "x")), ERROR_ACCESS_DENIED);
    let o = copy(&from, &to);
    rights(&["/remove:d", "*S-1-1-0"]);
    assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
    assert_eq!((names(&to), names(&o.folder)), (vec!["Mac".to_owned()], vec!["Mac (report).txt".to_owned(), "a.txt".to_owned()]));
}

/// The letter belongs to another drive now.
#[test]
fn another_drive_with_the_same_letter() {
    let place = Place::new("letter");
    let (from, to) = (place.folder("from"), place.folder("to"));
    fs::write(from.join("a.txt"), "a").unwrap();
    let o = run(&Job { identity: 1, ..job(&from, &to) }, &Progress::default());
    assert!(matches!(o.end, End::SourceGone) && names(&to).is_empty(), "{o:?}");
}

/// All files could be read, but there is a reason why some of them may be wrong.
#[test]
fn a_doubt_is_in_the_report() {
    let place = Place::new("doubt");
    let (from, to) = (place.folder("from"), place.folder("to"));
    fs::write(from.join("a.txt"), "a").unwrap();
    let progress = Progress::default();
    progress.doubt("Ein Mac hat geschrieben.".into());
    let o = run(&job(&from, &to), &progress);
    let report = fs::read_to_string(o.report.unwrap()).unwrap();
    assert_eq!((o.doubt.as_deref(), o.problems.len()), (Some("Ein Mac hat geschrieben."), 0));
    assert!(report.contains("Attention: Ein Mac hat geschrieben.") && !report.contains("Everything"), "{report}");
}

/// Links, compressed files and strange names: the copy has what the drive shows.
#[test]
fn a_drive_with_special_things() {
    let place = Place::new("special");
    let to = place.folder("to");
    let mac = Mac::new(image("special"), false);
    let o = copy(&mac.root, &to);
    assert!(matches!(o.end, End::Done), "{o:?}");
    let unknown = o.problems.iter().map(|p| p.path.clone()).collect::<Vec<_>>();
    let mut shown = tree_without(&mac.root, &unknown);
    shown.retain(|name, _| !unknown.contains(name));
    assert!(tree(&o.folder) == shown && shown.len() > 20, "{o:?}");
    assert!(o.problems.iter().all(|p| p.reason == Reason::Unreadable(ERROR_NOT_SUPPORTED)), "{o:?}");
}

/// Damage in the list of files must not look as if there had never been anything.
#[test]
fn damage_is_not_silent() {
    let place = Place::new("silent");
    // The contents of hard links are in a hidden folder. Here, they are not where they should be.
    let mut data = image("special");
    swap(&mut data, &utf16("iNode"), &utf16("iNodX"));
    let mac = Mac::new(data, false);
    let o = copy(&mac.root, &place.folder("links"));
    let lost = |path: &str| o.problems.iter().any(|p| p.path == path && p.reason == Reason::Unreadable(ERROR_FILE_CORRUPT));
    assert!(["Dokumente\\Link A", "Dokumente\\Link B", "Dokumente\\tief\\Link C", "einzelner Link"].into_iter().all(lost), "{o:?}");
    drop(mac);

    let files: [(&str, &[u8]); 7] = [
        ("\\Eltern\\", b""),
        ("\\Eltern\\Kind\\", b""),
        ("\\Eltern\\Kind\\a.txt", b"da"),
        ("\\kaputt.txt", b"k"),
        ("\\kaputtX.txt", b"k"),
        ("\\kaputt？.txt", b"gut"),
        ("\\zuletzt.txt", b"z"),
    ];
    let mut data = volume_with(image("plain"), &files);
    // On Windows, this one looks like the next one and gets a number. Then it is found in another way.
    swap(&mut data, &utf16("kaputtX"), &utf16("kaputt?"));
    // The entry with the way back from a folder to its name. Nobody needs it to see what is in the folder.
    let find = |start: &[u8], name: &str, end: &[u8]| {
        let name = [&(name.len() as u16).to_be_bytes()[..], &utf16(name), end].concat();
        let is_there = |i: usize, x: &[u8]| x == name && data[..i].ends_with(start);
        data.windows(name.len()).enumerate().find(|(i, x)| is_there(*i, x)).expect("it is on the disk").0
    };
    let kind_and_parent = [&[0, 3, 0, 0][..], &2u32.to_be_bytes()].concat();
    let back = find(&kind_and_parent, "Eltern", b"");
    // And two with an impossible kind.
    let kind = |name: &str| find(b"", name, &[0, 2]) + 2 + 2 * name.len();
    let kinds = [kind("kaputt.txt"), kind("kaputt?.txt")];
    data[back + 2..back + 4].copy_from_slice(&utf16("X"));
    kinds.into_iter().for_each(|at| data[at + 1] = 9);
    let mac = Mac::new(data, false);
    let o = copy(&mac.root, &place.folder("entries"));
    let damaged = |path: &str| Problem { path: path.into(), folder: false, reason: Reason::Unreadable(ERROR_FILE_CORRUPT) };
    assert_eq!(o.problems, [damaged("kaputt.txt"), damaged("kaputt？⁽2⁾.txt")], "{o:?}");
    let all = tree(&o.folder);
    assert_eq!(all.keys().collect::<Vec<_>>(), ["Eltern", "Eltern\\Kind", "Eltern\\Kind\\a.txt", "kaputt？.txt", "zuletzt.txt"]);
}

/// The Mac has moved some things to iCloud. A folder like that looks empty.
#[test]
fn things_that_are_only_in_icloud() {
    use support::apfs::{Container, DATALESS, Volume};
    let place = Place::new("cloud");
    let mut v = Volume::new("Mac");
    v.folder("/Wolke").marks = DATALESS;
    v.folder("/leer");
    v.file("/Bild.jpg", &[0; 5000]).marks = DATALESS;
    v.file("/da.txt", b"da");
    let dev = MemDevice::new(Container::with(300, vec![v]).disk);
    let container = hfsplus::any::Container::open(dev.clone(), &hfsplus::partition::scan(&*dev).unwrap()[0]).unwrap();
    let mac = Mac::of(container.open_volume(0, None, false).unwrap(), None);
    let o = copy(&mac.root, &place.folder("to"));
    let mut problems = o.problems.clone();
    problems.sort_by_key(|p| p.path.clone());
    let offline = |path: &str, folder| Problem { path: path.into(), folder, reason: Reason::Unreadable(ERROR_FILE_OFFLINE) };
    assert_eq!(problems, [offline("Bild.jpg", false), offline("Wolke", true)]);
    assert_eq!(names(&o.folder), ["Wolke", "da.txt", "leer"]);
}

/// Somebody pulls the drive out. That must not look like thousands of unreadable files.
#[test]
fn a_drive_that_disappears() {
    let place = Place::new("gone");
    let to = place.folder("to");
    let data: Vec<Vec<u8>> = (0..30).map(|i| contents(1_000_000, 100 + i)).collect();
    let paths: Vec<String> = (0..30).map(|i| format!("\\{i:02}.bin")).collect();
    let files: Vec<(&str, &[u8])> = paths.iter().zip(&data).map(|(p, d)| (p.as_str(), &d[..])).collect();
    let mac = Mac::with(&files);
    let start = Instant::now();
    let o = interrupted(&mac.root, &to, |p| p.now().files >= 15, |_| mac.dev().gone.store(true, Ordering::Relaxed));
    assert!(matches!(o.end, End::SourceGone), "{o:?}");
    assert!(o.problems.is_empty() && o.files < 30 && o.report.is_none(), "{o:?}");
    assert!(start.elapsed() < Duration::from_secs(30));
    mac.dev().gone.store(false, Ordering::Relaxed);
    let already = mac.dev().read.load(Ordering::Relaxed);
    let again = copy(&mac.root, &to);
    assert!(matches!(again.end, End::Done) && again.files >= 30, "{again:?}");
    assert!(data.iter().enumerate().all(|(i, d)| fs::read(again.folder.join(format!("{i:02}.bin"))).unwrap() == *d));
    // What was there already is not read again.
    let new = mac.dev().read.load(Ordering::Relaxed) - already;
    assert!(new < (30 - o.files) * 1_010_000 + 6_000_000, "{new} bytes for the other files");
}

/// Copying a whole drive of Time Machine would copy every file as often as there are backups.
#[test]
fn a_backup_of_time_machine() {
    let place = Place::new("backup");
    let to = place.folder("to");
    let dev = MemDevice::new(support::apfs::time_machine(None).disk);
    let container = hfsplus::any::Container::open(dev.clone(), &hfsplus::partition::scan(&*dev).unwrap()[0]).unwrap();
    let mac = Mac::of(container.open_volume(0, None, false).unwrap(), None);
    let all = backups(&mac.root, true);
    assert!(all.len() >= 3 && all.is_sorted(), "{all:?}");
    let o = copy(all.last().unwrap(), &to);
    assert!(matches!(o.end, End::Done) && o.problems.is_empty() && o.files >= 3, "{o:?}");
    assert!(tree(&o.folder) == tree(all.last().unwrap()));
    // The drive can also have other things on it.
    let without = Some(all.last().unwrap().file_name().unwrap().to_str().unwrap().to_owned());
    let o = run(&Job { without, ..job(&mac.root, &to) }, &Progress::default());
    let mut wanted = tree(&mac.root);
    wanted.retain(|name, _| !Path::new(&mac.root).join(name).starts_with(all.last().unwrap()));
    assert!(matches!(o.end, End::Done) && !wanted.is_empty() && tree(&o.folder) == wanted, "{o:?}");
}

/// On some Mac drives, "a" and "A" are two files. On Windows they are not.
#[test]
fn names_that_only_differ_in_case() {
    let place = Place::new("case");
    let to = place.folder("to");
    let data = volume_with(image("sensitive"), &[
        ("\\x.txt", b"klein"),
        ("\\X.txt", b"GROSS"),
        ("\\Ordner\\", b""),
        ("\\Ordner\\1", b"1"),
        ("\\ordner\\", b""),
        ("\\ordner\\2", b"2"),
        ("\\langer Name mit Zahl.txt", b"lang"),
        ("\\LANGER~1.TXT", b"kurz"),
    ]);
    let mac = Mac::new(data, false);
    let o = copy(&mac.root, &to);
    assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
    let all = tree(&o.folder);
    let with = |c: &[u8]| all.iter().filter(|(_, d)| d.as_deref() == Some(c)).map(|(n, _)| n.as_str()).collect::<Vec<_>>();
    let (small, large) = (with(b"klein"), with(b"GROSS"));
    assert!(small.len() == 1 && large.len() == 1 && !small[0].eq_ignore_ascii_case(large[0]), "{small:?} {large:?}");
    assert_eq!([small[0], large[0]].iter().filter(|n| n.contains("⁽2⁾")).count(), 1);
    assert_eq!([with(b"1").len(), with(b"2").len(), with(b"lang").len(), with(b"kurz").len()], [1; 4]);
    assert_ne!(Path::new(with(b"1")[0]).parent(), Path::new(with(b"2")[0]).parent());
}

/// Nothing may take the place of another file, not even with names like the ones that HFS Drive gives.
#[test]
fn names_that_look_like_ours() {
    let place = Place::new("ours");
    let to = place.folder("to");
    let files: [(&str, &[u8]); 9] = [
        ("\\a.txt", b"1 klein"),
        ("\\A.txt", b"2 gross"),
        ("\\A⁽2⁾.txt", b"3 mit Zahl"),
        ("\\a⁽2⁾.txt", b"4 mit Zahl"),
        ("\\Bild.jpg", b"5 heil"),
        ("\\Bild (incomplete).jpg", b"6 heil"),
        ("\\Bild (unvollständig).jpg", b"7 heil"),
        ("\\Bild (incomplete)⁽2⁾.jpg", b"8 heil"),
        // The copy that is being made has this name for a while.
        ("\\Mac (unfinished A750-69C3).tmp", b"9 heil"),
    ];
    let mac = Mac::new(volume_with(image("sensitive"), &files), false);
    for _ in 0..2 {
        let o = copy(&mac.root, &to);
        assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
        let mut there: Vec<Vec<u8>> = tree(&o.folder).into_values().flatten().collect();
        there.sort();
        assert!(there.iter().eq(files.iter().map(|f| f.1)), "{:?}", names(&o.folder));
    }
}

/// Windows allows 255 characters. With a number, these names would all be the same.
#[test]
fn very_long_names() {
    let place = Place::new("long");
    let names = ["abc", "abd", "ABC", "ABD"].map(|end| format!("\\{}{end}.txt", "x".repeat(248)));
    let files: Vec<(&str, &[u8])> = names.iter().zip([b"1", b"2", b"3", b"4"]).map(|(n, d)| (n.as_str(), &d[..])).collect();
    let mac = Mac::new(volume_with(image("sensitive"), &files), false);
    let o = copy(&mac.root, &place.folder("to"));
    assert!(matches!(o.end, End::Done) && o.problems.is_empty(), "{o:?}");
    let mut there: Vec<Vec<u8>> = tree(&o.folder).into_values().flatten().collect();
    there.sort();
    assert_eq!(there, [b"1", b"2", b"3", b"4"]);
}

/// Two backups have folders with the same name. The rest of one must not end up in the copy of the other.
#[test]
fn two_folders_with_the_same_name() {
    let place = Place::new("folders");
    let to = place.folder("to");
    let data: Vec<Vec<u8>> = (0..8).map(|i| contents(1_000_000, 300 + i)).collect();
    let paths: Vec<String> = (0..8).map(|i| format!("\\{}\\Daten\\{i}", ["alt", "neu"][i / 4])).collect();
    let mut files: Vec<(&str, &[u8])> = ["\\alt\\", "\\alt\\Daten\\", "\\neu\\", "\\neu\\Daten\\"].map(|f| (f, &b""[..])).into();
    files.extend(paths.iter().zip(&data).map(|(p, d)| (p.as_str(), &d[..])));
    let mac = Mac::with(&files);
    let o = interrupted(&mac.root.join("alt\\Daten"), &to, |p| p.now().files >= 1, Progress::stop);
    assert!(matches!(o.end, End::Stopped), "{o:?}");
    let o = copy(&mac.root.join("neu\\Daten"), &to);
    assert!(matches!(o.end, End::Done), "{o:?}");
    assert!(tree(&o.folder) == tree(&mac.root.join("neu\\Daten")));
    // The first one can still go on.
    assert_eq!(names(&to).len(), 3, "{:?}", names(&to));
    let o = copy(&mac.root.join("alt\\Daten"), &to);
    assert!(tree(&o.folder) == tree(&mac.root.join("alt\\Daten")));
    assert_eq!(names(&to).len(), 4, "{:?}", names(&to));
}

/// Many drives have the same name, for example "Untitled".
#[test]
fn two_drives_with_the_same_name() {
    let place = Place::new("same");
    let to = place.folder("to");
    let data: Vec<Vec<u8>> = (0..8).map(|i| contents(1_000_000, 200 + i)).collect();
    let with = |image: &str, n: usize| {
        let files = [("\\a.bin", &data[n][..]), ("\\b.bin", &data[n + 1]), ("\\c.bin", &data[n + 2]), ("\\d.bin", &data[n + 3])];
        let mut volume = volume_with(support::image(image), &files);
        // Both test images were made in the same second. The date is part of the number of a drive.
        volume[1024 + 19] ^= n as u8;
        Mac::new(volume, false)
    };
    let (one, two) = (with("journaled", 0), with("plain", 4));
    for mac in [&one, &two] {
        let o = interrupted(&mac.root, &to, |p| p.now().files >= 1, Progress::stop);
        assert!(matches!(o.end, End::Stopped), "{o:?}");
    }
    let halves = names(&to);
    assert!(halves.len() == 2 && halves.iter().all(|n| !n.contains("0000-0000")), "{halves:?}");
    for (mac, n) in [(&one, 0), (&two, 4)] {
        let o = copy(&mac.root, &to);
        assert!(matches!(o.end, End::Done), "{o:?}");
        for (i, name) in ["a.bin", "b.bin", "c.bin", "d.bin"].into_iter().enumerate() {
            assert!(fs::read(o.folder.join(name)).unwrap() == data[n + i], "{name}");
        }
    }
}

/// A folder has lost its name and its place, and that turns out while the files are counted. Another program shows the top
/// folder at the same time, so Windows still remembers what was in there before.
#[test]
fn lost_folders_are_copied_as_well() {
    let place = Place::new("lost");
    let mut files: Vec<(String, Vec<u8>)> = vec![("\\Anfang.txt".into(), b"A".to_vec()), ("\\Alles\\".into(), Vec::new())];
    for f in 0..80 {
        files.push((format!("\\Alles\\Ordner {f:03}\\"), Vec::new()));
        for i in 0..if f == 40 { 200 } else { 3 } {
            let path = format!("\\Alles\\Ordner {f:03}\\Datei {f:03} {i:03}");
            files.push((path.clone(), path.into_bytes()));
        }
    }
    let list: Vec<(&str, &[u8])> = files.iter().map(|(p, d)| (p.as_str(), &d[..])).collect();
    let mut data = volume_with(image("plain"), &list);
    // Its entry, and the way back from its number to its name.
    let name = utf16("Ordner 040");
    let places: Vec<usize> = data.windows(name.len()).enumerate().filter(|(_, x)| *x == name).map(|(i, _)| i / 4096 * 4096).collect();
    places.iter().for_each(|at| data[*at..at + 4096].fill(0));
    let mac = Mac::new(data, false);
    let window = File::options().access_mode(FILE_LIST_DIRECTORY).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(&mac.root).unwrap();
    assert_eq!(names(&mac.root), ["Alles", "Anfang.txt"]);
    let o = copy(&mac.root, &place.folder("to"));
    drop(window);
    let all = tree(&o.folder);
    let lost: Vec<&Vec<u8>> = all.iter().filter(|(p, _)| p.starts_with("lost+found")).filter_map(|(_, d)| d.as_ref()).collect();
    assert!(lost.len() > 180 && lost.iter().all(|d| d.starts_with(b"\\Alles\\Ordner 040\\")), "{} files", lost.len());
    // The folder it was in does not end as usual.
    assert!(o.problems.iter().any(|p| p.folder && matches!(p.reason, Reason::Gaps)), "{:?}", o.problems);
    // The second time, there is nothing left to do.
    let again = copy(&mac.root, &place.folder("to"));
    assert!(matches!(again.end, End::Done) && tree(&again.folder) == all, "{again:?}");
}

/// A large file lies on the disk in many pieces, and nobody knows any more where some of them are. Everything in front of the
/// gaps, between them and behind them is saved, although the first one is long, and there is a bad place between them.
#[test]
fn a_file_with_lost_pieces() {
    let place = Place::new("pieces");
    let (dev, fs) = mount(image("journaled"), true);
    fs.close(fs.create(&support::w("\\Film.mov"), false, &Default::default()).unwrap().0).unwrap();
    // The first eight pieces are in the list of files. After that, there is an entry for every eight of them.
    let mut film = Vec::new();
    for i in 0..350 {
        let blocks = match i {
            0..8 => 12,
            56..113 => 78,
            113..161 => 13,
            161..217 => 5,
            217..265 => 1,
            _ => 2,
        };
        let part = contents(blocks * 4096, i + 1);
        let h = fs.at("\\Film.mov");
        fs.write(&h, None, &part, false).unwrap();
        fs.close(h).unwrap();
        // Something else is behind every piece.
        fs.put(&format!("\\{i:03}"), b"x");
        film.extend(part);
    }
    let id = fs.lookup(&support::w("\\Film.mov")).unwrap().id as u32;
    fs.unmount().unwrap();
    let mut data = dev.snapshot();
    // The list with the entries. The journal can have older copies of it.
    let number = |data: &[u8], at: usize| data[at..at + 4].iter().fold(0, |n, b| n << 8 | usize::from(*b));
    let first = number(&data, 1024 + 192 + 16) * 4096;
    let list = first..first + number(&data, 1024 + 192 + 20) * 4096;
    // Length and kind of the key, and the file. After that come the first block and the pieces.
    let key = [&[0, 10, 0, 0][..], &id.to_be_bytes()].concat();
    let entries: Vec<usize> = data[list.clone()].windows(8).enumerate().filter(|(_, x)| *x == key).map(|(i, _)| list.start + i).collect();
    let leaf = entries[0] - 14;
    assert!(leaf % 4096 == 0 && entries.len() > 40 && entries[entries.len() - 1] < leaf + 4096);
    // Some sectors in the middle are zeros now. Everything that was at least partly in there is lost.
    let place_of = |at: usize| {
        let start = number(&data, at + 8);
        start * 4096..(start + (0..8).map(|i| number(&data, at + 16 + 8 * i)).sum::<usize>()) * 4096
    };
    // Where every part of the film is, by blocks.
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    for &at in &entries {
        let runs = (0..8).flat_map(|i| (0..number(&data, at + 16 + 8 * i)).map(move |n| (i, n)));
        blocks.extend(runs.enumerate().map(|(k, (i, n))| (number(&data, at + 8) + k, number(&data, at + 12 + 8 * i) + n)));
    }
    let sectors = [1, 3, 5].map(|n| leaf + n * 512..leaf + n * 512 + 512);
    let gaps = sectors.clone().map(|s| {
        let lost: Vec<_> = entries.iter().filter(|&&at| at < s.end && s.start < at + 76).map(|&at| place_of(at)).collect();
        lost[0].start..lost[lost.len() - 1].end
    });
    sectors.into_iter().for_each(|s| data[s].fill(0));
    // If the copy left out more and more after so many lost parts, it would skip the first good one.
    const PART: usize = 1 << 20;
    assert_eq!(gaps[0].end / PART - gaps[0].start.div_ceil(PART), 17);
    // All of the first part behind the long gap cannot be read. The next one begins well, and its end is in the second gap. The one
    // after that begins and ends in a gap, and there is something good in the middle.
    let bad = gaps[0].end.next_multiple_of(PART)..gaps[0].end.next_multiple_of(PART) + PART;
    assert!(bad.end < gaps[1].start && gaps[1].start < bad.end + PART - 65536);
    let next = bad.end + PART..bad.end + 2 * PART;
    assert!(gaps[1].contains(&next.start) && next.start + 5 * 65536 < gaps[1].end && gaps[2].contains(&(next.end - 65536)));
    let mac = Mac::new(data, false);
    for (_, block) in blocks.into_iter().filter(|(at, _)| bad.contains(&(at * 4096))) {
        mac.dev().bad.lock().unwrap().push(block as u64 * 4096..(block as u64 + 1) * 4096);
    }
    let o = copy(&mac.root, &place.folder("to"));
    let [Problem { path, reason: Reason::Incomplete { missing, size, saved_as }, .. }] = &o.problems[..] else { panic!("{o:?}") };
    assert_eq!((path.as_str(), saved_as.as_str()), ("Film.mov", "Film (incomplete).mov"));
    let lost = [gaps[0].clone(), bad, gaps[1].clone(), gaps[2].clone()];
    assert_eq!((*missing, *size), (lost.iter().map(|g| g.len() as u64).sum(), film.len() as u64));
    lost.into_iter().for_each(|g| film[g].fill(0));
    assert!(fs::read(o.folder.join(saved_as)).unwrap() == film);
    assert_eq!(fs::read(o.folder.join("349")).unwrap(), b"x");
}
