//! Disk images and backups that a user opens, with real drive letters. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::manager::{Manager, number_of};
use hfsdrive::protocol::{CheckEnd, Entry, Notice, Password, Problem, Reply, State};
use hfsplus::check::Problem as Error;
use hfsplus::volume::ReadOnly;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use support::apfs::{self, Volume};
use support::crypt::Encryption;
use support::image::{self, *};
use support::*;

/// Somebody with a folder of images.
struct User {
    images: Arc<Manager>,
    folder: PathBuf,
}

impl User {
    fn new(name: &str) -> User {
        let folder = std::env::temp_dir().join(format!("hfsdrive-images-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        User { images: Manager::for_images(), folder }
    }
    fn put(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.folder.join(name);
        fs::write(&path, data).unwrap();
        path
    }
    fn volumes(&self, image: u32) -> Vec<Entry> {
        self.images.board().snapshot().entries.into_iter().filter(|e| number_of(&e.key) == image).collect()
    }
    /// Opens an image and waits until everything about it is known.
    #[track_caller]
    fn open(&self, path: &Path) -> Vec<Entry> {
        let number = self.images.open_image(path);
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let all = self.volumes(number);
            if !all.is_empty() && all.iter().all(|e| e.state != State::Opening) {
                assert!(all.iter().all(|e| e.image && !e.external));
                return all;
            }
            assert!(Instant::now() < end, "{all:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Closes an image. Then its file must not be in use any more.
    #[track_caller]
    fn close(&self, image: u32, file: &Path) {
        self.images.close_image(image);
        let end = Instant::now() + Duration::from_secs(10);
        while !self.volumes(image).is_empty() || fs::remove_file(file).is_err() {
            assert!(Instant::now() < end, "the image is still in use");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[track_caller]
    fn unlock(&self, e: &Entry, password: &str) -> Reply {
        self.images.unlock(&e.key, Password::new(password.into()))
    }
}

impl Drop for User {
    fn drop(&mut self) {
        self.images.stop();
        let _ = fs::remove_dir_all(&self.folder);
    }
}

fn root(e: &Entry) -> PathBuf {
    format!("{}:\\", e.letter.expect("a drive letter")).into()
}

/// A disk with one volume and a file on it.
fn disk() -> Vec<u8> {
    let (dev, fs) = mount(support::image("journaled"), true);
    fs.put("\\Notiz.txt", b"Hallo");
    fs.unmount().unwrap();
    gpt(512, &[(HFS, &dev.snapshot())])
}

/// Floppy disks from the time before 1998 are mostly plain copies, or have the header of DiskCopy 4.2.
#[test]
fn an_old_floppy_disk() {
    let user = User::new("floppy");
    let mut damaged = support::image("old");
    let name = b"Number 50";
    let at = damaged.windows(name.len()).position(|x| x == name).unwrap();
    // The node with this file no longer looks like one.
    damaged[at / 512 * 512 + 8] = 0;
    let copied = image::diskcopy(&support::image("old"), &[0; 38_400]);
    for (name, data, why) in [
        ("Diskette.img", support::image("old"), ReadOnly::OldFormat),
        ("DiskCopy.image", copied, ReadOnly::OldFormat),
        ("Defekt.dsk", damaged, ReadOnly::OldDamaged),
    ] {
        let path = user.put(name, &data);
        let all = user.open(&path);
        let [e] = &all[..] else { panic!("{all:?}") };
        assert_eq!((e.label.as_str(), e.state, e.write), ("untitled", State::Ready(Some(why)), false));
        assert_eq!(fs::read(root(e).join("Size 512")).unwrap().len(), 512);
        assert_eq!(fs::write(root(e).join("neu.txt"), b"").unwrap_err().raw_os_error(), Some(19));
        user.close(number_of(&e.key), &path);
    }
}

/// Damage in the list of files only turns out when somebody opens the folder. Then everybody can see it.
#[test]
fn a_damaged_list_of_files() {
    let user = User::new("damaged");
    let (dev, fs) = mount(support::image("plain"), true);
    fs.mkdir("\\Fotos");
    (0..100).for_each(|i| fs.put(&format!("\\Fotos\\Bild {i}.jpg"), b"Bild"));
    fs.unmount().unwrap();
    let mut data = dev.snapshot();
    let name: Vec<u8> = "Bild 50.jpg".encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect();
    let at = data.windows(name.len()).position(|x| x == name).unwrap();
    data[at / 4096 * 4096..][..4096].fill(0);
    let path = user.put("Kaputt.dmg", &gpt(512, &[(HFS, &data)]));
    let all = user.open(&path);
    let [e] = &all[..] else { panic!("{all:?}") };
    assert_eq!(e.state, State::Ready(Some(ReadOnly::Requested)));
    assert_eq!(fs::read_dir(root(e).join("Fotos")).unwrap().count(), 100);
    let end = Instant::now() + Duration::from_secs(10);
    while user.volumes(number_of(&e.key))[0].state != State::Ready(Some(ReadOnly::ListDamaged)) {
        assert!(Instant::now() < end, "{:?}", user.volumes(number_of(&e.key)));
        std::thread::sleep(Duration::from_millis(20));
    }
    user.close(number_of(&e.key), &path);
}

/// The copy of a drive that was not ejected, and its journal is damaged. The image opens, and says that it is an older state.
#[test]
fn an_image_without_its_last_changes() {
    let user = User::new("older");
    let (dev, fs) = mount(support::image("journaled"), true);
    fs.put("\\Notiz.txt", b"Hallo");
    fs.flush(None).unwrap();
    let mut data = dev.snapshot();
    let number = |at: usize, len: usize| data[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b));
    let info = number(1024 + 12, 4) * number(1024 + 40, 4);
    data[info..info + 512].fill(0);
    let path = user.put("Kopie.dmg", &gpt(512, &[(HFS, &data)]));
    let all = user.open(&path);
    let [e] = &all[..] else { panic!("{all:?}") };
    assert_eq!((e.state, e.write), (State::Ready(Some(ReadOnly::ChangesLost)), false));
    assert_eq!(fs::read(root(e).join("Notiz.txt")).unwrap(), b"Hallo");
    let text = hfsdrive::text::explanation(e);
    assert!(text.contains("images and backups") && !text.contains("First Aid"), "{text}");
    user.close(number_of(&e.key), &path);
}

#[test]
fn an_image_becomes_a_drive() {
    let user = User::new("drive");
    let path = user.put("Mein Urlaub.dmg", &udif(&disk(), 1 << 20, &ALL, Lists::Modern));
    let all = user.open(&path);
    let [e] = &all[..] else { panic!("{all:?}") };
    assert_eq!((e.state, e.write), (State::Ready(Some(ReadOnly::Requested)), false));
    assert_eq!(user.images.letters(), 1 << (e.letter.unwrap() as u32 - 'A' as u32));
    assert_eq!(fs::read(root(e).join("Notiz.txt")).unwrap(), b"Hallo");
    assert_eq!(fs::write(root(e).join("neu.txt"), b"").unwrap_err().raw_os_error(), Some(19));
    // Nobody can change it, and opening it twice makes no difference.
    assert_eq!(fs::write(&path, b"").unwrap_err().raw_os_error(), Some(32));
    assert_eq!(user.open(&user.folder.join("MEIN URLAUB.DMG")), all);
    // Nothing about it is remembered, and writing is not possible at all.
    assert_eq!(user.images.set_write(&e.key, true, false, true), Reply::Done);
    assert_eq!(user.open(&path), all);

    let file = fs::File::open(root(e).join("Notiz.txt")).unwrap();
    assert_eq!(user.images.eject(&e.key, false), Reply::InUse(1));
    drop(file);
    assert_eq!(user.images.eject(&e.key, false), Reply::Done);
    assert!(!root(e).exists());
    user.close(number_of(&e.key), &path);
}

/// Newer Macs can encrypt the backup on a NAS as a whole, or only the volume in it.
#[test]
fn encrypted_backups() {
    let user = User::new("encrypted");
    let lock = Lock::with("geheim");
    let inside = |password| apfs::time_machine(Some(Encryption::with(&[password]))).disk;
    let nas = |name: &str, disk: &[u8]| {
        let folder = user.folder.join(name);
        bundle(&folder, disk, 1 << 20, Some(&lock));
        user.open(&folder)
    };
    for (name, password) in [("Erikas MacBook.sparsebundle", "geheim"), ("iMac.backupbundle", "anders")] {
        let before = nas(name, &inside(password));
        let [e] = &before[..] else { panic!("{before:?}") };
        let about = (e.state, e.size, e.label.as_str());
        assert_eq!(about, (State::Encrypted, 0, name.rsplit_once('.').unwrap().0));
        assert_eq!(user.unlock(e, "falsch"), Reply::WrongPassword);
        assert_eq!(user.volumes(number_of(&e.key)), before);
        assert_eq!(user.unlock(e, "geheim"), Reply::Done);
        let mut now = user.volumes(number_of(&e.key));
        if password != "geheim" {
            // The volume has a password of its own.
            assert!(now[0].state == State::Encrypted && now[0].size > 0, "{now:?}");
            assert_eq!(user.unlock(&now[0], "geheim"), Reply::WrongPassword);
            assert_eq!(user.unlock(&now[0], password), Reply::Done);
            now = user.volumes(number_of(&e.key));
        }
        assert_eq!(now[0].state, State::Ready(Some(ReadOnly::ApfsSpecial)));
        let mut dates: Vec<_> = fs::read_dir(root(&now[0])).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        dates.retain(|d| d.starts_with("2024"));
        assert!(dates.len() >= 3, "{dates:?}");
    }
    // This goes into a report that is passed on.
    let report = user.images.describe(Duration::from_secs(10)).join("\n");
    assert!(report.contains("sparse bundle of version 2") && report.contains("AES-128"), "{report}");
    for private in ["Erika", "iMac", "geheim", "anders", "Backups", "hfsdrive-images"] {
        assert!(!report.contains(private), "{private}: {report}");
    }
}

#[test]
fn several_volumes_in_one_image() {
    let user = User::new("several");
    let volume = |name: &str| {
        let mut v = Volume::new(name);
        v.file("/a.txt", name.as_bytes());
        v
    };
    let disk = gpt(4096, &[(APFS, &apfs::Container::with(2000, vec![volume("Eins"), volume("Zwei")]).disk)]);
    let all = user.open(&user.put("a.dmg", &udif(&disk, 1 << 20, &[Pack::Lzfse], Lists::Modern)));
    assert_eq!(all.len(), 2);
    for e in &all {
        assert_eq!(fs::read_to_string(root(e).join("a.txt")).unwrap(), e.label);
    }
    assert_ne!(all[0].letter, all[1].letter);
    assert_eq!(user.images.eject(&all[1].key, false), Reply::Done);
    // Another test can have got one of the letters by now.
    let is_there = |e: &Entry| fs::read_to_string(root(e).join("a.txt")).is_ok_and(|t| t == e.label);
    assert!(!all.iter().any(is_there), "the whole image is ejected");
    user.close(number_of(&all[0].key), &user.folder.join("a.dmg"));
}

#[test]
fn what_cannot_be_opened() {
    let user = User::new("failures");
    let state = |path: &Path| match &user.open(path)[..] {
        [e] => (e.state, e.label.clone()),
        all => panic!("{all:?}"),
    };
    let failed = |p| State::Failed(p);
    assert_eq!(state(&user.put("leer.dmg", &[0; 100_000])), (failed(Problem::NothingInside), "leer.dmg".into()));
    assert_eq!(state(&user.folder.join("fehlt.dmg")).0, failed(Problem::Other));
    let locked = Lock::with("x").file(&disk());
    assert_eq!(state(&user.put("halb.dmg", &locked[..200_000])).0, failed(Problem::Damaged));
    let folder = user.folder.join("neuer.sparsebundle");
    bundle(&folder, &disk(), 1 << 20, None);
    fs::write(folder.join("Info.plist"), image::info(1 << 20, 1 << 20, 3)).unwrap();
    assert_eq!(state(&folder), (failed(Problem::Unsupported), "neuer".into()));

    // It is still being downloaded.
    let path = user.put("laden.dmg", &disk());
    let other = fs::OpenOptions::new().write(true).share_mode(0).open(&path).unwrap();
    assert_eq!(state(&path).0, failed(Problem::InUse));
    drop(other);

    // On a NAS, backups often belong to an account of their own.
    let path = user.put("fremd.dmg", &disk());
    let everybody = "*S-1-1-0:(R)";
    assert!(Command::new("icacls").arg(&path).args(["/deny", everybody]).output().unwrap().status.success());
    assert_eq!(state(&path).0, failed(Problem::NoAccess));
}

/// A Mac goes on with its backup while it is open here.
#[test]
fn a_mac_writes_to_the_backup() {
    let user = User::new("changes");
    let folder = user.folder.join("Mac.sparsebundle");
    let (dev, _) = mount(support::image("journaled"), false);
    bundle(&folder, &dev.snapshot(), 1 << 20, None);
    let e = &user.open(&folder)[0];
    let notices = || user.images.board().snapshot().notices;
    let use_it = || fs::read_dir(root(e)).unwrap().count();
    use_it();
    std::thread::sleep(Duration::from_secs(11));
    assert_eq!(notices(), []);
    let mut band = fs::OpenOptions::new().read(true).write(true).open(folder.join("bands").join("0")).unwrap();
    let modified = SeekFrom::Start(1024 + 20);
    band.seek(modified).unwrap();
    let mut date = [0; 4];
    band.read_exact(&mut date).unwrap();
    date[3] ^= 1;
    band.seek(modified).unwrap();
    band.write_all(&date).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while notices().is_empty() {
        assert!(Instant::now() < end, "nobody has noticed it");
        // A file that Windows does not have in memory yet.
        let _ = fs::read_dir(root(e).join(format!("{:?}", Instant::now()).replace([':', '"'], "")));
        use_it();
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(matches!(&notices()[..], [(_, Notice::Changed, label)] if *label == e.label));
}

/// Looking for errors in images: one that is in order, one that is damaged, and an encrypted one.
#[test]
fn checking_images() {
    let user = User::new("check");
    let look = |e: &Entry| match user.images.check(&e.key, |_, _| true) {
        CheckEnd::Done(report) => report,
        end => panic!("{end:?}"),
    };
    let good = disk();
    let mut damaged = good.clone();
    let name: Vec<u8> = "Notiz.txt".encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect();
    // The record of the file behind its name. The journal has older copies of it.
    let all: Vec<usize> = (0..damaged.len() - name.len()).filter(|&at| damaged[at..].starts_with(&name)).collect();
    all.iter().for_each(|at| damaged[at + name.len() - 2..][..200].fill(0xFF));
    for (name, data, is_good) in [("Gut.dmg", &good, true), ("Kaputt.dmg", &damaged, false)] {
        let path = user.put(name, data);
        let e = user.open(&path).remove(0);
        let report = look(&e);
        assert_eq!((report.is_fine(), report.has_damage(), report.files), (is_good, !is_good, u64::from(is_good)), "{report:?}");
        let state = if is_good { ReadOnly::Requested } else { ReadOnly::MarkedDamaged };
        assert_eq!(user.volumes(number_of(&e.key))[0].state, State::Ready(Some(state)));
        // Afterwards, nobody holds on to the file.
        user.close(number_of(&e.key), &path);
    }

    let mut v = Volume::new("Geheim");
    v.encryption = Some(Encryption::with(&["Passwort"]));
    let path = user.put("Geheim.dmg", &apfs::Container::with(300, vec![v]).disk);
    let e = user.open(&path).remove(0);
    assert_eq!(user.images.check(&e.key, |_, _| true), CheckEnd::Unknown);
    assert_eq!(user.unlock(&e, "Passwort"), Reply::Done);
    // This image does not say which blocks are in use.
    let report = look(&e);
    assert_eq!(report.problems.keys().collect::<Vec<_>>(), [&Error::Broken]);
    user.close(number_of(&e.key), &path);
}

/// While a Mac goes on with its backup, nobody can say whether something is wrong. Afterwards, that works again.
#[test]
fn checking_a_backup_that_changes() {
    let user = User::new("check-changes");
    let folder = user.folder.join("Mac.sparsebundle");
    let (dev, _) = mount(support::image("journaled"), false);
    bundle(&folder, &dev.snapshot(), 1 << 20, None);
    let e = &user.open(&folder)[0];
    let look = || user.images.check(&e.key, |_, _| true);
    assert!(matches!(look(), CheckEnd::Done(r) if r.is_fine()));
    let is_over = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut band = fs::OpenOptions::new().write(true).open(folder.join("bands").join("0")).unwrap();
            for n in 0u32.. {
                // The date of the last change.
                band.seek(SeekFrom::Start(1024 + 20)).unwrap();
                band.write_all(&n.to_be_bytes()).unwrap();
                if is_over.load(Ordering::Relaxed) {
                    return;
                }
            }
        });
        let results: Vec<CheckEnd> = (0..20).map(|_| look()).collect();
        is_over.store(true, Ordering::Relaxed);
        assert!(results.contains(&CheckEnd::Disturbed), "{results:?}");
    });
    assert!(matches!(look(), CheckEnd::Done(r) if r.is_fine()));
    assert_eq!(user.volumes(number_of(&e.key))[0].state, State::Ready(Some(ReadOnly::Requested)));
}
