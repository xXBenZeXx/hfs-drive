//! Plugging in, ejecting, standby and unplugging, with disks in memory. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::disk::{Change, DiskInfo, Watch};
use hfsdrive::health::Health;
use hfsdrive::manager::{Erase, Manager, Source};
use hfsdrive::pipe;
use hfsdrive::protocol::{CheckEnd, DiskEntry, Entry, Fitness, Notice, Part, Password, Problem, Reply, Request, Setup, SetupEnd, Snapshot, State};
use hfsdrive::settings::Settings;
use hfsdrive::win::{self, wide};
use hfsplus::check::{Problem as Error, Report};
use hfsplus::create::Kind;
use hfsplus::device::{BlockDevice, SubDevice};
use hfsplus::partition::{Content, Partition, scan};
use hfsplus::volume::{ReadOnly, Volume};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};
use support::corestorage::{self, Plan};
use support::crypt::Encryption;
use support::damage::{self, Failing, Photos};
use support::blank::{Contents, PASSWORD, SIZE, Wanted, blank, store, volume};
use support::work::volume_in;
use support::*;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};

type Listener = dyn Fn(Change) -> bool + Send + Sync;

/// A disk that can do everything a real one can do to us.
struct Fake {
    media: Mutex<Option<Arc<MemDevice>>>,
    external: bool,
    removable_media: bool,
    protected: AtomicBool,
    /// Windows still needs another part of the disk.
    busy: AtomicBool,
    switched_off: AtomicBool,
    /// Another program uses something on it.
    in_use: AtomicBool,
    /// Every write takes a moment.
    slow: AtomicBool,
    /// How often somebody has put in another card.
    changes: AtomicU32,
    health: Mutex<Option<Health>>,
    listener: Mutex<Option<Arc<Listener>>>,
    /// Volumes for which Windows was asked to take back useless letters, for every time.
    useless_letters: Mutex<Vec<Vec<(u64, u64)>>>,
    /// Places of new volumes for which Windows was asked about a letter.
    asked: Mutex<Vec<Vec<u64>>>,
    /// Letters that nobody may have at that moment.
    reserved: AtomicU32,
    /// Windows shows another part of the disk.
    is_shared: AtomicBool,
    /// Everybody who ever wanted to know when somebody locks that part.
    locks: Mutex<Vec<Arc<Listener>>>,
    /// So many have something open on that part.
    keepers: AtomicU32,
    /// Somebody is about to lock that part.
    is_being_locked: AtomicBool,
    /// The program was still busy with closing its own volumes, but the other part could be locked already.
    was_too_early: AtomicBool,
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
            in_use: AtomicBool::new(false),
            slow: AtomicBool::new(false),
            changes: AtomicU32::new(1),
            health: Mutex::default(),
            listener: Mutex::new(None),
            useless_letters: Mutex::default(),
            asked: Mutex::default(),
            reserved: AtomicU32::new(0),
            is_shared: AtomicBool::new(false),
            locks: Mutex::default(),
            keepers: AtomicU32::new(0),
            is_being_locked: AtomicBool::new(false),
            was_too_early: AtomicBool::new(false),
        })
    }
    fn medium(&self) -> Arc<MemDevice> {
        self.media.lock().unwrap().clone().unwrap()
    }
    fn windows_asks(&self, c: Change) -> bool {
        // The disk has to be able to get another listener during the call.
        let listener = self.listener.lock().unwrap().clone().expect("somebody listens");
        listener(c)
    }
    /// Somebody wants to lock the part that Windows shows. Windows waits until everybody knows it, and then looks whether it is in use.
    fn lock_other_part(&self) -> bool {
        let listener = |n: usize| self.locks.lock().unwrap().get(n).cloned();
        self.is_being_locked.store(true, Ordering::Relaxed);
        // There can be a new one meanwhile.
        (0..).map_while(listener).for_each(|l| assert!(l(Change::Locks)));
        self.is_being_locked.store(false, Ordering::Relaxed);
        assert!(!self.was_too_early.load(Ordering::Relaxed), "Windows does not wait for ever");
        self.keepers.load(Ordering::Relaxed) == 0
    }
    /// The same, but it is the program itself. Then it cannot wait for its own answer, and it must not be the one that uses it.
    fn lock_by_itself(&self) {
        let start = Instant::now();
        assert!(self.lock_other_part(), "it is in its own way");
        assert!(start.elapsed() < Duration::from_secs(1), "it waits for itself");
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

struct Keeper(Arc<Fake>);

impl Drop for Keeper {
    fn drop(&mut self) {
        self.0.keepers.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Source for Connection {
    fn info(&self) -> DiskInfo {
        let (external, removable_media) = (self.0.external, self.0.removable_media);
        DiskInfo { name: "Fake Disk".into(), external, removable_media, erasable: external, ..DiskInfo::default() }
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
    fn watch(&self, l: Box<Listener>) -> Option<Watch> {
        *self.0.listener.lock().unwrap() = Some(l.into());
        None
    }
    fn eject(&self) -> io::Result<()> {
        if self.0.busy.load(Ordering::Relaxed) {
            return Err(io::Error::other("busy"));
        }
        self.0.switched_off.store(true, Ordering::Relaxed);
        Ok(())
    }
    fn eject_medium(&self) -> io::Result<()> {
        if self.0.is_shared.load(Ordering::Relaxed) {
            self.0.lock_by_itself();
            if self.0.busy.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::ResourceBusy.into());
            }
            *self.0.media.lock().unwrap() = None;
        }
        Ok(())
    }
    fn keep_in_use(&self) -> Option<Box<dyn Send>> {
        self.0.keepers.fetch_add(1, Ordering::Relaxed);
        Some(Box::new(Keeper(self.0.clone())))
    }
    fn watch_locks(&self, l: Arc<Listener>) -> Vec<Watch> {
        self.0.locks.lock().unwrap().extend(self.0.is_shared.load(Ordering::Relaxed).then_some(l));
        Vec::new()
    }
    fn remove_useless_letters(&self, volumes: &[(u64, u64)]) -> bool {
        self.0.useless_letters.lock().unwrap().push(volumes.to_vec());
        false
    }
    fn volumes(&self) -> io::Result<Vec<(Option<char>, String)>> {
        // Somebody asks this after closing everything.
        if self.0.is_being_locked.load(Ordering::Relaxed) && self.0.keepers.load(Ordering::Relaxed) == 0 {
            self.0.was_too_early.store(true, Ordering::Relaxed);
        }
        Ok(vec![(Some('Q'), "Windows".into()), (None, "EFI".into())])
    }
    /// Windows calls them Q, R and so on. While it does that, nobody else may take a letter for something on the disk.
    fn new_letters(&self, starts: &[u64]) -> Vec<Option<char>> {
        assert_eq!(unsafe { GetLogicalDrives() } & self.0.reserved.load(Ordering::Relaxed), 0);
        self.0.asked.lock().unwrap().push(starts.to_vec());
        ('Q'..).zip(starts).map(|(l, _)| Some(l)).collect()
    }
    fn media_changes(&self) -> u32 {
        self.0.changes.load(Ordering::Relaxed)
    }
    fn health(&self) -> Option<Health> {
        *self.0.health.lock().unwrap()
    }
    fn begin_erase(&self) -> io::Result<Box<dyn Erase>> {
        self.0.lock_by_itself();
        if self.0.in_use.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        Ok(Box::new(Slow(self.open(true)?, self.0.slow.load(Ordering::Relaxed))))
    }
}

struct Slow(Arc<dyn BlockDevice>, bool);

impl BlockDevice for Slow {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn sector_size(&self) -> u32 {
        self.0.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.1 {
            std::thread::sleep(Duration::from_millis(40));
        }
        self.0.write_at(offset, buf)
    }
}

impl Erase for Slow {
    fn device(&self) -> &dyn BlockDevice {
        self
    }
    fn finish(self: Box<Self>) {}
}

/// Drive letters for tests that run at the same time. Each one gets three, or has to wait.
static LETTERS: Mutex<Option<Vec<u32>>> = Mutex::new(None);
static LETTERS_BACK: Condvar = Condvar::new();

fn take_letters() -> u32 {
    let mut pool = LETTERS.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let letters = pool.get_or_insert_with(|| {
            let taken = unsafe { GetLogicalDrives() };
            let free: Vec<u32> = (3..26).filter(|i| taken >> i & 1 == 0).collect();
            assert!(free.len() >= 3, "not enough free drive letters");
            free.chunks_exact(3).map(|c| c.iter().fold(0, |m, i| m | 1 << i)).collect()
        });
        match letters.pop() {
            Some(own) => return own,
            None => pool = LETTERS_BACK.wait(pool).unwrap_or_else(|e| e.into_inner()),
        }
    }
}

/// A computer with its own memory for settings.
struct Computer {
    manager: Arc<Manager>,
    key: String,
    letters: u32,
}

impl Computer {
    fn new() -> Computer {
        let letters = take_letters();
        let key = format!("Software\\HFS Drive Test {} {letters}", std::process::id());
        let manager = Manager::new(Settings::new(HKEY_CURRENT_USER, &key), false);
        manager.letters_of_user(!letters);
        Computer { manager, key, letters }
    }
    fn plug_in(&self, disk: &Arc<Fake>) {
        self.manager.add(format!("{:p}", Arc::as_ptr(disk)), Box::new(Connection(disk.clone())));
    }
    fn pull_out(&self, disk: &Arc<Fake>) {
        disk.medium().broken.store(true, Ordering::Relaxed);
        self.manager.remove(&format!("{:p}", Arc::as_ptr(disk)));
    }
    /// The computer wakes up, but Windows does not take the disk for the same one. For everybody who still
    /// has it open, it is gone for good, and then there is a new one with the same name.
    fn find_again(&self, disk: &Arc<Fake>) {
        let before = disk.medium();
        before.sleep(None);
        before.broken.store(true, Ordering::Relaxed);
        *disk.media.lock().unwrap() = None;
        self.manager.wake_up();
        std::thread::sleep(Duration::from_millis(300));
        *disk.media.lock().unwrap() = Some(MemDevice::new(before.snapshot()));
        std::thread::sleep(Duration::from_millis(700));
        self.manager.remove(&format!("{:p}", Arc::as_ptr(disk)));
        self.plug_in(disk);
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
        LETTERS.lock().unwrap_or_else(|e| e.into_inner()).as_mut().unwrap().push(self.letters);
        LETTERS_BACK.notify_one();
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
    let (a, b) = (image("journaled"), image("small512"));
    let mut broken = image("tiny");
    // The catalog is gone, but the header is still there.
    broken[8192..].fill(0xA5);
    let parts: [(_, &[u8]); 5] = [(EFI, &[0; 65536]), (HFS, &a), (APPLE_RAID, &[0; 65536]), (HFS, &b), (HFS, &broken)];
    let disk = Fake::new(gpt(512, &parts));
    let pc = Computer::new();
    pc.plug_in(&disk);

    // The damaged one is the last.
    let all = |s: &Snapshot| s.entries.len() == 4 && matches!(s.entries[3].state, State::Failed(_));
    let s = pc.wait("all volumes", all);
    let states: Vec<State> = s.entries.iter().map(|e| e.state).collect();
    let untouched = State::Ready(Some(ReadOnly::Requested));
    assert_eq!(states, [untouched, State::Unsupported(Content::AppleRaid), untouched, State::Failed(Problem::Damaged)]);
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
    let after = pc.wait("all volumes again", all).entries;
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
fn apfs_with_several_volumes() {
    let volume = |name: &str, change: fn(&mut apfs::Volume)| {
        let mut v = apfs::Volume::new(name);
        v.file("/Name.txt", name.as_bytes());
        change(&mut v);
        v
    };
    let mut container = apfs::Container::with(3000, vec![
        volume("Macintosh HD - Data", |v| v.role = apfs::DATA),
        volume("Preboot", |v| v.role = apfs::PREBOOT),
        volume("Geheim", |v| v.encryption = Some(Encryption::with(&["Passwort"]))),
        volume("Fotos", |_| {}),
    ]);
    let mut broken = vec![0u8; 65536];
    broken[32..36].copy_from_slice(b"NXSB");
    let with = |c: &apfs::Container| gpt(512, &[(EFI, &[0; 65536]), (APFS, &c.disk), (APFS, &broken)]);
    let disk = Fake::new(with(&container));
    let pc = Computer::new();
    pc.plug_in(&disk);

    // Every volume has its own letter. Those that only macOS needs are not shown.
    let s = pc.wait("all volumes", |s| s.entries.len() == 4 && matches!(s.entries[3].state, State::Failed(_)));
    let shown: Vec<_> = s.entries.iter().map(|e| (e.label.as_str(), e.state, e.letter.is_some())).collect();
    let (ready, special) = (State::Ready(Some(ReadOnly::Apfs)), State::Ready(Some(ReadOnly::ApfsSpecial)));
    assert_eq!(shown, [
        ("Macintosh HD - Data", special, true),
        ("Geheim", State::Encrypted, false),
        ("Fotos", ready, true),
        ("Fake Disk", State::Failed(Problem::Damaged), false),
    ]);
    let (data, photos) = (&s.entries[0], &s.entries[2]);
    assert_ne!(data.letter, photos.letter);
    assert_eq!((photos.size, photos.external, photos.write), (3000 * 4096, true, false));
    for e in [data, photos] {
        assert_eq!(fs::read(root(e).join("Name.txt")).unwrap(), e.label.as_bytes());
        assert_eq!(code(fs::write(root(e).join("neu"), b"x")), WRITE_PROTECT);
    }

    // The disk belongs to a Mac, so nothing on it is changed. The wish to write is not even remembered.
    for (e, i) in [(data, 0), (photos, 2)] {
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
        let now = pc.manager.board().snapshot();
        assert_eq!((now.entries[i].write, now.entries[i].state), (false, special));
    }

    // Used on a Mac while the computer was asleep.
    pc.manager.fall_asleep(Duration::from_secs(10));
    container.volumes[3].file("/vom Mac.txt", b"vom Mac");
    container.commit();
    disk.medium().replace(with(&container));
    pc.manager.wake_up();
    let new = root(photos).join("vom Mac.txt");
    pc.wait("the new file", |_| new.exists());
    assert_eq!(fs::read(&new).unwrap(), b"vom Mac");

    // All volumes of a disk go together, and each one gets its letter back.
    assert_eq!(pc.manager.eject(&data.key, false), Reply::Done);
    assert!(disk.switched_off.load(Ordering::Relaxed));
    let only_here = 2;
    assert_eq!(Arc::strong_count(&disk.medium()), only_here, "something still uses the disk");
    assert!(pc.manager.board().snapshot().entries.iter().all(|e| e.letter.is_none()));
    pc.pull_out(&disk);
    pc.wait("empty list", |s| s.entries.is_empty());
    disk.medium().broken.store(false, Ordering::Relaxed);
    pc.plug_in(&disk);
    let again = pc.drives(2);
    assert_eq!((again[0].letter, again[2].letter), (data.letter, photos.letter));
    pc.manager.stop();
    assert!(disk.medium().snapshot() == with(&container), "nothing may be written");
}

const APFS_BLOCKS: usize = 12_000;

/// A disk with an APFS container and empty volumes.
fn with_apfs(volumes: &[&'static str]) -> Arc<Fake> {
    with_volumes(&volumes.iter().map(|v| volume(v)).collect::<Vec<_>>())
}

fn with_volumes(wanted: &[Wanted]) -> Arc<Fake> {
    let mut bytes = vec![0; APFS_BLOCKS * SIZE];
    for (no, b) in blank(APFS_BLOCKS as u64, wanted).contents() {
        bytes[no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]);
    }
    Fake::new(gpt(512, &[(EFI, &[0; 65536]), (APFS, &bytes)]))
}

fn apfs_in_order(disk: &Fake) {
    let data = disk.medium().snapshot();
    let part = scan(&*disk.medium()).unwrap().into_iter().find(|p| p.content == Content::Apfs).unwrap();
    let mut contents = Contents::new();
    store(&mut contents, 0, &data[part.offset as usize..(part.offset + part.len) as usize]);
    check::check(part.len / SIZE as u64, &contents).unwrap_or_else(|e| panic!("{e}"));
}

/// The volumes of a container share their space, no matter which of them can be changed.
#[test]
fn changing_apfs() {
    let disk = with_apfs(&["Fotos", "Musik"]);
    let in_order = || apfs_in_order(&disk);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let both = pc.drives(2);
    let untouched = State::Ready(Some(ReadOnly::Apfs));
    assert_eq!(both.iter().map(|e| (e.label.as_str(), e.state, e.write, e.apfs)).collect::<Vec<_>>(), [
        ("Fotos", untouched, false, true),
        ("Musik", untouched, false, true),
    ]);
    let [photos, music] = [root(&both[0]), root(&both[1])];
    assert_eq!(code(fs::write(photos.join("a"), b"x")), WRITE_PROTECT);

    assert_eq!(pc.manager.set_write(&both[0].key, true, false, false), Reply::Done);
    let s = pc.manager.board().snapshot();
    assert_eq!((s.entries[0].state, s.entries[0].write, s.entries[0].letter), (State::Ready(None), true, both[0].letter));
    assert_eq!((s.entries[1].state, s.entries[1].write), (untouched, false), "the other volume is not affected");
    let data = Rng(8).bytes(3_000_000);
    fs::create_dir_all(photos.join("2026\\Weihnachten")).unwrap();
    fs::write(photos.join("2026\\Weihnachten\\Baum.jpg"), &data).unwrap();
    fs::write(photos.join("weg"), b"weg").unwrap();
    fs::remove_file(photos.join("weg")).unwrap();
    assert_eq!(code(fs::write(music.join("a"), b"x")), WRITE_PROTECT);

    // Now both of them, while the first one is in use.
    let mut open = fs::File::create(photos.join("offen")).unwrap();
    assert_eq!(pc.manager.set_write(&both[1].key, true, false, false), Reply::Done);
    std::io::Write::write_all(&mut open, b"noch da").unwrap();
    fs::write(music.join("Lied.mp3"), &data[..1_000_000]).unwrap();
    drop(open);
    fs::copy(music.join("Lied.mp3"), photos.join("Lied.mp3")).unwrap();
    // Everything is on the disk a moment later, even without ejecting.
    let start = Instant::now();
    let is_there = |name: &str| {
        let parts = scan(&*disk.medium()).unwrap();
        let c = hfsplus::any::Container::open(disk.medium(), parts.iter().find(|p| p.content == Content::Apfs).unwrap()).unwrap();
        c.open_volume(0, None, false).unwrap().lookup(&w(name)).is_ok_and(|i| i.size == 1_000_000)
    };
    while !is_there("\\Lied.mp3") {
        assert!(start.elapsed() < Duration::from_secs(8), "the changes are not on the disk");
        std::thread::sleep(Duration::from_millis(100));
    }

    pc.manager.fall_asleep(Duration::from_secs(10));
    in_order();
    pc.manager.wake_up();
    fs::rename(photos.join("Lied.mp3"), photos.join("2026\\Lied.mp3")).unwrap();

    // Only one of them stops, and the other one goes on.
    assert_eq!(pc.manager.set_write(&both[0].key, false, false, false), Reply::Done);
    assert_eq!(code(fs::write(photos.join("a"), b"x")), WRITE_PROTECT);
    fs::write(music.join("b"), b"b").unwrap();
    assert_eq!(pc.manager.set_write(&both[0].key, true, false, false), Reply::Done);
    fs::write(photos.join("c"), b"c").unwrap();
    assert_eq!(pc.manager.eject(&both[0].key, false), Reply::Done);
    in_order();

    // The permission is remembered.
    for e in &both {
        assert_eq!(pc.manager.open(&e.key), Reply::Done);
    }
    let again = pc.drives(2);
    assert!(again.iter().all(|e| e.write && e.state == State::Ready(None)));
    assert_eq!(fs::read(photos.join("2026\\Weihnachten\\Baum.jpg")).unwrap(), data);
    assert_eq!(fs::read(photos.join("2026\\Lied.mp3")).unwrap(), data[..1_000_000]);
    assert_eq!((fs::read(photos.join("offen")).unwrap(), fs::read(music.join("b")).unwrap()), (b"noch da".to_vec(), b"b".to_vec()));

    // A Mac has used the drive while the computer was asleep. Nothing in memory is right any more.
    pc.manager.fall_asleep(Duration::from_secs(10));
    {
        let parts = scan(&*disk.medium()).unwrap();
        let c = hfsplus::any::Container::open(disk.medium(), parts.iter().find(|p| p.content == Content::Apfs).unwrap()).unwrap();
        let mac = c.open_volume(1, None, true).unwrap();
        mac.put("\\vom Mac", b"neu");
        mac.unmount().unwrap();
    }
    pc.manager.wake_up();
    pc.wait("the new file", |_| music.join("vom Mac").exists());
    fs::write(photos.join("danach"), b"1").unwrap();
    fs::write(music.join("danach"), b"2").unwrap();
    pc.manager.stop();
    in_order();
}

fn password(text: &str) -> Password {
    Password::new(text.into())
}

#[test]
fn an_encrypted_volume() {
    let mut secret = apfs::Volume::new("Geheim");
    let mut encryption = Encryption::with(&["richtig", "auch richtig"]);
    encryption.hint = "wie immer".into();
    secret.encryption = Some(encryption);
    secret.file("/a.txt", b"geheim");
    let mut other = apfs::Volume::new("Offen");
    other.file("/a.txt", b"offen");
    let mut container = apfs::Container::with(1000, vec![secret, other]);
    let disk = Fake::new(gpt(512, &[(APFS, &container.disk)]));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let locked = pc.drives(1);
    let e = &locked[0];
    assert_eq!((e.label.as_str(), e.state, e.letter, e.hint.as_str()), ("Geheim", State::Encrypted, None, "wie immer"));
    assert_eq!((locked[1].label.as_str(), locked[1].hint.as_str()), ("Offen", ""));

    assert_eq!(pc.manager.unlock(&e.key, password("falsch")), Reply::WrongPassword);
    assert_eq!(pc.manager.unlock("9.9", password("richtig")), Reply::Unknown);
    assert_eq!(pc.manager.board().snapshot().entries, locked);
    assert_eq!(pc.manager.unlock(&e.key, password("auch richtig")), Reply::Done);
    let open = pc.drives(2).remove(0);
    assert_eq!(open.state, State::Ready(Some(ReadOnly::ApfsSpecial)));
    let file = root(&open).join("a.txt");
    assert_eq!(fs::read(&file).unwrap(), b"geheim");
    assert_eq!(code(fs::write(&file, b"x")), WRITE_PROTECT);
    // Asking for something that is already open does no harm.
    assert_eq!(pc.manager.unlock(&e.key, password("falsch")), Reply::Done);

    // It stays open if it was used on a Mac while the computer was asleep, and if Windows wanted
    // to remove the disk, but does not do it in the end.
    pc.manager.fall_asleep(Duration::from_secs(10));
    container.volumes[0].file("/b.txt", b"neu");
    container.commit();
    disk.medium().replace(gpt(512, &[(APFS, &container.disk)]));
    pc.manager.wake_up();
    let new = file.with_file_name("b.txt");
    pc.wait("the new file", |_| new.exists());
    assert!(disk.windows_asks(Change::WantsToLeave));
    pc.drives(0);
    assert!(disk.windows_asks(Change::Stays));
    pc.drives(2);
    assert_eq!(fs::read(&file).unwrap(), b"geheim");

    // After ejecting, the password is needed again.
    assert_eq!(pc.manager.eject(&e.key, false), Reply::Done);
    assert_eq!(pc.manager.open(&e.key), Reply::Done);
    assert_eq!(pc.manager.board().snapshot().entries[0].state, State::Encrypted);
    assert_eq!(pc.manager.unlock(&e.key, password("richtig")), Reply::Done);
    let s = pc.manager.board().snapshot();
    assert_eq!((s.entries[0].letter, s.entries[0].state), (open.letter, open.state));
    pc.pull_out(&disk);
    pc.wait("empty list", |s| s.entries.is_empty());
    disk.medium().broken.store(false, Ordering::Relaxed);
    pc.plug_in(&disk);
    assert_eq!(pc.drives(1)[0].state, State::Encrypted);
    pc.manager.stop();
    assert!(disk.medium().snapshot() == gpt(512, &[(APFS, &container.disk)]), "nothing may be written");
}

/// The way Macs did it before there was APFS. Such a volume can also be changed.
#[test]
fn an_encrypted_hfs_volume() {
    let encrypted = |contents: &[u8]| {
        let mut e = Encryption::with(&["richtig", "auch richtig"]);
        e.hint = "wie immer".into();
        Plan::new(contents, Some(e)).build()
    };
    let with = |d: &corestorage::Partition| gpt(512, &[(EFI, &[0; 65536]), (CORE_STORAGE, &d.bytes())]);
    let drive = encrypted(&image("small512"));
    let disk = Fake::new(with(&drive));
    let now = || {
        let data = disk.medium().snapshot();
        let p = scan(&*MemDevice::new(data.clone())).unwrap().remove(1);
        data[p.offset as usize..][..p.len as usize].to_vec()
    };
    let pc = Computer::new();
    pc.plug_in(&disk);
    let is_locked = |s: &Snapshot| s.entries.len() == 1 && s.entries[0].state == State::Encrypted;
    let e = pc.wait("the volume", is_locked).entries.remove(0);
    assert_eq!((e.label.as_str(), e.letter, e.hint.as_str()), ("Alt & <sicher>", None, "wie immer"));
    assert_eq!(pc.manager.unlock(&e.key, password("falsch")), Reply::WrongPassword);
    assert_eq!(pc.manager.unlock(&e.key, password("auch richtig")), Reply::Done);
    let open = pc.drives(1).remove(0);
    assert_eq!((open.label.as_str(), open.state), ("Tiny Blocks", State::Ready(Some(ReadOnly::Requested))));
    let file = root(&open).join("Neu.txt");
    assert_eq!(code(fs::write(&file, b"x")), WRITE_PROTECT);

    // Allowing changes does not need the password again.
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    pc.wait("writing", |s| s.entries[0].state == State::Ready(None));
    fs::write(&file, vec![7; 100_000]).unwrap();

    // Used on a Mac while the computer was asleep.
    pc.manager.fall_asleep(Duration::from_secs(10));
    let (dev, mac) = mount(drive.open(&now()), true);
    assert_eq!(mac.get("\\Neu.txt"), vec![7; 100_000]);
    mac.put("\\vom Mac", b"neu");
    mac.unmount().unwrap();
    disk.medium().replace(with(&encrypted(&dev.snapshot())));
    pc.manager.wake_up();
    let new = file.with_file_name("vom Mac");
    pc.wait("the new file", |_| new.exists());
    fs::write(&new, b"von Windows").unwrap();

    // Next time, the password is needed again, but the permission to write is still there.
    assert_eq!(pc.manager.eject(&e.key, false), Reply::Done);
    pc.pull_out(&disk);
    pc.wait("empty list", |s| s.entries.is_empty());
    disk.medium().broken.store(false, Ordering::Relaxed);
    pc.plug_in(&disk);
    let key = pc.wait("the volume", is_locked).entries.remove(0).key;
    assert_eq!(pc.manager.unlock(&key, password("richtig")), Reply::Done);
    let again = pc.drives(1).remove(0);
    assert_eq!((again.letter, again.state), (open.letter, State::Ready(None)));
    assert_eq!(fs::read(&new).unwrap(), b"von Windows");
    pc.manager.stop();
    assert!(drive.is_untouched(&now()), "only the contents may change");
    fsck("ejected", drive.open(&now()));
}

/// A disk that never answers.
struct Stuck(Arc<(Mutex<bool>, Condvar)>);

impl Source for Stuck {
    fn info(&self) -> DiskInfo {
        DiskInfo { name: "Broken Disk".into(), external: true, ..DiskInfo::default() }
    }
    fn open(&self, _write: bool) -> io::Result<Arc<dyn BlockDevice>> {
        let (over, changed) = &*self.0;
        drop(changed.wait_while(over.lock().unwrap(), |over| !*over).unwrap());
        Err(io::Error::from_raw_os_error(23))
    }
}

/// Everything the service adds to a report about an error. It is meant to be passed on.
#[test]
fn facts_for_a_report() {
    let (dev, fs) = mount(image("small512"), true);
    fs.set_label(&w("Familie Muster")).unwrap();
    fs.put("\\Steuer.pdf", b"streng geheim");
    fs.unmount().unwrap();
    let mut e = Encryption::with(&["Minka"]);
    e.hint = "Name der Katze".into();
    let drive = Plan { name: "Privat", ..Plan::new(&dev.snapshot(), Some(e)) }.build();
    let disk = Fake::new(gpt(512, &[(EFI, &[0; 65536]), (CORE_STORAGE, &drive.bytes()), (HFS, &[0xA5; 65536])]));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let s = pc.wait("both volumes", |s| s.entries.len() == 2 && matches!(s.entries[1].state, State::Failed(_)));
    let check = |lines: &[String], expected: &[&str]| {
        let text = lines.join("\n");
        for word in ["Muster", "Steuer", "Minka", "Katze", "Privat", "streng"] {
            assert!(!text.contains(word), "{word}: {text}");
        }
        for e in expected {
            assert!(text.contains(e), "{e} is missing: {text}");
        }
    };
    let patience = Duration::from_secs(20);
    check(&pc.manager.describe(patience), &[
        "disk 1: Fake Disk, external\n", " bytes in sectors of 512\n", "CoreStorage", "needs a password",
        "first sector: 0000, types EE 00 00 00, mark 55AA, then \"EFI PART\"",
        "1.2.0: Encrypted, letter -, writing is allowed: false, 0 open files",
        "1.3: Failed(Damaged)", "does not open: the volume is damaged: no HFS+ volume header (signature A5A5, version 42405)",
    ]);
    assert_eq!(pc.manager.unlock(&s.entries[0].key, password("Minka")), Reply::Done);
    let open = pc.drives(1).remove(0);
    let file = fs::File::open(root(&open).join("Steuer.pdf")).unwrap();
    let state = format!("1.2.0: Ready(Some(Requested)), letter {}, writing is allowed: false, 1 open files", open.letter.unwrap());
    check(&pc.manager.describe(patience), &["volume 0: header: signature 482B", &state]);
    drop(file);

    // One that does not answer must not hold up the others.
    let over = Arc::new((Mutex::new(false), Condvar::new()));
    pc.manager.add("stuck".into(), Box::new(Stuck(over.clone())));
    let start = Instant::now();
    check(&pc.manager.describe(Duration::from_millis(1500)), &["disk 1: Fake Disk", "disk 2: no answer ("]);
    assert!(start.elapsed() < Duration::from_secs(5));
    *over.0.lock().unwrap() = true;
    over.1.notify_all();
    check(&pc.manager.describe(patience), &["disk 2: Broken Disk, external\n  cannot be opened: "]);

    // The same through the connection to the other programs.
    let pipe = format!("\\\\.\\pipe\\HfsDriveTest-describe-{}", std::process::id());
    let (server, name) = (pc.manager.clone(), pipe.clone());
    std::thread::spawn(move || pipe::serve(server, &name));
    let lines = (0..50).find_map(|_| pipe::describe(&pipe).map_err(|_| std::thread::sleep(Duration::from_millis(50))).ok());
    check(&lines.expect("an answer"), &["disk 1: Fake Disk, external\n", &state.replace("1 open", "0 open"), "disk 2: Broken Disk"]);
}

/// The startup disk of a Mac can have two volumes with the same passwords.
#[test]
fn encrypted_volumes_that_belong_together() {
    let volume = |name: &str, passwords: &[&str]| {
        let mut v = apfs::Volume::new(name);
        v.encryption = Some(Encryption::with(passwords));
        v
    };
    let volumes = vec![volume("Fremd", &["c"]), volume("System", &["a", "b"]), volume("Daten", &["b", "a"])];
    let one = apfs::Container::with(1000, volumes).disk;
    let other = apfs::Container::with(300, vec![volume("Anderer Container", &["a"])]).disk;
    let pc = Computer::new();
    pc.plug_in(&Fake::new(gpt(512, &[(APFS, &one), (APFS, &other)])));
    let s = pc.wait("all volumes", |s| s.entries.len() == 4 && s.entries.iter().all(|e| e.state == State::Encrypted));
    assert_eq!(pc.manager.unlock(&s.entries[2].key, password("c")), Reply::WrongPassword);
    assert!(pc.manager.board().snapshot().entries.iter().all(|e| e.state == State::Encrypted));
    assert_eq!(pc.manager.unlock(&s.entries[2].key, password("a")), Reply::Done);
    let open: Vec<_> = pc.manager.board().snapshot().entries.iter().map(|e| e.letter.is_some()).collect();
    assert_eq!(open, [false, true, true, false]);
}

/// The whole way, as the programs of the user go it.
#[test]
fn a_password_through_the_pipe() {
    let mut v = apfs::Volume::new("Geheim");
    v.encryption = Some(Encryption::with(&["Grüße\tan \"alle\"!"]));
    let pc = Computer::new();
    pc.plug_in(&Fake::new(apfs::Container::with(300, vec![v]).disk));
    pc.wait("the volume", |s| s.entries.len() == 1 && s.entries[0].state == State::Encrypted);
    let name = format!("\\\\.\\pipe\\HfsDriveTest{}", std::process::id());
    std::thread::spawn({
        let (manager, name) = (pc.manager.clone(), name.clone());
        move || pipe::serve(manager, &name)
    });
    let start = Instant::now();
    let e = loop {
        match pipe::list(&name) {
            Ok(s) => break s.entries[0].clone(),
            Err(e) => assert!(start.elapsed() < Duration::from_secs(5), "{e}"),
        }
    };
    let ask = |text: &str| pipe::ask(&name, &Request::Unlock { key: e.key.clone(), password: password(text) }).unwrap();
    assert_eq!(ask(&"日".repeat(255)), Reply::WrongPassword);
    assert_eq!(ask("Grüße\tan \"alle\"!"), Reply::Done);
    assert_eq!(pipe::list(&name).unwrap().entries[0].state, State::Ready(Some(ReadOnly::ApfsSpecial)));
}

/// Windows gives a new volume a letter, and this program must neither take it away nor write to
/// the volume.
#[test]
fn formatting_the_disk_in_windows() {
    let (mac, apfs) = (image("journaled"), apfs::Container::with(300, vec![apfs::Volume::new("APFS")]).disk);
    let parts: [(u8, &[u8]); 2] = [(0xAF, &mac), (0xAF, &apfs)];
    let disk = Fake::new(mbr(&parts));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(2);
    assert_eq!(pc.manager.set_write(&e[0].key, true, false, false), Reply::Done);
    let file = root(&e[0]).join("a.txt");
    fs::write(&file, b"a").unwrap();
    assert_eq!(pc.manager.set_write(&e[0].key, false, false, false), Reply::Done);
    assert_eq!(pc.manager.set_write(&e[0].key, true, false, false), Reply::Done);
    let places: Vec<(u64, u64)> = scan(&*disk.medium()).unwrap().iter().map(|p| (p.offset, p.len)).collect();
    // Another drive with a letter appears, like the new volume would. Then the disk is looked at.
    let another_letter = || {
        let other = Fake::new(image("small512"));
        let looks = || disk.useless_letters.lock().unwrap().len();
        // That happens once per second, unless there is nothing left on the disk.
        let wait_for_look = |before: usize| {
            let end = Instant::now() + Duration::from_secs(10);
            while looks() == before && !pc.manager.board().snapshot().entries.is_empty() {
                assert!(Instant::now() < end, "the disk was not looked at");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let before = looks();
        pc.plug_in(&other);
        wait_for_look(before);
        let before = looks();
        pc.pull_out(&other);
        // The next drive can get the same letter. Nobody would notice that before the disk was looked at without it.
        wait_for_look(before);
        disk.useless_letters.lock().unwrap().last().unwrap().clone()
    };

    // Another partition behind the others does not matter.
    let mac = disk.medium().snapshot()[places[0].0 as usize..][..mac.len()].to_vec();
    disk.medium().replace(mbr(&[(0xAF, &mac), (0xAF, &apfs), (0x07, &[0; 65536])]));
    assert_eq!(another_letter(), places);
    assert_eq!(fs::read(&file).unwrap(), b"a");

    // The first one now belongs to Windows. What was in it is still there, as after a quick format.
    let formatted = mbr(&[(0x07, &mac), (0xAF, &apfs)]);
    disk.medium().replace(formatted.clone());
    assert_eq!(another_letter(), places[1..]);
    let s = pc.wait("one drive", |s| s.entries.len() == 1);
    assert_eq!((s.entries[0].label.as_str(), s.entries[0].letter), ("APFS", e[1].letter));
    assert!(!root(&e[0]).exists());

    // The type is still the same, but the contents are not.
    disk.medium().replace(mbr(&[(0x07, &mac), (0xAF, &[0; 300 * 4096])]));
    assert_eq!(another_letter(), []);
    pc.wait("empty list", |s| s.entries.is_empty());
    assert_eq!(s.notices, []);
    pc.manager.stop();
    assert!(disk.medium().snapshot()[..2048 * 512 + mac.len()] == formatted[..2048 * 512 + mac.len()]);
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
    // Nobody may say that it can be unplugged now.
    assert!(s.entries.iter().all(|e| e.state == State::StillConnected && e.letter.is_none()));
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

    assert!(pc.manager.fall_asleep(Duration::from_secs(10)));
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

/// The format from before 1998. Files can be copied from it, and there is nothing to allow.
#[test]
fn old_hfs() {
    use std::os::windows::fs::MetadataExt;
    let disk = Fake::new(image("old"));
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    let state = State::Ready(Some(ReadOnly::OldFormat));
    assert_eq!((e.label.as_str(), e.state, e.write, e.size, e.apfs), ("untitled", state, false, 1_638_400, false));
    let r = root(&e);
    assert_eq!(fs::read_dir(&r).unwrap().count(), 18);
    assert_eq!(fs::read_dir(r.join("Folder\\Inside")).unwrap().count(), 120);
    // Byte k of file i is made of these two numbers.
    let content = |i: usize, len: usize| (0..len).map(|k| (31 * i + 7 * k + k / 251) as u8).collect::<Vec<_>>();
    assert!(fs::read(r.join("In many pieces")).unwrap() == content(8, 150_000));
    assert!(fs::read(r.join("grüße äöü.TXT")).unwrap() == content(6, 40));
    assert!(fs::read(r.join("Folder\\Inside\\Number 99")).unwrap() == content(99, 495));
    let copy = std::env::temp_dir().join(format!("hfsdrive-old-{}", std::process::id()));
    fs::copy(r.join("Size 5000"), &copy).unwrap();
    assert!(fs::read(&copy).unwrap() == content(5, 5000));
    fs::remove_file(copy).unwrap();
    let hidden = |name: &str| fs::metadata(r.join(name)).unwrap().file_attributes() & 3;
    assert_eq!((hidden("Size 1"), hidden("Size 511"), hidden("Size 512")), (2, 1, 0));
    // The clock on the wall showed 14:34 on December 26, 2026, wherever that was.
    let day = 24 * 60 * 60 * 10_000_000;
    let created = fs::metadata(r.join("Size 1")).unwrap().creation_time();
    let wall = 13_442_716_800 * 10_000_000 + day * 14 / 24;
    assert!((win::utc_of_local(wall)..win::utc_of_local(wall + day / 24)).contains(&created), "{created}");

    assert_eq!(code(fs::write(r.join("neu"), b"x")), WRITE_PROTECT);
    assert_eq!(code(fs::remove_file(r.join("Size 512"))), WRITE_PROTECT);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    let now = pc.manager.board().snapshot().entries.remove(0);
    assert_eq!((now.state, now.write, now.letter), (state, false, e.letter));

    // An old Mac has renamed a file while the computer was asleep.
    assert!(pc.manager.fall_asleep(Duration::from_secs(10)));
    let mut other = image("old");
    other[1024 + 73] ^= 1;
    let name = other.windows(8).position(|x| x == b"Size 513").unwrap();
    other[name + 7] = b'x';
    disk.medium().sleep(Some(other));
    pc.manager.wake_up();
    pc.wait("the drive", |s| s.entries.len() == 1 && s.entries[0].state == state && r.join("Size 51x").exists());
    assert!(fs::read(r.join("Size 512")).unwrap() == content(3, 512));
    let e = pc.drives(1).remove(0);
    assert_eq!(pc.manager.eject(&e.key, false), Reply::Done);
    pc.manager.stop();
}

/// An encrypted volume next to one that is not. Both can be changed at the same time.
#[test]
fn changing_encrypted_apfs() {
    let disk = with_volumes(&[Wanted { password: Some(PASSWORD), ..volume("Geheim") }, volume("Offen")]);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let locked = pc.drives(1);
    let untouched = State::Ready(Some(ReadOnly::Apfs));
    assert_eq!(locked.iter().map(|e| (e.label.as_str(), e.state)).collect::<Vec<_>>(), [("Geheim", State::Encrypted), ("Offen", untouched)]);
    let [secret, open] = [0, 1].map(|i| locked[i].key.clone());
    assert_eq!(pc.manager.set_write(&open, true, false, false), Reply::Done);
    let shopping = root(&pc.drives(1)[1]);
    fs::write(shopping.join("Liste"), b"Brot").unwrap();

    assert_eq!(pc.manager.unlock(&secret, password("falsch")), Reply::WrongPassword);
    assert_eq!(pc.manager.unlock(&secret, password(PASSWORD)), Reply::Done);
    let e = pc.drives(2).remove(0);
    assert_eq!((e.state, e.write), (untouched, false));
    let diary = root(&e);
    assert_eq!(code(fs::write(diary.join("a"), b"x")), WRITE_PROTECT);
    // Allowing changes does not need the password again, and nobody else is disturbed.
    let mut half = fs::File::create(shopping.join("halb")).unwrap();
    assert_eq!(pc.manager.set_write(&secret, true, false, false), Reply::Done);
    assert_eq!(pc.manager.board().snapshot().entries[0].state, State::Ready(None));
    io::Write::write_all(&mut half, b"und Butter").unwrap();
    let text = "Das geht niemanden etwas an. ".repeat(20_000);
    fs::create_dir(diary.join("2026")).unwrap();
    fs::write(diary.join("2026\\Tagebuch.txt"), &text).unwrap();
    fs::copy(diary.join("2026\\Tagebuch.txt"), diary.join("Kopie.txt")).unwrap();
    fs::remove_file(diary.join("Kopie.txt")).unwrap();
    drop(half);

    // Used on a Mac while the computer was asleep.
    pc.manager.fall_asleep(Duration::from_secs(10));
    apfs_in_order(&disk);
    let parts = scan(&*disk.medium()).unwrap();
    let c = hfsplus::any::Container::open(disk.medium(), parts.iter().find(|p| p.content == Content::Apfs).unwrap()).unwrap();
    let mac = volume_in(&c, 0, true);
    assert!(mac.get("\\2026\\Tagebuch.txt") == text.as_bytes());
    mac.put("\\vom Mac", b"neu");
    mac.unmount().unwrap();
    drop((mac, c));
    pc.manager.wake_up();
    pc.wait("both volumes", |_| diary.join("vom Mac").exists() && shopping.join("Liste").exists());
    fs::write(diary.join("danach"), b"1").unwrap();
    fs::write(shopping.join("danach"), b"2").unwrap();

    // Next time, the password is needed again, but the permission to write is still there.
    assert_eq!(pc.manager.eject(&secret, false), Reply::Done);
    apfs_in_order(&disk);
    pc.pull_out(&disk);
    pc.wait("empty list", |s| s.entries.is_empty());
    disk.medium().broken.store(false, Ordering::Relaxed);
    pc.plug_in(&disk);
    let again = pc.drives(1);
    assert_eq!((again[0].state, again[1].state), (State::Encrypted, State::Ready(None)));
    fs::write(shopping.join("noch eins"), b"3").unwrap();
    assert_eq!(pc.manager.unlock(&again[0].key, password(PASSWORD)), Reply::Done);
    let again = pc.drives(2);
    assert_eq!((again[0].letter, again[0].state), (e.letter, State::Ready(None)));
    assert!(fs::read(diary.join("2026\\Tagebuch.txt")).unwrap() == text.as_bytes());
    fs::write(diary.join("Ende"), &text[..5000]).unwrap();
    pc.manager.stop();
    apfs_in_order(&disk);
    let data = disk.medium().snapshot();
    let holds = |what: &str| data.windows(what.len()).any(|w| w == what.as_bytes());
    assert_eq!(["Brot", "niemanden", "Tagebuch"].map(holds), [true, false, false]);
}

/// What a Mac leaves on a disk with a single volume.
fn used_on_a_mac(disk: &Fake) -> Vec<u8> {
    let mac = MemDevice::new(disk.medium().snapshot());
    let part = scan(&*mac).unwrap().into_iter().find(|p| p.content.is_readable()).unwrap();
    let fs = if part.content == Content::Apfs {
        volume_in(&hfsplus::any::Container::open(mac.clone(), &part).unwrap(), 0, true)
    } else {
        hfsplus::any::FileSystem::open_volume(Arc::new(SubDevice::new(mac.clone(), part.offset, part.len)), true).unwrap()
    };
    assert_eq!(fs.read_only(), None);
    for n in fs.names("\\") {
        fs.rm(&format!("\\{n}"));
    }
    (0..5).for_each(|i| fs.put(&format!("\\Mac {i}"), &vec![i; 1_500_000]));
    fs.unmount().unwrap();
    mac.snapshot()
}

/// Somebody copies a large file, the computer sleeps, and the disk is used on a Mac in the meantime. Windows
/// may say in time that it is going to sleep, only afterwards that it did, or nothing at all.
#[test]
fn a_mac_uses_the_disk_in_the_middle_of_a_copy() {
    for (is_apfs, before, after) in [(false, true, true), (true, true, true), (false, false, true), (true, false, false)] {
        let disk = if is_apfs { with_apfs(&["Mac"]) } else { Fake::new(image("journaled")) };
        let pc = Computer::new();
        pc.plug_in(&disk);
        let e = pc.drives(1).remove(0);
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
        let r = root(&e);
        fs::write(r.join("alt.txt"), b"alt").unwrap();
        // Another program has not finished this one, and does not notice anything.
        let half = fs::File::create(r.join("halb")).unwrap();
        half.set_len(2_000_000).unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let copying = s.spawn(|| -> io::Result<()> {
                let mut f = fs::File::create(r.join("Film.mov"))?;
                f.set_len(30_000_000)?;
                for i in 0.. {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    io::Seek::seek(&mut f, io::SeekFrom::Start(i % 30 * 1_000_000))?;
                    io::Write::write_all(&mut f, &vec![i as u8; 1_000_000])?;
                    f.sync_all()?;
                }
                Ok(())
            });
            std::thread::sleep(Duration::from_millis(400));
            if before {
                pc.manager.fall_asleep(Duration::from_secs(10));
            } else {
                // Nobody can write in the very moment in which a disk in memory changes.
                stop.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(300));
            }
            let mac = used_on_a_mac(&disk);
            disk.medium().sleep(Some(mac.clone()));
            if after {
                pc.manager.wake_up();
            }
            pc.wait("the drive as the Mac left it", |s| s.entries[0].state == State::Ready(None) && r.join("Mac 4").exists());
            assert_eq!(copying.join().unwrap().is_err(), before);
            for i in 0..5 {
                assert!(fs::read(r.join(format!("Mac {i}"))).unwrap() == vec![i; 1_500_000]);
            }
            assert!(disk.medium().snapshot() == mac, "something was written to the disk of the Mac");
        });
        // If the drive has noticed it first, everybody could see for a moment that writing has failed.
        let notices = pc.manager.board().snapshot().notices;
        assert!(notices == [(1, Notice::LostData, e.label.clone())] || !before && notices.is_empty(), "{notices:?}");
        drop(half);
        fs::write(r.join("danach"), b"1").unwrap();
        pc.manager.stop();
        if is_apfs { apfs_in_order(&disk) } else { disk.check() }
    }
}

/// Nobody has used the disk while the computer slept, but Windows takes it for a new one. Its volumes must
/// never be open for writing twice.
#[test]
fn a_disk_that_is_found_again_after_standby() {
    let disk = with_apfs(&["Eins", "Zwei"]);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let both = pc.drives(2);
    for e in &both {
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    }
    let letters = [both[0].letter, both[1].letter];
    for round in 0..3 {
        fs::write(root(&both[0]).join(format!("vorher {round}")), b"vorher").unwrap();
        // This one is not finished yet.
        let mut open = fs::File::create(root(&both[1]).join("offen")).unwrap();
        open.set_len(1_000_000).unwrap();
        pc.manager.fall_asleep(Duration::from_secs(10));
        let start = Instant::now();
        pc.find_again(&disk);
        let mut saved = Vec::new();
        while start.elapsed() < Duration::from_secs(4) {
            let entries = pc.manager.board().snapshot().entries;
            for name in ["Eins", "Zwei"] {
                let open: Vec<_> = entries.iter().filter(|e| e.label == name && e.letter.is_some()).collect();
                assert!(open.len() <= 1, "{name} is open twice: {open:#?}");
            }
            let file = root(&both[0]).join(format!("{round}-{}", saved.len()));
            if fs::write(&file, vec![round; 9000]).is_ok() {
                saved.push(file);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let now = pc.drives(2);
        assert_eq!([now[0].letter, now[1].letter], letters);
        assert!(now.iter().all(|e| e.state == State::Ready(None)));
        assert!(!saved.is_empty());
        for f in saved {
            assert!(fs::read(&f).unwrap() == vec![round; 9000], "{f:?}");
        }
        // For this program, the disk is gone.
        assert!(io::Write::write_all(&mut open, b"zu spaet").and_then(|()| open.sync_all()).is_err());
        assert_eq!(fs::read(root(&both[0]).join(format!("vorher {round}"))).unwrap(), b"vorher");
        assert_eq!(pc.manager.board().snapshot().notices.last(), Some(&(u64::from(round) + 1, Notice::Unplugged, "Zwei".into())));
    }
    pc.manager.stop();
    apfs_in_order(&disk);
}

/// Writing has failed, and the user has only switched it on again for one of two volumes.
#[test]
fn a_healthy_volume_next_to_a_failed_one() {
    let disk = with_apfs(&["Eins", "Zwei"]);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let both = pc.drives(2);
    for e in &both {
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    }
    fs::write(root(&both[0]).join("verloren"), b"x").unwrap();
    disk.medium().broken.store(true, Ordering::Relaxed);
    let has_failed = |e: &Entry| e.state == State::Ready(Some(ReadOnly::WriteFailed));
    pc.wait("the error", |s| s.entries.iter().all(has_failed));
    disk.medium().broken.store(false, Ordering::Relaxed);
    assert_eq!(pc.manager.set_write(&both[1].key, true, true, false), Reply::Done);
    let s = pc.manager.board().snapshot();
    assert!(has_failed(&s.entries[0]) && s.entries[1].state == State::Ready(None));
    fs::write(root(&both[1]).join("a"), b"a").unwrap();

    pc.manager.fall_asleep(Duration::from_secs(10));
    disk.medium().sleep(None);
    pc.manager.wake_up();
    pc.wait("both volumes", |s| s.entries.iter().all(|e| e.state == State::Ready(None)));
    for e in &both {
        fs::write(root(e).join("danach"), b"danach").unwrap();
    }
    assert_eq!(fs::read(root(&both[1]).join("a")).unwrap(), b"a");
    pc.manager.stop();
    apfs_in_order(&disk);
}

/// What is written to one volume is no reason to close the other one, which is only read.
#[test]
fn reading_next_to_a_volume_that_changes() {
    let disk = with_apfs(&["Lesen", "Schreiben"]);
    let part = scan(&*disk.medium()).unwrap().into_iter().find(|p| p.content == Content::Apfs).unwrap();
    let first = hfsplus::any::Container::open(disk.medium(), &part).unwrap().open_volume(0, None, true).unwrap();
    first.put("\\Bild", &[5; 3_000_000]);
    first.unmount().unwrap();
    drop(first);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let both = pc.drives(2);
    assert_eq!(pc.manager.set_write(&both[1].key, true, false, false), Reply::Done);
    let mut picture = fs::File::open(root(&both[0]).join("Bild")).unwrap();
    for i in 0..3 {
        fs::write(root(&both[1]).join(format!("{i}")), vec![i; 100_000]).unwrap();
        pc.manager.fall_asleep(Duration::from_secs(10));
        disk.medium().sleep(None);
        // Windows says so twice.
        pc.manager.wake_up();
        pc.manager.wake_up();
        let mut buf = vec![0; 500_000];
        io::Read::read_exact(&mut picture, &mut buf).unwrap();
        assert!(buf == [5; 500_000]);
    }
    std::thread::sleep(Duration::from_millis(1500));
    io::Read::read_exact(&mut picture, &mut [0; 1000]).unwrap();
    pc.manager.stop();
    apfs_in_order(&disk);
}

/// Nobody could save anything before the computer went to sleep. Afterwards the drive looks fine again, so
/// the user has to hear about it.
#[test]
fn changes_that_were_lost_before_standby() {
    for is_apfs in [false, true] {
        let disk = if is_apfs { with_apfs(&["Mac"]) } else { Fake::new(image("journaled")) };
        let pc = Computer::new();
        pc.plug_in(&disk);
        let e = pc.drives(1).remove(0);
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
        fs::write(root(&e).join("verloren"), b"x").unwrap();
        disk.medium().broken.store(true, Ordering::Relaxed);
        pc.manager.fall_asleep(Duration::from_secs(10));
        disk.medium().sleep(None);
        disk.medium().broken.store(false, Ordering::Relaxed);
        pc.manager.wake_up();
        let start = Instant::now();
        while let Err(e) = fs::write(root(&e).join("danach"), b"x") {
            assert!(start.elapsed() < Duration::from_secs(10), "{e}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let s = pc.manager.board().snapshot();
        assert_eq!((s.entries[0].state, s.notices), (State::Ready(None), vec![(1, Notice::LostData, e.label.clone())]));
        assert!(!root(&e).join("verloren").exists());
        pc.manager.stop();
        if is_apfs { apfs_in_order(&disk) } else { disk.check() }
    }
}

/// On a Mac, the disk was divided in another way. What was open before does not exist any more, although a
/// part of it is still there.
#[test]
fn a_disk_that_was_partitioned_during_standby() {
    let (one, two) = (image("journaled"), image("sensitive"));
    let disk = Fake::new(gpt(512, &[(EFI, &[0; 65536]), (HFS, &one), (HFS, &two)]));
    let pc = Computer::new();
    pc.plug_in(&disk);
    for e in &pc.drives(2) {
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
        fs::write(root(e).join("alt"), b"alt").unwrap();
    }
    pc.manager.fall_asleep(Duration::from_secs(10));
    // The header of the first volume is where it was, but the space belongs to something else.
    let old = disk.medium().snapshot();
    let parts = scan(&*disk.medium()).unwrap();
    let (start, first) = (parts[0].offset as usize, parts.iter().find(|p| p.content.is_readable()).unwrap().offset as usize);
    let mut other = vec![0xEE; 65536 + one.len() + two.len()];
    other[first - start..][..4096].copy_from_slice(&old[first..][..4096]);
    let small = image("small512");
    let new = gpt(512, &[(EFI, &other), (HFS, &small)]);
    disk.medium().sleep(Some(new.clone()));
    pc.manager.wake_up();
    let e = pc.drives(1).remove(0);
    assert_eq!((e.size, e.write), (small.len() as u64, false));
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    fs::write(root(&e).join("neu"), b"neu").unwrap();
    pc.manager.stop();
    let start = scan(&*MemDevice::new(new.clone())).unwrap().into_iter().find(|p| p.content.is_readable()).unwrap().offset as usize;
    assert!(disk.medium().snapshot()[..start] == new[..start], "something was written where it does not belong");
    disk.check();
}

/// The disk reports an error. The user hears about it once, and nobody may believe that all is well.
#[test]
fn a_disk_that_cannot_be_written_any_more() {
    for is_apfs in [false, true] {
        let disk = if is_apfs { with_apfs(&["Mac"]) } else { Fake::new(image("journaled")) };
        let pc = Computer::new();
        pc.plug_in(&disk);
        let e = pc.drives(1).remove(0);
        assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
        let r = root(&e);
        fs::write(r.join("sicher"), b"sicher").unwrap();
        fs::File::options().write(true).open(r.join("sicher")).unwrap().sync_all().unwrap();
        let break_it = |on: bool| disk.medium().broken.store(on, Ordering::Relaxed);

        // It can be opened again later on.
        fs::write(r.join("verloren"), b"x").unwrap();
        break_it(true);
        pc.wait("the error", |s| s.entries[0].state == State::Ready(Some(ReadOnly::WriteFailed)));
        break_it(false);
        assert_eq!(code(fs::write(r.join("neu"), b"x")), WRITE_PROTECT);
        assert_eq!(pc.manager.set_write(&e.key, true, true, false), Reply::Done);
        assert_eq!(pc.drives(1)[0].state, State::Ready(None));
        fs::write(r.join("neu"), b"neu").unwrap();

        // It breaks while everything is being finished.
        break_it(true);
        assert!(matches!(pc.manager.eject(&e.key, true), Reply::Failed(_)));
        break_it(false);
        assert_eq!(pc.manager.open(&e.key), Reply::Done);
        assert_eq!(fs::read(r.join("sicher")).unwrap(), b"sicher");
        pc.manager.stop();
        if is_apfs { apfs_in_order(&disk) } else { disk.check() }
    }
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

/// A stick can have a part for the Mac and one for Windows. Whichever of them somebody ejects, all of it goes, and nothing gets lost.
#[test]
fn a_stick_with_a_part_for_windows() {
    let disk = Fake::with(image("journaled"), true, true);
    disk.is_shared.store(true, Ordering::Relaxed);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let e = pc.drives(1).remove(0);
    assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done);
    let closed = || pc.manager.board().snapshot().entries.iter().all(|e| e.letter.is_none());
    let path = root(&e).join("Datei.bin");

    // The Explorer ejects the other part. As soon as Windows has its answer, everything is on the disk.
    fs::write(&path, [7; 100_000]).unwrap();
    let start = Instant::now();
    assert!(disk.lock_other_part() && closed());
    // Other programs have had some time to notice that a drive is gone. If there is nothing to close, nobody has to wait.
    assert!(start.elapsed() > Duration::from_millis(900), "{:?}", start.elapsed());
    let start = Instant::now();
    assert!(disk.lock_other_part() && start.elapsed() < Duration::from_millis(500));
    disk.check();
    let stick = disk.media.lock().unwrap().take();
    let s = pc.wait("empty list", |s| s.entries.is_empty());
    assert_eq!(s.notices, []);
    *disk.media.lock().unwrap() = stick;
    let e = pc.drives(1).remove(0);
    assert_eq!((fs::read(&path).unwrap(), e.state), (vec![7; 100_000], State::Ready(None)));

    // Somebody locks it, for example to check it, and does not eject it. Two of them do not make a difference.
    assert!(disk.lock_other_part() && disk.lock_other_part() && closed());
    let e = pc.drives(1).remove(0);
    assert_eq!(fs::read(&path).unwrap(), [7; 100_000]);

    // A file is open. It stays open, and nobody can lock the other part. Only the first attempt waits for the file.
    let open = root(&e).join("Offen.bin");
    let mut file = fs::File::create(&open).unwrap();
    io::Write::write_all(&mut file, &[8; 50_000]).unwrap();
    assert!(!disk.lock_other_part() && !closed());
    let start = Instant::now();
    assert!(!disk.lock_other_part() && !closed() && start.elapsed() < Duration::from_secs(1));
    io::Write::write_all(&mut file, &[9; 50_000]).unwrap();
    drop(file);
    // Somebody who tries it again does not have to wait. Without that, the other part is soon free as well.
    assert!(disk.lock_other_part() && closed());
    pc.drives(1);
    assert!(fs::read(&open).unwrap() == [[8; 50_000], [9; 50_000]].concat());
    let in_use = |path: &Path| {
        let file = fs::File::open(path).unwrap();
        assert!(!disk.lock_other_part());
        drop(file);
    };
    in_use(&open);
    let end = Instant::now() + Duration::from_secs(10);
    while disk.keepers.load(Ordering::Relaxed) > 0 {
        assert!(Instant::now() < end, "it is in use for ever");
        std::thread::sleep(Duration::from_millis(50));
    }

    // Now somebody ejects it here. As long as Windows still needs the other part, nobody may unplug the stick.
    disk.busy.store(true, Ordering::Relaxed);
    assert_eq!(pc.manager.eject(&e.key, false), Reply::DoneStillConnected);
    assert_eq!(pc.manager.board().snapshot().entries[0].state, State::StillConnected);
    assert_eq!(pc.manager.open(&e.key), Reply::Done);
    pc.drives(1);
    disk.busy.store(false, Ordering::Relaxed);
    let stick = disk.medium();
    in_use(&path);
    assert_eq!(pc.manager.eject(&e.key, false), Reply::Done);
    assert!(disk.media.lock().unwrap().is_none() && !disk.switched_off.load(Ordering::Relaxed));
    let s = pc.wait("empty list", |s| s.entries.is_empty());
    assert_eq!(s.notices, []);
    *disk.media.lock().unwrap() = Some(stick);
    disk.check();
    pc.drives(1);

    // Erasing the stick locks the other part as well.
    in_use(&path);
    let end = pc.manager.set_up(setup(&only_disk(&pc), Kind::HfsPlus, "Neu"), |_, _| true);
    assert!(matches!(&end, SetupEnd::Done(l) if l[0].is_some()), "{end:?}");
}

/// A program writes one file after the other and does not know that somebody ejects the drive. Whatever it could close without an error
/// has to be on the disk. Windows keeps the contents in its own memory at first, and nobody hears about it if they get lost there.
#[test]
fn ejecting_while_a_program_writes() {
    let disk = Fake::new(mbr(&[(0xAF, &image("journaled")), (0xAF, &image("small512"))]));
    // Then it stays connected.
    disk.busy.store(true, Ordering::Relaxed);
    let pc = Computer::new();
    pc.plug_in(&disk);
    let all = pc.drives(2);
    all.iter().for_each(|e| assert_eq!(pc.manager.set_write(&e.key, true, false, false), Reply::Done));
    const FILES: usize = 8;
    let contents = |round: usize, n: usize| Rng((round * 10_000 + n) as u64).bytes(20_000);
    for round in 0..4 {
        let folders: Vec<PathBuf> = pc.drives(2).iter().map(|e| root(e).join(format!("Runde {round}"))).collect();
        folders.iter().for_each(|f| fs::create_dir(f).unwrap());
        let written: Vec<usize> = std::thread::scope(|s| {
            let write = |folder: &PathBuf| {
                let folder = folder.clone();
                s.spawn(move || {
                    let write = |n: usize| {
                        std::thread::sleep(Duration::from_millis(12));
                        fs::write(folder.join(format!("{}.bin", n % FILES)), contents(round, n)).is_ok()
                    };
                    (0..).take_while(|&n| write(n)).count()
                })
            };
            let threads: Vec<_> = folders.iter().map(write).collect();
            std::thread::sleep(Duration::from_millis(50));
            while pc.manager.eject(&all[0].key, false) != Reply::DoneStillConnected {}
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        all.iter().for_each(|e| assert_eq!(pc.manager.open(&e.key), Reply::Done));
        pc.drives(2);
        for (folder, count) in folders.iter().zip(&written) {
            for n in count.saturating_sub(FILES)..*count {
                assert!(fs::read(folder.join(format!("{}.bin", n % FILES))).unwrap() == contents(round, n), "round {round}, {n} of {count} in {folder:?}");
            }
        }
    }
    disk.check();
}

/// While somebody else has the part for Windows, the volumes next to it are closed for a moment. If somebody ejects them in that time,
/// they must not come back.
#[test]
fn a_moment_next_to_a_part_for_windows() {
    let disks = ["journaled", "small512"].map(|name| Fake::with(image(name), true, true));
    let pc = Computer::new();
    let mut keys = Vec::new();
    for d in &disks {
        d.is_shared.store(true, Ordering::Relaxed);
        pc.plug_in(d);
        let new = pc.drives(keys.len() + 1).into_iter().map(|e| e.key).find(|k| !keys.contains(k));
        keys.extend(new);
    }
    let are_closed = || pc.manager.board().snapshot().entries.iter().all(|e| e.letter.is_none());

    // Somebody needs several attempts. The time begins again with every one of them.
    let lock_both = || disks.iter().for_each(|d| assert!(d.lock_other_part()));
    lock_both();
    std::thread::sleep(Duration::from_secs(2));
    let start = Instant::now();
    lock_both();
    pc.wait("one of them", |s| s.entries.iter().any(|e| e.letter.is_some()));
    assert!(start.elapsed() > Duration::from_millis(2900), "{:?}", start.elapsed());
    pc.drives(2);

    // Windows wants to remove the first disk, and somebody ejects the second one here. Then Windows changes its mind.
    lock_both();
    assert!(disks[0].windows_asks(Change::WantsToLeave));
    disks[1].busy.store(true, Ordering::Relaxed);
    assert_eq!(pc.manager.eject(&keys[1], false), Reply::DoneStillConnected);
    assert!(disks[1].windows_asks(Change::Stays));
    std::thread::sleep(Duration::from_secs(5));
    assert!(are_closed());
    assert!(disks[0].windows_asks(Change::Stays));
    assert_eq!(pc.drives(1).iter().find(|e| e.letter.is_some()).map(|e| &e.key), keys.first());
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

// ---- damaged lists of files ----

struct FailingSource(Arc<Failing>);

impl Source for FailingSource {
    fn info(&self) -> DiskInfo {
        DiskInfo { external: true, removable_media: true, ..DiskInfo::default() }
    }
    fn open(&self, _write: bool) -> io::Result<Arc<dyn BlockDevice>> {
        Ok(self.0.clone())
    }
}

impl Computer {
    /// Plugs in a disk, and allows writing on all of its volumes.
    fn with_failing(dev: &Arc<Failing>, volumes: usize, write: bool) -> (Computer, Vec<Entry>) {
        let c = Computer::new();
        c.manager.add("failing".into(), Box::new(FailingSource(dev.clone())));
        for e in c.drives(volumes).into_iter().filter(|_| write) {
            assert_eq!(c.manager.set_write(&e.key, true, false, true), Reply::Done);
        }
        let all = c.drives(volumes);
        assert!(!write || all.iter().all(|e| e.state == State::Ready(None)));
        (c, all)
    }
}

const DAMAGED: State = State::Ready(Some(ReadOnly::ListDamaged));

fn count_photos(e: &Entry) -> io::Result<usize> {
    fs::read_dir(root(e).join("Fotos")).map(|l| l.filter(|e| e.is_ok()).count())
}

/// It takes a while to find out what is left of the list of files. The user hears why, everything else can still be used, and
/// nobody has to wait for the end. That is also the case for a drive that can be written to, and for another volume in the
/// same container.
#[test]
fn a_long_search() {
    let hfs = Photos::on_hfs("plain");
    let apfs = Photos::on_apfs(&[volume("Fotos"), volume("Musik")], 0);
    let runs: Vec<(usize, bool, bool)> = (0..8).map(|i| (i & 1, i & 2 != 0, i & 4 != 0)).collect();
    std::thread::scope(|s| {
        for (kind, write, ejects) in runs {
            let (photos, volumes) = if kind == 0 { (&hfs, 1) } else { (&apfs, 2) };
            s.spawn(move || {
                let what = format!("{volumes} volumes, writing {write}, ejecting {ejects}");
                let dev = Failing::new(photos.data.clone(), Vec::new(), 0);
                let (c, all) = Computer::with_failing(&dev, volumes, write);
                let e = &all[0];
                let open_file = write.then(|| {
                    fs::write(root(e).join("Neu.txt"), b"neu").unwrap();
                    fs::File::create(root(e).join("Offen.txt")).unwrap()
                });
                // Ejecting comes long before the end.
                dev.fail_at(photos.leaves[..3].to_vec(), if ejects { 3500 } else { 1300 });
                let damaged = e.clone();
                let search = std::thread::spawn(move || count_photos(&damaged));
                c.wait("the message", |s| s.notices.iter().any(|n| n.1 == Notice::Searching && n.2 == e.label));
                assert!(!search.is_finished(), "{what}");
                let start = Instant::now();
                assert_eq!(fs::read(root(e).join("Anfang.txt")).unwrap(), b"A");
                if let Some(mut f) = open_file {
                    io::Write::write_all(&mut f, &[7; 200_000]).unwrap();
                    f.sync_all().unwrap();
                    // What was written is on the disk at once, and nobody has to wait for the end of the search.
                    let now = damage::open(MemDevice::new(dev.snapshot()), false);
                    assert_eq!((now.get("\\Neu.txt"), now.get("\\Offen.txt").len()), (b"neu".to_vec(), 200_000), "{what}");
                }
                if let Some(other) = all.get(1) {
                    assert_eq!(fs::read_dir(root(other)).unwrap().count(), 0);
                }
                assert!(start.elapsed() < Duration::from_secs(3), "{what}: {:?}", start.elapsed());
                if ejects {
                    let start = Instant::now();
                    assert_eq!(c.manager.eject(&e.key, true), Reply::Done, "{what}");
                    assert!(start.elapsed() < Duration::from_secs(6), "{what}: {:?}", start.elapsed());
                    let _ = search.join().unwrap();
                } else {
                    let count = search.join().unwrap();
                    assert!(count.as_ref().is_ok_and(|&n| n > 1400), "{what}: {count:?}");
                    c.wait("the damage", |s| s.entries[0].state == DAMAGED);
                    assert_eq!(c.manager.board().snapshot().notices.len(), 1, "{what}");
                }
            });
        }
    });
}

/// The damage is where the top folder is, so it already shows when the volume is opened.
#[test]
fn a_long_search_while_opening() {
    let photos = Photos::on_hfs("plain");
    for ejects in [false, true] {
        let dev = Failing::new(photos.data.clone(), vec![photos.top.clone(), photos.leaves[0].clone()], if ejects { 4000 } else { 1500 });
        let c = Computer::new();
        c.manager.add("failing".into(), Box::new(FailingSource(dev.clone())));
        c.wait("the message", |s| s.notices.iter().any(|n| n.1 == Notice::Searching));
        let e = c.manager.board().snapshot().entries.remove(0);
        assert_eq!(e.state, State::Opening);
        if ejects {
            let start = Instant::now();
            assert_eq!(c.manager.eject(&e.key, true), Reply::Done);
            assert!(start.elapsed() < Duration::from_secs(9), "{:?}", start.elapsed());
        } else {
            let e = c.drives(1).remove(0);
            assert_eq!((e.state, c.manager.board().snapshot().notices.len()), (DAMAGED, 1));
            // The folder has lost its place, but not what is in it.
            let folders = fs::read_dir(root(&e).join("lost+found")).unwrap().map(|e| e.unwrap().path());
            assert!(folders.map(|f| fs::read_dir(f).unwrap().filter(|e| e.is_ok()).count()).max().unwrap() > 1300);
        }
    }
}

/// Once damage is known, nothing new is written to the volume, also after standby or if it is opened again. Only if somebody
/// else has changed it, maybe to repair it, it gets another chance.
#[test]
fn a_damaged_volume_stays_as_it_is() {
    let all = [Photos::on_hfs("journaled"), Photos::on_one_apfs_volume()];
    std::thread::scope(|s| {
        for (photos, sleeps) in all.iter().flat_map(|p| [(p, false), (p, true)]) {
            s.spawn(move || {
                let dev = Failing::new(photos.with_damage(), Vec::new(), 0);
                let (c, all) = Computer::with_failing(&dev, 1, true);
                let e = &all[0];
                fs::write(root(e).join("Neu.txt"), b"neu").unwrap();
                // After a moment, the volume is closed, and nothing on it says that it is in use.
                std::thread::sleep(Duration::from_millis(3500));
                assert!(count_photos(e).unwrap() > 1400);
                c.wait("the damage", |s| s.entries[0].state == DAMAGED);
                let before = dev.snapshot();
                if sleeps {
                    assert!(c.manager.fall_asleep(Duration::from_secs(10)));
                    c.manager.wake_up();
                    std::thread::sleep(Duration::from_millis(1500));
                } else {
                    assert_eq!(c.manager.eject(&e.key, false), Reply::Done);
                    assert_eq!(c.manager.open(&e.key), Reply::Done);
                }
                let now = c.drives(1).remove(0);
                assert_eq!((now.state, now.write), (DAMAGED, true));
                assert!(fs::write(root(&now).join("Noch eins.txt"), b"x").is_err());
                assert_eq!(fs::read(root(&now).join("Neu.txt")).unwrap(), b"neu");
                // Only the beginning of an APFS container gets its usual copy of the latest state.
                let is_apfs = &before[32..36] == b"NXSB";
                let from = if is_apfs { 4096 } else { 0 };
                assert!(dev.snapshot()[from..] == before[from..], "something was written to a damaged volume");
                if sleeps {
                    return;
                }
                // Another computer repairs it, and that takes some changes.
                assert_eq!(c.manager.eject(&e.key, false), Reply::Done);
                let repaired = MemDevice::new(photos.data.clone());
                let fs = damage::open(repaired.clone(), true);
                for i in 0..5 {
                    fs.put(&format!("\\Repariert {i}.txt"), b"x");
                    fs.flush(None).unwrap();
                }
                fs.unmount().unwrap();
                drop(fs);
                dev.replace(repaired.snapshot());
                assert_eq!(c.manager.open(&e.key), Reply::Done);
                assert_eq!(c.drives(1)[0].state, State::Ready(None));
            });
        }
    });
}

const OLDER: State = State::Ready(Some(ReadOnly::ChangesLost));

/// The drive was pulled out while it was in use, and now the place for its last changes cannot be read. Everything else is
/// still there, and nothing on the drive changes, although writing was allowed. The next time, it may be in order again.
#[test]
fn the_last_changes_are_lost() {
    let hfs = Photos::on_hfs("journaled");
    let apfs = Photos::on_one_apfs_volume();
    std::thread::scope(|s| {
        for photos in [&hfs, &apfs] {
            s.spawn(move || {
                let dev = Failing::new(photos.data.clone(), Vec::new(), 0);
                let (c, all) = Computer::with_failing(&dev, 1, true);
                let e = &all[0];
                let is_apfs = &photos.data[32..36] == b"NXSB";
                let mut in_use = None;
                for i in 0..4 {
                    let f = fs::File::create(root(e).join(format!("Neu {i}.txt"))).unwrap();
                    io::Write::write_all(&mut &f, b"neu").unwrap();
                    f.sync_all().unwrap();
                    in_use = Some(dev.snapshot());
                }
                let data = in_use.unwrap();
                let number = |at: usize, len: usize, is_big: bool| {
                    let b = &data[at..at + len];
                    if is_big { b.iter().fold(0, |n, b| n << 8 | u64::from(*b)) } else { b.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b)) }
                };
                // The start of the journal, or of the newest state.
                let bad = if is_apfs {
                    let (first, count) = (number(112, 8, false), number(104, 4, false));
                    let is_start = |no: &u64| data[*no as usize * 4096 + 32..][..4] == *b"NXSB";
                    (first..first + count).filter(is_start).max_by_key(|no| number(*no as usize * 4096 + 16, 8, false)).unwrap() * 4096
                } else {
                    let info = number(1024 + 12, 4, true) * number(1024 + 40, 4, true);
                    number(info as usize + 36, 8, true)
                };
                // It is ejected here, but on the disk it looks as if nobody had done that.
                assert_eq!(c.manager.eject(&e.key, true), Reply::Done);
                dev.replace(data.clone());
                dev.fail_at(vec![bad..bad + 4096], 0);
                assert_eq!(c.manager.open(&e.key), Reply::Done);
                let now = c.drives(1).remove(0);
                assert_eq!((now.state, now.write), (OLDER, true), "APFS {is_apfs}");
                assert_eq!(count_photos(&now).unwrap(), damage::PHOTOS);
                assert_eq!(fs::read(root(&now).join("Neu 0.txt")).unwrap(), b"neu");
                assert!(fs::write(root(&now).join("Noch eins.txt"), b"x").is_err());
                assert!(dev.snapshot() == data, "something was written");
                assert_eq!(c.manager.eject(&e.key, false), Reply::Done);
                assert!(c.manager.board().snapshot().notices.is_empty());
                dev.fail_at(Vec::new(), 0);
                assert_eq!(c.manager.open(&e.key), Reply::Done);
                let now = c.drives(1).remove(0);
                assert_eq!((now.state, fs::read(root(&now).join("Neu 3.txt")).unwrap()), (State::Ready(None), b"neu".to_vec()));
            });
        }
    });
}

/// What was written last does not get to the disk, although the damage is already known. That is worse, so the user has to
/// see it.
#[test]
fn lost_changes_on_a_damaged_volume() {
    for photos in [Photos::on_hfs("journaled"), Photos::on_one_apfs_volume()] {
        let dev = Failing::new(photos.with_damage(), Vec::new(), 0);
        let (c, all) = Computer::with_failing(&dev, 1, true);
        let mut f = fs::File::create(root(&all[0]).join("Wichtig.txt")).unwrap();
        io::Write::write_all(&mut f, &[7; 100_000]).unwrap();
        assert!(count_photos(&all[0]).unwrap() > 1400);
        c.wait("the damage", |s| s.entries[0].state == DAMAGED);
        dev.refuses_writes.store(true, Ordering::Relaxed);
        io::Write::write_all(&mut f, &[7; 100_000]).unwrap();
        drop(f);
        let s = c.wait("the message", |s| s.notices.iter().any(|n| n.1 == Notice::LostData));
        assert_eq!(s.notices.len(), 1);
        c.wait("the state", |s| s.entries[0].state == State::Ready(Some(ReadOnly::WriteFailed)));
    }
}

/// Two volumes share a container, and one of them is damaged. The other one can only be read from then on. Both show it at
/// the same time, so that nobody hears about the wrong one first.
#[test]
fn a_volume_next_to_a_damaged_one() {
    let photos = Photos::on_apfs(&[volume("Fotos"), volume("Musik")], 0);
    let dev = Failing::new(photos.with_damage(), Vec::new(), 0);
    let (c, all) = Computer::with_failing(&dev, 2, true);
    let mut song = fs::File::create(root(&all[1]).join("Lied.mp3")).unwrap();
    let before = c.manager.board().snapshot();
    assert!(count_photos(&all[0]).unwrap() > 1400);
    let both = c.wait("the damage", |s| s.entries.iter().zip(&before.entries).any(|(a, b)| a.state != b.state));
    let states: Vec<State> = both.entries.iter().map(|e| e.state).collect();
    assert_eq!(states, [DAMAGED, State::Ready(Some(ReadOnly::MarkedDamaged))]);
    // Only what is already open can be finished.
    io::Write::write_all(&mut song, &[5; 300_000]).unwrap();
    drop(song);
    assert!(fs::write(root(&all[1]).join("Noch eins.mp3"), b"x").is_err());
    assert_eq!(fs::read(root(&all[1]).join("Lied.mp3")).unwrap(), [5; 300_000]);
    assert_eq!(c.manager.eject(&all[0].key, false), Reply::Done);
    assert!(c.manager.board().snapshot().notices.is_empty());
    apfs_in_order_except_for(&dev.snapshot());
}

/// The other volume has everything that was written to it.
fn apfs_in_order_except_for(data: &[u8]) {
    let dev = MemDevice::new(data.to_vec());
    let c = hfsplus::any::Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap();
    assert_eq!(volume_in(&c, 1, false).get("\\Lied.mp3"), [5; 300_000]);
}

/// Writing was allowed earlier, and now the disk is failing. Everything is searched once, and not a second time only because
/// of that.
#[test]
fn failing_with_permission_to_write() {
    let photos = Photos::on_hfs("plain");
    let mut reads = Vec::new();
    for write in [false, true] {
        let dev = Failing::new(photos.data.clone(), Vec::new(), 0);
        let (c, _) = Computer::with_failing(&dev, 1, write);
        c.manager.remove("failing");
        c.wait("empty list", |s| s.entries.is_empty());
        dev.fail_at(vec![photos.top.clone()], 1);
        c.manager.add("failing".into(), Box::new(FailingSource(dev.clone())));
        assert_eq!(c.drives(1)[0].state, DAMAGED);
        reads.push(dev.failed_reads());
    }
    assert!(reads[0] < 12 && reads[1] <= reads[0], "{reads:?}");
}

// ---- looking for errors ----

const MARKED: State = State::Ready(Some(ReadOnly::MarkedDamaged));
const ONLY_READING: State = State::Ready(Some(ReadOnly::Requested));

/// Looks for errors on a volume and waits for the result.
#[track_caller]
fn look_for_errors(c: &Computer, key: &str) -> Report {
    match c.manager.check(key, |_, _| true) {
        CheckEnd::Done(report) => report,
        end => panic!("{end:?}"),
    }
}

/// Nothing changes on a volume that is in order, and it can be used as before.
#[test]
fn checking_healthy_volumes() {
    let c = Computer::new();
    let (hfs, apfs) = (Fake::new(image("journaled")), with_apfs(&["Eins", "Zwei"]));
    c.plug_in(&hfs);
    c.plug_in(&apfs);
    let before = (hfs.medium().snapshot(), apfs.medium().snapshot());
    for e in c.drives(3) {
        let report = look_for_errors(&c, &e.key);
        assert!(report.is_fine() && c.drives(3).iter().any(|now| *now == e), "{report:?}");
    }
    assert!(before == (hfs.medium().snapshot(), apfs.medium().snapshot()), "something was written");
    // The same while somebody writes.
    for e in c.drives(3) {
        assert_eq!(c.manager.set_write(&e.key, true, false, false), Reply::Done);
        fs::create_dir(root(&e).join("Ordner")).unwrap();
        let mut open = fs::File::create(root(&e).join("Ordner").join("offen.txt")).unwrap();
        io::Write::write_all(&mut open, &[1; 50_000]).unwrap();
        let report = look_for_errors(&c, &e.key);
        assert!(report.is_fine() && (report.files, report.folders) == (1, 1), "{report:?}");
        io::Write::write_all(&mut open, &[2; 50_000]).unwrap();
        drop(open);
        assert_eq!(fs::read(root(&e).join("Ordner").join("offen.txt")).unwrap(), [[1; 50_000], [2; 50_000]].concat());
        assert_eq!(c.drives(3).iter().find(|now| now.key == e.key).unwrap().state, State::Ready(None));
    }
    assert_eq!(c.manager.check("77.1", |_, _| true), CheckEnd::Unknown);
    let key = c.drives(3)[0].key.clone();
    assert_eq!(c.manager.eject(&key, false), Reply::Done);
    assert_eq!(c.manager.check(&key, |_, _| true), CheckEnd::Unknown);
    assert!(c.manager.board().snapshot().notices.is_empty());
}

/// The check finds damage that nobody has come across yet. From then on, nothing new is written until somebody has repaired
/// it, also after the volume was opened again.
#[test]
fn checking_a_damaged_volume() {
    for photos in [Photos::on_hfs("journaled"), Photos::on_one_apfs_volume()] {
        let dev = Failing::new(photos.with_damage(), Vec::new(), 0);
        let (c, all) = Computer::with_failing(&dev, 1, false);
        let e = &all[0];
        assert!(matches!(e.state, State::Ready(Some(ReadOnly::Requested | ReadOnly::Apfs))));
        let before = dev.snapshot();
        let report = look_for_errors(&c, &e.key);
        assert!(report.has_damage() && report.problems[&Error::Broken].count == 1, "{report:?}");
        assert!(report.problems.values().all(|f| f.notes.is_empty()), "notes are only for the log");
        assert_eq!(c.manager.board().snapshot().entries[0].state, MARKED);
        // Now writing is allowed, and that is not possible any more.
        assert_eq!(c.manager.eject(&e.key, false), Reply::Done);
        assert_eq!(c.manager.open(&e.key), Reply::Done);
        assert_eq!(c.manager.set_write(&e.key, true, false, false), Reply::Done);
        let now = c.drives(1).remove(0);
        assert_eq!((now.state, now.write), (MARKED, true));
        assert!(fs::write(root(&now).join("neu.txt"), b"x").is_err());
        assert!(dev.snapshot() == before, "something was written to a damaged volume");
        // Somebody repairs it on a Mac.
        assert_eq!(c.manager.eject(&e.key, false), Reply::Done);
        let repaired = MemDevice::new(photos.data.clone());
        let fs = damage::open(repaired.clone(), true);
        for i in 0..5 {
            fs.put(&format!("\\Repariert {i}.txt"), b"x");
            fs.flush(None).unwrap();
        }
        fs.unmount().unwrap();
        drop(fs);
        dev.replace(repaired.snapshot());
        assert_eq!(c.manager.open(&e.key), Reply::Done);
        assert!(look_for_errors(&c, &e.key).is_fine());
        assert_eq!(c.drives(1)[0].state, State::Ready(None));
    }
}

/// The same while the volume is open for writing. A file that is open can still be finished. The disk only had trouble for a
/// moment, so the next check finds nothing, and then the volume can be changed again.
#[test]
fn trouble_that_goes_away() {
    let all = [Photos::on_hfs("journaled"), Photos::on_one_apfs_volume()];
    for (photos, is_opened_again) in all.iter().flat_map(|p| [(p, false), (p, true)]) {
        let dev = Failing::new(photos.data.clone(), Vec::new(), 0);
        let (c, all) = Computer::with_failing(&dev, 1, true);
        let e = &all[0];
        let mut open = fs::File::create(root(e).join("offen.txt")).unwrap();
        io::Write::write_all(&mut open, &[1; 50_000]).unwrap();
        dev.fail_at(vec![photos.leaves[photos.leaves.len() / 2].clone()], 0);
        let report = look_for_errors(&c, &e.key);
        assert!(report.problems.contains_key(&Error::Unreadable), "{report:?}");
        assert_eq!(c.manager.board().snapshot().entries[0].state, MARKED);
        assert!(fs::write(root(e).join("neu.txt"), b"x").is_err());
        io::Write::write_all(&mut open, &[2; 50_000]).unwrap();
        dev.fail_at(Vec::new(), 0);
        // As long as somebody has a file open, nobody takes the drive away.
        let report = look_for_errors(&c, &e.key);
        assert!(report.is_fine(), "{report:?}");
        assert_eq!(c.manager.board().snapshot().entries[0].state, MARKED);
        drop(open);
        if is_opened_again {
            assert_eq!(c.manager.eject(&e.key, false), Reply::Done);
            assert_eq!(c.manager.open(&e.key), Reply::Done);
            let now = c.drives(1).remove(0);
            assert_eq!((now.state, now.write), (MARKED, true));
        }
        assert!(look_for_errors(&c, &e.key).is_fine());
        let now = c.drives(1).remove(0);
        assert_eq!((now.state, now.write), (State::Ready(None), true));
        assert_eq!(fs::read(root(&now).join("offen.txt")).unwrap(), [[1; 50_000], [2; 50_000]].concat());
        fs::write(root(&now).join("neu.txt"), b"x").unwrap();
        assert!(c.manager.board().snapshot().notices.is_empty());
    }
}

/// Volumes in the same container share their space. If something is wrong with one of them, writing to another one could destroy
/// files on it. Everything is in order again as soon as a check of the damaged one finds nothing any more.
#[test]
fn damage_concerns_the_whole_container() {
    let photos = Photos::on_apfs(&[volume("Fotos"), volume("Musik")], 0);
    let leaf = photos.leaves[photos.leaves.len() / 2].clone();
    let states = |c: &Computer| c.manager.board().snapshot().entries.iter().map(|e| e.state).collect::<Vec<_>>();
    let ready = State::Ready(None);

    // Both are open for writing.
    let dev = Failing::new(photos.data.clone(), Vec::new(), 0);
    let (c, all) = Computer::with_failing(&dev, 2, true);
    let mut song = fs::File::create(root(&all[1]).join("Lied.mp3")).unwrap();
    io::Write::write_all(&mut song, &[1; 50_000]).unwrap();
    dev.fail_at(vec![leaf.clone()], 0);
    assert!(look_for_errors(&c, &all[0].key).has_damage());
    assert_eq!(states(&c), [MARKED, MARKED]);
    assert!(fs::write(root(&all[1]).join("neu.mp3"), b"x").is_err());
    io::Write::write_all(&mut song, &[2; 50_000]).unwrap();
    drop(song);
    dev.fail_at(Vec::new(), 0);
    // The other one was never damaged, so that says nothing about this one.
    assert!(look_for_errors(&c, &all[1].key).is_fine());
    assert_eq!(states(&c), [MARKED, MARKED]);
    assert!(look_for_errors(&c, &all[0].key).is_fine());
    assert_eq!(states(&c), [ready, ready]);
    for e in c.drives(2) {
        fs::write(root(&e).join("neu.txt"), b"x").unwrap();
    }
    assert_eq!(fs::read(root(&all[1]).join("Lied.mp3")).unwrap(), [[1; 50_000], [2; 50_000]].concat());

    // The damaged one is only open for reading, and somebody writes to the other one. The drive is ejected in between.
    let dev = Failing::new(photos.with_damage(), Vec::new(), 0);
    let (c, all) = Computer::with_failing(&dev, 2, false);
    assert_eq!(c.manager.set_write(&all[1].key, true, false, false), Reply::Done);
    let mut song = fs::File::create(root(&all[1]).join("Lied.mp3")).unwrap();
    assert!(look_for_errors(&c, &all[0].key).has_damage());
    assert_eq!(states(&c), [MARKED, MARKED]);
    assert!(fs::write(root(&all[1]).join("neu.mp3"), b"x").is_err());
    // Finishing the file changes the container, but that does not repair anything.
    io::Write::write_all(&mut song, &[1; 50_000]).unwrap();
    drop(song);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(c.manager.eject(&all[0].key, false), Reply::Done);
    all.iter().for_each(|e| assert_eq!(c.manager.open(&e.key), Reply::Done));
    assert_eq!(c.drives(2)[1].state, MARKED);
    assert!(look_for_errors(&c, &all[1].key).is_fine());
    assert_eq!(c.drives(2)[1].state, MARKED);
    assert!(c.manager.board().snapshot().notices.is_empty());
}

/// A check can take minutes on a failing disk. Nobody has to wait for it.
#[test]
fn the_end_of_a_check() {
    let photos = Photos::on_hfs("plain");
    let slow = || Failing::new(photos.data.clone(), photos.leaves.clone(), 100);
    let begin = |c: &Computer, e: &Entry| {
        let (manager, key, (told, hears)) = (c.manager.clone(), e.key.clone(), mpsc::channel());
        let check = std::thread::spawn(move || manager.check(&key, |done, all| told.send((done, all)).is_ok()));
        // By now, it has begun for sure.
        let (done, all) = hears.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(done < all, "{done} of {all}");
        (check, hears)
    };
    let within = |limit: u64, what: &str, start: Instant| assert!(start.elapsed() < Duration::from_secs(limit), "{what}: {:?}", start.elapsed());

    // Ejecting it.
    let dev = slow();
    let (c, all) = Computer::with_failing(&dev, 1, false);
    let (check, _hears) = begin(&c, &all[0]);
    let start = Instant::now();
    assert_eq!(c.manager.eject(&all[0].key, false), Reply::Done);
    within(3, "ejecting", start);
    assert_eq!(check.join().unwrap(), CheckEnd::Closed);
    // Now nobody has the disk open any more.
    assert_eq!(Arc::strong_count(&dev), 2);

    // The user does not want to wait any longer.
    assert_eq!(c.manager.open(&all[0].key), Reply::Done);
    let e = c.drives(1).remove(0);
    let (check, hears) = begin(&c, &e);
    drop(hears);
    let start = Instant::now();
    assert_eq!(check.join().unwrap(), CheckEnd::Stopped);
    within(3, "stopping", start);
    assert_eq!(c.drives(1)[0].state, ONLY_READING);

    // Pulling it out.
    let (check, _hears) = begin(&c, &e);
    dev.fail_at(vec![0..u64::MAX], 0);
    c.manager.remove("failing");
    let start = Instant::now();
    assert!(matches!(check.join().unwrap(), CheckEnd::Closed | CheckEnd::Failed(_)));
    within(3, "pulling it out", start);
    c.wait("empty list", |s| s.entries.is_empty());
    assert!(c.manager.board().snapshot().notices.is_empty());
}

/// Somebody allows writing on another volume in the same container. What the check reads could change from then on.
#[test]
fn a_check_next_to_a_volume_that_changes() {
    let photos = Photos::on_apfs(&[volume("Fotos"), volume("Musik")], 0);
    let dev = Failing::new(photos.data.clone(), photos.leaves.clone(), 100);
    let (c, all) = Computer::with_failing(&dev, 2, false);
    let ((told, hears), manager, key) = (mpsc::channel(), c.manager.clone(), all[0].key.clone());
    let check = std::thread::spawn(move || manager.check(&key, |_, _| told.send(()).is_ok()));
    hears.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(c.manager.set_write(&all[1].key, true, false, false), Reply::Done);
    assert_eq!(check.join().unwrap(), CheckEnd::Closed);
    assert_eq!(c.drives(2)[1].state, State::Ready(None));
    // Both can go on together if the check begins later.
    dev.fail_at(Vec::new(), 0);
    let is_over = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            for n in 0u32.. {
                fs::write(root(&all[1]).join("Lied.mp3"), vec![n as u8; 100_000]).unwrap();
                if is_over.load(Ordering::Relaxed) {
                    return;
                }
            }
        });
        for _ in 0..10 {
            let report = look_for_errors(&c, &all[0].key);
            assert!(report.is_fine() && report.files > 1000, "{report:?}");
        }
        is_over.store(true, Ordering::Relaxed);
    });
}

/// The whole way, as the programs of the user go it.
#[test]
fn a_check_through_the_pipe() {
    let photos = Photos::on_hfs("plain");
    let dev = Failing::new(photos.data.clone(), photos.leaves.clone(), 100);
    let (c, all) = Computer::with_failing(&dev, 1, false);
    let healthy = Fake::new(image("journaled"));
    c.plug_in(&healthy);
    let name = format!("\\\\.\\pipe\\HfsDriveCheckTest{}", std::process::id());
    std::thread::spawn({
        let (manager, name) = (c.manager.clone(), name.clone());
        move || pipe::serve(manager, &name)
    });
    let start = Instant::now();
    while let Err(e) = pipe::list(&name) {
        assert!(start.elapsed() < Duration::from_secs(5), "{e}");
    }
    let other = c.drives(2).into_iter().find(|e| e.key != all[0].key).unwrap();
    assert!(matches!(pipe::check(&name, &other.key, |_, _| true).unwrap(), CheckEnd::Done(r) if r.is_fine()));
    assert_eq!(pipe::check(&name, "77.1", |_, _| true).unwrap(), CheckEnd::Unknown);
    // What the drive says about its hardware comes the same way.
    let health = Some(Health { unreadable: 7, temperature: Some(-3), ..Health::default() });
    *healthy.health.lock().unwrap() = health;
    assert_eq!([&other.key, &all[0].key, "77.1"].map(|key| pipe::health(&name, key).unwrap()), [health, None, None]);

    // Somebody stops it, and that also ends it over there.
    let mut told = 0;
    assert_eq!(pipe::check(&name, &all[0].key, |_, _| { told += 1; told < 3 }).unwrap(), CheckEnd::Stopped);
    let failed = || { std::thread::sleep(Duration::from_millis(1500)); dev.failed_reads() };
    assert_eq!(failed(), failed(), "somebody still reads");

    // Everything arrives, also names with characters that are not in every alphabet.
    dev.fail_at(photos.leaves.clone(), 0);
    let here = look_for_errors(&c, &all[0].key);
    let CheckEnd::Done(there) = pipe::check(&name, &all[0].key, |_, _| true).unwrap() else { panic!() };
    assert!(there == here && here.has_damage(), "{here:?}");
    assert!(here.problems.values().any(|f| f.names.iter().any(|n| n.starts_with("\\Fotos"))), "{here:?}");
}

// ---- setting up a disk for a Mac ----

fn setup(d: &DiskEntry, kind: Kind, label: &str) -> Setup {
    divided(d, &[(kind, label, 0)])
}

fn divided(d: &DiskEntry, parts: &[(Kind, &str, u64)]) -> Setup {
    let parts = parts.iter().map(|&(kind, label, size)| Part { kind, label: label.into(), size }).collect();
    Setup { disk: d.number, seen: d.seen.clone(), parts, force: false }
}

#[track_caller]
fn only_disk(c: &Computer) -> DiskEntry {
    let (mut all, silent) = c.manager.disks(Duration::from_secs(10));
    assert_eq!((all.len(), silent), (1, 0), "{all:?}");
    all.remove(0)
}

/// What somebody has formatted can be used at once, whatever was on the disk before.
#[test]
fn setting_up_a_disk() {
    let disk = Fake::new(image("journaled"));
    let c = Computer::new();
    c.plug_in(&disk);
    let old = c.drives(1).remove(0);
    let mut seen = Vec::new();
    for (kind, label) in [(Kind::HfsPlus, "Größe 1"), (Kind::Apfs, "日本"), (Kind::Apfs, "Noch einmal"), (Kind::HfsPlus, "Zurück")] {
        let d = only_disk(&c);
        let before = c.manager.board().snapshot().entries.remove(0);
        assert_eq!((d.name.as_str(), d.size, d.fitness), ("Fake Disk", 64 << 20, Fitness::Good));
        assert_eq!(d.volumes, [(before.letter, before.label.clone()), (Some('Q'), "Windows".into())]);
        assert!(!seen.contains(&d.seen), "every state of the disk is another one");
        seen.push(d.seen.clone());
        let mut last = (0, 0);
        let end = c.manager.set_up(setup(&d, kind, label), |done, all| { last = (done, all); true });
        let e = c.manager.board().snapshot().entries.remove(0);
        assert!(e.letter.is_some() && end == SetupEnd::Done(vec![e.letter]), "{end:?}");
        assert_eq!((e.label.as_str(), e.state, e.write, e.apfs), (label, State::Ready(None), true, kind == Kind::Apfs));
        let key = e.key.clone();
        assert!(!root(&e).join("Dokumente").exists() && fs::read_dir(root(&e)).unwrap().next().is_none());
        for n in 0..20 {
            fs::write(root(&e).join(format!("Datei {n}.txt")), vec![n; 50_000]).unwrap();
        }
        // Only looking at it or using it changes nothing about what the user has seen.
        assert_eq!(only_disk(&c).seen, only_disk(&c).seen);
        assert_eq!(c.manager.eject(&key, false), Reply::Done);
        if kind == Kind::HfsPlus {
            disk.check();
        } else {
            apfs_in_order(&disk);
        }
        assert_eq!(c.manager.open(&key), Reply::Done);
        let e = c.drives(1).remove(0);
        assert!((0..20).all(|n| fs::read(root(&e).join(format!("Datei {n}.txt"))).unwrap() == vec![n; 50_000]));
    }
    assert_ne!(old.label, "Zurück");
    assert_eq!(c.manager.board().snapshot().notices, []);
}

/// Several volumes at once. Those for Windows are none of our business, except for their letters.
#[test]
fn dividing_a_disk() {
    let disk = Fake::new({ let mut data = image("journaled"); data.resize(700 << 20, 0); data });
    let c = Computer::new();
    c.plug_in(&disk);
    c.drives(1);
    disk.reserved.store(c.letters, Ordering::Relaxed);
    let small = |kind, name| (kind, name, 64 << 20);
    let mut many = vec![small(Kind::HfsPlus, "Mac")];
    many.extend(["1", "2", "3", "4", "5", "6", "7", "8"].map(|n| small(Kind::ExFat, n)));
    many.push(small(Kind::Apfs, "Rest"));
    let wishes: [&[(Kind, &str, u64)]; 4] = [
        &[(Kind::HfsPlus, "Mac", 200 << 20), (Kind::ExFat, "Windows", 0)],
        &many,
        &[(Kind::ExFat, "Eins", 100 << 20), (Kind::Apfs, "Zwei", 200 << 20), (Kind::ExFat, "Drei", 100 << 20), (Kind::HfsPlus, "Vier", 0)],
        &[(Kind::ExFat, "Nur Windows", 0)],
    ];
    for parts in wishes {
        let d = only_disk(&c);
        let end = c.manager.set_up(divided(&d, parts), |_, _| true);
        let all = c.manager.board().snapshot().entries;
        // Every part has its letter, in the order in which they are on the disk.
        let (mut mac, mut windows) = (all.iter(), 'Q'..);
        let expected = parts.iter().map(|p| if p.0 == Kind::ExFat { windows.next() } else { mac.next().unwrap().letter });
        assert_eq!(end, SetupEnd::Done(expected.collect()));
        let places: Vec<u64> = scan(&*disk.medium()).unwrap().iter().zip(parts).filter(|(_, w)| w.0 == Kind::ExFat).map(|(p, _)| p.offset).collect();
        assert_eq!(disk.asked.lock().unwrap().pop(), Some(places));
        assert!(all.iter().map(|e| (e.label.as_str(), e.state, e.write)).eq(parts.iter().filter(|p| p.0 != Kind::ExFat).map(|p| (p.1, State::Ready(None), true))), "{all:?}");
        for (n, e) in all.iter().enumerate() {
            fs::write(root(e).join("Datei.txt"), vec![n as u8; 70_000]).unwrap();
        }
        for (n, e) in all.iter().enumerate() {
            assert!(fs::read(root(e).join("Datei.txt")).unwrap() == vec![n as u8; 70_000]);
        }
        for p in scan(&*disk.medium()).unwrap().iter().zip(parts).filter(|(_, w)| w.0 == Kind::ExFat).map(|(p, _)| p) {
            support::exfat::look(&*disk.medium(), p.offset, p.len).unwrap();
        }
    }
    // What does not fit changes nothing.
    let d = only_disk(&c);
    let before = disk.medium().snapshot();
    let end = c.manager.set_up(divided(&d, &[(Kind::ExFat, "Eins", 650 << 20), (Kind::HfsPlus, "Zwei", 0)]), |_, _| true);
    assert!(matches!(end, SetupEnd::Failed { empty: false, .. }) && disk.medium().snapshot() == before, "{end:?}");
}

/// If anything is not as it should be, not a single byte on the disk may change.
#[test]
fn disks_that_must_not_be_erased() {
    let data = image("special");
    let refused = |disk: &Arc<Fake>, c: &Computer, s: Setup, expected: SetupEnd| {
        // Ejecting the volume notes that this has happened.
        assert_eq!(c.manager.set_up(s, |_, _| true), expected);
        let now = disk.medium().snapshot();
        assert!(now == data, "{expected:?}: something was written");
    };
    // Inside of the computer.
    let (disk, c) = (Fake::with(data.clone(), false, false), Computer::new());
    c.plug_in(&disk);
    let number: u32 = c.drives(1)[0].key.split('.').next().unwrap().parse().unwrap();
    assert_eq!(c.manager.disks(Duration::from_secs(10)), (Vec::new(), 0));
    let blind = Setup { disk: number, seen: String::new(), parts: vec![Part { kind: Kind::Apfs, label: "Weg".into(), size: 0 }], force: true };
    refused(&disk, &c, blind.clone(), SetupEnd::Refused);
    refused(&disk, &c, Setup { disk: 77, ..blind }, SetupEnd::Unknown);
    drop(c);

    let (disk, c) = (Fake::with(data.clone(), true, true), Computer::new());
    c.plug_in(&disk);
    c.drives(1);
    let d = only_disk(&c);
    // A name that cannot be.
    let end = c.manager.set_up(setup(&d, Kind::HfsPlus, "a/b"), |_, _| true);
    assert!(matches!(end, SetupEnd::Failed { empty: false, .. }), "{end:?}");
    // The switch on the card.
    disk.protected.store(true, Ordering::Relaxed);
    assert_eq!(only_disk(&c).fitness, Fitness::Locked);
    refused(&disk, &c, setup(&d, Kind::Apfs, "Weg"), SetupEnd::Refused);
    disk.protected.store(false, Ordering::Relaxed);
    // Another program uses it. After that, the old volume is there again.
    disk.in_use.store(true, Ordering::Relaxed);
    refused(&disk, &c, setup(&d, Kind::Apfs, "Weg"), SetupEnd::Busy);
    disk.in_use.store(false, Ordering::Relaxed);
    let e = c.drives(1).remove(0);
    // A file on it is open.
    let file = fs::File::open(fs::read_dir(root(&e)).unwrap().map(|f| f.unwrap().path()).find(|p| p.is_file()).unwrap()).unwrap();
    refused(&disk, &c, setup(&d, Kind::Apfs, "Weg"), SetupEnd::InUse(1));
    drop(file);
    // Somebody has put another card into the reader.
    let other = image("journaled");
    *disk.media.lock().unwrap() = Some(MemDevice::new(other.clone()));
    assert_eq!(c.manager.set_up(setup(&d, Kind::Apfs, "Weg"), |_, _| true), SetupEnd::Changed);
    assert!(disk.medium().snapshot() == other);
    // Cards that were made from the same image look the same, but Windows has noticed the change.
    *disk.media.lock().unwrap() = Some(MemDevice::new(data.clone()));
    disk.changes.store(2, Ordering::Relaxed);
    refused(&disk, &c, setup(&d, Kind::Apfs, "Weg"), SetupEnd::Changed);
    // Several disks that Windows uses as one.
    let spaces = [0x8F, 0xAF, 0x5C, 0xE7, 0x80, 0xF6, 0xEE, 0x4C, 0xAF, 0xA3, 0xB0, 0x01, 0xE5, 0x6E, 0xFC, 0x2D];
    let mut pool = gpt(512, &[(APFS, &vec![0; 70 << 20])]);
    let entries = 1024;
    pool[entries..entries + 16].copy_from_slice(&spaces);
    *disk.media.lock().unwrap() = Some(MemDevice::new(pool));
    assert_eq!(c.manager.disks(Duration::from_secs(10)), (Vec::new(), 0));
    *disk.media.lock().unwrap() = None;
    assert_eq!(c.manager.set_up(setup(&d, Kind::Apfs, "Weg"), |_, _| true), SetupEnd::Refused);
    drop(c);

    // Nothing can be read from it. It must not be missing in the list without a word.
    let (silent, c) = (Fake::new(image("journaled")), Computer::new());
    silent.medium().broken.store(true, Ordering::Relaxed);
    c.plug_in(&silent);
    assert_eq!(c.manager.disks(Duration::from_secs(20)), (Vec::new(), 1));
    drop(c);

    let (small, c) = (Fake::new(image("tiny")), Computer::new());
    c.plug_in(&small);
    c.drives(1);
    let d = only_disk(&c);
    assert_eq!(d.fitness, Fitness::Unsuitable);
    assert_eq!(c.manager.set_up(setup(&d, Kind::HfsPlus, "Weg"), |_, _| true), SetupEnd::Refused);
    assert!(small.medium().snapshot() == image("tiny"));
}

/// Files that are open only matter until the user says so.
#[test]
fn setting_up_a_disk_in_use() {
    let (disk, c) = (Fake::new(image("special")), Computer::new());
    c.plug_in(&disk);
    let e = c.drives(1).remove(0);
    let path = fs::read_dir(root(&e)).unwrap().map(|f| f.unwrap().path()).find(|p| p.is_file()).unwrap();
    let file = fs::File::open(path).unwrap();
    let d = only_disk(&c);
    assert_eq!(c.manager.set_up(setup(&d, Kind::HfsPlus, "Neu"), |_, _| true), SetupEnd::InUse(1));
    assert!(matches!(&c.manager.set_up(Setup { force: true, ..setup(&d, Kind::HfsPlus, "Neu") }, |_, _| true), SetupEnd::Done(l) if l[0].is_some()));
    drop(file);
    assert_eq!(c.drives(1)[0].label, "Neu");
}

#[test]
fn setting_up_a_disk_through_the_pipe() {
    let (disk, c) = (Fake::new(image("journaled")), Computer::new());
    c.plug_in(&disk);
    c.drives(1);
    let names = [false, true].map(|is_careful| {
        let name = format!("\\\\.\\pipe\\HfsDriveSetupTest{}-{is_careful}", std::process::id());
        std::thread::spawn({
            let (manager, name) = (c.manager.clone(), name.clone());
            move || pipe::serve_with(manager, &name, is_careful)
        });
        let start = Instant::now();
        while let Err(e) = pipe::list(&name) {
            assert!(start.elapsed() < Duration::from_secs(5), "{e}");
        }
        name
    });
    let d = pipe::disks(&names[0]).unwrap().0.remove(0);
    assert_eq!(d, only_disk(&c));
    // Nobody but an administrator can erase a disk of the whole computer, not even with the code. On GitHub, everything
    // runs as an administrator, so this cannot be tried there.
    let is_admin = pipe::ask(&names[1], &Request::Allow { code: String::new() }).unwrap() != Reply::NeedsAdmin;
    let before = disk.medium().snapshot();
    let mut answers = Vec::new();
    let allow = |code: &str| {
        assert_eq!(code.len(), 32);
        for code in [code, "1234", ""] {
            answers.push(pipe::ask(&names[1], &Request::Allow { code: code.into() }).unwrap());
        }
        std::thread::sleep(Duration::from_millis(1200));
        false
    };
    if !is_admin {
        assert_eq!(pipe::set_up(&names[1], setup(&d, Kind::Apfs, "Weg"), allow, |_, _| true).unwrap(), SetupEnd::Denied);
        assert_eq!(answers, [Reply::NeedsAdmin, Reply::NeedsAdmin, Reply::NeedsAdmin]);
        std::thread::sleep(Duration::from_millis(1200));
    }
    assert!(disk.medium().snapshot() == before);

    // The user stops it in the middle. Then the disk is empty, and everybody knows that.
    disk.slow.store(true, Ordering::Relaxed);
    let mut told = 0;
    let end = pipe::set_up(&names[0], setup(&d, Kind::HfsPlus, "Neu"), |_| panic!(), |done, _| { told += u32::from(done > 0); told < 2 });
    assert_eq!(end.unwrap(), SetupEnd::Stopped(true));
    c.wait("no drives", |s| s.entries.is_empty());
    assert!(scan(&*disk.medium()).unwrap().is_empty());
    // The next attempt works.
    disk.slow.store(false, Ordering::Relaxed);
    let d = pipe::disks(&names[0]).unwrap().0.remove(0);
    let end = pipe::set_up(&names[0], setup(&d, Kind::HfsPlus, "Größe 1"), |_| panic!(), |_, _| true).unwrap();
    let e = c.drives(1).remove(0);
    assert_eq!((end, e.label.as_str()), (SetupEnd::Done(vec![e.letter]), "Größe 1"));
}
