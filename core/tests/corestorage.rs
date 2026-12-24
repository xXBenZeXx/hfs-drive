//! Encrypted HFS+ volumes, as Macs made them before there was APFS.
mod support;

use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::corestorage::CoreStorage;
use hfsplus::describe::{self, Known};
use hfsplus::device::BlockDevice;
use hfsplus::fs;
use hfsplus::partition::{Content, scan};
use hfsplus::volume::ReadOnly;
use std::sync::Arc;
use support::corestorage::*;
use support::crypt::Encryption;
use support::*;

const BLOCK: usize = 4096;
const PASSWORD: &str = "geheim";

fn encryption() -> Option<Encryption> {
    Some(Encryption::with(&[PASSWORD]))
}

fn file(i: u64) -> (String, Vec<u8>) {
    (format!("\\Datei {i}"), Rng(i + 1).bytes([0, 5, 600, 9000, 60_000][i as usize % 5]))
}

/// A volume with 30 files.
fn contents() -> Vec<u8> {
    let (dev, fs) = mount(image("tiny"), true);
    (0..30).map(file).for_each(|(path, data)| fs.put(&path, &data));
    fs.unmount().unwrap();
    dev.snapshot()
}

#[track_caller]
fn check(fs: &fs::FileSystem) {
    for (path, data) in (0..30).map(file) {
        assert!(fs.get(&path) == data, "{path}");
    }
}

/// A volume in several parts that are mixed up.
fn mixed(contents: &[u8]) -> Vec<(usize, usize)> {
    let n = contents.len() / BLOCK;
    vec![(n / 2, 100), (0, 3), (n / 2 + 100, n - n / 2 - 100), (3, n / 2 - 3)]
}

fn container(dev: &Arc<MemDevice>) -> hfsplus::Result<Container> {
    let part = scan(&**dev).unwrap().into_iter().find(|p| p.content == Content::CoreStorage);
    Container::open(dev.clone(), &part.expect("a partition with CoreStorage"))
}

/// Opens the first volume, with the password if it needs one.
fn open(dev: &Arc<MemDevice>, write: bool) -> hfsplus::Result<fs::FileSystem> {
    let c = container(dev)?;
    let fs = match c.open_volume(0, None, write) {
        Err(Error::Encrypted) => c.open_volume(0, Some(&c.unlock(0, PASSWORD)?), write)?,
        done => done?,
    };
    let FileSystem::Hfs(fs) = fs else { panic!("this is not HFS+") };
    Ok(fs)
}

fn open_disk(disk: Vec<u8>) -> hfsplus::Result<fs::FileSystem> {
    open(&MemDevice::new(disk), false)
}

/// Name of the first volume in the log. That is not the name in the volume itself.
fn name(drive: &Partition) -> String {
    let c = container(&MemDevice::new(drive.bytes())).unwrap();
    c.volumes().remove(0).1.expect("a name")
}

#[test]
fn opening_with_a_password() {
    let contents = contents();
    let mut encryption = Encryption::with(&["Grüße", "zweites"]);
    encryption.hint = "wie <immer> & \"überall\"".into();
    let drive = Plan::new(&contents, Some(encryption)).build().bytes();
    for disk in [gpt(512, &[(EFI, &[0; 40960]), (CORE_STORAGE, &drive)]), drive] {
        let dev = MemDevice::new(disk.clone());
        let c = container(&dev).unwrap();
        assert_eq!(c.volumes(), [(0, Some("Alt & <sicher>".to_string()))]);
        assert_eq!(c.password_hint(0), "wie <immer> & \"überall\"");
        assert!(matches!(c.open_volume(0, None, true), Err(Error::Encrypted)));
        for wrong in ["", "grüße", "zweites "] {
            assert!(matches!(c.unlock(0, wrong), Err(Error::WrongPassword)), "{wrong}");
        }
        // An accent can be written in two ways.
        for right in ["Grüße", "Gru\u{308}ße", "zweites"] {
            let key = c.unlock(0, right).unwrap();
            let Ok(FileSystem::Hfs(fs)) = c.open_volume(0, Some(&key), false) else { panic!("{right}") };
            check(&fs);
            assert_eq!(fs.read_only(), Some(ReadOnly::Requested));
        }
        assert!(matches!(c.unlock(1, "zweites"), Err(Error::Corrupt(_))), "there is no second volume");
        assert!(dev.snapshot() == disk, "nothing may be written");
    }
    // The key of one volume does not open another one.
    let mut other = apfs::Volume::new("x");
    other.encryption = self::encryption();
    let other = apfs::Container::with(1000, vec![other]);
    let dev = MemDevice::new(gpt(512, &[(APFS, &other.disk)]));
    let foreign = Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap().unlock(0, PASSWORD).unwrap();
    let c = container(&MemDevice::new(Plan::new(&contents, self::encryption()).build().bytes())).unwrap();
    assert!(matches!(c.open_volume(0, Some(&foreign), false), Err(Error::Encrypted)));
}

#[test]
fn writing() {
    let contents = contents();
    let mut images = Vec::new();
    for (what, encryption, pieces, with_base) in [
        ("whole", encryption(), Vec::new(), false),
        ("encrypted-later", encryption(), Vec::new(), true),
        ("mixed", encryption(), mixed(&contents), false),
        ("mixed-encrypted-later", encryption(), mixed(&contents), true),
        ("not-encrypted", None, mixed(&contents), false),
    ] {
        let drive = Plan { pieces, with_base, ..Plan::new(&contents, encryption) }.build();
        let dev = MemDevice::new(drive.bytes());
        let fs = open(&dev, true).unwrap();
        assert_eq!(fs.read_only(), None, "{what}");
        check(&fs);
        let new = Rng(9).bytes(300_001);
        fs.put("\\neu", &new);
        fs.mkdir("\\Ordner");
        fs.mv("\\Datei 9", "\\Ordner\\verschoben");
        (10..15).for_each(|i| fs.rm(&format!("\\Datei {i}")));
        let h = fs.at("\\Datei 4");
        fs.write(&h, Some(1234), &[7; 3000], false).unwrap();
        fs.close(h).unwrap();
        fs.unmount().unwrap();
        drop(fs);

        let after = dev.snapshot();
        assert!(drive.is_untouched(&after), "{what}: only the contents may change");
        let plain = drive.open(&after);
        let mut changed = file(4).1;
        changed[1234..4234].fill(7);
        for fs in [open_disk(after).unwrap(), mount(plain.clone(), false).1] {
            assert!(fs.get("\\neu") == new && fs.get("\\Ordner\\verschoben") == file(9).1 && fs.get("\\Datei 4") == changed);
            assert_eq!(fs.names("\\").iter().filter(|n| n.starts_with("Datei")).count(), 24, "{what}");
        }
        images.push((what.to_string(), plain));
    }
    fsck_all(&images).unwrap();
}

#[test]
fn any_place_and_any_length() {
    let mut model = contents();
    for with_base in [false, true] {
        let drive = Plan { pieces: mixed(&model), with_base, ..Plan::new(&model, encryption()) }.build();
        let dev = MemDevice::new(drive.bytes());
        let c = CoreStorage::open(dev.clone(), Vec::new()).unwrap();
        let (volume, refused) = c.contents(0, Some(&c.unlock(0, PASSWORD).unwrap())).unwrap();
        assert_eq!((volume.size(), volume.sector_size(), refused), (model.len() as u64, 512, None));
        let (mut rng, size) = (Rng(21), model.len());
        for i in 0..4000 {
            let (at, most) = (rng.below(size), [3, 600, 5000, 70_000][rng.below(4)]);
            let len = rng.below(most).min(size - at);
            // Whole sectors are treated in another way.
            let (at, len) = if i % 3 == 0 { (at / 512 * 512, len / 512 * 512) } else { (at, len) };
            if i % 2 == 0 {
                let data = rng.bytes(len);
                volume.write_at(at as u64, &data).unwrap();
                model[at..at + len].copy_from_slice(&data);
            } else {
                let mut data = vec![0; len];
                volume.read_at(at as u64, &mut data).unwrap();
                assert!(data == model[at..at + len], "{len} bytes at {at}");
            }
        }
        for (at, len) in [(size - 1, 2), (size, 1), (usize::MAX, 1), (usize::MAX - 600, 512)] {
            assert!(volume.read_at(at as u64, &mut vec![0; len]).is_err() && volume.write_at(at as u64, &vec![0; len]).is_err());
        }

        // Several programs change different parts of the same sectors.
        std::thread::scope(|s| {
            for t in 0..8 {
                let volume = &volume;
                s.spawn(move || (0..300).for_each(|i| volume.write_at(i * 512 + t * 64, &[i as u8 ^ t as u8; 64]).unwrap()));
            }
        });
        for i in 0..300 * 8 {
            model[i * 64..][..64].fill((i / 8) as u8 ^ (i % 8) as u8);
        }
        let after = dev.snapshot();
        assert!(drive.open(&after) == model && drive.is_untouched(&after));
        dev.broken.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(volume.read_at(0, &mut [0; 10]).is_err() && volume.write_at(5, &[0; 10]).is_err() && volume.flush().is_err());
    }
}

#[test]
fn startup_disks_have_their_keys_in_a_file() {
    let contents = contents();
    let plan = |passwords: &[&str], updated| {
        let mut e = Encryption::with(passwords);
        e.hint = format!("seit {updated}");
        Plan { keys_in_file: true, with_base: true, picture: 3001, updated, ..Plan::new(&contents, Some(e)) }
    };
    let recovery_key = "ABCD-EFGH-IJKL-MNOP-QRST-UVW2";
    let mut drive = plan(&["neu", recovery_key], 2000).build();
    let [new, old] = [drive.key_file.clone().unwrap(), plan(&["alt"], 1000).build().key_file.unwrap()];
    // This is what the file of another disk looks like without its key.
    let foreign = Rng(2).bytes(5000);
    for (wiped, first, second) in [(false, "P", "R"), (true, "S", "P"), (true, "R", "S")] {
        if wiped {
            drive.log.wipe(FAMILY);
        }
        let boot = [boot(&foreign, "P"), boot(&old, first), boot(&new, second), vec![5; 40960]];
        let mut parts: Vec<(&str, &[u8])> = boot.iter().map(|b| (APPLE_BOOT, &b[..])).collect();
        let partition = drive.bytes();
        parts.insert(2, (CORE_STORAGE, &partition));
        let dev = MemDevice::new(gpt(512, &parts));
        let c = container(&dev).unwrap();
        assert_eq!(c.password_hint(0), "seit 2000");
        assert!(matches!(c.open_volume(0, None, false), Err(Error::Encrypted)));
        assert!(matches!(c.unlock(0, "alt"), Err(Error::WrongPassword)), "the newest keys count");
        for right in ["neu", recovery_key, "abcd efgh ijkl mnop qrst uvw2"] {
            let key = c.unlock(0, right).unwrap();
            let Ok(FileSystem::Hfs(fs)) = c.open_volume(0, Some(&key), true) else { panic!("{right}") };
            assert_eq!(fs.read_only(), None);
            check(&fs);
        }
        // Without the file, nobody can open it.
        let disk = MemDevice::new(gpt(512, &[(CORE_STORAGE, &partition), (APPLE_BOOT, &boot[0])]));
        let c = container(&disk).unwrap();
        assert!(matches!(c.open_volume(0, None, false), Err(Error::Unsupported(_))));
        assert!(matches!(c.unlock(0, "neu"), Err(Error::Unsupported(_))));
        assert_eq!(c.password_hint(0), "");
    }
}

#[test]
fn long_lists_with_keys() {
    let contents = contents();
    let plan = Plan { picture: 60_000, ..Plan::new(&contents, encryption()) };
    let mut drive = plan.build();
    assert!(drive.log.map.contains_key(&(MORE + 4)), "the list has several parts");
    check(&open_disk(drive.bytes()).unwrap());
    // One of the parts is missing.
    drive.log.wipe(MORE + 2);
    assert!(matches!(open_disk(drive.bytes()), Err(Error::Unsupported(_))));
}

#[test]
fn volumes_that_are_not_encrypted() {
    let contents = contents();
    let decrypted = Plan { in_use: 2, ..Plan::new(&contents, encryption()) };
    let mut nothing_known = Plan::new(&contents, None).build();
    nothing_known.log.wipe(FAMILY);
    // A startup disk that was decrypted, but the file with the old keys is still there.
    let mut old = Plan { keys_in_file: true, ..Plan::new(&contents, encryption()) }.build();
    let text = "<dict><key>com.apple.corestorage.lvf.encryption.type</key><string>None</string></dict>";
    let file = old.key_file.take().unwrap();
    old = Plan::new(&contents, None).build();
    old.log.change(&family_objects(text), true);
    let dev = MemDevice::new(gpt(512, &[(CORE_STORAGE, &old.bytes()), (APPLE_BOOT, &boot(&file, "P"))]));
    check(&open(&dev, false).unwrap());
    assert!(container(&dev).unwrap().open_volume(0, None, false).is_ok());
    for drive in [Plan::new(&contents, None).build(), decrypted.build(), nothing_known] {
        let c = container(&MemDevice::new(drive.bytes())).unwrap();
        let Ok(FileSystem::Hfs(fs)) = c.open_volume(0, None, true) else { panic!("it needs no password") };
        assert_eq!(fs.read_only(), None);
        check(&fs);
        assert!(c.unlock(0, PASSWORD).is_err());
        assert_eq!(c.password_hint(0), "");
    }
}

#[test]
fn while_a_mac_is_encrypting() {
    let contents = contents();
    let is_busy = |drive: &Partition| {
        let c = container(&MemDevice::new(drive.bytes())).unwrap();
        let [open, unlock] = [c.open_volume(0, None, false).err(), c.unlock(0, PASSWORD).err()];
        matches!(open, Some(Error::HalfEncrypted)) && matches!(unlock, Some(Error::HalfEncrypted))
    };
    for status in ["Converting", "Pending", "Unknown"] {
        assert!(is_busy(&Plan { status, ..Plan::new(&contents, encryption()) }.build()), "{status}");
    }
    // Every part of a volume has a mark that tells which key it needs.
    let mut drive = Plan { pieces: mixed(&contents), ..Plan::new(&contents, encryption()) }.build();
    let with_marks = |marks: [u64; 4], places: &[(usize, usize, usize)]| {
        let entry = |(&(first, from, len), m): (&(usize, usize, usize), u64)| numbers(&[0, first as u64, len as u64 | m << 54, 0, from as u64]);
        list(&places.iter().zip(marks).map(entry).collect::<Vec<_>>())
    };
    drive.log.change(&[(PIECES, with_marks([1; 4], &drive.places))], true);
    check(&open_disk(drive.bytes()).unwrap());
    drive.log.change(&[(PIECES, with_marks([1, 1, 0, 1], &drive.places))], true);
    assert!(is_busy(&drive));
}

#[test]
fn the_last_complete_change_counts() {
    let contents = contents();
    let plan = Plan { log: 192, ..Plan::new(&contents, encryption()) };
    let mut drive = plan.build();
    let volume = |name: &str| {
        let text = format!(
            "<dict><key>com.apple.corestorage.lv.name</key><string>{name}</string><key>com.apple.corestorage.lv.size</key><integer>{}</integer>\
            <key>com.apple.corestorage.lv.uuid</key><string>1D1D1D1D-1D1D-1D1D-1D1D-1D1D1D1D1D1D</string>\
            <key>com.apple.corestorage.lv.familyUUID</key><string>FAFAFAFA-FAFA-FAFA-FAFA-FAFAFAFAFAFA</string></dict>",
            contents.len()
        );
        volume_object(&text, false)
    };
    // Small changes do not lead to a new label.
    drive.log.change(&[(VOLUME, volume("eins"))], false);
    assert_eq!(name(&drive), "eins");
    let before = drive.log.blocks.clone();
    drive.log.change(&[(12, vec![2]), (VOLUME, volume("zwei"))], false);
    assert_eq!(name(&drive), "zwei");
    // The power failed before everything was written.
    let place = |drive: &Partition, object| drive.log.map[&object] as usize;
    let (volume_at, other_at) = (place(&drive, VOLUME), place(&drive, 12));
    let complete = std::mem::replace(&mut drive.log.blocks[other_at], before[other_at].clone());
    assert_eq!(name(&drive), "eins");
    drive.log.blocks[other_at] = complete;
    // And if a change is missing, later ones do not count either.
    drive.log.change(&[(VOLUME, volume("drei"))], false);
    assert_eq!(name(&drive), "drei");
    let change = std::mem::take(&mut drive.log.blocks[volume_at]);
    assert_eq!(name(&drive), "eins");
    drive.log.blocks[volume_at] = change;

    // Used for years: changes go on in the next part of the log, and it starts again when it is full.
    let objects: Vec<(u64, Vec<u8>)> = drive.log.map.iter().map(|(o, no)| (*o, drive.log.blocks[*no as usize][64..].to_vec())).collect();
    for i in 0..60 {
        let name_now = format!("Nummer {i}");
        let mut all = objects.clone();
        all.iter_mut().filter(|o| o.0 == VOLUME).for_each(|o| o.1 = volume(&name_now));
        drive.log.change(&all, i % 4 != 3);
        assert_eq!(name(&drive), name_now);
        if i % 9 == 0 {
            check(&open_disk(drive.bytes()).unwrap());
        }
    }
    let is_split = |b: &Vec<u8>| b.get(10) == Some(&0x14);
    assert!(drive.log.blocks.iter().all(|b| !b.is_empty()) && drive.log.blocks.iter().any(is_split));

    // A volume that was deleted does not come back, although it still is in the log.
    let mut drive = plan.build();
    drive.log.change(&[(VOLUME + 100, volume("weg"))], true);
    let count = |drive: &Partition| container(&MemDevice::new(drive.bytes())).unwrap().volumes().len();
    assert_eq!(count(&drive), 1, "its kind says that it is something else");
    let no = drive.log.map[&(VOLUME + 100)] as usize;
    drive.log.blocks[no][10..12].copy_from_slice(&[0x1A, 0]);
    seal(&mut drive.log.blocks[no]);
    assert_eq!(count(&drive), 2);
    drive.log.map.remove(&(VOLUME + 100));
    drive.log.change(&[], true);
    assert_eq!(count(&drive), 1);
}

#[test]
fn damaged_places() {
    let contents = contents();
    let mut drive = Plan::new(&contents, encryption()).build();
    let good = drive.bytes();
    let block = |n: usize| n * BLOCK..(n + 2) * BLOCK;
    let log_block = |copy: usize, no: u64| block(drive.log_at[copy] + 2 * no as usize);
    let [family, volume, pieces] = [FAMILY, VOLUME, PIECES].map(|o| drive.log.map[&o]);

    // Both copies of the log have a bad place, but not the same one.
    let mut disk = good.clone();
    disk[log_block(0, family)][..100].fill(0);
    disk[log_block(1, pieces)][..100].fill(0);
    check(&open_disk(disk.clone()).unwrap());
    // The last small change is missing in both. The one before is complete.
    (0..2).for_each(|copy| disk[log_block(copy, volume)][..100].fill(0));
    check(&open_disk(disk.clone()).unwrap());
    // Now something is missing in both that has no other version.
    disk[log_block(0, pieces)][..100].fill(0);
    assert!(matches!(open_disk(disk), Err(Error::Corrupt(_))));
    // The first copy is gone completely.
    let mut disk = good.clone();
    disk[drive.log_at[0] * BLOCK..drive.log_at[1] * BLOCK].fill(0x55);
    check(&open_disk(disk.clone()).unwrap());
    disk[drive.log_at[1] * BLOCK..][..64 * 2 * BLOCK].fill(0);
    assert!(matches!(open_disk(disk), Err(Error::Corrupt(_))));

    // Without the newest label, everything since the one before still is in the log. The first
    // labels are from the time before there was a volume.
    let newest = drive.log.labels.iter().zip(drive.labels_at).max().unwrap().1;
    let mut disk = good.clone();
    disk[block(newest)][..200].fill(0);
    check(&open_disk(disk).unwrap());
    // The label is fine, but what it says about the log is behind it, and that is gone.
    let mut disk = good.clone();
    disk[block(newest + 2)][..48].fill(0);
    let fs = open(&MemDevice::new(disk), true).unwrap();
    assert_eq!(fs.read_only(), Some(ReadOnly::HeaderDamaged));
    check(&fs);
    drive.log.change(&[], true);
    let labels = drive.log.labels;
    assert!(labels.iter().all(|l| l.0 > 0));
    let mut disk = drive.bytes();
    drive.labels_at.iter().for_each(|&at| disk[block(at)][..200].fill(0));
    assert!(matches!(open_disk(disk), Err(Error::Corrupt(_))));

    // The header has a copy at the end. Then nothing is written any more.
    for at in [0, 8, 88, 180, 511] {
        let mut disk = gpt(512, &[(CORE_STORAGE, &good)]);
        let start = scan(&*MemDevice::new(disk.clone())).unwrap()[0].offset as usize;
        disk[start + at] ^= 1;
        let dev = MemDevice::new(disk.clone());
        let fs = open(&dev, true).unwrap();
        assert_eq!(fs.read_only(), Some(ReadOnly::HeaderDamaged));
        check(&fs);
        disk[start + good.len() - 512 + at] ^= 1;
        assert!(dev.snapshot() != disk && matches!(open_disk(disk), Err(Error::Corrupt(_))));
    }

    // A disk that does not answer is something else than a damaged one.
    let dev = MemDevice::new(good);
    let part = scan(&*dev).unwrap().remove(0);
    dev.broken.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(Container::open(dev, &part), Err(Error::Io(_))));
}

#[test]
fn nothing_is_written_if_the_log_contradicts_itself() {
    let contents = contents();
    let drive = || Plan { pieces: mixed(&contents), ..Plan::new(&contents, encryption()) }.build();
    let owners = |change: fn(usize, &mut [u64; 6])| {
        let entry = |(i, &(first, from, len)): (usize, &(usize, usize, usize))| {
            let mut e = [from as u64, len as u64, FAMILY, 0, 0, first as u64];
            change(i, &mut e);
            numbers(&e)
        };
        let mut drive = drive();
        let entries: Vec<_> = drive.places.iter().enumerate().map(entry).collect();
        drive.log.change(&[(OWNERS, list(&entries))], true);
        drive
    };
    let state = |drive: &Partition, write| {
        let dev = MemDevice::new(drive.bytes());
        let fs = open(&dev, write).unwrap();
        check(&fs);
        fs.read_only()
    };
    assert_eq!(state(&owners(|_, _| {}), true), None);
    let changes: [fn(usize, &mut [u64; 6]); 4] =
        [|i, e| e[1] -= (i == 2) as u64, |i, e| e[2] += (i == 0) as u64, |i, e| e[5] += (i == 3) as u64, |i, e| e[0] += (i == 1) as u64];
    for (i, change) in changes.into_iter().enumerate() {
        let drive = owners(change);
        assert_eq!(state(&drive, true), Some(ReadOnly::Unconfirmed), "{i}");
        assert_eq!(state(&drive, false), Some(ReadOnly::Requested), "{i}");
    }
    let mut without = drive();
    without.log.wipe(OWNERS);
    assert_eq!(state(&without, true), Some(ReadOnly::Unconfirmed));
}

#[test]
fn drives_that_cannot_be_opened() {
    let contents = contents();
    let blocks = (contents.len() / BLOCK) as u64;
    let with = |entries: &[[u64; 5]]| {
        let mut drive = Plan::new(&contents, encryption()).build();
        drive.log.change(&[(PIECES, list(&entries.iter().map(|e| numbers(e)).collect::<Vec<_>>()))], true);
        open_disk(drive.bytes())
    };
    let from = Plan::new(&contents, encryption()).build().places[0].1 as u64;
    check(&with(&[[0, 0, blocks, 0, from]]).unwrap());
    // One part is on the other disk of a Fusion Drive.
    let second_disk = 1 << 48;
    assert!(matches!(with(&[[0, 0, 100, 0, from], [0, 100, blocks - 100, 0, from + 100 + second_disk]]), Err(Error::Unsupported(_))));
    // Outside of the partition, and twice at the same place.
    for wrong in [[0, 0, blocks, 0, from + 100_000], [0, 1 << 60, blocks, 0, from], [0, 0, u64::from(u32::MAX), 0, 1 << 47]] {
        assert!(matches!(with(&[wrong]), Err(Error::Corrupt(_))));
    }
    assert!(matches!(with(&[[0, 0, blocks, 0, from], [0, 10, 20, 0, from]]), Err(Error::Corrupt(_))));
    // The end is missing. That does not matter as long as nobody needs it.
    let mut drive = Plan::new(&contents, encryption()).build();
    drive.log.change(&[(PIECES, list(&[numbers(&[0, 0, blocks - 1, 0, from])]))], true);
    let dev = MemDevice::new(drive.bytes());
    let fs = open(&dev, true).unwrap();
    assert_eq!(fs.read_only(), Some(ReadOnly::Unconfirmed));
    check(&fs);

    let header = |at: usize, value: u8| {
        let mut disk = Plan::new(&contents, encryption()).build().bytes();
        let end = disk.len();
        for start in [0, end - 512] {
            disk[start + at] = value;
            seal(&mut disk[start..start + 512]);
        }
        open_disk(disk)
    };
    // Another checksum, key length or kind of encryption, or impossible sizes.
    for (at, value) in [(90, 2), (168, 32), (172, 1), (48, 1), (49, 0), (50, 1), (96, 1), (97, 0), (99, 0x80)] {
        assert!(matches!(header(at, value), Err(Error::Unsupported(_))), "{at}");
    }
    let empty = gpt(512, &[(CORE_STORAGE, &[0; 65536])]);
    assert!(matches!(open_disk(empty), Err(Error::Corrupt(_))));
}

/// Whatever is on a disk, reading it must end, and it must end without a crash.
#[test]
fn damaged_drives_do_no_harm() {
    let contents = contents();
    let mut drives: Vec<Partition> = [(0, false), (20_000, true)]
        .map(|(picture, with_base)| {
            let encryption = Some(Encryption { rounds: 1, ..Encryption::with(&[PASSWORD]) });
            Plan { picture, with_base, pieces: mixed(&contents), ..Plan::new(&contents, encryption) }.build()
        })
        .into();
    let good: Vec<Vec<u8>> = drives.iter().map(Partition::bytes).collect();
    let (mut rng, mut opened) = (Rng(5), 0);
    for _ in 0..400 {
        let i = rng.below(2);
        let (drive, mut disk) = (&mut drives[i], good[i].clone());
        let spoil = |b: &mut [u8], rng: &mut Rng| {
            for _ in 0..1 + rng.below(5) {
                let at = [8 + rng.below(56), 64 + rng.below(200), 8 + rng.below(b.len() - 8)][rng.below(3)];
                b[at] = [0, 0xFF, b[at] ^ 1 << rng.below(8), rng.next() as u8, b'<', b'0'][rng.below(6)];
            }
            seal(b);
        };
        let used: Vec<usize> = (0..drive.log.blocks.len()).filter(|&n| !drive.log.blocks[n].is_empty()).collect();
        for _ in 0..1 + rng.below(3) {
            match rng.below(8) {
                0 => {
                    let end = disk.len();
                    spoil(&mut disk[..512], &mut rng);
                    disk.copy_within(..512, end - 512);
                }
                1 => drive.labels_at.iter().for_each(|&at| spoil(&mut disk[at * BLOCK..][..2 * BLOCK], &mut rng)),
                2 => {
                    // What the label says about the log.
                    let at = (drive.labels_at[rng.below(4)] + 2) * BLOCK + rng.below(48);
                    disk[at] = rng.next() as u8;
                }
                _ => {
                    let no = used[rng.below(used.len())];
                    let before = drive.log.blocks[no].clone();
                    spoil(&mut drive.log.blocks[no], &mut rng);
                    drive.write_log(&mut disk, no);
                    drive.log.blocks[no] = before;
                }
            }
        }
        let dev = MemDevice::new(disk);
        if !matches!(scan(&*dev).unwrap()[..], [ref p] if p.content == Content::CoreStorage) {
            continue;
        }
        let disk: Arc<dyn BlockDevice> = dev.clone();
        assert!(!describe::volumes(&disk, &scan(&*dev).unwrap()[0], &|_| Known::default()).is_empty());
        let Ok(c) = container(&dev) else { continue };
        let _ = (c.volumes(), c.password_hint(0));
        if let Ok(fs) = open(&dev, rng.below(2) == 0) {
            opened += 1;
            for (path, _) in (0..30).map(file) {
                if let Ok((h, _)) = fs.open(&w(&path)) {
                    let _ = fs.read(&h, 0, &mut vec![0; 70_000]);
                    let _ = fs.close(h);
                }
            }
        }
    }
    assert!((100..400).contains(&opened), "{opened}");
}
