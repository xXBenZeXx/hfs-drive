//! The computer can fall asleep at any time, and before it is awake again, somebody can use the drive on
//! a Mac. Whatever a program wanted to write has no place there any more.
mod support;
use hfsplus::Result;
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::BlockDevice;
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::blank::*;
use support::check::check;
use support::work::volume_in;
use support::*;

/// A drive with one volume in either format.
enum Drive {
    Hfs(Arc<MemDevice>),
    Apfs(Arc<Disk>),
}

/// With and without a journal, and with small blocks, where everything goes through the same memory.
const ALL: [&str; 5] = ["apfs", "encrypted", "journaled", "plain", "small512"];
const SMALL: [&str; 5] = ["apfs", "encrypted", "tiny", "tinyx", "small512"];

impl Drive {
    fn new(kind: &str) -> Drive {
        match kind {
            "apfs" => Drive::Apfs(blank(16_000, &[volume("Mac")])),
            "encrypted" => Drive::Apfs(blank(16_000, &[Wanted { password: Some(PASSWORD), ..volume("Mac") }])),
            _ => Drive::Hfs(MemDevice::new(image(kind))),
        }
    }
    fn dev(&self) -> Arc<dyn BlockDevice> {
        match self {
            Drive::Hfs(d) => d.clone(),
            Drive::Apfs(d) => d.clone(),
        }
    }
    fn open(&self) -> FileSystem {
        let fs = self.open_on(self.dev());
        assert_eq!(fs.read_only(), None);
        fs
    }
    fn open_on(&self, dev: Arc<dyn BlockDevice>) -> FileSystem {
        match self {
            Drive::Hfs(_) => FileSystem::open_volume(dev, true).unwrap(),
            Drive::Apfs(_) => {
                let part = &scan(&*dev).unwrap()[0];
                volume_in(&Container::open(dev.clone(), part).unwrap(), 0, true)
            }
        }
    }
    /// Another drive with the same contents.
    fn copy(&self) -> Drive {
        match self {
            Drive::Hfs(d) => Drive::Hfs(MemDevice::new(d.snapshot())),
            Drive::Apfs(d) => Drive::Apfs(Disk::new(d.count(), d.contents())),
        }
    }
    fn is_like(&self, other: &Drive) -> bool {
        match (self, other) {
            (Drive::Hfs(a), Drive::Hfs(b)) => a.snapshot() == b.snapshot(),
            (Drive::Apfs(a), Drive::Apfs(b)) => a.contents() == b.contents(),
            _ => false,
        }
    }
    /// What a Mac would make of it.
    fn used_on_a_mac(&self) -> Drive {
        let mac = self.copy();
        let fs = mac.open_on(mac.dev());
        if fs.read_only().is_none() {
            for name in fs.names("\\") {
                if !fs.lookup(&w(&format!("\\{name}"))).unwrap().folder {
                    fs.rm(&format!("\\{name}"));
                }
            }
            for i in 0..8 {
                fs.put(&format!("\\Mac {i}"), &vec![0xA0 + i; 150_000]);
            }
            fs.unmount().unwrap();
        } else if let Drive::Hfs(d) = &mac {
            // Without a journal, only a Mac can repair it, and that is not for free either.
            d.write_at(1024 + 71, &[d.snapshot()[1024 + 71].wrapping_add(1)]).unwrap();
        }
        mac
    }
    fn sleep(&self, new: Option<&Drive>) {
        match (self, new) {
            (Drive::Hfs(d), None) => d.sleep(None),
            (Drive::Apfs(d), None) => d.sleep(None),
            (Drive::Hfs(d), Some(Drive::Hfs(n))) => d.sleep(Some(n.snapshot())),
            (Drive::Apfs(d), Some(Drive::Apfs(n))) => d.sleep(Some(n.contents())),
            _ => unreachable!(),
        }
    }
    /// Apple's checker needs a while to start, so it gets everything at the end.
    fn judge(&self, what: &str, later: &mut Vec<(String, Vec<u8>)>) {
        match self {
            Drive::Hfs(d) => later.push((what.replace(' ', "-"), d.snapshot())),
            Drive::Apfs(d) => _ = check(d.count(), &d.contents()).unwrap_or_else(|e| panic!("{what}: {e}")),
        }
    }
    fn bytes_written(&self, f: impl FnOnce()) -> usize {
        let count = |log: Vec<Op>| log.iter().map(|op| if let Op::Write(_, b) = op { b.len() } else { 0 }).sum();
        match self {
            Drive::Hfs(d) => (d.start_log(), f(), count(d.take_log())).2,
            Drive::Apfs(d) => (d.start_log(), f(), count(d.take_log())).2,
        }
    }
}

const PIECE: usize = 64 * 1024;

/// Copies a large file again and again. The size comes first, as Explorer does it. Returns what has to be
/// in the file.
fn copy_a_large_file(fs: &FileSystem, rounds: &AtomicUsize, stop: &AtomicBool) -> Result<Vec<u8>> {
    let mut wanted = vec![0; 40 * PIECE];
    let (h, _) = fs.create(&w("\\groß"), false, &Basics::default())?;
    fs.set_size(&h, wanted.len() as u64)?;
    while !stop.load(Ordering::Relaxed) {
        let round = rounds.fetch_add(1, Ordering::Relaxed);
        let at = round % 40 * PIECE;
        wanted[at..at + PIECE].fill((round % 250) as u8 + 1);
        fs.write(&h, Some(at as u64), &wanted[at..at + PIECE], false)?;
    }
    fs.close(h)?;
    Ok(wanted)
}

fn many_small_files(fs: &FileSystem, rounds: &AtomicUsize, stop: &AtomicBool) -> Result<()> {
    fs.close(fs.create(&w("\\Ordner"), true, &Basics::default())?.0)?;
    while !stop.load(Ordering::Relaxed) {
        let i = rounds.load(Ordering::Relaxed);
        let (h, _) = fs.create(&w(&format!("\\Ordner\\{i}")), false, &Basics::default())?;
        fs.write(&h, None, &[i as u8; 3000], false)?;
        fs.close(h)?;
        if i >= 20 {
            fs.delete(&w(&format!("\\Ordner\\{}", i - 20)))?;
        }
        rounds.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Files that are longer than what was written to them. Closing them takes a while.
fn many_gaps(fs: &FileSystem, rounds: &AtomicUsize, stop: &AtomicBool) -> Result<()> {
    while !stop.load(Ordering::Relaxed) {
        let (h, _) = fs.create(&w("\\Lücke"), false, &Basics::default())?;
        fs.write(&h, None, b"Anfang", false)?;
        fs.set_size(&h, 3_000_000)?;
        fs.close(h)?;
        let (h, _) = fs.open(&w("\\Lücke"))?;
        fs.write(&h, Some(3_400_000), b"Ende", false)?;
        fs.close(h)?;
        fs.delete(&w("\\Lücke"))?;
        rounds.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Ends the programs if a test fails. Otherwise it would wait for them forever.
struct Rescue<'a>(&'a FileSystem, &'a AtomicBool);

impl Drop for Rescue<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.1.store(true, Ordering::Relaxed);
            self.0.give_up();
        }
    }
}

/// Several programs are busy, the computer sleeps, and then they go on. Or the drive was used elsewhere,
/// and not a single byte may be written any more.
fn programs_in_the_middle_of_something(kind: &str, is_used: bool, later: &mut Vec<(String, Vec<u8>)>) {
    let drive = Drive::new(kind);
    let fs = drive.open();
    fs.put("\\alt", &[1; 100_000]);
    let (stop, rounds) = (AtomicBool::new(false), [const { AtomicUsize::new(0) }; 3]);
    let start = Instant::now();
    let wait_for = |more: usize| {
        let before = rounds.each_ref().map(|r| r.load(Ordering::Relaxed));
        while rounds.iter().zip(before).any(|(r, b)| r.load(Ordering::Relaxed) < b + more) {
            assert!(start.elapsed() < Duration::from_secs(60), "{kind}: nothing moves");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let result = std::thread::scope(|s| {
        let _rescue = Rescue(&fs, &stop);
        let copying = s.spawn(|| copy_a_large_file(&fs, &rounds[0], &stop));
        let others = [s.spawn(|| many_small_files(&fs, &rounds[1], &stop)), s.spawn(|| many_gaps(&fs, &rounds[2], &stop))];
        for i in 0..3 {
            wait_for(3);
            fs.fall_asleep().unwrap();
            let asleep = drive.copy();
            asleep.judge(&format!("{kind} asleep {i}"), later);
            std::thread::sleep(Duration::from_millis(30));
            // Windows may ask twice.
            fs.fall_asleep().unwrap();
            fs.tick().unwrap();
            assert!(drive.is_like(&asleep), "{kind}: something was written");
            if is_used {
                break;
            }
            drive.sleep(None);
            assert!(fs.wake_up().unwrap() && fs.wake_up().unwrap(), "{kind}");
        }
        let mac = is_used.then(|| drive.used_on_a_mac());
        if let Some(mac) = &mac {
            drive.sleep(Some(mac));
            std::thread::sleep(Duration::from_millis(10));
            assert!(!fs.wake_up().unwrap(), "{kind}");
        } else {
            wait_for(3);
            stop.store(true, Ordering::Relaxed);
        }
        let copied = copying.join().unwrap();
        for o in others {
            assert_eq!(o.join().unwrap().is_err(), is_used, "{kind}");
        }
        (copied, mac)
    });
    match result {
        (Ok(wanted), None) => {
            fs.unmount().unwrap();
            drop(fs);
            drive.judge(&format!("{kind} afterwards"), later);
            let fs = drive.open();
            assert!(fs.get("\\groß") == wanted && fs.get("\\alt") == [1; 100_000], "{kind}");
        }
        (Err(_), Some(mac)) => {
            assert_eq!(fs.read_only(), Some(ReadOnly::WriteFailed));
            assert!(fs.flush(None).is_err() && fs.unmount().is_err());
            fs.give_up();
            drop(fs);
            assert!(drive.is_like(&mac), "{kind}: something was written after a Mac had used the drive");
            assert_eq!(drive.open().get("\\Mac 7"), vec![0xA7; 150_000]);
        }
        (copied, _) => panic!("{kind}: {:?}", copied.map(|c| c.len())),
    }
}

#[test]
fn a_nap_in_the_middle_of_a_copy() {
    let mut later = Vec::new();
    ALL.iter().for_each(|kind| programs_in_the_middle_of_something(kind, false, &mut later));
    fsck_all(&later).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn a_mac_uses_the_drive_in_the_middle_of_a_copy() {
    let mut later = Vec::new();
    ALL.iter().for_each(|kind| programs_in_the_middle_of_something(kind, true, &mut later));
    fsck_all(&later).unwrap_or_else(|e| panic!("{e}"));
}

/// Falls asleep right behind one of its writes, without telling anybody.
struct Sleepy {
    drive: Arc<Drive>,
    dev: Arc<dyn BlockDevice>,
    left: AtomicI64,
    is_used: bool,
    mac: Mutex<Option<Drive>>,
}

impl BlockDevice for Sleepy {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn sector_size(&self) -> u32 {
        self.dev.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.dev.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.dev.write_at(offset, buf)?;
        if self.left.fetch_sub(1, Ordering::Relaxed) == 1 {
            let mac = self.is_used.then(|| self.drive.used_on_a_mac());
            self.drive.sleep(mac.as_ref());
            *self.mac.lock().unwrap() = mac;
        }
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.dev.flush()
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.dev.time_asleep()
    }
}

/// Windows does not always wait until everything is saved, so it can happen behind any of the writes.
#[test]
fn asleep_in_the_middle_of_saving() {
    let work = |fs: &FileSystem| -> Vec<Result<()>> {
        let create = |name: &str, data: &[u8]| -> Result<()> {
            let (h, _) = fs.create(&w(name), false, &Basics::default())?;
            let r = fs.set_size(&h, data.len() as u64 + 5000).and_then(|_| fs.write(&h, Some(0), data, false));
            fs.close(h).and(r.map(|_| ()))
        };
        vec![
            create("\\eins", &[1; 200_000]),
            fs.flush(None),
            fs.rename(&w("\\alt"), &w("\\neu"), false),
            create("\\zwei", &[2; 30_000]),
            fs.delete(&w("\\eins")),
            fs.flush(None),
            create("\\drei", &[3; 90_000]),
            fs.unmount(),
        ]
    };
    let mut later = Vec::new();
    for kind in SMALL {
        for is_used in [false, true] {
            for n in 1.. {
                let drive = Arc::new(Drive::new(kind));
                let first = drive.open();
                first.put("\\alt", b"alt");
                first.unmount().unwrap();
                drop(first);
                let dev = Arc::new(Sleepy { drive: drive.clone(), dev: drive.dev(), left: AtomicI64::new(n), is_used, mac: Mutex::default() });
                let fs = drive.open_on(dev.clone());
                let results = work(&fs);
                if dev.left.load(Ordering::Relaxed) > 0 {
                    assert!(n > 10, "{kind}: too few writes");
                    break;
                }
                assert_eq!(fs.wake_up().unwrap(), !is_used, "{kind}, write {n}: {results:?}");
                if let Some(mac) = &*dev.mac.lock().unwrap() {
                    fs.unmount().unwrap_err();
                    assert!(drive.is_like(mac), "{kind}, write {n}");
                    continue;
                }
                assert!(results.iter().all(|r| r.is_ok()), "{kind}, write {n}: {results:?}");
                drop(fs);
                drive.judge(&format!("{kind} write {n}"), &mut later);
                let fs = drive.open();
                assert_eq!(fs.get("\\zwei"), [vec![2; 30_000], vec![0; 5000]].concat(), "{kind}, write {n}");
                assert_eq!(fs.names("\\").len(), 3);
            }
        }
    }
    fsck_all(&later).unwrap_or_else(|e| panic!("{e}"));
}

/// Needs a while for every write.
struct Slow {
    dev: Arc<dyn BlockDevice>,
    running: AtomicI64,
    started: AtomicBool,
}

impl BlockDevice for Slow {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn sector_size(&self) -> u32 {
        self.dev.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.dev.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.running.fetch_add(1, Ordering::Relaxed);
        self.started.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(10));
        let r = self.dev.write_at(offset, buf);
        self.running.fetch_sub(1, Ordering::Relaxed);
        r
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.dev.time_asleep()
    }
}

#[test]
fn what_is_just_being_written_still_arrives() {
    for kind in ALL {
        let drive = Drive::new(kind);
        let dev = Arc::new(Slow { dev: drive.dev(), running: AtomicI64::new(0), started: AtomicBool::new(false) });
        let fs = drive.open_on(dev.clone());
        let (h, _) = fs.create(&w("\\a"), false, &Basics::default()).unwrap();
        fs.set_size(&h, 2_000_000).unwrap();
        fs.flush(None).unwrap();
        dev.started.store(false, Ordering::Relaxed);
        std::thread::scope(|s| {
            let _rescue = Rescue(&fs, &AtomicBool::new(false));
            let writing = s.spawn(|| fs.write(&h, Some(0), &[1; 2_000_000], false).map(|_| ()));
            while !dev.started.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            fs.fall_asleep().unwrap();
            assert_eq!(dev.running.load(Ordering::Relaxed), 0, "{kind}");
            let asleep = drive.copy();
            std::thread::sleep(Duration::from_millis(50));
            assert!(drive.is_like(&asleep), "{kind}");
            drive.sleep(None);
            assert!(fs.wake_up().unwrap());
            writing.join().unwrap().unwrap();
        });
        fs.close(h).unwrap();
        fs.unmount().unwrap();
        drop(fs);
        assert!(drive.open().get("\\a") == [1; 2_000_000], "{kind}");
    }
    // It is the same if something else could not be saved a moment ago.
    let drive = Drive::new("journaled");
    let dev = Arc::new(Slow { dev: drive.dev(), running: AtomicI64::new(0), started: AtomicBool::new(false) });
    let fs = drive.open_on(dev.clone());
    let (h, _) = fs.create(&w("\\a"), false, &Basics::default()).unwrap();
    fs.set_size(&h, 2_000_000).unwrap();
    fs.flush(None).unwrap();
    dev.started.store(false, Ordering::Relaxed);
    std::thread::scope(|s| {
        let _rescue = Rescue(&fs, &AtomicBool::new(false));
        s.spawn(|| fs.write(&h, Some(0), &[1; 2_000_000], false).map(|_| ()));
        while !dev.started.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
        fs.give_up();
        assert!(fs.fall_asleep().is_err());
        assert_eq!(dev.running.load(Ordering::Relaxed), 0);
        assert!(!fs.wake_up().unwrap());
    });
}

/// Nothing of what was read before the sleep may be mixed with what is there now.
#[test]
fn reading_after_a_mac_has_used_the_drive() {
    for kind in ALL {
        let drive = Drive::new(kind);
        let fs = drive.open();
        fs.put("\\Bild", &[5; 1_000_000]);
        fs.flush(None).unwrap();
        let h = fs.at("\\Bild");
        let mut buf = vec![0; 1000];
        drive.sleep(None);
        assert_eq!(fs.read(&h, 500_000, &mut buf).unwrap(), 1000);
        assert!(buf == [5; 1000]);
        drive.sleep(Some(&drive.used_on_a_mac()));
        assert!(fs.read(&h, 500_000, &mut buf).is_err(), "{kind}");
        assert!(!fs.wake_up().unwrap());
        assert!(fs.read(&h, 500_000, &mut buf).is_err(), "{kind}");
        let _ = fs.close(h);
    }
}

/// Two volumes in one container, and only one of them can be changed. The other one has to know that this is not
/// the work of a Mac.
#[test]
fn next_to_a_volume_that_changes() {
    for nth in [None, Some(0), Some(1)] {
        next_to_each_other(nth);
    }
}

fn next_to_each_other(encrypted: Option<usize>) {
    let mut volumes = [volume("Lesen"), volume("Schreiben")];
    if let Some(nth) = encrypted {
        volumes[nth].password = Some(PASSWORD);
    }
    let disk = blank(4000, &volumes);
    let part = &scan(&*disk).unwrap()[0];
    let first = Container::open(disk.clone(), part).unwrap();
    let reading = volume_in(&first, 0, false);
    let writing = volume_in(&Container::open_beside(disk.clone(), part, Some(&first)).unwrap(), 1, true);
    for i in 0..5 {
        writing.put(&format!("\\{i}"), &[i; 50_000]);
        writing.fall_asleep().unwrap();
        disk.sleep(None);
        // It does not matter who is the first.
        if i % 2 == 0 {
            assert!(reading.wake_up().unwrap() && writing.wake_up().unwrap());
        } else {
            assert!(reading.names("\\").is_empty());
            assert!(writing.wake_up().unwrap() && !reading.is_outdated());
        }
    }
    writing.fall_asleep().unwrap();
    let mac = Disk::new(disk.count(), disk.contents());
    let on_mac = volume_in(&Container::open(mac.clone(), part).unwrap(), 0, true);
    on_mac.put("\\vom Mac", b"neu");
    on_mac.unmount().unwrap();
    disk.sleep(Some(mac.contents()));
    assert!(!reading.wake_up().unwrap() && writing.is_outdated() && !writing.wake_up().unwrap());
    // What is known now is of no use for anybody else.
    let again = volume_in(&Container::open_beside(disk.clone(), part, Some(&first)).unwrap(), 0, true);
    assert!(again.wake_up().unwrap());
    assert_eq!(again.names("\\"), ["vom Mac"]);
}

/// A gap in a file can take longer than Windows waits. It has to be filled some other time.
#[test]
fn long_gaps_can_wait() {
    for kind in ALL {
        let drive = Drive::new(kind);
        let fs = drive.open();
        let (h, _) = fs.create(&w("\\Lücke"), false, &Basics::default()).unwrap();
        fs.write(&h, None, b"Anfang", false).unwrap();
        fs.set_size(&h, 12_000_000).unwrap();
        let written = drive.bytes_written(|| fs.fall_asleep().unwrap());
        assert!(written < 1_000_000, "{kind}: {written} bytes");
        // Whoever pulls out the drive now has to hear that something is missing.
        assert!(fs.is_unfinished(), "{kind}");
        let size = |d: &Drive| d.open().lookup(&w("\\Lücke")).unwrap().size;
        assert_eq!(size(&drive.copy()), 6, "{kind}");
        drive.sleep(None);
        assert!(fs.wake_up().unwrap());
        assert_eq!(fs.info(&h).size, 12_000_000);
        fs.close(h).unwrap();
        fs.unmount().unwrap();
        assert!(!fs.is_unfinished(), "{kind}");
        drop(fs);
        assert_eq!(size(&drive), 12_000_000, "{kind}");
        let found = drive.open().get("\\Lücke");
        assert!(found.starts_with(b"Anfang") && found[6..].iter().all(|&b| b == 0));
    }
}

/// A disk needs some time until it turns again. Until then, everybody has to be patient.
#[test]
fn a_disk_that_does_not_answer_yet() {
    for kind in ALL {
        let drive = Drive::new(kind);
        let fs = drive.open();
        fs.put("\\a", b"a");
        fs.fall_asleep().unwrap();
        drive.sleep(None);
        let broken = match &drive {
            Drive::Hfs(d) => &d.broken,
            Drive::Apfs(d) => &d.broken,
        };
        std::thread::scope(|s| {
            let _rescue = Rescue(&fs, &AtomicBool::new(false));
            let program = s.spawn(|| fs.put("\\b", b"b"));
            broken.store(true, Ordering::Relaxed);
            for _ in 0..3 {
                assert!(fs.wake_up().is_err());
            }
            std::thread::sleep(Duration::from_millis(20));
            assert!(!program.is_finished());
            broken.store(false, Ordering::Relaxed);
            assert!(fs.wake_up().unwrap());
            program.join().unwrap();
        });
        assert_eq!((fs.get("\\a"), fs.get("\\b")), (b"a".to_vec(), b"b".to_vec()));
        fs.unmount().unwrap();
    }
}
