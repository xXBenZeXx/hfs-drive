//! Plugging in, ejecting, standby and unplugging, with disks in memory. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::disk::{Change, DiskInfo, Watch};
use hfsdrive::manager::{Manager, Source};
use hfsdrive::pipe;
use hfsdrive::protocol::{Entry, Notice, Password, Problem, Reply, Request, Snapshot, State};
use hfsdrive::settings::Settings;
use hfsdrive::win::wide;
use hfsplus::device::{BlockDevice, SubDevice};
use hfsplus::partition::{Content, Partition, scan};
use hfsplus::volume::{ReadOnly, Volume};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use support::corestorage::{self, Plan};
use support::crypt::Encryption;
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
    listener: Mutex<Option<Arc<Listener>>>,
    /// Volumes for which Windows was asked to take back useless letters, for every time.
    useless_letters: Mutex<Vec<Vec<(u64, u64)>>>,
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
            useless_letters: Mutex::default(),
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
        DiskInfo { name: "Fake Disk".into(), external: self.0.external, removable_media: self.0.removable_media, image: None }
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
    fn remove_useless_letters(&self, volumes: &[(u64, u64)]) -> bool {
        self.0.useless_letters.lock().unwrap().push(volumes.to_vec());
        false
    }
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

    let s = pc.wait("all volumes", |s| s.entries.len() == 4 && matches!(s.entries[3].state, State::Failed(_)));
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
    let ready = State::Ready(Some(ReadOnly::Apfs));
    assert_eq!(shown, [
        ("Macintosh HD - Data", ready, true),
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

    // The wish to write is not even remembered.
    assert_eq!(pc.manager.set_write(&photos.key, true, false, false), Reply::Done);
    let now = pc.manager.board().snapshot();
    assert_eq!((now.entries[2].write, now.entries[2].state), (false, ready));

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
    assert_eq!(open.state, State::Ready(Some(ReadOnly::Apfs)));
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
    assert_eq!(pipe::list(&name).unwrap().entries[0].state, State::Ready(Some(ReadOnly::Apfs)));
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
        let before = disk.useless_letters.lock().unwrap().len();
        pc.plug_in(&other);
        let end = Instant::now() + Duration::from_secs(10);
        while disk.useless_letters.lock().unwrap().len() == before {
            assert!(Instant::now() < end, "the disk was not looked at");
            std::thread::sleep(Duration::from_millis(50));
        }
        pc.pull_out(&other);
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
