//! Reading APFS volumes. The containers are put together in `support/apfs.rs`.

mod support;

use hfsplus::Error;
use hfsplus::any::FileSystem;
use hfsplus::apfs::blocks::checksum;
use hfsplus::apfs::container::Container;
use hfsplus::describe::{self, Known};
use hfsplus::device::BlockDevice;
use hfsplus::fs::{Basics, Info};
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use support::apfs::{self, *};
use support::crypt::{self, Encryption};
use support::*;

fn open(disk: Vec<u8>, number: usize) -> hfsplus::Result<FileSystem> {
    FileSystem::open_apfs(MemDevice::new(disk), number, None)
}

fn open_with(disk: &[u8], number: usize, password: &str) -> hfsplus::Result<FileSystem> {
    let dev = MemDevice::new(disk.to_vec());
    let key = Container::open(dev.clone())?.unlock(number, password)?;
    FileSystem::open_apfs(dev, number, Some(&key))
}

/// Opens a container with a single volume.
fn single(blocks: usize, v: Volume) -> FileSystem {
    open(apfs::Container::with(blocks, vec![v]).disk, 0).unwrap()
}

#[track_caller]
fn info(fs: &FileSystem, path: &str) -> Info {
    fs.lookup(&w(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Reads a file in steps that do not fit its blocks.
#[track_caller]
fn read(fs: &FileSystem, path: &str) -> Result<Vec<u8>, Error> {
    let (h, info) = fs.open(&w(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    let (mut data, mut buf) = (Vec::new(), vec![0; 70_001]);
    loop {
        let n = fs.read(&h, data.len() as u64, &mut buf)?;
        if n == 0 {
            assert_eq!(data.len() as u64, info.size, "{path}");
            fs.close(h)?;
            return Ok(data);
        }
        data.extend(&buf[..n]);
    }
}

fn read_if(fs: &FileSystem, path: &str) -> Option<Vec<u8>> {
    let (h, info) = fs.open(&w(path)).ok()?;
    let mut data = vec![0; info.size as usize];
    fs.read(&h, 0, &mut data).ok()?;
    Some(data)
}

#[track_caller]
fn has(fs: &FileSystem, path: &str, data: &[u8]) {
    assert!(read(fs, path).unwrap() == data, "{path} has other contents");
}

fn names(fs: &FileSystem, folder: &str) -> Vec<String> {
    let (h, _) = fs.open(&w(folder)).unwrap();
    let mut list: Vec<String> = fs.list(&h).unwrap().entries.iter().map(|e| s(&e.name)).collect();
    list.sort();
    list
}

#[test]
fn files_and_folders() {
    let big = Rng(1).bytes(300_000);
    let mut v = Volume::new("Meine Daten");
    v.folder("/Bilder").dates = [1_234_567_890_123_456_789, 0, 1, u64::MAX];
    v.folder("/Bilder/Sommer");
    v.file("/Bilder/Sommer/Cafe\u{301}.jpg", &big);
    v.file("/leer", b"");
    v.file("/Block", &big[..4096]);
    let hole = 5 << 20;
    v.file("/Lücke", b"").parts = vec![Part::Hole(4096), Part::Data(big[..8192].to_vec()), Part::Hole(hole), Part::Data(b"Ende".to_vec())];
    v.copy("/Kopie", "/Bilder/Sommer/Cafe\u{301}.jpg");
    v.second_name("/Bilder/zweiter Name", "/Block");
    let text = "Komprimiert. ".repeat(20_000);
    v.compressed("/klein", 3, &text.as_bytes()[..3000]);
    v.compressed("/groß", 4, text.as_bytes()).unpacked = Some(text.len() as u64);
    let fs = single(2000, v);

    assert_eq!((fs.format(), fs.read_only(), fs.is_case_sensitive()), ("APFS", Some(ReadOnly::Apfs), false));
    let about = fs.volume_info().unwrap();
    assert_eq!((s(&about.label).as_str(), about.total), ("Meine Daten", 2000 * 4096));
    assert!(about.free > 0 && about.free < about.total);
    assert_eq!(names(&fs, "\\"), ["Bilder", "Block", "Kopie", "Lücke", "groß", "klein", "leer"]);
    assert_eq!(names(&fs, "\\Bilder"), ["Sommer", "zweiter Name"]);
    // Neither upper and lower case matter, nor how an accent is written.
    for path in ["\\Bilder\\Sommer\\Café.jpg", "\\BILDER\\sommer\\CAFE\u{301}.JPG", "\\Kopie"] {
        has(&fs, path, &big);
    }
    let (h, _) = fs.open(&w("\\bilder\\SOMMER\\café.JPG")).unwrap();
    assert_eq!(s(h.path()), "\\Bilder\\Sommer\\Café.jpg");
    has(&fs, "\\leer", b"");
    has(&fs, "\\Block", &big[..4096]);
    has(&fs, "\\Bilder\\zweiter Name", &big[..4096]);
    assert_eq!(info(&fs, "\\Block").id, info(&fs, "\\Bilder\\zweiter Name").id);
    has(&fs, "\\klein", &text.as_bytes()[..3000]);
    has(&fs, "\\groß", text.as_bytes());
    let sparse = [&vec![0; 4096], &big[..8192], &vec![0; hole as usize], b"Ende"].concat();
    has(&fs, "\\Lücke", &sparse);
    let i = info(&fs, "\\Lücke");
    assert_eq!((i.size, i.allocated), (sparse.len() as u64, 3 * 4096));

    // In steps of 100 nanoseconds since 1601, and 0 if there is no date.
    let i = info(&fs, "\\Bilder");
    let days = 134_774 * 86_400 * 10_000_000;
    assert_eq!((i.created, i.modified, i.changed, i.accessed), (days + 12_345_678_901_234_567, 0, days, days - 1));
    assert!(i.folder && i.size == 0);

    assert!(matches!(fs.lookup(&w("\\Bilder\\fehlt")), Err(Error::NotFound)));
    assert!(matches!(fs.lookup(&w("\\fehlt\\fehlt")), Err(Error::PathNotFound)));
    assert!(matches!(fs.lookup(&w("\\leer\\fehlt")), Err(Error::PathNotFound)));
    let (h, _) = fs.open(&w("\\Bilder")).unwrap();
    assert!(matches!(fs.read(&h, 0, &mut [0; 10]), Err(Error::IsADirectory)));
    assert_eq!(fs.parent_info(&h).unwrap().id, 2);
    assert_eq!(s(&fs.entry(&h, &w("SOMMER")).unwrap().name), "Sommer");
    // Everything that writes is refused.
    assert!(matches!(fs.create(&w("\\neu"), false, &Basics::default()), Err(Error::ReadOnly)));
    assert!(matches!(fs.delete(&w("\\leer")), Err(Error::ReadOnly)));
    assert!(matches!(fs.write(&h, None, b"x", false), Err(Error::ReadOnly)));
}

#[test]
fn folders_with_many_files() {
    const FILES: usize = 6000;
    let name = |i: usize| format!("Datei mit einem längeren Namen {i}");
    let mut v = Volume::new("Viele");
    v.folder("/Ordner");
    for i in 0..FILES {
        v.file(&format!("/Ordner/{}", name(i)), format!("Inhalt {i}").as_bytes());
    }
    // A short key directly behind a large folder.
    v.file("/danach", b"danach");
    let fs = single(FILES * 2 + 2000, v);
    assert_eq!(names(&fs, "\\Ordner").len(), FILES);
    for i in (0..FILES).step_by(7) {
        has(&fs, &format!("\\Ordner\\{}", name(i)), format!("Inhalt {i}").as_bytes());
    }
    has(&fs, "\\danach", b"danach");
}

#[test]
fn links() {
    let mut v = Volume::new("Mac/HD");
    v.folder("/a");
    v.folder("/a/b");
    v.file("/a/b/Ziel.txt", b"Ziel");
    v.link("/relativ", "a/b/Ziel.txt");
    v.link("/a/b/hinauf", "../../relativ");
    v.link("/absolut", "/a/./b//Ziel.txt");
    v.link("/ganz", "/Volumes/Mac:HD/a/b/Ziel.txt");
    v.link("/Ordner", "a/b");
    v.link("/durch", "Ordner/Ziel.txt");
    v.link("/kaputt", "a/fehlt");
    v.link("/außerhalb", "../../etc/hosts");
    v.link("/Kreis", "Kreis");
    v.link("/anderes", "/Volumes/Mac:HD2/a");
    let fs = single(300, v);
    for path in ["\\relativ", "\\a\\b\\hinauf", "\\absolut", "\\ganz", "\\durch"] {
        has(&fs, path, b"Ziel");
        assert_eq!(info(&fs, path).id, info(&fs, "\\a\\b\\Ziel.txt").id);
    }
    // Everything else shows where it leads to.
    for (path, target) in [
        ("\\Ordner", "a/b"),
        ("\\kaputt", "a/fehlt"),
        ("\\außerhalb", "../../etc/hosts"),
        ("\\Kreis", "Kreis"),
        ("\\anderes", "/Volumes/Mac:HD2/a"),
    ] {
        assert!(!info(&fs, path).folder);
        has(&fs, path, target.as_bytes());
    }
}

#[test]
fn marks_and_special_files() {
    let mut v = Volume::new("Marken");
    v.file("/unsichtbar", b"").marks = HIDDEN;
    v.file("/Finder", b"").finder = 0x4000;
    v.file("/.punkt", b"");
    v.file("/gesperrt", b"").marks = LOCKED;
    v.folder("/Ordner").marks = LOCKED;
    v.file("/Wolke", &[0; 5000]).marks = DATALESS;
    v.file("/normal", b"");
    // Two attributes and a name that is a prefix of the other.
    let f = v.compressed("/komprimiert", 3, b"Inhalt");
    f.attributes.insert(0, ("com.apple.decmpfs2", b"falsch".to_vec(), false));
    // A method that does not exist.
    v.compressed("/unbekannt", 3, b"Inhalt").attributes[0].1[4] = 99;
    let fs = single(300, v);
    let marks = |p: &str| {
        let i = info(&fs, p);
        (i.hidden, i.read_only, i.offline)
    };
    for p in ["\\unsichtbar", "\\Finder", "\\.punkt"] {
        assert_eq!(marks(p), (true, false, false), "{p}");
    }
    assert_eq!(marks("\\gesperrt"), (false, true, false));
    // For folders, this mark has another meaning in Windows.
    assert_eq!(marks("\\Ordner"), (false, false, false));
    assert_eq!(marks("\\normal"), (false, false, false));
    // The contents are in iCloud. Zeros instead of them would be a lie.
    assert_eq!(marks("\\Wolke"), (false, false, true));
    assert_eq!(info(&fs, "\\Wolke").size, 5000);
    assert!(matches!(read(&fs, "\\Wolke"), Err(Error::OnlyInCloud)));
    has(&fs, "\\komprimiert", b"Inhalt");
    assert!(matches!(read(&fs, "\\unbekannt"), Err(Error::Unsupported(_))));
}

#[test]
fn names_that_windows_does_not_allow() {
    let long = "🎄".repeat(200);
    let mut v = Volume::new("Namen");
    v.features = 0;
    let all = ["a:b", "Frage?", "Punkt.", "CON", "x", "X", "é", "e\u{301}", "日本語", &long];
    for n in all {
        v.file(&format!("/{n}"), n.as_bytes());
    }
    let fs = single(300, v);
    assert!(fs.is_case_sensitive());
    let shown = names(&fs, "\\");
    assert_eq!(shown.len(), all.len());
    let mut found = Vec::new();
    for n in &shown {
        assert!(n.encode_utf16().count() <= 255 && !n.contains([':', '?', '/']) && !n.ends_with('.'), "{n}");
        found.push(String::from_utf8(read(&fs, &format!("\\{n}")).unwrap()).unwrap());
    }
    // Every file can be reached under its own name.
    let mut expected = all.map(String::from).to_vec();
    (found.sort(), expected.sort());
    assert_eq!(found, expected);
    has(&fs, "\\x", b"x");
    has(&fs, "\\X", b"X");
}

/// A container the way a Mac starts from it, and with everything else that can be in one.
fn many_volumes() -> apfs::Container {
    let volume = |name: &str, change: fn(&mut Volume)| {
        let mut v = Volume::new(name);
        v.folder("/Ordner");
        v.file("/Ordner/Name.txt", name.as_bytes());
        v.link("/Verweis", "Ordner/Name.txt");
        change(&mut v);
        v
    };
    let volumes = vec![
        volume("Macintosh HD", |v| {
            (v.role, v.features, v.numbers) = (SYSTEM, CASE_INSENSITIVE | SEALED, 0x0800_0000_0000_0000);
            for i in 0..300 {
                v.file(&format!("/Ordner/System {i}"), format!("{i}").as_bytes());
            }
            v.compressed("/groß", 4, &[7; 200_000]);
        }),
        volume("Preboot", |v| v.role = PREBOOT),
        volume("Macintosh HD - Data", |v| v.role = DATA),
        volume("Geheim", |v| v.encryption = Some(Encryption::with(&["Passwort"]))),
        volume("Groß und klein", |v| v.features = HASHED),
        volume("Alt", |v| v.features = 0),
        volume("Begrenzt", |v| v.quota = 100),
        volume("Zukunft", |v| v.features |= 0x1000),
    ];
    apfs::Container::with(3000, volumes)
}

#[test]
fn containers_with_several_volumes() {
    let disk = many_volumes().disk;
    let c = Container::open(MemDevice::new(disk.clone())).unwrap();
    let volumes: Vec<_> = c.volumes().into_iter().map(|(n, v)| (n, v.unwrap())).collect();
    let hidden: Vec<_> = volumes.iter().filter(|v| v.1.is_internal()).map(|v| v.1.label()).collect();
    assert_eq!(hidden, ["Preboot"]);
    let mut ids = Vec::new();
    for (n, header) in &volumes {
        let name = header.label();
        let fs = match open(disk.clone(), *n) {
            Ok(fs) => fs,
            Err(Error::Encrypted) if name == "Geheim" && header.is_encrypted() => continue,
            Err(Error::Unsupported(_)) if name == "Zukunft" => continue,
            Err(e) => panic!("{name}: {e}"),
        };
        assert_eq!(s(&fs.volume_info().unwrap().label), name);
        has(&fs, "\\Ordner\\Name.txt", name.as_bytes());
        has(&fs, "\\Verweis", name.as_bytes());
        assert_eq!(fs.lookup(&w("\\ordner\\NAME.TXT")).is_err(), fs.is_case_sensitive(), "{name}");
        let limit = if name == "Begrenzt" { 100 } else { 3000 };
        assert_eq!(fs.volume_info().unwrap().total, limit * 4096);
        ids.push(fs.id());
    }
    assert_eq!(ids.len(), 6);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 6, "every volume has its own number");
    assert!(matches!(open(disk.clone(), 8), Err(Error::NotFound)));

    let sealed = open(disk, 0).unwrap();
    assert_eq!(names(&sealed, "\\Ordner").len(), 301);
    has(&sealed, "\\Ordner\\System 299", b"299");
    has(&sealed, "\\groß", &[7; 200_000]);
}

#[test]
fn the_newest_complete_state_counts() {
    let mut c = apfs::Container::new(3000);
    c.volumes.push(Volume::new("Alt"));
    // From now on, old versions of all objects are kept.
    c.snapshot(0, "Alt", 0);
    // More states than there are places for superblocks.
    for i in 1..=6 {
        c.volumes[0].file(&format!("/{i}"), b"");
        c.volumes[0].name = format!("Stand {i}");
        c.commit();
    }
    let before = c.disk.clone();
    let start = c.next;
    c.volumes[0].file("/7", b"sieben");
    c.volumes[0].name = "Stand 7".into();
    c.commit();
    let label = |disk: &[u8]| s(&open(disk.to_vec(), 0).unwrap().volume_info().unwrap().label);
    assert_eq!(label(&c.disk), "Stand 7");
    let fs = open(c.disk.clone(), 0).unwrap();
    assert_eq!(names(&fs, "\\"), ["1", "2", "3", "4", "5", "6", "7"]);

    // The first block is only a copy and can be older, even from before the container was enlarged.
    let mut disk = c.disk.clone();
    disk[..BLOCK].copy_from_slice(&before[..BLOCK]);
    disk[40..48].copy_from_slice(&30u64.to_le_bytes());
    seal(&mut disk[..BLOCK]);
    assert_eq!(label(&disk), "Stand 7");
    // The partition can be larger than the container.
    disk.extend([0xEE; 10 * BLOCK]);
    let fs = open(disk, 0).unwrap();
    assert_eq!(names(&fs, "\\").len(), 7);
    assert_eq!(fs.volume_info().unwrap().total, 3000 * 4096);

    // The power failed before everything was written.
    let mut older = 0;
    for no in start..c.next {
        let at = no as usize * BLOCK;
        let block = &c.disk[at..at + BLOCK];
        // This program does not need the list of snapshots that belongs to the map.
        if block[..8] != checksum(block).to_le_bytes() || block[28] == 0x13 {
            continue;
        }
        let mut disk = c.disk.clone();
        disk[at + 100..at + 200].fill(0x55);
        assert_eq!(label(&disk), "Stand 6", "block {no}");
        older += 1;
    }
    assert_eq!(older, 7, "root of the files, map and its tree, snapshots, volume, map of the container and its tree");

    // The same as before, used on a Mac, and formatted.
    let dev = MemDevice::new(before.clone());
    let fs = FileSystem::open_apfs(dev.clone(), 0, None).unwrap();
    assert!(fs.is_still_there().unwrap() && fs.wake_up().unwrap() && !fs.has_changed().unwrap());
    dev.replace(c.disk.clone());
    assert!(fs.is_still_there().unwrap() && !fs.wake_up().unwrap() && fs.has_changed().unwrap());
    dev.replace(vec![0; before.len()]);
    assert!(!fs.is_still_there().unwrap() && !fs.wake_up().unwrap());
}

/// A disk with a block that cannot be read any more.
struct Scratched {
    dev: Arc<MemDevice>,
    block: u64,
    failures: AtomicUsize,
}

impl BlockDevice for Scratched {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let at = self.block * BLOCK as u64;
        if offset < at + BLOCK as u64 && offset + buf.len() as u64 > at {
            self.failures.fetch_add(1, Ordering::Relaxed);
            return Err(std::io::Error::other("bad spot"));
        }
        self.dev.read_at(offset, buf)
    }
    fn write_at(&self, _: u64, _: &[u8]) -> std::io::Result<()> {
        unreachable!()
    }
    fn flush(&self) -> std::io::Result<()> {
        unreachable!()
    }
}

#[test]
fn bad_spots_only_affect_what_is_there() {
    let mut v = Volume::new("Alte Platte");
    v.folder("/a");
    for i in 0..400 {
        v.file(&format!("/a/{i}"), format!("{i}").as_bytes());
    }
    let disk = apfs::Container::with(3000, vec![v]).disk;
    // A leaf in the middle of the tree with the files.
    let leaves: Vec<u64> = (0..3000).filter(|n| {
        let b = &disk[n * BLOCK..][..BLOCK];
        b[24..36] == [3, 0, 0, 0, 0xE, 0, 0, 0, 2, 0, 0, 0]
    }).map(|n| n as u64).collect();
    assert!(leaves.len() > 10);
    let dev = Arc::new(Scratched { dev: MemDevice::new(disk), block: leaves[leaves.len() / 2], failures: AtomicUsize::new(0) });
    let fs = FileSystem::open_apfs(dev.clone(), 0, None).unwrap();
    let whole = |i: &usize| read_if(&fs, &format!("\\a\\{i}")).is_some_and(|d| d == format!("{i}").as_bytes());
    let readable = (0..400).filter(whole).count();
    assert!((300..400).contains(&readable), "{readable}");
    // Once for the whole piece, then only when somebody needs exactly this block.
    let before = dev.failures.load(Ordering::Relaxed);
    assert_eq!((0..400).filter(whole).count(), readable);
    let again = dev.failures.load(Ordering::Relaxed) - before;
    assert!(again <= 2 * (400 - readable), "{again} failures for {} files", 400 - readable);
}

#[test]
fn containers_this_program_cannot_read() {
    let good = many_volumes().disk;
    let with = |change: fn(&mut [u8])| {
        let mut disk = good.clone();
        for block in disk.chunks_exact_mut(BLOCK).filter(|b| &b[32..36] == b"NXSB") {
            change(block);
            seal(block);
        }
        Container::open(MemDevice::new(disk)).err()
    };
    assert!(with(|_| {}).is_none());
    assert!(matches!(with(|b| b[65] = 1), Some(Error::Unsupported(_))), "Fusion Drive");
    assert!(matches!(with(|b| b[64] = 1), Some(Error::Unsupported(_))), "first version");
    assert!(matches!(with(|b| b[36] = 1), Some(Error::Corrupt(_))), "size of blocks");
    assert!(matches!(with(|b| b[160..168].fill(0xFF)), Some(Error::Corrupt(_))), "object map");
    for nothing in [vec![], vec![0; 10], vec![0; 4096], vec![0xFF; 100_000]] {
        assert!(Container::open(MemDevice::new(nothing)).is_err());
    }
}

/// A volume in which everything has to be decrypted that can be stored in different ways.
fn secret_volume(name: &str, encryption: Encryption) -> Volume {
    let big = Rng(1).bytes(300_001);
    let mut v = Volume::new(name);
    v.encryption = Some(encryption);
    v.folder("/Ordner");
    for i in 0..800 {
        v.file(&format!("/Ordner/{i}"), format!("Inhalt {i}").as_bytes());
    }
    v.file("/groß", &big);
    v.file("/leer", b"");
    v.file("/Lücke", b"").parts =
        vec![Part::Hole(4096), Part::Data(big[..8192].to_vec()), Part::Hole(1 << 20), Part::Data(b"Ende".to_vec())];
    v.copy("/Kopie", "/groß");
    v.link("/Verweis", "Ordner/7");
    v.compressed("/klein", 3, &[5; 3000]);
    v.compressed("/komprimiert", 4, &big[..200_000]);
    v
}

fn check_secret_volume(fs: &FileSystem) {
    let big = Rng(1).bytes(300_001);
    assert_eq!(names(fs, "\\Ordner").len(), 800);
    for i in (0..800).step_by(9) {
        has(fs, &format!("\\Ordner\\{i}"), format!("Inhalt {i}").as_bytes());
    }
    has(fs, "\\groß", &big);
    has(fs, "\\Kopie", &big);
    has(fs, "\\leer", b"");
    has(fs, "\\Lücke", &[&vec![0; 4096], &big[..8192], &vec![0; 1 << 20], b"Ende"].concat());
    has(fs, "\\Verweis", b"Inhalt 7");
    has(fs, "\\klein", &[5; 3000]);
    has(fs, "\\komprimiert", &big[..200_000]);
    // Any part of a file, although only whole units can be decrypted.
    let (h, _) = fs.open(&w("\\groß")).unwrap();
    let mut rng = Rng(3);
    for _ in 0..500 {
        let (at, len) = (rng.below(big.len()), [1, 16, 511, 512, 513, 4096, 9000][rng.below(7)]);
        let at = if rng.below(2) == 0 { at } else { at / 512 * 512 };
        let mut buf = vec![0; len];
        let n = fs.read(&h, at as u64, &mut buf).unwrap();
        assert!(n == len.min(big.len() - at) && buf[..n] == big[at..][..n], "{len} bytes at {at}");
    }
}

#[test]
fn encrypted_volumes() {
    let recovery = "ABCD-EFGH-1JKL-MNOP-QRST-UVWX";
    let mut first = Encryption::with(&["Paßwort 1", "zweiter Benutzer", recovery]);
    first.hint = "wie immer".into();
    let mut old = Encryption::with(&["kurz"]);
    old.short = true;
    let mut open_volume = Volume::new("Offen");
    open_volume.file("/a", b"a");
    let volumes = vec![secret_volume("Erstes", first), open_volume, secret_volume("Altes", old)];
    let disk = apfs::Container::with(6000, volumes).disk;

    let first = ["Paßwort 1", "zweiter Benutzer", recovery, "ABCDEFGH1JKLMNOPQRSTUVWX", "abcd efgh 1jkl-mnop qrst uvwx"];
    for (number, name, passwords) in [(0, "Erstes", &first[..]), (2, "Altes", &["kurz"])] {
        for p in passwords {
            let fs = open_with(&disk, number, p).unwrap_or_else(|e| panic!("{p}: {e}"));
            assert_eq!(s(&fs.volume_info().unwrap().label), name);
            assert_eq!(fs.read_only(), Some(ReadOnly::ApfsSpecial));
        }
        check_secret_volume(&open_with(&disk, number, passwords[0]).unwrap());
        assert!(matches!(open(disk.clone(), number), Err(Error::Encrypted)));
        for p in ["", "paßwort 1", "Paßwort 1 ", "Passwort 1", "KURZ"] {
            assert!(matches!(open_with(&disk, number, p), Err(Error::WrongPassword)), "{p}");
        }
    }
    let c = Container::open(MemDevice::new(disk.clone())).unwrap();
    assert_eq!((c.password_hint(0).as_str(), c.password_hint(1).as_str(), c.password_hint(2).as_str()), ("wie immer", "", ""));

    // A key only opens the volume it was made for, and is not needed for one without encryption.
    let key = c.unlock(0, "Paßwort 1").unwrap();
    let with_key = |n| FileSystem::open_apfs(MemDevice::new(disk.clone()), n, Some(&key));
    assert!(matches!(with_key(2), Err(Error::Encrypted)));
    has(&with_key(1).unwrap(), "\\a", b"a");
}

#[test]
fn a_power_failure_with_an_encrypted_volume() {
    let mut v = Volume::new("vorher");
    v.encryption = Some(Encryption::with(&["a"]));
    v.file("/a", b"a");
    let mut c = apfs::Container::with(300, vec![v]);
    let start = c.next;
    c.volumes[0].name = "nachher".into();
    c.volumes[0].file("/b", b"b");
    c.commit();
    let mut older = 0;
    for no in start as usize..c.next as usize {
        let block = &c.disk[no * BLOCK..][..BLOCK];
        // Without the password, only blocks that are not encrypted can be checked.
        if block[..8] == checksum(block).to_le_bytes() {
            let mut disk = c.disk.clone();
            disk[no * BLOCK + 100] ^= 1;
            let fs = open_with(&disk, 0, "a").unwrap();
            assert_eq!(s(&fs.volume_info().unwrap().label), "vorher", "block {no}");
            has(&fs, "\\a", b"a");
            older += 1;
        }
    }
    assert_eq!(older, 6, "map and its tree, snapshots, volume, map of the container and its tree");
    has(&open_with(&c.disk, 0, "a").unwrap(), "\\b", b"b");
}

#[test]
fn passwords_with_accents() {
    // On the left as a keyboard in Windows writes it.
    for (typed, stored) in [("Schlüssel é", "Schlu\u{308}ssel e\u{301}"), ("Schlu\u{308}ssel", "Schlüssel"), ("한글", "한글")] {
        let mut v = Volume::new("Umlaute");
        v.file("/a", b"a");
        v.encryption = Some(Encryption::with(&[stored]));
        let disk = apfs::Container::with(300, vec![v]).disk;
        has(&open_with(&disk, 0, typed).unwrap(), "\\a", b"a");
    }
}

/// Finds a block of the container by the first bytes behind its header.
fn superblock(disk: &mut [u8], magic: &[u8; 4], change: impl Fn(&mut [u8])) {
    for b in disk.chunks_exact_mut(BLOCK).filter(|b| b[32..36] == *magic) {
        change(b);
        seal(b);
    }
}

#[test]
fn encrypted_volumes_that_cannot_be_opened() {
    let mut e = Encryption::with(&["a"]);
    e.hint = "Hinweis".into();
    let mut v = Volume::new("Geheim");
    v.encryption = Some(e);
    v.file("/a", b"a");
    let good = apfs::Container::with(300, vec![v]);
    let with = |magic, change: fn(&mut [u8])| {
        let mut disk = good.disk.clone();
        superblock(&mut disk, magic, change);
        open_with(&disk, 0, "a").map(|_| ())
    };
    assert!(with(b"APSB", |_| {}).is_ok());
    // A Mac has started to change the encryption, so half of the contents have another key or none.
    assert!(matches!(with(b"APSB", |b| b[976] = 1), Err(Error::HalfEncrypted)));
    assert!(matches!(with(b"APSB", |b| (b[264], b[976]) = (1, 1)), Err(Error::HalfEncrypted)));
    assert!(matches!(with(b"APSB", |b| b[264] = 0), Err(Error::Unsupported(_))), "a key for every file");
    assert!(matches!(with(b"NXSB", |b| b[1296..1312].fill(0)), Err(Error::Unsupported(_))), "keys in a chip");
    assert!(matches!(with(b"NXSB", |b| b[1304..1312].fill(0xFF)), Err(Error::Unsupported(_))), "impossible size");
    assert!(matches!(with(b"NXSB", |b| b[1296] ^= 1), Err(Error::Corrupt(_))), "no keybag there");
    assert!(matches!(with(b"NXSB", |b| b[1303] = 1), Err(Error::Corrupt(_))), "outside of the disk");

    // Other contents for the record of the user, written down like a Mac would do it.
    let id = apfs::volume_id(0);
    let (volume_key, users) = Encryption::with(&["a"]).records(&id);
    let with_record = |record: Vec<u8>| {
        let mut c = apfs::Container::with(300, vec![]);
        (c.disk, c.next) = (good.disk.clone(), good.next);
        let users = c.keybag(&id, crypt::FOR_VOLUME, &[(id, 3, record), (id, 4, b"x".to_vec())]);
        let place = [users, 1].map(u64::to_le_bytes).concat();
        let keys = c.keybag(&[0xC0; 16], crypt::FOR_CONTAINER, &[(id, 3, place), (id, 2, volume_key.clone())]);
        superblock(&mut c.disk, b"NXSB", |b| b[1296..1304].copy_from_slice(&keys.to_le_bytes()));
        c.disk
    };
    let record = &users[0].2;
    assert!(open_with(&with_record(record.clone()), 0, "a").is_ok());
    let mut rng = Rng(5);
    for _ in 0..300 {
        let mut r = record.clone();
        for _ in 0..1 + rng.below(4) {
            // Everything except the number of rounds, that would only take long.
            let at = rng.below(r.len() - 30);
            r[at] = rng.next() as u8;
        }
        if rng.below(4) == 0 {
            r.truncate(rng.below(r.len()));
        }
        let disk = with_record(r);
        assert!(open_with(&disk, 0, "b").is_err());
        assert_eq!(Container::open(MemDevice::new(disk)).unwrap().password_hint(0), "x");
    }
    // So many rounds would keep the computer busy for a long time.
    let mut slow = record.clone();
    let rounds = slow.windows(4).position(|w| w == [0x84, 2, 3, 0xE8]).unwrap();
    slow.splice(rounds..rounds + 4, [0x84, 4, 0x40, 0, 3, 0xE8]);
    // Both lists around this number are two bytes longer now.
    const INNER: usize = 50;
    assert_eq!((slow[0], slow[1], slow[INNER]), (0x30, 0x81, 0xA3));
    [2, INNER + 1].iter().for_each(|&at| slow[at] += 2);
    let start = Instant::now();
    assert!(matches!(open_with(&with_record(slow), 0, "a"), Err(Error::WrongPassword)));
    assert!(start.elapsed() < Duration::from_secs(2));
}

fn check_time_machine(fs: &FileSystem) {
    assert_eq!(fs.warning(), None);
    let latest = format!("{}.previous", DATES[2]);
    assert_eq!(names(fs, "\\"), [DATES[0], DATES[1], DATES[2], &latest, "backup_manifest.plist"]);
    let mut numbers = Vec::new();
    for (i, date) in DATES.into_iter().enumerate() {
        assert_eq!(names(fs, &format!("\\{date}")), ["Macintosh HD - Data"]);
        let data = format!("\\{date}\\Macintosh HD - Data");
        assert_eq!(names(fs, &data), ["Brief.txt", "Verweis", "immer.txt", &format!("nur {i}.txt")]);
        has(fs, &format!("{data}\\Brief.txt"), format!("Fassung {i}").repeat(2000).as_bytes());
        has(fs, &format!("{data}\\Verweis"), format!("Fassung {i}").repeat(2000).as_bytes());
        has(fs, &format!("{data}\\immer.txt"), b"immer");
        has(fs, &format!("{data}\\nur {i}.txt"), date.as_bytes());
        numbers.push(info(fs, &format!("{data}\\Brief.txt")).id);

        // The folder has the date of the backup, and says the same in the list and on its own.
        let folder = info(fs, &format!("\\{date}"));
        let day = 116_444_736_000_000_000 + (19_873 + i as u64) * DAY / 100;
        assert_eq!((folder.created, folder.modified, folder.folder, folder.hidden), (day, day, true, false));
        let (top, _) = fs.open(&w("\\")).unwrap();
        assert_eq!(fs.entry(&top, &w(date)).unwrap().info, folder);
        // The way back up.
        let (h, _) = fs.open(&w(&data)).unwrap();
        assert_eq!(fs.parent_info(&h).unwrap(), folder);
        let (h, _) = fs.open(&w(&format!("\\{date}"))).unwrap();
        assert_eq!((s(h.path()).as_str(), fs.parent_info(&h).unwrap().id), (format!("\\{date}").as_str(), 2));
        numbers.push(folder.id);
    }
    // Nobody needs to see the latest one twice.
    assert!(info(fs, &format!("\\{latest}")).hidden);
    let data = format!("\\{latest}\\Macintosh HD - Data");
    assert_eq!(names(fs, &data), ["Brief.txt", "Verweis", "immer.txt"]);
    has(fs, &format!("{data}\\Brief.txt"), "Fassung 2".repeat(2000).as_bytes());
    numbers.push(info(fs, &format!("{data}\\Brief.txt")).id);
    // To Windows, files with the same number would be the same file.
    numbers.sort();
    numbers.dedup();
    assert_eq!(numbers.len(), 7);
    assert!(matches!(fs.lookup(&w("\\2024-05-29-120000")), Err(Error::NotFound)));
    assert!(matches!(fs.delete(&w(&format!("\\{}", DATES[0]))), Err(Error::ReadOnly)));
}

#[test]
fn older_backups_of_time_machine() {
    check_time_machine(&open(time_machine(None).disk, 0).unwrap());
    let encrypted = time_machine(Some(Encryption::with(&["a"]))).disk;
    assert!(matches!(open(encrypted.clone(), 0), Err(Error::Encrypted)));
    check_time_machine(&open_with(&encrypted, 0, "a").unwrap());
}

#[test]
fn snapshots_that_are_no_backups() {
    let mut v = Volume::new("Daten");
    v.file("/a", b"a");
    let mut c = apfs::Container::with(3000, vec![v]);
    // Made every hour on the disk of a Mac itself, and for updates of macOS.
    c.snapshot(0, "com.apple.TimeMachine.2024-06-01-120000.local", DAY);
    c.snapshot(0, "com.apple.os.update-0123", DAY);
    assert_eq!(names(&open(c.disk.clone(), 0).unwrap(), "\\"), ["a"]);

    // On a drive for backups, everything is shown, also if it looks different than expected.
    c.volumes[0].role = BACKUP;
    c.volumes[0].file("/b", b"b");
    c.snapshot(0, "Name: ohne Datum", DAY);
    c.volumes[0].remove("/a");
    c.volumes[0].folder("/x.backup");
    c.volumes[0].folder("/y.backup");
    c.snapshot(0, "com.apple.TimeMachine.zwei.backup", DAY);
    c.volumes[0].file("/zwei", b"steht im Weg");
    c.commit();
    let fs = open(c.disk.clone(), 0).unwrap();
    let list = names(&fs, "\\");
    let numbered = "zwei⁽2⁾";
    assert_eq!(list, [
        "Name／ ohne Datum", "b", "com.apple.TimeMachine.2024-06-01-120000.local", "com.apple.os.update-0123", "x.backup", "y.backup",
        "zwei", numbered,
    ]);
    assert_eq!(names(&fs, "\\Name／ ohne Datum"), ["a", "b"]);
    has(&fs, "\\Name／ ohne Datum\\a", b"a");
    // Both things with the same name can be reached.
    has(&fs, "\\zwei", b"steht im Weg");
    assert_eq!(names(&fs, &format!("\\{numbered}")), ["b", "x.backup", "y.backup"]);

    // The contents of a snapshot can be gone, or it is just being deleted.
    c.volumes[0].snapshots[0].flags = 1;
    c.volumes[0].snapshots[1].flags = 2;
    c.commit();
    assert_eq!(names(&open(c.disk.clone(), 0).unwrap(), "\\").len(), 6);
}

#[test]
fn hundreds_of_backups() {
    let mut v = Volume::new("Viele");
    v.role = BACKUP;
    v.file("/Stand", b"");
    let mut c = apfs::Container::with(9000, vec![v]);
    for i in 0..300 {
        c.volumes[0].item_at("/Stand").parts = vec![Part::Data(format!("Stand {i}").into_bytes())];
        c.snapshot(0, &format!("com.apple.TimeMachine.{i:03}.backup"), i * DAY);
    }
    let fs = open(c.disk, 0).unwrap();
    assert_eq!(names(&fs, "\\").len(), 301);
    for i in (0..300).chain([5, 299, 0]) {
        has(&fs, &format!("\\{i:03}\\Stand"), format!("Stand {i}").as_bytes());
    }
}

#[test]
fn damaged_snapshots_do_not_hide_the_rest() {
    let good = time_machine(None).disk;
    let all = |kind: [u8; 8]| -> Vec<usize> {
        (0..good.len() / BLOCK).filter(|n| good[n * BLOCK..][24..32] == kind).collect()
    };
    let copies = all([0xD, 0, 0, 0x40, 0, 0, 0, 0]);
    let lists = all([2, 0, 0, 0x40, 0x10, 0, 0, 0]);
    let mut disk = good.clone();
    disk[lists.last().unwrap() * BLOCK + 60] ^= 1;
    // The state before is complete, and has the same snapshots.
    let fs = open(disk.clone(), 0).unwrap();
    assert_eq!((fs.warning(), names(&fs, "\\").len()), (None, 5));
    // In no state the snapshots can be found any more.
    lists.iter().for_each(|n| disk[n * BLOCK + 61] ^= 1);
    let fs = open(disk, 0).unwrap();
    assert!(fs.warning().is_some());
    let latest = format!("{}.previous", DATES[2]);
    let all = fs.list(&fs.open(&w("\\")).unwrap().0).unwrap();
    assert_eq!((all.entries.len(), all.is_whole, fs.read_only()), (2, false, Some(ReadOnly::ListDamaged)));
    assert!(!info(&fs, &format!("\\{latest}")).hidden, "now it is the only one");

    // One superblock is damaged, then the other backups can still be read.
    assert_eq!(copies.len(), 3);
    let mut disk = good.clone();
    disk[copies[1] * BLOCK + 60] ^= 1;
    let fs = open(disk, 0).unwrap();
    assert_eq!(names(&fs, "\\").len(), 5);
    assert!(matches!(fs.open(&w(&format!("\\{}\\x", DATES[1]))), Err(Error::Corrupt(_))));
    assert_eq!(names(&fs, &format!("\\{}", DATES[2])), ["Macintosh HD - Data"]);
}

/// Whatever is on a disk, reading it must end, and it must end without a crash.
#[test]
fn damaged_containers_do_no_harm() {
    let mut v = Volume::new("Schaden");
    v.folder("/a");
    for i in 0..70 {
        v.file(&format!("/a/{i}"), &[1; 5000]);
    }
    v.compressed("/klein", 3, b"klein");
    v.compressed("/groß", 4, &[3; 100_000]);
    v.file("/Schrift", b"").attributes.push(("com.apple.ResourceFork", vec![4; 9000], true));
    v.file("/Symbol", b"x").attributes.push(("com.apple.ResourceFork", vec![5; 90], false));
    v.link("/Verweis", "a/1");
    v.link("/Ordner", "a");
    let mut sealed = Volume::new("Versiegelt");
    sealed.features |= SEALED;
    sealed.file("/x", b"x");
    let mut backups = Volume::new("Backups");
    backups.role = BACKUP;
    backups.folder("/a.backup");
    backups.file("/a.backup/a", b"a");
    let mut c = apfs::Container::with(2000, vec![v, sealed, backups]);
    (0..5).for_each(|i| c.snapshot(2, &format!("com.apple.TimeMachine.{i}.backup"), i));
    let good = c.disk;
    let meta: Vec<usize> = (0..c.next as usize).filter(|i| {
        let b = &good[i * BLOCK..][..BLOCK];
        b[..8] == checksum(b).to_le_bytes() || b[..32] == [0; 32] && b[32..].iter().any(|&b| b != 0)
    }).collect();
    assert!(meta.len() > 20);

    let mut rng = Rng(11);
    let mut opened = 0;
    for round in 0..300 {
        let mut disk = good.clone();
        for _ in 0..1 + rng.below(3) {
            let block = &mut disk[meta[rng.below(meta.len())] * BLOCK..][..BLOCK];
            for _ in 0..1 + rng.below(5) {
                // Mostly where the structure is described: at the start and at the end.
                let at = [8 + rng.below(56), 56 + rng.below(200), BLOCK - 1 - rng.below(300), 8 + rng.below(BLOCK - 8)][rng.below(4)];
                block[at] = [0, 0xFF, block[at] ^ 1 << rng.below(8), rng.next() as u8][rng.below(4)];
            }
            seal(block);
        }
        if round % 5 == 0 {
            let dev: Arc<dyn BlockDevice> = MemDevice::new(disk.clone());
            for p in scan(&*dev).unwrap() {
                assert!(!describe::volumes(&dev, &p, &|_| Known::default()).is_empty());
            }
        }
        for n in 0..3 {
            let Ok(fs) = open(disk.clone(), n) else { continue };
            opened += 1;
            for folder in ["\\", "\\a", "\\0", "\\4"] {
                let Ok((h, _)) = fs.open(&w(folder)) else { continue };
                for e in fs.list(&h).map(|l| l.entries).unwrap_or_default().into_iter().take(500) {
                    let path = [&w(folder)[..], &w("\\")[..usize::from(folder.len() > 1)], &e.name].concat();
                    let Ok((h, _)) = fs.open(&path) else { continue };
                    let _ = fs.read(&h, 0, &mut [0; 6000]);
                    let _ = fs.read(&h, u64::MAX - 3, &mut [0; 10]);
                    let _ = fs.resource_fork(&h).map(|f| f.map(|f| (f.read(0, &mut [0; 10_000]), f.read(u64::MAX - 3, &mut [0; 10]))));
                }
                let _ = fs.resource_forks(&h);
            }
        }
    }
    assert!(opened > 100, "{opened}");
}
