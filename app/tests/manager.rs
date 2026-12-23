//! Plugging in, ejecting, standby and unplugging, with disks in memory. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::disk::{Change, DiskInfo, Watch};
use hfsdrive::manager::{Manager, Source};
use hfsdrive::protocol::{Entry, Notice, Problem, Reply, Snapshot, State};
use hfsdrive::settings::Settings;
use hfsdrive::win::wide;
use hfsplus::device::{BlockDevice, SubDevice};
use hfsplus::partition::{Content, Partition, scan};
use hfsplus::volume::{ReadOnly, Volume};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::*;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};

type Listener = Box<dyn Fn(Change) -> bool + Send + Sync>;

/// A disk that can do everything a real one can do to us.
struct Fake {
    media: Mutex<Option<Arc<MemDevice>>>,
    external: bool,
    removable_media: bool,
    protected: AtomicBool,
    /// Windows still needs another part of the disk.
    busy: AtomicBool,
    switched_off: AtomicBool,
    listener: Mutex<Option<Listener>>,
}

impl Fake {
    fn new(data: Vec<u8>) -> Arc<Fake> {
        Fake::with(data, true, false)
    }
    fn with(data: Vec<u8>, external: bool, removable_media: bool) -> Arc<Fake> {
        Arc::new(Fake {
            media: Mutex::new(Some(MemDevice::new(data))),
            external,
            removable_media,
            protected: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            switched_off: AtomicBool::new(false),
            listener: Mutex::new(None),
        })
    }
    fn medium(&self) -> Arc<MemDevice> {
        self.media.lock().unwrap().clone().unwrap()
    }
    fn windows_asks(&self, c: Change) -> bool {
        (self.listener.lock().unwrap().as_ref().expect("somebody listens"))(c)
    }
    /// Waits until nothing is lost if the disk is pulled out. The disk must not have partitions.
    fn wait_until_closed(&self) {
        const PROPERLY_CLOSED: u8 = 1;
        let start = Instant::now();
        let mut attributes = [0; 4];
        while attributes[2] & PROPERLY_CLOSED == 0 {
            assert!(start.elapsed() < Duration::from_secs(5), "the volume is still open");
            std::thread::sleep(Duration::from_millis(50));
            self.medium().read_at(1024 + 4, &mut attributes).unwrap();
        }
    }
    /// Apple's opinion about every volume that this program can open.
    fn check(&self) {
        let data = self.medium().snapshot();
        let parts = scan(&*MemDevice::new(data.clone())).unwrap();
        let part = |p: &Partition| SubDevice::new(self.medium(), p.offset, p.len);
        let volumes = parts.iter().filter(|p| p.content.is_readable() && Volume::open(Arc::new(part(p)), false).is_ok());
        let images: Vec<_> = volumes
            .map(|p| (format!("partition-{}", p.index), data[p.offset as usize..(p.offset + p.len) as usize].to_vec()))
            .collect();
        fsck_all(&images).unwrap();
    }
}

struct Connection(Arc<Fake>);

impl Source for Connection {
    fn info(&self) -> DiskInfo {
        DiskInfo { name: "Fake Disk".into(), external: self.0.external, removable_media: self.0.removable_media }
    }
    fn open(&self, _write: bool) -> io::Result<Arc<dyn BlockDevice>> {
        match &*self.0.media.lock().unwrap() {
            Some(m) => Ok(m.clone()),
            None => Err(io::Error::from_raw_os_error(21)),
        }
    }
    fn has_media(&self) -> bool {
        self.0.media.lock().unwrap().is_some()
    }
    fn is_write_protected(&self) -> bool {
        self.0.protected.load(Ordering::Relaxed)
    }
    fn watch(&self, l: Listener) -> Option<Watch> {
        *self.0.listener.lock().unwrap() = Some(l);
        None
    }
    fn eject(&self) -> io::Result<()> {
        if self.0.busy.load(Ordering::Relaxed) {
            return Err(io::Error::other("busy"));
        }
        self.0.switched_off.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// A computer with its own memory for settings.
struct Computer {
    manager: Arc<Manager>,
    key: String,
}

impl Computer {
    fn new() -> Computer {
        static NEXT: Mutex<u32> = Mutex::new(0);
        let mut next = NEXT.lock().unwrap_or_else(|e| e.into_inner());
        let n = *next;
        *next += 1;
        let key = format!("Software\\HFS Drive Test {} {n}", std::process::id());
        let manager = Manager::new(Settings::new(HKEY_CURRENT_USER, &key), false);
        // Tests run at the same time, so each one gets its own three letters.
        let slot = std::env::var("HFS_TEST_SLOT").ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let taken = unsafe { GetLogicalDrives() };
        let free = (3..26).filter(|i| taken >> i & 1 == 0);
        let own = free.skip((slot + n) as usize * 3).take(3).fold(0, |m, i| m | 1 << i);
        assert_ne!(own, 0, "not enough free drive letters");
        manager.letters_of_user(!own);
        Computer { manager, key }
    }
    fn plug_in(&self, disk: &Arc<Fake>) {
        self.manager.add(format!("{:p}", Arc::as_ptr(disk)), Box::new(Connection(disk.clone())));
    }
    fn pull_out(&self, disk: &Arc<Fake>) {
        disk.medium().broken.store(true, Ordering::Relaxed);
        self.manager.remove(&format!("{:p}", Arc::as_ptr(disk)));
    }
    /// Waits until the drives look as expected.
    #[track_caller]
    fn wait(&self, what: &str, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let s = self.manager.board().snapshot();
            if ready(&s) {
                return s;
            }
            assert!(Instant::now() < end, "waiting for {what}: {s:#?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[track_caller]
    fn drives(&self, n: usize) -> Vec<Entry> {
        self.wait("drives", |s| s.entries.iter().filter(|e| e.letter.is_some()).count() == n).entries
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        self.manager.stop();
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.key).as_ptr()) };
    }
}

fn root(e: &Entry) -> PathBuf {
    format!("{}:\\", e.letter.expect("a drive letter")).into()
}

#[track_caller]
fn code<T: std::fmt::Debug>(r: io::Result<T>) -> i32 {
    r.unwrap_err().raw_os_error().unwrap()
}

const WRITE_PROTECT: i32 = 19;

#[test]
fn plugging_in_and_allowing_changes() {
    let mut apfs = vec![0u8; 65536];
    apfs[32..36].copy_from_slice(b"NXSB");
    let (a, b) = (image("journaled"), image("small512"));
    let mut broken = image("tiny");
    // The catalog is gone, but the header is still there.
    broken[8192..].fill(0xA5);
    let disk = Fake::new(gpt(512, &[(EFI, &[0; 65536]), (HFS, &a), (APFS, &apfs), (HFS, &b), (HFS, &broken)]));
    let pc = Computer::new();
    pc.plug_in(&disk);

    let s = pc.wait("all volumes", |s| s.entries.len() == 4 && matches!(s.entries[3].state, State::Failed(_)));
    let states: Vec<State> = s.entries.iter().map(|e| e.state).collect();
    let untouched = State::Ready(Some(ReadOnly::Requested));
    assert_eq!(states, [untouched, State::Unsupported(Content::Apfs), untouched, State::Failed(Problem::Damaged)]);
    let first = &s.entries[0];
    assert_eq!((first.label.as_str(), first.size, first.external, first.write), ("Test Mac", 64 << 20, true, false));
    assert_ne!(first.letter, s.entries[2].letter);

    // Nothing can be changed until the user allows it.
    let file = root(first).join("Neu.txt");
    assert_eq!(code(fs::write(&file, b"1")), WRITE_PROTECT);
    assert_eq!(pc.manager.set_write(&first.key, true, false, false), Reply::Done);
    let s = pc.wait("writing", |s| s.entries[0].state == State::Ready(None));
    assert_eq!((s.entries[0].letter, s.entries[0].write), (first.letter, true));
    assert_eq!(s.entries[2].state, untouched, "the other volume is not affected");
    fs::write(&file, b"1").unwrap();

    // Switching back with an open file needs the consent of the user.
    let open = fs::File::open(&file).unwrap();
    assert_eq!(pc.manager.set_write(&first.key, false, false, false), Reply::InUse(1));
    assert_eq!(pc.manager.set_write(&first.key, false, true, false), Reply::Done);
    drop(open);
    pc.wait("reading only", |s| s.entries[0].state == untouched);
    assert_eq!(fs::read(&file).unwrap(), b"1");
    assert_eq!(code(fs::write(&file, b"2")), WRITE_PROTECT);

    // Letter and permission are remembered.
    assert_eq!(pc.manager.set_write(&first.key, true, false, false), Reply::Done);
    let before = pc.drives(2);
    pc.manager.remove(&format!("{:p}", Arc::as_ptr(&disk)));
    pc.wait("empty list", |s| s.entries.is_empty());
    pc.plug_in(&disk);
    let after = pc.drives(2);
    for (a, b) in before.iter().zip(&after) {
        assert_eq!((a.letter, a.write, a.state), (b.letter, b.write, b.state));
        assert_ne!(a.key, b.key, "commands meant for the old connection must not reach the new one");
    }
    assert_eq!(pc.manager.eject(&before[0].key, false), Reply::Unknown);
    fs::write(&file, b"3").unwrap();
    pc.manager.stop();
    disk.check();
    assert!(pc.manager.board().snapshot().entries.is_empty());
}

#[test]
fn ejecting() {
    let disk = Fake::new(mbr(&[(0xAF, &image("journaled")), (0xAF, &image("small512"))]));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(2);
    assert_eq!(pc.manager.set_write(&e[0].key, true, false, false), Reply::Done);
    let path = root(&e[0]).join("Datei.bin");
    let mut file = fs::File::create(&path).unwrap();
    io::Write::write_all(&mut file, &[7; 100_000]).unwrap();

    // Windows asks as well, for example when the user clicks on its own symbol.
    assert!(!disk.windows_asks(Change::WantsToLeave));
    assert_eq!(pc.manager.eject(&e[1].key, false), Reply::InUse(1));
    drop(file);

    disk.busy.store(true, Ordering::Relaxed);
    assert_eq!(pc.manager.eject(&e[1].key, false), Reply::DoneStillConnected);
    let s = pc.manager.board().snapshot();
    assert!(s.entries.iter().all(|e| e.state == State::Ejected && e.letter.is_none()));
    assert!(!root(&e[0]).exists());
    disk.check();

    // Opened again.
    assert_eq!(pc.manager.open(&e[0].key), Reply::Done);
    let again = pc.drives(1);
    assert_eq!(again[0].letter, e[0].letter);
    assert_eq!(fs::read(&path).unwrap(), [7; 100_000]);

    // Windows asks to remove the disk, but some other program refuses in the end.
    assert!(disk.windows_asks(Change::WantsToLeave));
    pc.drives(0);
    assert!(disk.windows_asks(Change::Stays));
    pc.drives(1);

    disk.busy.store(false, Ordering::Relaxed);
    assert_eq!(pc.manager.eject(&e[0].key, false), Reply::Done);
    assert!(disk.switched_off.load(Ordering::Relaxed));
    disk.check();
}

#[test]
fn standby() {
    let disk = Fake::new(image("journaled"));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    let r = root(&e);
    fs::write(r.join("vorher.txt"), b"vorher").unwrap();
    let mut open = fs::File::create(r.join("offen.txt")).unwrap();
    io::Write::write_all(&mut open, b"erster Teil, ").unwrap();

    pc.manager.fall_asleep(Duration::from_secs(10));
    // Everything has to be on disk now, and nothing may be written until the computer is awake.
    let asleep = disk.medium().snapshot();
    let writer = std::thread::spawn({
        let p = r.join("nachher.txt");
        move || fs::write(p, b"nachher")
    });
    std::thread::sleep(Duration::from_millis(700));
    assert!(!writer.is_finished());
    assert!(asleep == disk.medium().snapshot());
    pc.manager.wake_up();
    writer.join().unwrap().unwrap();
    fsck("asleep", asleep);
    io::Write::write_all(&mut open, b"zweiter Teil").unwrap();
    drop(open);
    assert_eq!(fs::read(r.join("offen.txt")).unwrap(), b"erster Teil, zweiter Teil");

    // The same again, but this time the disk was used on a Mac in the meantime.
    pc.manager.fall_asleep(Duration::from_secs(10));
    let (dev, mac) = mount(disk.medium().snapshot(), true);
    mac.rm("\\vorher.txt");
    mac.put("\\vom Mac.txt", b"vom Mac");
    mac.unmount().unwrap();
    disk.medium().replace(dev.snapshot());
    pc.manager.wake_up();
    pc.wait("the drive", |s| s.entries.iter().all(|e| e.state == State::Ready(None)) && r.join("vom Mac.txt").exists());
    assert_eq!(fs::read(r.join("vom Mac.txt")).unwrap(), b"vom Mac");
    assert!(!r.join("vorher.txt").exists());
    fs::write(r.join("danach.txt"), b"danach").unwrap();
    pc.manager.stop();
    disk.check();
    assert!(pc.manager.board().snapshot().notices.is_empty());
}

#[test]
fn a_disk_that_does_not_come_back_from_standby() {
    let disk = Fake::new(image("journaled"));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    let file = root(&e).join("a.txt");
    fs::write(&file, b"a").unwrap();
    pc.manager.fall_asleep(Duration::from_secs(10));
    let writer = std::thread::spawn(move || fs::write(file, b"b"));
    std::thread::sleep(Duration::from_millis(300));
    pc.pull_out(&disk);
    pc.wait("empty list", |s| s.entries.is_empty());
    assert!(writer.join().unwrap().is_err());
}

#[test]
fn pulling_out_the_disk() {
    let pc = Computer::new();
    let disk = Fake::new(image("journaled"));
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    let r = root(&e);

    // Everything is finished soon, then no harm is done and nobody needs to hear about it.
    fs::write(r.join("a.txt"), b"a").unwrap();
    disk.wait_until_closed();
    pc.pull_out(&disk);
    let s = pc.wait("empty list", |s| s.entries.is_empty());
    assert_eq!(s.notices, []);
    assert!(!r.exists());
    disk.check();

    // In the middle of writing.
    disk.medium().broken.store(false, Ordering::Relaxed);
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    fs::write(root(&e).join("b.txt"), vec![1; 1_000_000]).unwrap();
    pc.pull_out(&disk);
    let s = pc.wait("notice", |s| !s.notices.is_empty() && s.entries.is_empty());
    assert_eq!(s.notices, [(1, Notice::Unplugged, "Test Mac".to_string())]);

    // The drive is fine again after plugging it back in, and so are the older files.
    disk.medium().broken.store(false, Ordering::Relaxed);
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    assert_eq!(e.state, State::Ready(None));
    assert_eq!(fs::read(root(&e).join("a.txt")).unwrap(), b"a");
    pc.manager.stop();
    disk.check();
}

#[test]
fn a_card_reader() {
    let disk = Fake::with(image("journaled"), true, true);
    let card = disk.media.lock().unwrap().take();
    let pc = Computer::new();
    pc.plug_in(&disk);
    std::thread::sleep(Duration::from_millis(500));
    assert!(pc.manager.board().snapshot().entries.is_empty());
    *disk.media.lock().unwrap() = card;
    let e = pc.drives(1).remove(0);

    // The switch on the card is stronger than the setting.
    disk.protected.store(true, Ordering::Relaxed);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    let s = pc.manager.board().snapshot();
    assert_eq!((s.entries[0].write, s.entries[0].locked), (true, true));
    assert_eq!(code(fs::write(root(&e).join("x"), b"x")), WRITE_PROTECT);

    // Ejecting does not switch off the reader.
    assert_eq!(pc.manager.eject(&e.key, false), Reply::Done);
    assert!(!disk.switched_off.load(Ordering::Relaxed));

    // Another card.
    *disk.media.lock().unwrap() = None;
    pc.wait("empty list", |s| s.entries.is_empty());
    *disk.media.lock().unwrap() = Some(MemDevice::new(image("small512")));
    let other = pc.drives(1).remove(0);
    assert_ne!(other.size, e.size);
}

#[test]
fn internal_disks_need_an_administrator() {
    let disk = Fake::with(image("journaled"), false, false);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::NeedsAdmin);
    assert_eq!(pc.manager.set_write(&e.key, true, false, true), Reply::Done);
    assert_eq!(pc.manager.set_write(&e.key, false, false, false), Reply::Done);
    assert_eq!(pc.manager.eject(&e.key, false), Reply::Done);
    assert!(!disk.switched_off.load(Ordering::Relaxed), "an internal disk is not switched off");
}
