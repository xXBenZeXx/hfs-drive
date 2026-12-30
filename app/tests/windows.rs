//! Uses mounted volumes the way ordinary Windows programs do. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::drive::Drive;
use hfsdrive::win::{self, wide};
use hfsplus::any::FileSystem;
use hfsplus::apfs::container::Container;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use support::blank::{Contents, PASSWORD, SIZE, Wanted, blank, store, volume};
use support::corestorage::{Partition, Plan};
use support::crypt::Encryption;
use support::damage::{self, Failing, PHOTOS, Photos};
use support::work::volume_in;
use support::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Memory::*;

struct Test {
    dev: Arc<MemDevice>,
    drive: Option<Drive>,
    root: PathBuf,
    /// What is around an encrypted HFS+ volume.
    layer: Option<Partition>,
}

impl Test {
    fn new(data: Vec<u8>, write: bool) -> Test {
        let dev = MemDevice::new(data);
        Test::with(dev.clone(), FileSystem::open_volume(dev, write).unwrap())
    }
    /// The same volume, but encrypted.
    fn encrypted(data: &[u8]) -> Test {
        let encryption = Some(Encryption::with(&["geheim"]));
        let layer = Plan { with_base: true, ..Plan::new(data, encryption) }.build();
        let dev = MemDevice::new(layer.bytes());
        let c = hfsplus::any::Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap();
        let fs = c.open_volume(0, Some(&c.unlock(0, "geheim").unwrap()), true).unwrap();
        Test { layer: Some(layer), ..Test::with(dev, fs) }
    }
    /// An empty APFS volume with this many blocks.
    fn new_apfs(count: usize) -> Test {
        Test::with_volume(count, volume("Test Mac"))
    }
    fn new_encrypted_apfs(count: usize) -> Test {
        Test::with_volume(count, Wanted { password: Some(PASSWORD), ..volume("Test Mac") })
    }
    fn with_volume(count: usize, wanted: Wanted) -> Test {
        let mut data = vec![0; count * SIZE];
        let blocks = blank(count as u64, &[wanted]).contents();
        blocks.iter().for_each(|(no, b)| data[*no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]));
        let dev = MemDevice::new(data);
        let c = hfsplus::any::Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap();
        Test::with(dev, volume_in(&c, 0, true))
    }
    fn apfs(data: Vec<u8>, number: usize, password: Option<&str>) -> Test {
        let dev = MemDevice::new(data);
        let key = password.map(|p| Container::open(dev.clone()).unwrap().unlock(number, p).unwrap());
        Test::with(dev.clone(), FileSystem::open_apfs(dev, number, key.as_ref()).unwrap())
    }
    fn with(dev: Arc<MemDevice>, fs: FileSystem) -> Test {
        let mut drive = Drive::new(fs, 512).expect("WinFsp has to be installed");
        // Two tests must not choose the same free letter at the same moment. If there is none, one of the others
        // will be done soon.
        static CHOOSING: Mutex<()> = Mutex::new(());
        let start = Instant::now();
        let letter = loop {
            let turn = CHOOSING.lock().unwrap_or_else(|e| e.into_inner());
            let taken = unsafe { GetLogicalDrives() };
            let mut free = ('D'..='Z').rev().filter(|&c| taken >> (c as u32 - 'A' as u32) & 1 == 0);
            if let Some(letter) = free.find(|&c| drive.assign(c, false).is_ok()) {
                break letter;
            }
            drop(turn);
            assert!(start.elapsed() < Duration::from_secs(60), "there is no free drive letter");
            std::thread::sleep(Duration::from_millis(100));
        };
        Test { dev, drive: Some(drive), root: format!("{letter}:\\").into(), layer: None }
    }
    fn p(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
    fn drive(&self) -> &Drive {
        self.drive.as_ref().unwrap()
    }
    /// Ejects the drive and lets Apple's checker look at the volume.
    fn finish(mut self) -> Vec<u8> {
        self.drive.take().unwrap().eject().unwrap();
        let mut data = self.dev.snapshot();
        if let Some(layer) = &self.layer {
            assert!(layer.is_untouched(&data));
            data = layer.open(&data);
        }
        judge(&data);
        data
    }
}

/// Apple's checker looks at HFS+ volumes, and one of our own at APFS.
fn judge(data: &[u8]) {
    if &data[32..36] != b"NXSB" {
        return fsck("ejected", data.to_vec());
    }
    let mut contents = Contents::new();
    for (i, b) in data.chunks(SIZE).enumerate().filter(|(_, b)| b.iter().any(|&x| x != 0)) {
        store(&mut contents, (i * SIZE) as u64, b);
    }
    check::check((data.len() / SIZE) as u64, &contents).unwrap_or_else(|e| panic!("{e}"));
}

/// Opens a volume again without write access.
fn reopen(data: Vec<u8>) -> FileSystem {
    let dev = MemDevice::new(data);
    if dev.snapshot()[32..36] != *b"NXSB" {
        return FileSystem::open_volume(dev, false).unwrap();
    }
    volume_in(&hfsplus::any::Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), 0, false)
}

fn list(p: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[track_caller]
fn code<T: std::fmt::Debug>(r: std::io::Result<T>) -> u32 {
    r.unwrap_err().raw_os_error().unwrap() as u32
}

/// The path of an open file as Windows knows it.
fn final_path(f: &File) -> String {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle(), buf.as_mut_ptr(), 1024, VOLUME_NAME_NONE) };
    assert!(n > 0, "{}", std::io::Error::last_os_error());
    String::from_utf16_lossy(&buf[..n as usize])
}

#[test]
fn it_looks_like_any_other_drive() {
    any_other_drive(Test::new(image("journaled"), true), "HFS+");
}

#[test]
fn apfs_looks_like_any_other_drive() {
    any_other_drive(Test::new_apfs((64 << 20) / SIZE), "APFS");
    any_other_drive(Test::new_encrypted_apfs((64 << 20) / SIZE), "APFS");
}

fn any_other_drive(t: Test, format: &str) {
    let (mut label, mut system, mut longest, mut flags) = ([0u16; 64], [0u16; 64], 0, 0);
    let root = wide(&t.root);
    unsafe {
        let r = GetVolumeInformationW(
            root.as_ptr(), label.as_mut_ptr(), 64, null_mut(), &mut longest, &mut flags, system.as_mut_ptr(), 64,
        );
        win::ok(r).unwrap();
        assert_eq!((win::text(&label).as_str(), win::text(&system).as_str(), longest), ("Test Mac", format, 255));
        const READ_ONLY_VOLUME: u32 = 0x80000;
        assert_eq!(flags & READ_ONLY_VOLUME, 0);
        let (mut free, mut total) = (0, 0);
        win::ok(GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, null_mut())).unwrap();
        assert_eq!(total, 64 << 20);
        assert!(free > 60 << 20 && free < total);
        // Windows only lets administrators rename a drive.
        match win::ok(SetVolumeLabelW(root.as_ptr(), wide("Größere Platte").as_ptr())) {
            Err(e) => assert_eq!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32)),
            Ok(()) => {
                let name = label.as_mut_ptr();
                GetVolumeInformationW(root.as_ptr(), name, 64, null_mut(), null_mut(), null_mut(), null_mut(), 0);
                assert_eq!(win::text(&label), "Größere Platte");
            }
        }
    }

    fs::create_dir_all(t.p("Bilder\\Sommer 2024")).unwrap();
    fs::write(t.p("Bilder\\Sommer 2024\\Café.jpg"), b"Bild").unwrap();
    // Upper and lower case do not matter, and neither does how an accent is written.
    for p in ["bilder\\SOMMER 2024\\CAFÉ.JPG", "Bilder\\Sommer 2024\\Cafe\u{301}.jpg"] {
        assert_eq!(fs::read(t.p(p)).unwrap(), b"Bild", "{p}");
    }
    let f = File::open(t.p("bilder\\SOMMER 2024\\CAFÉ.JPG")).unwrap();
    assert_eq!(final_path(&f), "\\Bilder\\Sommer 2024\\Café.jpg");
    drop(f);
    assert_eq!(list(&t.p("Bilder")), ["Sommer 2024"]);

    // Dates to the second, or more precisely if the format can do it, and the usual marks.
    let f = OpenOptions::new().write(true).open(t.p("Bilder\\Sommer 2024\\Café.jpg")).unwrap();
    let date = SystemTime::UNIX_EPOCH + Duration::new(1_234_567_890, if format == "APFS" { 123_456_700 } else { 0 });
    f.set_modified(date).unwrap();
    drop(f);
    let m = fs::metadata(t.p("Bilder\\Sommer 2024\\Café.jpg")).unwrap();
    assert_eq!((m.modified().unwrap(), m.len()), (date, 4));
    let hidden = wide(t.p("Bilder"));
    win::ok(unsafe { SetFileAttributesW(hidden.as_ptr(), FILE_ATTRIBUTE_HIDDEN) }).unwrap();
    assert_eq!(fs::metadata(t.p("Bilder")).unwrap().file_attributes(), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_DIRECTORY);

    // Error codes programs rely on.
    assert_eq!(code(fs::read(t.p("fehlt"))), ERROR_FILE_NOT_FOUND);
    assert_eq!(code(fs::read(t.p("fehlt\\auch"))), ERROR_PATH_NOT_FOUND);
    assert_eq!(code(fs::create_dir(t.p("Bilder"))), ERROR_ALREADY_EXISTS);
    assert_eq!(code(fs::remove_dir(t.p("Bilder"))), ERROR_DIR_NOT_EMPTY);
    // Folders that only mean something to Windows are not created.
    assert_eq!(code(fs::create_dir(t.p("$RECYCLE.BIN"))), ERROR_ACCESS_DENIED);

    assert_eq!(reopen(t.finish()).get("\\Bilder\\Sommer 2024\\Café.jpg"), b"Bild");
}

#[test]
fn renaming_and_deleting() {
    std::thread::scope(|s| {
        s.spawn(|| rename_and_delete(Test::new(image("growing"), true)));
        s.spawn(|| rename_and_delete(Test::new_apfs(3000)));
        s.spawn(|| rename_and_delete(Test::new_encrypted_apfs(3000)));
    });
}

fn rename_and_delete(t: Test) {
    fs::write(t.p("eins.txt"), b"1").unwrap();
    fs::write(t.p("zwei.txt"), b"2").unwrap();
    // Only the case changes.
    fs::rename(t.p("eins.txt"), t.p("EINS.txt")).unwrap();
    assert_eq!(list(&t.root), ["EINS.txt", "zwei.txt"]);
    // Editors save like this: write a new file, then put it in place of the old one.
    fs::rename(t.p("zwei.txt"), t.p("eins.txt")).unwrap();
    assert_eq!((list(&t.root), fs::read(t.p("eins.txt")).unwrap()), (vec!["eins.txt".to_string()], b"2".to_vec()));
    let backup = t.p("eins.bak");
    fs::write(t.p("neu.tmp"), b"3").unwrap();
    unsafe {
        let r = ReplaceFileW(
            wide(t.p("eins.txt")).as_ptr(), wide(t.p("neu.tmp")).as_ptr(), wide(&backup).as_ptr(), 0, null(), null(),
        );
        win::ok(r).unwrap();
    }
    assert_eq!((fs::read(t.p("eins.txt")).unwrap(), fs::read(&backup).unwrap()), (b"3".to_vec(), b"2".to_vec()));

    fs::create_dir_all(t.p("A\\B\\C")).unwrap();
    fs::write(t.p("A\\B\\C\\tief.txt"), b"tief").unwrap();
    fs::rename(t.p("A\\B"), t.p("B")).unwrap();
    assert_eq!(fs::read(t.p("B\\C\\tief.txt")).unwrap(), b"tief");
    assert_eq!(code(fs::rename(t.p("B"), t.p("B\\C\\D"))), ERROR_ACCESS_DENIED);

    // Files marked as read-only are protected from programs that do not ask for more.
    let mut p = fs::metadata(t.p("eins.txt")).unwrap().permissions();
    p.set_readonly(true);
    fs::set_permissions(t.p("eins.txt"), p.clone()).unwrap();
    assert_eq!(code(OpenOptions::new().write(true).open(t.p("eins.txt"))), ERROR_ACCESS_DENIED);
    #[allow(clippy::permissions_set_readonly_false)]
    p.set_readonly(false);
    fs::set_permissions(t.p("eins.txt"), p).unwrap();

    // Deleted while it is still open: the name disappears with the last handle.
    let mut f = File::open(t.p("eins.txt")).unwrap();
    fs::remove_file(t.p("eins.txt")).unwrap();
    let mut b = Vec::new();
    f.read_to_end(&mut b).unwrap();
    assert_eq!(b, b"3");
    drop(f);
    assert_eq!(fs::read(t.p("eins.txt")).unwrap_err().kind(), ErrorKind::NotFound);

    // Temporary files that delete themselves.
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(t.p("temp"))
        .unwrap();
    f.write_all(b"weg").unwrap();
    drop(f);
    fs::remove_dir_all(t.p("B")).unwrap();
    fs::remove_dir(t.p("A")).unwrap();
    assert_eq!(list(&t.root), ["eins.bak"]);
    t.finish();
}

/// Views a file as memory, as many programs do.
struct View(*mut u8, usize);

impl View {
    fn new(f: &File, len: usize) -> View {
        unsafe {
            let m = win::Owned::check(CreateFileMappingW(f.as_raw_handle(), null(), PAGE_READWRITE, 0, len as u32, null()));
            let m = m.unwrap();
            let p = MapViewOfFile(m.0, FILE_MAP_WRITE | FILE_MAP_READ, 0, 0, len);
            assert!(!p.Value.is_null(), "{}", std::io::Error::last_os_error());
            View(p.Value.cast(), len)
        }
    }
    fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.0, self.1) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.0.cast() }) };
    }
}

#[repr(align(4096))]
struct Aligned([u8; 65536]);

/// Every way to change a file, in random order. A copy in memory says what must come out.
#[test]
fn random_access_through_all_channels() {
    let jobs: Vec<_> = ["journaled", "sensitive", "small512", "big8k", "encrypted", "apfs", "encrypted apfs"]
        .into_iter()
        .enumerate()
        .map(|(n, name)| {
            std::thread::spawn(move || {
                let t = match name {
                    "encrypted" => Test::encrypted(&image("journaled")),
                    "apfs" => Test::new_apfs(6000),
                    "encrypted apfs" => Test::new_encrypted_apfs(6000),
                    _ => Test::new(image(name), true),
                };
                let mut rng = Rng(99 + n as u64);
                let path = t.p("Datei mit wechselndem Inhalt");
                let mut model: Vec<u8> = Vec::new();
                let open = || OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).unwrap();
                let mut f = open();
                let direct = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
                    .open(&path)
                    .unwrap();
                const MAX: usize = 1_200_000;
                for step in 0..1500 {
                    let at = rng.below(model.len() + 5000).min(MAX);
                    let most = if rng.below(4) == 0 { 200_000 } else { 9000 };
                    let len = 1 + rng.below(most);
                    match rng.below(20) {
                        0..=6 => {
                            let data = rng.bytes(len);
                            assert_eq!(f.seek_write(&data, at as u64).unwrap(), len);
                            model.resize(model.len().max(at + len), 0);
                            model[at..at + len].copy_from_slice(&data);
                        }
                        7..=11 => {
                            let mut data = vec![0; len];
                            let n = f.seek_read(&mut data, at as u64).unwrap();
                            assert_eq!(n, model.len().saturating_sub(at).min(len), "{name} {step}");
                            assert!(data[..n] == model[at.min(model.len())..][..n], "{name} {step}: read at {at}");
                        }
                        12 => {
                            f.set_len(at as u64).unwrap();
                            model.resize(at, 0);
                        }
                        13..=14 if !model.is_empty() => {
                            let mut v = View::new(&f, model.len());
                            assert!(v.bytes() == &model[..], "{name} {step}: view");
                            let at = rng.below(model.len());
                            let n = len.min(model.len() - at);
                            let data = rng.bytes(n);
                            v.bytes()[at..at + n].copy_from_slice(&data);
                            model[at..at + n].copy_from_slice(&data);
                        }
                        15..=16 => {
                            // Past the cache of Windows, in whole sectors.
                            let mut b = Box::new(Aligned([0; 65536]));
                            let at = at / 4096 * 4096;
                            let n = (1 + rng.below(16)) * 4096;
                            let data = rng.bytes(n);
                            b.0[..n].copy_from_slice(&data);
                            assert_eq!(direct.seek_write(&b.0[..n], at as u64).unwrap(), n);
                            model.resize(model.len().max(at + n), 0);
                            model[at..at + n].copy_from_slice(&data);
                        }
                        17 => {
                            let mut b = Box::new(Aligned([0; 65536]));
                            let at = at / 4096 * 4096;
                            f.flush().unwrap();
                            let n = match direct.seek_read(&mut b.0, at as u64) {
                                Ok(n) => n,
                                Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => 0,
                                Err(e) => panic!("{e}"),
                            };
                            assert_eq!(n, model.len().saturating_sub(at).min(65536), "{name} {step}");
                            assert!(b.0[..n] == model[at.min(model.len())..][..n], "{name} {step}: direct at {at}");
                        }
                        18 => {
                            drop(f);
                            f = open();
                            assert_eq!(f.metadata().unwrap().len(), model.len() as u64);
                        }
                        _ => f.sync_all().unwrap(),
                    }
                }
                drop((f, direct));
                assert!(fs::read(&path).unwrap() == model, "{name}");
                assert!(reopen(t.finish()).get("\\Datei mit wechselndem Inhalt") == model, "{name}: after ejecting");
            })
        })
        .collect();
    for j in jobs {
        j.join().unwrap();
    }
}

#[test]
fn many_programs_at_once() {
    many_programs(Test::new(image("big8k"), true));
}

#[test]
fn many_programs_at_once_on_apfs() {
    many_programs(Test::new_apfs(16_000));
}

#[test]
fn many_programs_at_once_on_encrypted_apfs() {
    many_programs(Test::new_encrypted_apfs(16_000));
}

fn many_programs(t: Test) {
    std::thread::scope(|s| {
        for n in 0..8u64 {
            let t = &t;
            s.spawn(move || {
                let mut rng = Rng(n + 1);
                let dir = t.p(&format!("Ordner {n}"));
                fs::create_dir(&dir).unwrap();
                for i in 0..60 {
                    let data = { let len = rng.below(120_000); rng.bytes(len) };
                    let p = dir.join(format!("Datei {i}"));
                    fs::write(&p, &data).unwrap();
                    assert!(fs::read(&p).unwrap() == data);
                    if i % 3 == 0 {
                        fs::rename(&p, dir.join(format!("umbenannt {i}"))).unwrap();
                    } else if i % 7 == 0 {
                        fs::remove_file(&p).unwrap();
                    }
                }
                assert_eq!(list(&dir).len(), 60 - (0..60).filter(|i| i % 3 != 0 && i % 7 == 0).count());
            });
        }
    });
    assert_eq!(t.drive().files_in_use(), 0);
    t.finish();
}

#[test]
fn large_folders_and_patterns() {
    std::thread::scope(|s| {
        s.spawn(|| large_folders(Test::new(image("growing"), true)));
        s.spawn(|| large_folders(Test::new_apfs(6000)));
        s.spawn(|| large_folders(Test::new_encrypted_apfs(6000)));
    });
}

fn large_folders(t: Test) {
    let dir = t.p("viele");
    fs::create_dir(&dir).unwrap();
    for i in 0..3000 {
        File::create(dir.join(format!("Notiz {i:04}.{}", if i % 10 == 0 { "md" } else { "txt" }))).unwrap();
    }
    let names = list(&dir);
    assert_eq!((names.len(), names[0].as_str(), names[2999].as_str()), (3000, "Notiz 0000.md", "Notiz 2999.txt"));
    let count = |pattern: &str| unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileW(wide(dir.join(pattern)).as_ptr(), &mut d);
        if h == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut n = 1;
        while FindNextFileW(h, &mut d) != 0 {
            n += 1;
        }
        FindClose(h);
        n
    };
    assert_eq!((count("*.md"), count("notiz 12*"), count("NOTIZ 0010.MD"), count("fehlt.md")), (300, 100, 1, 0));
    fs::remove_dir_all(&dir).unwrap();
    assert!(list(&t.root).is_empty());
    t.finish();
}

#[test]
fn a_full_drive_reports_it() {
    fill(Test::new(image("tiny"), true));
    fill(Test::new_apfs(1500));
    fill(Test::new_encrypted_apfs(1500));
}

fn fill(t: Test) {
    let mut f = File::create(t.p("zu groß")).unwrap();
    let block = vec![7u8; 65536];
    let e = (0..200).find_map(|_| f.write_all(&block).err()).expect("the drive has only a few megabytes");
    assert_eq!(e.raw_os_error(), Some(ERROR_DISK_FULL as i32));
    assert_eq!(code(f.set_len(1 << 40)), ERROR_DISK_FULL);
    drop(f);
    fs::remove_file(t.p("zu groß")).unwrap();
    fs::write(t.p("passt"), &block).unwrap();
    assert!(fs::read(t.p("passt")).unwrap() == block);
    t.finish();
}

#[test]
fn a_read_only_drive_refuses_changes() {
    let before = image("special");
    let t = Test::new(before.clone(), false);
    assert_eq!(code(fs::write(t.p("neu"), b"x")), ERROR_WRITE_PROTECT);
    assert_eq!(code(fs::create_dir(t.p("neu"))), ERROR_WRITE_PROTECT);
    assert_eq!(code(fs::remove_file(t.p("Dokumente\\Ziel.txt"))), ERROR_WRITE_PROTECT);
    assert_eq!(code(fs::rename(t.p("Dokumente"), t.p("Papiere"))), ERROR_WRITE_PROTECT);
    assert_eq!(code(OpenOptions::new().write(true).open(t.p("Dokumente\\Ziel.txt"))), ERROR_WRITE_PROTECT);
    assert_eq!(fs::read(t.p("relativ")).unwrap(), b"Inhalt des Ziels");
    assert_eq!(fs::read(t.p("gepackt\\lzfse")).unwrap().len(), 300_000);
    assert!(list(&t.root).contains(&"Was？ ＂Ja＂".to_string()));
    assert!(t.finish() == before, "not a single byte may change");
}

#[test]
fn an_apfs_volume() {
    check_apfs(None);
}

#[test]
fn an_encrypted_apfs_volume() {
    check_apfs(Some("Paßwort"));
}

fn check_apfs(password: Option<&str>) {
    let photo = Rng(5).bytes(3_000_001);
    let mut v = apfs::Volume::new("Meine Daten");
    v.encryption = password.map(|p| Encryption::with(&[p]));
    v.folder("/Bilder");
    v.folder("/Bilder/Sommer 2024");
    let date = 1_234_567_890_000_000_000;
    v.file("/Bilder/Sommer 2024/Cafe\u{301}.jpg", &photo).dates = [date; 4];
    v.file("/Bilder/unsichtbar", b"").marks = apfs::HIDDEN;
    v.file("/Bilder/gesperrt", b"gesperrt").marks = apfs::LOCKED;
    v.file("/Wolke", &[0; 5000]).marks = apfs::DATALESS;
    v.file("/Was? \"Ja\"", b"Ja");
    v.link("/Verweis", "Bilder/Sommer 2024/Cafe\u{301}.jpg");
    v.compressed("/gepackt", 4, &[7; 200_000]);
    for i in 0..500 {
        v.file(&format!("/Bilder/{i}.txt"), format!("{i}").as_bytes());
    }
    let before = apfs::Container::with(3000, vec![apfs::Volume::new("andere"), v]).disk;
    let mut t = Test::apfs(before.clone(), 1, password);
    let (mut label, mut system, mut longest, mut flags) = ([0u16; 64], [0u16; 64], 0, 0);
    let (name, format) = (label.as_mut_ptr(), system.as_mut_ptr());
    let root = wide(&t.root);
    win::ok(unsafe {
        GetVolumeInformationW(root.as_ptr(), name, 64, null_mut(), &mut longest, &mut flags, format, 64)
    }).unwrap();
    assert_eq!((win::text(&label).as_str(), win::text(&system).as_str(), longest), ("Meine Daten", "APFS", 255));
    const READ_ONLY_VOLUME: u32 = 0x80000;
    assert_ne!(flags & READ_ONLY_VOLUME, 0);

    assert_eq!(list(&t.root), ["Bilder", "Verweis", "Was？ ＂Ja＂", "Wolke", "gepackt"]);
    assert_eq!(list(&t.p("Bilder")).len(), 503);
    for name in ["bilder\\SOMMER 2024\\CAFÉ.JPG", "Bilder\\Sommer 2024\\Cafe\u{301}.jpg", "Verweis"] {
        assert!(fs::read(t.p(name)).unwrap() == photo, "{name}");
    }
    assert_eq!(final_path(&File::open(t.p("bilder\\SOMMER 2024\\CAFÉ.JPG")).unwrap()), "\\Bilder\\Sommer 2024\\Café.jpg");
    assert_eq!(fs::read(t.p("gepackt")).unwrap(), [7; 200_000]);
    assert_eq!(fs::read(t.p("Was？ ＂Ja＂")).unwrap(), b"Ja");
    let marks = |name: &str| fs::metadata(t.p(name)).unwrap().file_attributes();
    assert_ne!(marks("Bilder\\unsichtbar") & FILE_ATTRIBUTE_HIDDEN, 0);
    assert_ne!(marks("Bilder\\gesperrt") & FILE_ATTRIBUTE_READONLY, 0);
    // Its contents are in iCloud.
    assert_ne!(marks("Wolke") & FILE_ATTRIBUTE_OFFLINE, 0);
    assert_eq!(code(fs::read(t.p("Wolke"))), ERROR_FILE_OFFLINE);

    // The reason why people use this.
    let copy = std::env::temp_dir().join(format!("hfs-drive-{}-{}.jpg", std::process::id(), password.is_some()));
    fs::copy(t.p("Bilder\\Sommer 2024\\Café.jpg"), &copy).unwrap();
    let (same, modified) = (fs::read(&copy).unwrap() == photo, fs::metadata(&copy).unwrap().modified().unwrap());
    fs::remove_file(&copy).unwrap();
    assert!(same);
    assert_eq!(modified, SystemTime::UNIX_EPOCH + Duration::from_nanos(date));
    std::thread::scope(|s| {
        for n in 0..8 {
            let t = &t;
            s.spawn(move || {
                for i in (n..500).step_by(3) {
                    assert_eq!(fs::read(t.p(&format!("Bilder\\{i}.txt"))).unwrap(), format!("{i}").as_bytes());
                }
            });
        }
    });

    assert_eq!(code(fs::write(t.p("neu"), b"x")), ERROR_WRITE_PROTECT);
    assert_eq!(code(fs::create_dir(t.p("neu"))), ERROR_WRITE_PROTECT);
    assert_eq!(code(fs::remove_file(t.p("gepackt"))), ERROR_WRITE_PROTECT);
    assert_eq!(code(fs::rename(t.p("Bilder"), t.p("Fotos"))), ERROR_WRITE_PROTECT);
    assert_eq!(code(OpenOptions::new().write(true).open(t.p("gepackt"))), ERROR_WRITE_PROTECT);
    t.drive.take().unwrap().eject().unwrap();
    assert!(t.dev.snapshot() == before, "not a single byte may change");
}

/// The number of a file. Programs take files with the same number for the same file.
fn number(p: &Path) -> u64 {
    let f = File::open(p).unwrap();
    unsafe {
        let mut i: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        win::ok(GetFileInformationByHandle(f.as_raw_handle(), &mut i)).unwrap();
        u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow)
    }
}

#[test]
fn older_backups_of_time_machine() {
    let before = apfs::time_machine(Some(Encryption::with(&["a"]))).disk;
    let mut t = Test::apfs(before.clone(), 0, Some("a"));
    let latest = format!("{}.previous", apfs::DATES[2]);
    let [first, second, third] = apfs::DATES;
    assert_eq!(list(&t.root), [first, second, third, &latest, "backup_manifest.plist"]);
    let mut numbers = Vec::new();
    // Programs have them all open at the same time.
    let open: Vec<File> = apfs::DATES.map(|d| File::open(t.p(d).join("Macintosh HD - Data\\Brief.txt")).unwrap()).into();
    for (i, date) in apfs::DATES.into_iter().enumerate() {
        let folder = t.p(date);
        let day = SystemTime::UNIX_EPOCH + Duration::from_nanos((19_873 + i as u64) * apfs::DAY);
        let m = fs::metadata(&folder).unwrap();
        assert_eq!((m.is_dir(), m.modified().unwrap(), m.created().unwrap()), (true, day, day));
        let data = folder.join("Macintosh HD - Data");
        let expected = format!("Fassung {i}").repeat(2000);
        assert_eq!(fs::read_to_string(data.join("Brief.txt")).unwrap(), expected);
        let mut whole = String::new();
        (&open[i]).read_to_string(&mut whole).unwrap();
        assert_eq!(whole, expected);
        assert_eq!(final_path(&open[i]), format!("\\{date}\\Macintosh HD - Data\\Brief.txt"));
        assert_eq!(list(&data), ["Brief.txt", "Verweis", "immer.txt", &format!("nur {i}.txt")]);
        assert_eq!(code(fs::write(data.join("neu"), b"x")), ERROR_WRITE_PROTECT);
        numbers.push(number(&data.join("Brief.txt")));
    }
    numbers.push(number(&t.p(&latest).join("Macintosh HD - Data\\Brief.txt")));
    numbers.sort();
    numbers.dedup();
    assert_eq!(numbers.len(), 4);
    drop(open);
    t.drive.take().unwrap().eject().unwrap();
    assert!(t.dev.snapshot() == before, "not a single byte may change");
}

#[test]
fn links_to_the_same_contents_stay_in_step() {
    let t = Test::new(image("special"), true);
    let mut a = OpenOptions::new().read(true).write(true).open(t.p("Dokumente\\Link A")).unwrap();
    let mut b = OpenOptions::new().read(true).write(true).open(t.p("Dokumente\\Link B")).unwrap();
    let mut buf = [0; 6];
    b.read_exact(&mut buf).unwrap();
    a.write_all(b"von A!").unwrap();
    b.seek(SeekFrom::Start(0)).unwrap();
    b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"von A!");
    b.seek(SeekFrom::Start(100)).unwrap();
    b.write_all(b"von B!").unwrap();
    a.seek(SeekFrom::Start(100)).unwrap();
    a.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"von B!");
    drop((a, b));
    fs::write(t.p("relativ"), b"durch den Link").unwrap();
    assert_eq!(fs::read(t.p("Dokumente\\Ziel.txt")).unwrap(), b"durch den Link");
    fs::remove_file(t.p("relativ")).unwrap();
    assert_eq!(fs::read(t.p("absolut")).unwrap(), b"durch den Link");
    t.finish();
}

/// Whoever wants to close a drive locks it first. Programs that come too late hear about it, and nothing that they write gets lost.
#[test]
fn nobody_can_use_a_locked_drive() {
    let t = Test::new(image("journaled"), true);
    let (old, new) = (t.p("vorhanden"), t.p("neu"));
    fs::write(&old, b"1").unwrap();
    let file = File::open(&old).unwrap();
    // As long as a file is open, that is not possible, and everybody can go on.
    assert!(!t.drive().lock());
    assert_eq!(fs::read(&old).unwrap(), b"1");
    drop(file);
    let end = Instant::now() + Duration::from_secs(10);
    while !t.drive().lock() {
        assert!(Instant::now() < end, "it is in use for ever");
        std::thread::sleep(Duration::from_millis(20));
    }
    const NOT_READY: i32 = 21;
    for r in [fs::read(&old).map(drop), fs::write(&old, b"2"), fs::write(&new, b"3"), fs::copy(&old, &new).map(drop)] {
        assert_eq!(r.unwrap_err().raw_os_error(), Some(NOT_READY));
    }
    t.drive().unlock();
    assert!(fs::read(&old).unwrap() == b"1" && !new.exists());
    fs::write(&new, b"4").unwrap();
    t.finish();
}

#[test]
fn ejecting_while_a_file_is_open() {
    let data = eject_with_open_file(Test::new(image("journaled"), true));
    let (_, fs) = mount(data, false);
    assert!(fs.read_only() == Some(ReadOnly::Requested), "marked as properly ejected");
    eject_with_open_file(Test::new_apfs(3000));
    eject_with_open_file(Test::new_encrypted_apfs(3000));
}

fn eject_with_open_file(mut t: Test) -> Vec<u8> {
    fs::write(t.p("fertig"), vec![1; 100_000]).unwrap();
    let mut f = File::create(t.p("angefangen")).unwrap();
    f.write_all(&[2; 50_000]).unwrap();
    f.sync_all().unwrap();
    assert_eq!(t.drive().files_in_use(), 1);
    t.drive.take().unwrap().eject().unwrap();
    assert!(f.write_all(&[3; 100]).and_then(|_| f.sync_all()).is_err());
    drop(f);
    let data = t.dev.snapshot();
    judge(&data);
    let fs = reopen(data.clone());
    assert_eq!((fs.get("\\fertig").len(), fs.get("\\angefangen")), (100_000, vec![2; 50_000]));
    data
}

#[test]
fn a_drive_that_is_pulled_out_reports_errors() {
    pull_out(Test::new(image("journaled"), true));
    pull_out(Test::new_apfs(16_000));
    pull_out(Test::new_encrypted_apfs(16_000));
}

fn pull_out(t: Test) {
    fs::write(t.p("Datei"), vec![1; 5_000_000]).unwrap();
    t.dev.broken.store(true, std::sync::atomic::Ordering::Relaxed);
    // What Windows still has in memory may be read, but nothing beyond that.
    let f = OpenOptions::new().read(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(t.p("Datei")).unwrap();
    assert!(f.seek_read(&mut Box::new(Aligned([0; 65536])).0, 0).is_err());
    drop(f);
    // Windows writes in the background, so the drive has to remember that something was lost.
    let r = File::create(t.p("neu")).and_then(|mut f| f.write_all(&vec![2; 5_000_000]).and_then(|_| f.sync_all()));
    assert!(r.is_err());
    // It may also have noticed by itself before that. Then it takes no new files, says so, and has
    // nothing left to write.
    let noticed = |d: &Drive| d.read_only() == Some(ReadOnly::WriteFailed);
    assert!(t.drive().take_lost_data() || noticed(t.drive()));
    let mut t = t;
    let d = t.drive.take().unwrap();
    let nothing_left = noticed(&d);
    assert!(d.eject().is_err() || nothing_left);
}

// ---- damage that turns out while the drive is in use ----

/// Volumes with a damaged folder "Fotos".
fn damaged() -> [(&'static str, Test); 2] {
    let open = |photos: Photos| {
        let dev = MemDevice::new(photos.with_damage());
        Test::with(dev.clone(), damage::open(dev, true))
    };
    [("HFS+", open(Photos::on_hfs("journaled"))), ("APFS", open(Photos::on_one_apfs_volume()))]
}

/// Somebody opens the damaged folder in the Explorer.
fn look_at_the_photos(root: &Path) {
    let n = fs::read_dir(root.join("Fotos")).unwrap().filter(|e| e.is_ok()).count();
    assert!(n > PHOTOS - 50, "{n} photos");
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i + seed) % 251) as u8 + 1).collect()
}

/// A program is writing to files when the damage is found. Windows still has a part of the contents in its memory, and the
/// program will never hear about it if that is lost.
#[test]
fn files_that_are_open_when_damage_is_found() {
    for (name, mut t) in damaged() {
        assert_eq!(t.drive().read_only(), None);
        // This one is written completely, one is in the middle, and one is only going to be written.
        let contents = [pattern(500_000, 0), pattern(3_000_000, 7), pattern(700_000, 99)];
        let mut files: Vec<File> = (0..3).map(|i| File::create(t.p(&format!("Datei {i}"))).unwrap()).collect();
        files[0].write_all(&contents[0]).unwrap();
        files[1].set_len(3_000_000).unwrap();
        files[1].write_all(&contents[1][..1_000_000]).unwrap();
        look_at_the_photos(&t.root);
        assert_eq!(t.drive().read_only(), Some(ReadOnly::ListDamaged), "{name}");
        files[1].write_all(&contents[1][1_000_000..]).unwrap();
        files[2].write_all(&contents[2]).unwrap();
        // Nothing new can begin.
        assert_eq!(code(File::create(t.p("zu spät"))), ERROR_WRITE_PROTECT, "{name}");
        assert_eq!(code(OpenOptions::new().write(true).open(t.p("Anfang.txt"))), ERROR_WRITE_PROTECT, "{name}");
        assert_eq!(code(fs::remove_file(t.p("Anfang.txt"))), ERROR_WRITE_PROTECT, "{name}");
        assert_eq!(code(fs::rename(t.p("Anfang.txt"), t.p("Ende.txt"))), ERROR_WRITE_PROTECT, "{name}");
        drop(files);
        for (i, wanted) in contents.iter().enumerate() {
            assert!(fs::read(t.p(&format!("Datei {i}"))).unwrap() == *wanted, "{name}: file {i}");
            assert_eq!(fs::metadata(t.p(&format!("Datei {i}"))).unwrap().len(), wanted.len() as u64);
        }
        assert!(!t.drive().take_lost_data(), "{name}");
        t.drive.take().unwrap().eject().unwrap();
        let fs = damage::open(t.dev.clone(), false);
        contents.iter().enumerate().for_each(|(i, wanted)| assert!(fs.get(&format!("\\Datei {i}")) == *wanted, "{name}: file {i} afterwards"));
        assert_eq!(fs.get("\\Anfang.txt"), b"A");
    }
}

/// The user copies files to the drive with the function that the Explorer uses, too, and opens the damaged folder meanwhile.
/// Every copy without an error has to be right.
#[test]
fn copies_while_damage_is_found() {
    let from = std::env::temp_dir().join(format!("hfsdrive-copies-{}", std::process::id()));
    fs::create_dir_all(&from).unwrap();
    let small = pattern(40_000, 3);
    let large = pattern(20_000_000, 5);
    (0..300).for_each(|i| fs::write(from.join(format!("{i}")), &small).unwrap());
    fs::write(from.join("Film.mov"), &large).unwrap();
    for wait in [0, 10, 40] {
        for (name, mut t) in damaged() {
            let copy = |file: String| (fs::copy(from.join(&file), t.p(&file)).is_ok(), file);
            let done: Vec<String> = std::thread::scope(|s| {
                let film = s.spawn(|| copy("Film.mov".into()));
                let others = s.spawn(|| (0..300).map(|i| copy(format!("{i}"))).collect::<Vec<_>>());
                while !t.p("5").exists() || !t.p("Film.mov").exists() {
                    std::thread::yield_now();
                }
                std::thread::sleep(Duration::from_millis(wait));
                look_at_the_photos(&t.root);
                let all = others.join().unwrap().into_iter().chain([film.join().unwrap()]);
                all.filter(|(is_done, _)| *is_done).map(|(_, file)| file).collect()
            });
            assert_eq!(t.drive().read_only(), Some(ReadOnly::ListDamaged));
            assert!(!t.drive().take_lost_data(), "{name}");
            // The file that was in the middle is finished, and most of the others came too late.
            assert!(done.contains(&"Film.mov".into()), "{name}");
            println!("{name}, {wait} ms: {} copies", done.len());
            t.drive.take().unwrap().eject().unwrap();
            let fs = damage::open(t.dev.clone(), false);
            for file in &done {
                let wanted = if file == "Film.mov" { &large } else { &small };
                assert!(fs.get(&format!("\\{file}")) == *wanted, "{name}, {wait} ms: {file}");
            }
        }
    }
    fs::remove_dir_all(&from).unwrap();
}

/// If the end of a file does not get to the drive after all, somebody has to say so.
#[test]
fn contents_that_are_lost_after_damage() {
    for (name, photos) in [("HFS+", Photos::on_hfs("journaled")), ("APFS", Photos::on_one_apfs_volume())] {
        let dev = Failing::new(photos.with_damage(), Vec::new(), 0);
        let mut t = Test::with(MemDevice::new(Vec::new()), damage::open(dev.clone(), true));
        let mut f = File::create(t.p("Datei")).unwrap();
        f.write_all(&pattern(300_000, 0)).unwrap();
        look_at_the_photos(&t.root);
        assert_eq!(t.drive().read_only(), Some(ReadOnly::ListDamaged));
        dev.refuses_writes.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = f.write_all(&pattern(300_000, 0));
        drop(f);
        assert!(t.drive().take_lost_data(), "{name}");
        let noticed = t.drive().read_only() == Some(ReadOnly::WriteFailed);
        assert!(t.drive.take().unwrap().eject().is_err() || noticed, "{name}");
    }
}
