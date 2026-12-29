//! Disk images in all forms. They are put together in `support/image.rs`.
mod support;

use hfsplus::Error;
use hfsplus::any::FileSystem;
use hfsplus::device::SubDevice;
use hfsplus::image::{Image, is_image};
use hfsplus::partition::{Content, scan};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use support::image::{self, *};
use support::*;

const PASSWORD: &str = "geheim";

/// A folder that is gone after the test.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("hfsdrive-image-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Folder(path)
    }
    fn put(&self, name: &str, data: &[u8]) {
        std::fs::write(self.0.join(name), data).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file(i: u64) -> (String, Vec<u8>) {
    let size = [0, 5, 600, 9000, 60_000][i as usize % 5];
    // Some contents repeat themselves, others do not.
    let data = if i % 2 == 0 { Rng(i + 1).bytes(size) } else { (0..size).map(|k| (k / 9 % 200) as u8).collect() };
    (format!("\\Datei {i}"), data)
}

/// A disk with a volume and 30 files on it.
fn disk() -> Vec<u8> {
    let (dev, fs) = mount(support::image("tiny"), true);
    (0..30).map(file).for_each(|(path, data)| fs.put(&path, &data));
    fs.unmount().unwrap();
    gpt(512, &[(HFS, &dev.snapshot())])
}

/// Compares everything with the disk the image was made from.
#[track_caller]
fn check(image: &Image, disk: &[u8]) {
    let dev = image.disk().unwrap();
    assert_eq!((dev.size(), dev.sector_size()), (disk.len() as u64, 512));
    let mut all = vec![1u8; disk.len()];
    dev.read_at(0, &mut all).unwrap();
    assert!(all == disk, "the contents are different");
    // Several programs read at once.
    std::thread::scope(|s| {
        for seed in 1..5 {
            let dev = &dev;
            s.spawn(move || {
                let mut rng = Rng(seed);
                for _ in 0..60 {
                    let at = rng.below(disk.len());
                    let most = [10, 5000, 300_000][rng.below(3)];
                    let len = rng.below(most).min(disk.len() - at);
                    let mut part = vec![1u8; len];
                    dev.read_at(at as u64, &mut part).unwrap();
                    assert!(part == disk[at..at + len], "{len} bytes at {at}");
                }
            });
        }
    });
    assert!(dev.read_at(disk.len() as u64 - 5, &mut [0; 6]).is_err());
    let p = scan(&*dev).unwrap().into_iter().find(|p| p.content == Content::HfsPlus).unwrap();
    let fs = FileSystem::open_volume(Arc::new(SubDevice::new(dev, p.offset, p.len)), false).unwrap();
    for (path, data) in (0..30).map(file) {
        let (h, info) = fs.open(&w(&path)).unwrap();
        let mut b = vec![0; info.size as usize];
        assert_eq!(fs.read(&h, 0, &mut b).unwrap(), data.len());
        assert!(b == data, "{path}");
        fs.close(h).unwrap();
    }
}

fn open(data: Vec<u8>) -> hfsplus::Result<Image> {
    Image::new(MemDevice::new(data))
}

#[test]
fn compressed_images() {
    let disk = disk();
    for (piece, packs) in [(1 << 20, &ALL[..]), (65536, &ALL), (512 * 7, &ALL[2..3])] {
        for lists in [Lists::Modern, Lists::Old] {
            check(&open(udif(&disk, piece, packs, lists)).unwrap(), &disk);
        }
    }
    for pack in ALL {
        let image = open(udif(&disk, 1 << 18, &[pack], Lists::Modern)).unwrap();
        check(&image, &disk);
        let about = image.describe().join(" ");
        assert!(about.contains(&format!("{pack:?}")) && about.contains("Empty"), "{about}");
        assert!(image.disk().unwrap().write_at(0, &[1]).is_err());
    }
}

#[test]
fn images_with_nothing_around_them() {
    let disk = disk();
    check(&open(disk.clone()).unwrap(), &disk);
    check(&open(stub(&disk)).unwrap(), &disk);
    let folder = Folder::new();
    folder.put("x.dmg", &disk);
    let image = Image::open(&folder.0.join("x.dmg")).unwrap();
    check(&image, &disk);
    assert!(!image.can_change() && image.disk().unwrap().write_at(0, &[1]).is_err());
    #[cfg(windows)]
    assert!(std::fs::write(folder.0.join("x.dmg"), b"").is_err(), "nobody can change the file while it is open");
    drop(image);
    folder.put("x.dmg", b"");
    assert_eq!(Image::open(&folder.0.join("x.dmg")).unwrap().disk().unwrap().size(), 0);
    assert!(matches!(Image::open(&folder.0.join("y.dmg")), Err(Error::Io(_))));
}

/// Copies of floppy disks have a header, and sometimes something behind the disk that nobody needs any more.
#[test]
fn floppy_disks() {
    let (disk, folder) = (disk(), Folder::new());
    let tags = Rng(4).bytes(disk.len() / 512 * 12);
    let about = |image: &Image| image.describe().join(" ");
    for tags in [&tags[..], &[]] {
        folder.put("x.image", &diskcopy(&disk, tags));
        let image = Image::open(&folder.0.join("x.image")).unwrap();
        check(&image, &disk);
        assert!(about(&image).contains("DiskCopy 4.2") && about(&image).contains("right checksum"), "{}", about(&image));
        assert!(image.disk().unwrap().write_at(0, &[1]).is_err());
    }
    let whole = diskcopy(&disk, &tags);
    check(&open(whole[..84 + disk.len()].to_vec()).unwrap(), &disk);
    check(&open([&whole[..], &[0; 100]].concat()).unwrap(), &disk);
    assert!(matches!(open(whole[..83 + disk.len()].to_vec()), Err(Error::Corrupt(_))), "a part of the disk is missing");

    // Apple's own program calculates the same for these bytes.
    let counting: Vec<u8> = (0..1024).map(|i| i as u8).collect();
    let mut small = diskcopy(&counting, &[]);
    small[72..76].copy_from_slice(&0x0004_0400u32.to_be_bytes());
    assert!(about(&open(small.clone()).unwrap()).contains("right checksum"));
    // Somebody has changed the disk with an emulator.
    small[500] ^= 1;
    let image = open(small.clone()).unwrap();
    assert!(about(&image).contains("wrong checksum"));
    assert_eq!(image.disk().unwrap().size(), 1024);

    // Others only look a bit like that.
    for (at, new) in [(0, 64), (64, 1), (67, 1), (66, 0), (82, 0), (83, 1)] {
        let mut other = small.clone();
        other[at] = new;
        let image = open(other.clone()).unwrap();
        assert!(about(&image).contains("nothing but the disk"), "{at}: {}", about(&image));
        assert_eq!(image.disk().unwrap().size(), other.len() as u64);
    }
    for len in [0, 1, 83, 84] {
        let image = open(vec![0; len]).unwrap();
        assert_eq!(image.disk().unwrap().size(), len as u64);
    }
}

#[test]
fn sparse_images() {
    let disk = disk();
    // With bands of 512 bytes, the list of the bands needs several pages.
    for band in [512, 4096, 100 * 512, 1 << 20] {
        let data = sparse_image(&disk, band);
        assert!(data.len() < disk.len(), "something should be missing");
        check(&open(data).unwrap(), &disk);
    }
}

#[test]
fn folders_with_bands() {
    let disk = disk();
    for band in [4096, 100 * 512, 1 << 20, 1 << 24] {
        let folder = Folder::new();
        assert!(!is_image(&folder.0));
        bundle(&folder.0, &disk, band, None);
        assert!(is_image(&folder.0));
        let image = Image::open(&folder.0).unwrap();
        assert!(image.can_change());
        check(&image, &disk);
        // Only as much of a band counts as fits in.
        let first = folder.0.join("bands").join("0");
        let mut longer = std::fs::read(&first).unwrap();
        longer.resize(band, 0);
        longer.extend([9; 100]);
        std::fs::write(&first, longer).unwrap();
        image.rest();
        check(&image, &disk);
    }
}

/// A Mac writes the description again and again, and for a moment it is empty.
#[test]
fn the_description_exists_twice() {
    let (disk, folder) = (disk(), Folder::new());
    bundle(&folder.0, &disk, 1 << 20, None);
    folder.put("Info.plist", b"");
    check(&Image::open(&folder.0).unwrap(), &disk);
    std::fs::remove_file(folder.0.join("Info.plist")).unwrap();
    std::fs::remove_file(folder.0.join("token")).unwrap();
    check(&Image::open(&folder.0).unwrap(), &disk);
    folder.put("Info.bckup", b"<plist><dict></dict></plist>");
    assert!(matches!(Image::open(&folder.0), Err(Error::Io(_))));
    folder.put("Info.plist", b"nothing");
    assert!(matches!(Image::open(&folder.0), Err(Error::Corrupt(_))));
}

/// Only what was never written is empty. Everything else has to be an error, for example if the
/// connection to a NAS is lost.
#[test]
fn missing_parts_are_not_empty_without_a_reason() {
    let (disk, folder) = (disk(), Folder::new());
    let nas = folder.0.join("nas");
    bundle(&nas, &disk, 1 << 20, None);
    let image = Image::open(&nas).unwrap();
    let dev = image.disk().unwrap();
    let mut b = [0u8; 512];
    dev.read_at(0, &mut b).unwrap();
    image.rest();
    std::thread::sleep(std::time::Duration::from_millis(3100));
    image.rest();
    let gone = folder.0.join("gone");
    std::fs::rename(&nas, &gone).unwrap();
    assert!(dev.read_at(0, &mut b).is_err());
    std::fs::rename(&gone, &nas).unwrap();
    check(&image, &disk);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let other = folder.0.join("other");
        bundle(&other, &disk, 1 << 20, None);
        let first = other.join("bands").join("0");
        let locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&first).unwrap();
        let image = Image::open(&other).unwrap();
        assert!(image.disk().unwrap().read_at(0, &mut b).is_err());
        drop(locked);
        check(&image, &disk);
    }
    drop((image, dev));
    std::fs::rename(nas.join("bands"), nas.join("other")).unwrap();
    assert!(matches!(Image::open(&nas), Err(Error::Io(_))), "without the bands, the disk would look empty");
}

#[test]
fn encrypted_images() {
    let disk = disk();
    for (key_len, old) in [(16, false), (32, false), (16, true), (32, true)] {
        let lock = Lock { key_len, old, passwords: vec!["anderes", PASSWORD], ..Lock::with("") };
        let folder = Folder::new();
        bundle(&folder.0, &disk, 1 << 20, Some(&lock));
        let inside = [disk.clone(), udif(&disk, 1 << 18, &ALL, Lists::Modern), sparse_image(&disk, 1 << 16)];
        let images = inside.iter().map(|i| open(lock.file(i))).chain([Image::open(&folder.0)]);
        for image in images.map(Result::unwrap) {
            assert!(matches!(image.disk(), Err(Error::Encrypted)));
            assert!(matches!(image.unlock("falsch"), Err(Error::WrongPassword)));
            assert!(matches!(image.disk(), Err(Error::Encrypted)));
            image.unlock(PASSWORD).unwrap();
            check(&image, &disk);
            let about = image.describe().join(" ");
            assert!(about.contains(&format!("AES-{}", key_len * 8)) && !about.contains(PASSWORD), "{about}");
        }
    }
}

/// An accent can be typed in two ways.
#[test]
fn passwords_with_accents() {
    let image = open(Lock::with("Gr\u{fc}n").file(&disk())).unwrap();
    image.unlock("Gru\u{308}n").unwrap();
    let image = open(Lock::with("Gru\u{308}n").file(&disk())).unwrap();
    image.unlock("Gr\u{fc}n").unwrap();
}

#[test]
fn what_cannot_be_opened() {
    let (disk, folder) = (disk(), Folder::new());
    let unsupported = |data: Vec<u8>| matches!(open(data), Err(Error::Unsupported(_)));
    let damaged = |data: Vec<u8>| matches!(open(data), Err(Error::Corrupt(_)));
    let change = |mut data: Vec<u8>, at: usize, new: &[u8]| {
        data[at..at + new.len()].copy_from_slice(new);
        data
    };
    let udif = udif(&disk, 1 << 18, &ALL, Lists::Modern);
    let end = udif.len() - 512;
    assert!(unsupported(change(udif.clone(), end + 60, &3u32.to_be_bytes())), "split into several files");
    assert!(damaged(change(udif.clone(), end + 216, &u64::MAX.to_be_bytes())));
    assert!(damaged(change(udif.clone(), end + 224, &100u64.to_be_bytes())));
    assert!(unsupported(change(disk.clone(), 0, b"shdw")), "ASIF");
    let sparse = sparse_image(&disk, 512);
    assert!(unsupported(change(sparse.clone(), 7, &[4])));
    assert!(damaged(change(sparse.clone(), 8, &[0; 4])));
    assert!(damaged(change(sparse.clone(), 20, &5000u64.to_be_bytes())));
    let locked = Lock::with(PASSWORD).file(&disk);
    assert!(damaged(locked[..200_000].to_vec()), "the end is missing");
    for at in [8, 12, 16, 20, 24, 28, 32] {
        assert!(unsupported(change(locked.clone(), at, &[0, 0, 0, 77])), "{at}");
    }
    assert!(damaged(change(locked.clone(), 52, &[0, 0, 2, 1])));
    let first = u64::from_be_bytes(locked[100..108].try_into().unwrap()) as usize;
    assert!(damaged(change(locked.clone(), first + 100, &[0; 4])), "a key without a single byte");
    assert!(unsupported(Lock { passwords: vec![], ..Lock::with("") }.file(&disk)), "only a certificate opens it");
    let old = [&disk[..], b"cdsaencr"].concat();
    assert!(unsupported(old));

    bundle(&folder.0, &disk, 1 << 20, None);
    folder.put("Info.plist", image::info(disk.len(), 1 << 20, 3).as_bytes());
    assert!(matches!(Image::open(&folder.0), Err(Error::Unsupported(_))), "a later version");
    folder.put("Info.plist", image::info(disk.len(), 0, 1).replace("sparsebundle", "other").as_bytes());
    folder.put("Info.bckup", b"");
    assert!(matches!(Image::open(&folder.0), Err(Error::Corrupt(_))));
}

/// Whatever is in the file, it must neither crash nor take long, and what can be read has to be right
/// if the damage is somewhere else.
#[test]
fn damaged_images() {
    let disk = disk();
    let lock = Lock { rounds: 1, ..Lock::with(PASSWORD) };
    let packed = udif(&disk, 1 << 16, &ALL, Lists::Modern);
    let sparse = sparse_image(&disk, 1 << 14);
    let old = udif(&disk, 1 << 16, &ALL, Lists::Old);
    let all = [packed.clone(), old, sparse.clone(), lock.file(&packed), lock.file(&sparse), diskcopy(&disk, &[7; 1200])];
    let next = AtomicU32::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                loop {
                    let round = next.fetch_add(1, Ordering::Relaxed);
                    if round >= 400 {
                        break;
                    }
                    let mut rng = Rng(u64::from(round) + 1);
                    let mut data = all[round as usize % all.len()].clone();
                    // Mostly where something is described: at the start or at the end.
                    let near = [data.len(), 5000][rng.below(2)];
                    for _ in 0..1 + rng.below(4) {
                        let at = if rng.below(2) == 0 { rng.below(near) } else { data.len() - 1 - rng.below(near) };
                        let new = [0, 0xFF, 1, rng.next() as u8][rng.below(4)];
                        let end = (at + [1, 4, 8, 600][rng.below(4)]).min(data.len());
                        data[at..end].fill(new);
                    }
                    if rng.below(8) == 0 {
                        data.truncate(rng.below(data.len()));
                    }
                    let Ok(image) = open(data) else { continue };
                    let _ = image.unlock(PASSWORD);
                    let _ = image.describe();
                    let Ok(dev) = image.disk() else { continue };
                    let _ = scan(&*dev);
                    let mut b = vec![0u8; 100_000];
                    for at in (0..dev.size().min(4 << 20)).step_by(b.len()) {
                        let n = (dev.size() - at).min(b.len() as u64) as usize;
                        let _ = dev.read_at(at, &mut b[..n]);
                    }
                }
            });
        }
    });
}
