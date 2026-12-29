//! Setting up disks for a Mac. Whatever was on them before, the result has to be what a Mac would have made: Apple's own checker,
//! `apfsck` and `sgdisk` look at it, and then somebody uses it.
mod support;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::check::Progress;
use hfsplus::create::{self, Ended, Kind, MOST_PARTS, Wanted, WantedPart, check_label, is_possible, places, plan};
use hfsplus::device::{BlockDevice, SubDevice};
use hfsplus::partition::{Content, Partition, Scheme, scan};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use support::blank::{Contents, Disk, SIZE, blank, volume};
use support::exfat::look;
use support::work::volume_in;
use support::*;

const KINDS: [Kind; 2] = [Kind::HfsPlus, Kind::Apfs];
const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;
const TB: u64 = 1 << 40;

fn wanted(kind: Kind, label: &str) -> Wanted {
    several(&[(kind, label, 0)])
}

fn several(parts: &[(Kind, &str, u64)]) -> Wanted {
    let parts = parts.iter().map(|&(kind, label, size)| WantedPart { kind, label: w(label), size });
    Wanted { parts: parts.collect(), time_zone: 3600 }
}

/// Disks that say how large their sectors are.
struct Sectors(Arc<Disk>, u32);

impl BlockDevice for Sectors {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn sector_size(&self) -> u32 {
        self.1
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.0.write_at(offset, buf)
    }
}

fn set_up(disk: &Arc<Disk>, sector: u32, kind: Kind) {
    set_up_as(disk, sector, &wanted(kind, "Größe 1"));
}

fn set_up_as(disk: &Arc<Disk>, sector: u32, wanted: &Wanted) {
    let dev = Sectors(disk.clone(), sector);
    let progress = Progress::default();
    plan(dev.size(), sector, wanted).unwrap().write(&dev, &progress).unwrap();
    let (done, all) = progress.now();
    assert!(done == all && all > 0);
}

fn empty_disk(size: u64) -> Arc<Disk> {
    Disk::new(size / SIZE as u64, Contents::new())
}

fn the_volume(dev: &dyn BlockDevice) -> Partition {
    let mut all = scan(dev).unwrap();
    let last = all.pop().unwrap();
    // Everything else is the small partition for starting a computer, and nobody gets to see it.
    assert!(all.len() < 2 && all.iter().all(|p| p.content == Content::Other), "{all:?}");
    last
}

fn open(disk: &Arc<Disk>, sector: u32, write: bool) -> FileSystem {
    let part = the_volume(&Sectors(disk.clone(), sector));
    open_part(disk, sector, &part, write)
}

fn open_part(disk: &Arc<Disk>, sector: u32, part: &Partition, write: bool) -> FileSystem {
    let dev: Arc<dyn BlockDevice> = Arc::new(Sectors(disk.clone(), sector));
    if Container::is_in(part) {
        return volume_in(&Container::open(dev, part).unwrap(), 0, write);
    }
    FileSystem::open_volume(Arc::new(SubDevice::new(dev, part.offset, part.len)), write).unwrap()
}

/// Only what is in the partition with the volume.
fn volume_of(disk: &Arc<Disk>, sector: u32) -> (u64, Contents) {
    inside(disk, &the_volume(&Sectors(disk.clone(), sector)))
}

fn inside(disk: &Arc<Disk>, part: &Partition) -> (u64, Contents) {
    assert!(part.offset % SIZE as u64 == 0 && part.len % SIZE as u64 == 0);
    let (first, count) = (part.offset / SIZE as u64, part.len / SIZE as u64);
    let inside = disk.contents().into_iter().filter(|(no, _)| (first..first + count).contains(no));
    (count, inside.map(|(no, b)| (no - first, b)).collect())
}

#[track_caller]
fn assert_fine(fs: &FileSystem, files: u64) {
    let r = fs.begin_check(&[]).unwrap().run(&Progress::default()).unwrap();
    assert!(r.is_fine() && (r.files, r.folders) == (files, 0), "{}", r.describe());
}

/// Other programs look at all of the disks. They need minutes for very large ones, so that only happens with `LARGE=1`.
fn judge(all: Vec<(String, u32, Kind, Arc<Disk>)>) {
    let most = if std::env::var_os("LARGE").is_some() { 9 * TB } else { 100 * GB };
    let small = all.iter().filter(|a| a.3.size() < most);
    // That one only knows sectors with 512 bytes in files.
    let tables: Vec<_> = small.clone().filter(|a| a.1 == 512).map(|(n, _, _, d)| (n.clone(), d.count(), d.contents())).collect();
    let volumes = |wanted: Kind| {
        let some = small.clone().filter(move |a| a.2 == wanted);
        some.map(|(n, s, _, d)| { let (count, inside) = volume_of(d, *s); (n.clone(), count, inside) }).collect::<Vec<_>>()
    };
    let apfs: Vec<_> = volumes(Kind::Apfs).into_iter().filter(|d| d.1 >= 131_072).collect();
    std::thread::scope(|s| {
        s.spawn(|| sgdisk_all(&tables).unwrap_or_else(|e| panic!("{e}")));
        s.spawn(|| fsck_large(&volumes(Kind::HfsPlus)).unwrap_or_else(|e| panic!("{e}")));
        s.spawn(|| apfsck_all(&apfs, false).unwrap_or_else(|e| panic!("{e}")));
    });
}

#[test]
fn disks_of_every_size() {
    // The odd ones do not end where a block does.
    let sizes = [64 * MB, 100 * MB, 159 * MB, GB, 2 * GB, 4 * GB + 8192, 16_008_609_792, 62_742_792_192, 500_107_862_016, 4_000_787_030_016, 8 * TB, 20_000_588_955_648, 36 * TB];
    let all: Vec<(u64, u32, Kind)> = sizes.iter().flat_map(|&s| [512, 4096].into_iter().flat_map(move |n| KINDS.map(|k| (s, n, k)))).collect();
    let made = std::sync::Mutex::new(Vec::new());
    for_all(all.len(), |i| {
        let (size, sector, kind) = all[i];
        let name = format!("{kind:?}-{size}-{sector}");
        let disk = empty_disk(size);
        set_up(&disk, sector, kind);
        let part = the_volume(&Sectors(disk.clone(), sector));
        let content = if kind == Kind::Apfs { Content::Apfs } else { Content::HfsPlus };
        assert_eq!((part.scheme, part.content), (Scheme::Gpt, content), "{name}");
        // Little of the disk is lost.
        assert!(size - part.len < 460 * MB && (size >= 2 * GB || size - part.len < MB), "{name}: {part:?}");
        let fs = open(&disk, sector, false);
        let info = fs.volume_info().unwrap();
        assert_eq!((s(&info.label), fs.names("\\").len(), fs.is_case_sensitive()), ("Größe 1".into(), 0, false), "{name}");
        assert!(info.free > part.len / 100 * 85, "{name}: {} of {}", info.free, part.len);
        assert_fine(&fs, 0);
        drop(fs);
        made.lock().unwrap().push((name.clone(), sector, kind, Disk::new(disk.count(), disk.contents())));
        // Now somebody uses it.
        let fs = open(&disk, sector, true);
        assert_eq!(fs.read_only(), None, "{name}");
        let free = fs.volume_info().unwrap().free;
        let data = Rng(size).bytes(300_000);
        (0..40).for_each(|n| fs.put(&format!("\\Bild {n}.jpg"), &data[n * 1000..]));
        assert!(fs.volume_info().unwrap().free < free);
        fs.unmount().unwrap();
        let fs = open(&disk, sector, false);
        assert!((0..40).all(|n| fs.get(&format!("\\Bild {n}.jpg")) == data[n * 1000..]), "{name}");
        assert_fine(&fs, 40);
        drop(fs);
        made.lock().unwrap().push((format!("{name}-used"), sector, kind, disk));
    });
    judge(made.into_inner().unwrap());
}

/// Several volumes on one disk, in every order that matters. None of them may know anything about its neighbours.
#[test]
fn disks_with_several_parts() {
    const H: Kind = Kind::HfsPlus;
    const A: Kind = Kind::Apfs;
    const X: Kind = Kind::ExFat;
    // As many as possible, and also some of each format next to each other.
    let names: Vec<String> = (1..=MOST_PARTS).map(|n| format!("Teil {n}")).collect();
    let many = |kinds: &[Kind], size: u64| -> Vec<(Kind, &str, u64)> { names.iter().enumerate().map(|(i, n)| (kinds[i % kinds.len()], n.as_str(), size)).collect() };
    let (mixed, small, hfs_only) = (many(&[H, X, A, A, X, H, H], 520 * MB), many(&[X, X, H, A], 550 * MB), many(&[H], 80 * GB));
    let all: [(u64, u32, &[(Kind, &str, u64)]); 16] = [
        (16_008_609_792, 512, &mixed),
        (8 * GB, 4096, &small[..12]),
        (2_000_398_934_016, 512, &hfs_only),
        (GB, 512, &[(H, "Mac", 400 * MB), (X, "Windows", 0)]),
        (GB, 4096, &[(X, "Windows", 100 * MB), (A, "Mac", 0)]),
        (4 * GB + 8192, 512, &[(H, "Größe 1", GB), (X, "Größe 2", 0)]),
        (4 * GB, 4096, &[(H, "Eins", GB), (H, "Zwei", 0)]),
        (8 * GB, 512, &[(X, "Austausch", 3 * GB), (H, "Backup", 0)]),
        (8 * GB, 512, &[(A, "Neu", 2 * GB), (H, "Alt", 2 * GB), (X, "Beide", GB), (A, "Rest", 0)]),
        (16_008_609_792, 512, &[(H, "1", 3 * GB), (H, "2", 3 * GB), (H, "3", 3 * GB), (H, "4", 0)]),
        (62_742_792_192, 512, &[(A, "Mac", 40 * GB), (X, "Windows", 0)]),
        (128_320_801_792, 512, &[(H, "Mac", 60 * GB), (X, "Windows", 0)]),
        (128_320_801_792, 4096, &[(X, "日本", 60 * GB + 12_345), (X, "a.b", 0)]),
        (500_107_862_016, 512, &[(X, "Klein", 64 * MB), (H, "Time Machine", 0)]),
        (2_000_398_934_016, 512, &[(H, "Time Machine", TB), (A, "Daten", 500 * GB), (X, "Austausch", 0)]),
        (64 * MB, 512, &[(X, "Allein", 0)]),
    ];
    let (tables, hfs, apfs) = (std::sync::Mutex::new(Vec::new()), std::sync::Mutex::new(Vec::new()), std::sync::Mutex::new(Vec::new()));
    for_all(all.len(), |i| {
        let (size, sector, parts) = &all[i];
        let (disk, name) = (empty_disk(*size), format!("several-{i}"));
        let (size, dev) = (disk.size(), Sectors(disk.clone(), *sector));
        // Leftovers at all places that could be taken for a volume, or for a part of the new one.
        let garbage = Rng(i as u64).bytes(3 << 20);
        let plan = plan(size, *sector, &several(parts)).unwrap();
        plan.volumes().iter().for_each(|v| [v.start, v.end - garbage.len() as u64].iter().for_each(|&at| disk.write_at(at, &garbage).unwrap()));
        plan.write(&dev, &Progress::default()).unwrap();
        let found = scan(&dev).unwrap();
        let has_helper = size >= 2 * GB;
        assert_eq!(found.len(), parts.len() + usize::from(has_helper), "{name}: {found:?}");
        let found = &found[usize::from(has_helper)..];
        let mut end = 0;
        for (n, ((p, v), (kind, label, wanted))) in found.iter().zip(plan.volumes()).zip(*parts).enumerate() {
            let name = format!("{name}-{n}");
            assert_eq!(p.offset..p.offset + p.len, *v, "{name}");
            assert!(p.offset >= end && (n == 0 && *kind != X || p.offset % MB == 0), "{name}: {p:?} after {end}");
            // The user gets what was asked for, and the last part everything that is left.
            assert!(if n + 1 < parts.len() { p.len == wanted / MB * MB } else { size - p.offset - p.len < 130 * MB }, "{name}: {p:?}");
            end = p.offset + p.len + if *kind == H && has_helper { 128 * MB } else { 0 };
            assert!(end <= size - 16_384 - u64::from(*sector), "{name}: {p:?} touches the table");
            if *kind == X {
                assert_eq!(p.content, Content::Other);
                let v = look(&dev, p.offset, p.len).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert!(v.label == *label && v.size > p.len / 100 * 96, "{name}: {v:?} of {}", p.len);
                let unit = match p.len { n if n <= 256 * MB => 4096, n if n <= 32 * GB => 32_768, _ => 131_072 };
                assert_eq!(v.unit, unit, "{name}: as Windows would do it");
                continue;
            }
            assert_eq!(p.content, if *kind == A { Content::Apfs } else { Content::HfsPlus }, "{name}");
            let data = Rng(n as u64).bytes(200_000);
            let fs = open_part(&disk, *sector, p, true);
            assert_eq!((s(&fs.volume_info().unwrap().label), fs.names("\\").len()), (label.to_string(), 0), "{name}");
            (0..20).for_each(|n| fs.put(&format!("\\Bild {n}.jpg"), &data[n * 1000..]));
            fs.unmount().unwrap();
            let fs = open_part(&disk, *sector, p, false);
            assert_fine(&fs, 20);
            assert!((0..20).all(|n| fs.get(&format!("\\Bild {n}.jpg")) == data[n * 1000..]), "{name}");
        }
        // Whatever happened to one of them, the others are still what they were.
        for (n, (p, (kind, ..))) in found.iter().zip(*parts).enumerate() {
            let list = match kind {
                Kind::ExFat => { look(&dev, p.offset, p.len).unwrap(); continue }
                Kind::HfsPlus => &hfs,
                Kind::Apfs => &apfs,
            };
            assert_fine(&open_part(&disk, *sector, p, false), 20);
            let (count, inside) = inside(&disk, p);
            list.lock().unwrap().push((format!("{name}-{n}"), count, inside));
        }
        if *sector == 512 {
            tables.lock().unwrap().push((name, disk.count(), disk.contents()));
        }
    });
    let [tables, hfs, apfs] = [tables, hfs, apfs].map(|m| m.into_inner().unwrap());
    std::thread::scope(|s| {
        s.spawn(|| sgdisk_all(&tables).unwrap_or_else(|e| panic!("{e}")));
        s.spawn(|| fsck_large(&hfs).unwrap_or_else(|e| panic!("{e}")));
        s.spawn(|| apfsck_all(&apfs, false).unwrap_or_else(|e| panic!("{e}")));
    });
}

#[test]
fn parts_that_do_not_fit() {
    const H: Kind = Kind::HfsPlus;
    const X: Kind = Kind::ExFat;
    let room = |size: u64, parts: &[(Kind, u64)]| places(size, 512, parts).map(|all| all.iter().map(|r| r.end - r.start).collect::<Vec<_>>());
    // One of them alone gets everything, and nobody has to know how much that is.
    assert_eq!(room(8 * GB, &[(X, 0)]), room(8 * GB, &[(X, 77 * TB)]));
    let two = room(8 * GB, &[(H, 3 * GB), (X, 0)]).unwrap();
    assert!(two[0] == 3 * GB && two[1] > 4 * GB + 600 * MB && two[1] < 5 * GB, "{two:?}");
    // Most of the rest is still enough, and a little more is not.
    let most = 8 * GB - 395 * MB;
    assert!(room(8 * GB, &[(H, most), (X, 0)]).is_some() && room(8 * GB, &[(H, most + 10 * MB), (X, 0)]).is_none());
    for bad in [&[][..], &[(H, 0), (X, 0)], &[(H, 61 * MB), (X, 0)], &[(H, 8 * GB), (X, 0)], &[(H, u64::MAX), (X, 0)], &[(X, 100 * MB); MOST_PARTS + 1]] {
        assert_eq!(room(8 * GB, bad), None, "{bad:?}");
    }
    assert!(room(8 * GB, &[(X, 100 * MB); MOST_PARTS]).is_some());
    assert_eq!((room(63 * MB, &[(X, 0)]), places(8 * GB, 520, &[(X, 0)])), (None, None));
    assert!(matches!(plan(8 * GB, 512, &several(&[(H, "a", 8 * GB), (X, "b", 0)])), Err(Error::NoSpace)));
    // A name that is not possible for one of them.
    for (names, is_long) in [(["a/b", "b"], false), (["a", "zwölf Zeichen"], true), (["a", "b?"], false)] {
        let r = plan(8 * GB, 512, &several(&[(H, names[0], GB), (X, names[1], 0)]));
        assert!(matches!(r, Err(Error::NameTooLong)) == is_long && r.is_err(), "{names:?}");
    }
}

/// The containers for other tests were accepted by several real Macs, so the same has to come out here.
#[test]
fn the_same_containers_as_in_other_tests() {
    use hfsplus::apfs::blocks::checksum;
    // Dates, numbers of the container and the volume, the name of the program, and numbers that objects get.
    let differs = |b: &[u8], at: usize| {
        let kind = u16::from_le_bytes([b[24], b[25]]);
        match kind {
            _ if at < 8 => true,
            1 => (72..88).contains(&at) || (1384..1392).contains(&at),
            13 => [64..72, 240..264, 272..312].iter().any(|r| r.contains(&at)),
            _ => false,
        }
    };
    for size in [64 * MB, 100 * MB, 128 * MB, 400 * MB, 1023 * MB] {
        let disk = empty_disk(size);
        set_up(&disk, 512, Kind::Apfs);
        let (count, ours) = volume_of(&disk, 512);
        let theirs = blank(count, &[volume("Größe 1")]).contents();
        let mut places: Vec<u64> = theirs.keys().chain(ours.keys()).copied().collect();
        places.sort_unstable();
        places.dedup();
        let mut others = Vec::new();
        for no in places {
            // Empty blocks are often left out.
            let nothing = Arc::new([0; SIZE]);
            let [a, b] = [&ours, &theirs].map(|all| all.get(&no).unwrap_or(&nothing).clone());
            // Bits have no checksum.
            assert_eq!(u64::from_le_bytes(a[..8].try_into().unwrap()) == checksum(&a[..]), u64::from_le_bytes(b[..8].try_into().unwrap()) == checksum(&b[..]));
            let wrong: Vec<usize> = (0..SIZE).filter(|&i| a[i] != b[i] && !differs(&b[..], i)).collect();
            if !wrong.is_empty() {
                others.push((no, u16::from_le_bytes([b[24], b[25]]), wrong));
            }
        }
        // The list of files has dates in it. The queue for the whole container has another number here, the one that a Mac gives it.
        others.retain(|(_, kind, wrong)| !(*kind == 2 && wrong.len() < 100));
        let known = |(_, kind, wrong): &(u64, u16, Vec<usize>)| match kind {
            5 => wrong.iter().all(|i| (248..256).contains(i)),
            12 => wrong.iter().all(|i| (40 + 3 * 40..40 + 4 * 40).contains(i)),
            _ => false,
        };
        assert!(others.iter().all(known), "{size}: {others:?}");
    }
}

/// Fills a disk with something that was there before.
fn used_before(size: u64, which: usize) -> Arc<Disk> {
    let disk = empty_disk(size);
    match which {
        // An older volume of the same kind or of the other one, with many changes.
        0 | 1 => {
            set_up(&disk, 512, KINDS[which]);
            let fs = open(&disk, 512, true);
            for n in 0..300 {
                fs.put(&format!("\\alt {n}"), &Rng(n).bytes(9000));
                if n % 10 == 0 { fs.flush(None).unwrap() }
            }
            fs.unmount().unwrap();
        }
        // Without a table, and with garbage at every place that could matter.
        _ => {
            let mut rng = Rng(5);
            for at in (0..40 * MB).chain(size - 40 * MB..size).chain(200 * MB..260 * MB).step_by(64 * 1024) {
                disk.write_at(at, &rng.bytes(8192)).unwrap();
            }
            disk.write_at(1024, &image("tiny")[1024..4096]).unwrap();
        }
    }
    disk
}

/// Nothing from earlier may shine through, and it must not be found again if the new list of files gets damaged.
#[test]
fn whatever_was_there_before() {
    let made = std::sync::Mutex::new(Vec::new());
    for_all(12, |i| {
        let (size, which, kind) = ([GB, 5 * GB][i % 2], i / 2 % 3, KINDS[i / 6]);
        let disk = used_before(size, which);
        set_up(&disk, 512, kind);
        let fs = open(&disk, 512, false);
        assert!(fs.names("\\").is_empty(), "{size} {which} {kind:?}");
        assert_fine(&fs, 0);
        drop(fs);
        let fs = open(&disk, 512, true);
        (0..100).for_each(|n| fs.put(&format!("\\neu {n}"), &[7; 5000]));
        fs.unmount().unwrap();
        assert_fine(&open(&disk, 512, false), 100);
        made.lock().unwrap().push((format!("{kind:?}-{size}-over-{which}"), 512, kind, disk));
    });
    judge(made.into_inner().unwrap());
}

/// Somebody pulls out the disk at any moment. Then it is as before, empty or done, and nothing in between.
#[test]
fn pulled_out_in_the_middle() {
    let both = [(Kind::HfsPlus, "Mac", GB), (Kind::ExFat, "Windows", 0)];
    for wanted in KINDS.map(|k| wanted(k, "Größe 1")).into_iter().chain([several(&both)]) {
        let disk = used_before(3 * GB, 0);
        let mut now = disk.contents();
        let before = scan(&*disk).unwrap();
        disk.start_log();
        set_up_as(&disk, 512, &wanted);
        let log = disk.take_log();
        let (mut empty, mut done) = (0, 0);
        assert!(log.len() > 40, "{}", log.len());
        for (i, op) in log.iter().enumerate() {
            let Op::Write(at, data) = op else { continue };
            blank_store(&mut now, *at, data);
            let after = scan(&*Disk::new(disk.count(), now.clone())).unwrap();
            if after.is_empty() {
                empty += 1;
            } else if i + 2 >= log.len() || after != before {
                done += 1;
                // The table is complete, and everything behind it was already there.
                let disk = Disk::new(disk.count(), now.clone());
                assert_eq!(after.len(), 1 + wanted.parts.len());
                for (p, w) in after[1..].iter().zip(&wanted.parts) {
                    match w.kind {
                        Kind::ExFat => assert_eq!(look(&*disk, p.offset, p.len).unwrap().label, "Windows"),
                        _ => assert_fine(&open_part(&disk, 512, p, false), 0),
                    }
                }
            }
            assert!(empty == 0 || !after.contains(&before[1]), "the old volume must not come back");
        }
        assert!(empty > log.len() / 2 && done >= 1, "{empty} {done}");
    }
}

fn blank_store(blocks: &mut Contents, at: u64, data: &[u8]) {
    support::blank::store(blocks, at, data);
}

/// Something is wrong with the disk.
struct Broken {
    disk: Arc<Disk>,
    /// Behind this place, everything is written somewhere else, as on sticks that claim to be larger.
    real: u64,
    writes_left: AtomicU64,
}

impl BlockDevice for Broken {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.disk.read_at(offset % self.real, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.writes_left.fetch_sub(1, Ordering::Relaxed) == 0 {
            return Err(io::Error::other("write error"));
        }
        self.disk.write_at(offset % self.real, buf)
    }
}

/// With the thirtieth write, somebody closes the lid of the computer.
struct Sleeping(Arc<Disk>, AtomicU64);

impl BlockDevice for Sleeping {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.1.fetch_add(1, Ordering::Relaxed) == 30 {
            self.0.sleep(None);
        }
        self.0.write_at(offset, buf)
    }
    fn time_asleep(&self) -> (std::time::Duration, std::time::Duration) {
        self.0.time_asleep()
    }
}

#[test]
fn disks_that_do_not_work() {
    for kind in KINDS {
        let make = |real: u64, writes: u64| Broken { disk: empty_disk(32 * GB), real, writes_left: AtomicU64::new(writes) };
        let run = |dev: &Broken, progress: &Progress| plan(dev.size(), 512, &wanted(kind, "Test")).unwrap().write(dev, progress);
        // It has only an eighth of what it says.
        assert!(matches!(run(&make(4 * GB, u64::MAX), &Progress::default()), Err(Ended::Forgetful)), "{kind:?}");
        for writes in [0, 3, 20, 40] {
            let dev = make(64 * GB, writes);
            assert!(matches!(run(&dev, &Progress::default()), Err(Ended::Failed(Error::Io(_)))), "{kind:?} {writes}");
            assert!(scan(&*dev.disk).unwrap().is_empty());
        }
        // Nobody wants it any more, before anything has happened.
        let (dev, progress) = (make(64 * GB, 0), Progress::default());
        progress.stop();
        assert!(matches!(run(&dev, &progress), Err(Ended::Stopped)));
        // The computer falls asleep in the middle of it.
        let asleep = Sleeping(empty_disk(4 * GB), AtomicU64::new(0));
        let r = plan(4 * GB, 512, &wanted(kind, "Test")).unwrap().write(&asleep, &Progress::default());
        assert!(matches!(r, Err(Ended::Failed(Error::Io(_)))) && scan(&*asleep.0).unwrap().is_empty());
        // The plan is for another disk.
        let other = plan(31 * GB, 512, &wanted(kind, "Test")).unwrap();
        assert!(matches!(other.write(&dev, &Progress::default()), Err(Ended::Failed(Error::Corrupt(_)))));
    }
    assert!(!is_possible(10 * MB, 512) && !is_possible(GB, 520) && is_possible(64 * MB, 4096));
    assert!(matches!(plan(10 * MB, 512, &wanted(Kind::Apfs, "Test")), Err(Error::Unsupported(_))));
}

#[test]
fn names_that_a_mac_accepts() {
    for kind in KINDS {
        for good in ["a", "Größe", "日本", "Fotos 2026", "a.b", &"x".repeat(255)] {
            assert!(check_label(kind, &w(good)).is_ok(), "{kind:?} {good}");
        }
        for bad in ["", "a/b", "a:b", ".", "..", &"x".repeat(256)] {
            assert!(check_label(kind, &w(bad)).is_err() && create::plan(GB, 512, &wanted(kind, bad)).is_err(), "{kind:?} {bad}");
        }
    }
    // Older Macs do not know this character, and nobody can say which Mac comes first.
    assert!(check_label(Kind::Apfs, &w("\u{1FAE0}")).is_err());
    assert!(check_label(Kind::Apfs, &[0xD800]).is_err());
}
