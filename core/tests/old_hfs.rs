//! HFS, the format from before 1998. The image was made with Apple's own `mkfs.hfsplus -h` and filled by
//! hfsutils, which writes this format without knowing anything about this program.
mod support;
use hfsplus::any::FileSystem;
use hfsplus::bytes::*;
use hfsplus::describe::{Known, volumes};
use hfsplus::device::{BlockDevice, SubDevice};
use hfsplus::fs::{Basics, Info};
use hfsplus::partition::{Content, scan};
use hfsplus::volume::ReadOnly;
use hfsplus::{Error, Result};
use std::sync::Arc;
use support::work::*;
use support::*;

const DAY: u64 = 24 * 60 * 60 * 10_000_000;

/// What the files on the image are filled with.
fn content(number: usize, len: usize) -> Vec<u8> {
    (0..len).map(|k| (31 * number + 7 * k + k / 251) as u8).collect()
}

fn try_open(disk: &Arc<MemDevice>) -> Result<FileSystem> {
    let part = scan(&**disk)?.into_iter().find(|p| p.content == Content::HfsStandard).ok_or(Error::NotFound)?;
    FileSystem::open_volume(Arc::new(SubDevice::new(disk.clone(), part.offset, part.len)), true)
}

fn open(image: Vec<u8>) -> FileSystem {
    try_open(&MemDevice::new(image)).unwrap()
}

#[test]
fn everything_on_it() {
    let fs = open(image("old"));
    let mut top = fs.names("\\");
    top.sort();
    let mut expected = vec![
        ".dot", "Empty", "Folder", "Grüße ÄÖÜ.txt", "Icon␍", "In many pieces", "Size 0", "Size 1", "Size 5000", "Size 511", "Size 512",
        "Size 513", "What… A", "What？ A", "What？ A／test＊.txt", "a name with 31 characters 12345", "ends with a dot．", "ｃon",
    ];
    expected.sort();
    assert_eq!(top, expected);
    for (i, size) in [0, 1, 511, 512, 513, 5000].into_iter().enumerate() {
        assert!(fs.get(&format!("\\Size {size}")) == content(i, size), "{size}");
    }
    assert_eq!((fs.names("\\Empty").len(), fs.names("\\Folder"), fs.names("\\Folder\\Inside").len()), (0, vec!["Inside".to_string()], 120));
    (10..130).for_each(|i| assert!(fs.get(&format!("\\Folder\\Inside\\Number {i}")) == content(i, 5 * i)));
    assert!(fs.get("\\In many pieces") == content(8, 150_000));

    // Upper and lower case are the same, and the path comes back as it is on the disk.
    let (h, info) = fs.open(&w("\\GRÜßE äöü.TXT")).unwrap();
    assert_eq!((String::from_utf16_lossy(h.path()), info.size, h.is_linked()), ("\\Grüße ÄÖÜ.txt".to_string(), 40, false));
    let error = |path: &str| fs.lookup(&w(path)).unwrap_err();
    assert!(matches!(error("\\Grusse"), Error::NotFound) && matches!(error("\\nothing\\x"), Error::PathNotFound));
    assert!(matches!(error("\\Size 1\\x"), Error::PathNotFound));
    let looks = |name: &str| { let i = fs.lookup(&w(name)).unwrap(); (i.folder, i.hidden, i.read_only) };
    assert_eq!([looks("\\Size 1"), looks("\\Size 511"), looks("\\Size 512")], [(false, true, false), (false, false, true), (false, false, false)]);
    assert_eq!((looks("\\"), looks("\\Folder")), ((true, false, false), (true, false, false)));

    let i = fs.volume_info().unwrap();
    assert_eq!((String::from_utf16_lossy(&i.label), i.total, i.free), ("untitled".into(), 3194 * 512, 1_320_960));
    assert_eq!((fs.format(), fs.block_size(), fs.is_case_sensitive()), ("HFS", 512, false));
}

#[test]
fn reading_in_places() {
    let fs = open(image("old"));
    let (h, all) = (fs.at("\\In many pieces"), content(8, 150_000));
    let mut rng = Rng(5);
    for _ in 0..2000 {
        let (at, len) = (rng.below(151_000), rng.below(20_000));
        let mut buf = vec![0xEE; len];
        let n = fs.read(&h, at as u64, &mut buf).unwrap();
        assert_eq!(n, len.min(all.len().saturating_sub(at)));
        assert!(n == 0 || buf[..n] == all[at..at + n]);
        assert!(buf[n..].iter().all(|&b| b == 0xEE));
    }
    let (folder, _) = fs.open(&w("\\Folder\\Inside")).unwrap();
    assert!(matches!(fs.read(&folder, 0, &mut [0; 5]), Err(Error::IsADirectory)));
    assert!(matches!(fs.list(&h), Err(Error::NotADirectory)) && matches!(fs.entry(&h, &w("x")), Err(Error::NotADirectory)));
    assert_eq!(String::from_utf16_lossy(&fs.entry(&folder, &w("NUMBER 77")).unwrap().name), "Number 77");
    assert_eq!(fs.parent_info(&folder).unwrap(), fs.lookup(&w("\\Folder")).unwrap());
    assert_eq!(fs.parent_info(&h).unwrap(), fs.lookup(&w("\\")).unwrap());
    fs.close(h).unwrap();
    fs.close(folder).unwrap();
}

#[test]
fn nothing_can_be_changed() {
    let (before, disk) = (image("old"), MemDevice::new(image("old")));
    let fs = try_open(&disk).unwrap();
    assert_eq!(fs.read_only(), Some(ReadOnly::OldFormat));
    let (h, basics) = (fs.at("\\Size 512"), Basics { hidden: Some(true), ..Basics::default() });
    let results = [
        fs.write(&h, None, b"x", false).map(|_| ()), fs.write(&h, Some(3), b"x", true).map(|_| ()), fs.set_size(&h, 5).map(|_| ()),
        fs.set_allocation(&h, 5000).map(|_| ()), fs.set_basics(&h, &basics).map(|_| ()), fs.overwrite(&h, &basics).map(|_| ()),
        fs.create(&w("\\neu"), false, &basics).map(|_| ()), fs.create(&w("\\neu"), true, &basics).map(|_| ()), fs.can_delete(&w("\\Empty")),
        fs.delete(&w("\\Size 512")), fs.rename(&w("\\Size 512"), &w("\\neu"), false), fs.set_label(&w("Neu")),
    ];
    assert!(results.iter().all(|r| matches!(r, Err(Error::ReadOnly))), "{results:?}");
    fs.flush(Some(&h)).unwrap();
    fs.close(h).unwrap();
    fs.flush(None).and(fs.tick()).and(fs.fall_asleep()).unwrap();
    assert!(fs.wake_up().unwrap() && !fs.is_unfinished());
    fs.unmount().unwrap();
    assert!(disk.snapshot() == before);
}

/// Old Macs note the time on the wall. Somebody else has to say what that means.
#[test]
fn dates() {
    let mut fs = open(image("old"));
    let looks = |fs: &FileSystem, path: &str| { let i = fs.lookup(&w(path)).unwrap(); (i.created, i.modified, i.changed, i.accessed) };
    let (file, volume) = (looks(&fs, "\\Size 1"), fs.created());
    // The clock on the wall showed 14:34 on December 26, 2026.
    let two = 13_442_716_800 * 10_000_000 + DAY * 14 / 24;
    assert!(file.0 > two + DAY / 48 && file.0 < two + DAY / 24 && file.0 == file.1 && file.1 == file.2 && file.2 == file.3, "{file:?}");
    fs.convert_local_dates(|d| d - DAY / 24);
    assert_eq!((looks(&fs, "\\Size 1").0, looks(&fs, "\\Folder\\Inside").0 < file.0, fs.created()), (file.0 - DAY / 24, true, volume - DAY / 24));
    // Others already know what their dates mean.
    let mut plus = FileSystem::open_volume(MemDevice::new(image("plain")), false).unwrap();
    let before = plus.created();
    plus.convert_local_dates(|_| 0);
    assert_eq!(plus.created(), before);
}

#[test]
fn used_by_somebody_else() {
    let disk = MemDevice::new(image("old"));
    let fs = try_open(&disk).unwrap();
    assert!(!fs.has_changed().unwrap() && fs.is_still_there().unwrap());
    disk.sleep(None);
    assert!(fs.wake_up().unwrap());
    assert!(fs.get("\\Size 5000") == content(5, 5000));

    // An old Mac has written something.
    let mut other = image("old");
    let count = be32(&other, 1024 + 70);
    put_be32(&mut other, 1024 + 70, count + 1);
    disk.sleep(Some(other));
    let h = fs.at("\\Size 5000");
    assert!(fs.read(&h, 0, &mut [0; 10]).is_err() && fs.is_outdated());
    assert!(!fs.wake_up().unwrap() && fs.has_changed().unwrap() && fs.is_still_there().unwrap());
    disk.replace(image("plain"));
    assert!(!fs.is_still_there().unwrap());
}

#[test]
fn a_report_has_no_names() {
    let disk: Arc<dyn BlockDevice> = MemDevice::new(image("old"));
    let lines = volumes(&disk, &scan(&*disk).unwrap()[0], &|_| Known::default()).join("\n");
    assert!(lines.contains("3194 blocks of 512") && lines.ends_with("opens") && !lines.contains("untitled"), "{lines}");
}

/// Where a node of the catalog is. The header only knows its first three pieces, and that is enough here.
fn node(image: &[u8], n: usize) -> Option<usize> {
    let h = &image[1024..];
    assert_eq!(be32(h, 20), 512);
    let mut left = n;
    for at in [150, 154, 158] {
        let (start, count) = (usize::from(be16(h, at)), usize::from(be16(h, at + 2)));
        if left < count {
            return Some(usize::from(be16(h, 28)) * 512 + (start + left) * 512);
        }
        left -= count;
    }
    None
}

/// The first nodes with files and folders, in their order.
fn leaves(image: &[u8]) -> Vec<usize> {
    let link = |at: usize| Some(be32(image, at) as usize).filter(|&n| n != 0).and_then(|n| node(image, n));
    std::iter::successors(link(node(image, 0).unwrap() + 14 + 10), |&at| link(at)).collect()
}

fn count(fs: &FileSystem) -> usize {
    let mut n = 0;
    walk_all(fs, "", &mut |_, _| n += 1);
    n
}

/// One part of the list cannot be read. Everything else is still there, and the user hears about it.
#[test]
fn a_damaged_list() {
    let good = image("old");
    let (all, leaves) = (count(&open(good.clone())), leaves(&good));
    assert!(leaves.len() > 5, "{}", leaves.len());
    let nodes: [fn(&mut [u8]); 3] = [|n| n[8] = 0, |n| n[..4].copy_from_slice(&[0xFF; 4]), |n| n[510] = 0xFF];
    for (i, damage) in nodes.into_iter().enumerate() {
        let mut bad = good.clone();
        damage(&mut bad[leaves[leaves.len() / 2]..][..512]);
        let fs = open(bad);
        assert_eq!(fs.read_only(), Some(ReadOnly::OldDamaged), "{i}");
        let now = count(&fs);
        assert!(now > all - 20 && now <= all, "{i}: {now} of {all}");
        assert!(fs.get("\\Size 1") == content(1, 1));
    }
    // A chain that leads back to its start.
    let mut bad = good.clone();
    let first = be32(&good, node(&good, 0).unwrap() + 14 + 10);
    put_be32(&mut bad, leaves[2], first);
    let fs = open(bad);
    assert_eq!((fs.read_only(), count(&fs)), (Some(ReadOnly::OldDamaged), all));

    // Even without the top folder or the start of the list, there is something to show, but not without all of it.
    for at in [leaves[0], node(&good, 0).unwrap()] {
        let mut bad = good.clone();
        bad[at..at + 512].fill(0);
        let fs = open(bad);
        assert_eq!(fs.volume_info().unwrap().label, open(good.clone()).volume_info().unwrap().label);
        let now = count(&fs);
        assert!(now > all - 20 && now <= all + 2, "{now} of {all}");
    }
    // Nothing at all is left.
    let mut bad = good.clone();
    (1024 * 3..bad.len()).step_by(512).filter(|&at| good[at + 8] == 0xFF).for_each(|at| bad[at..at + 512].fill(0));
    assert!(matches!(try_open(&MemDevice::new(bad)), Err(Error::Corrupt(_))));
    for (at, value) in [(18, 0xFFFF), (18, 0), (20, 1), (22, 0), (22, 700), (28, 0xFFFF)] {
        let mut bad = good.clone();
        put_be16(&mut bad, 1024 + at, value);
        assert!(try_open(&MemDevice::new(bad)).is_err(), "{at}");
    }
}

/// The path of a folder without a name would be the one of the folder it is in, and a copy would never end. But the
/// name is there a second time.
#[test]
fn a_folder_without_a_name() {
    let mut bad = image("old");
    let name = b"Inside";
    // The other one is in the record that leads from the number of the folder to its name.
    let places: Vec<usize> = (0..bad.len() - 6).filter(|&i| &bad[i..i + 6] == name && bad[i - 1] == 6 && bad[i - 7] >= 11).collect();
    let is_key = |&&i: &&usize| bad[(i + name.len()).next_multiple_of(2)] == 1;
    let at = *places.iter().find(is_key).unwrap();
    bad[at - 1] = 0;
    let fs = open(bad);
    assert_eq!((fs.names("\\Folder"), fs.read_only()), (vec!["Inside".to_string()], Some(ReadOnly::OldDamaged)));
}

/// The place of a file cannot be right. Nobody gets the contents of others instead.
#[test]
fn a_file_that_is_nowhere() {
    let good = image("old");
    let name = b"Size 5000";
    let key = good.windows(name.len()).position(|x| x == name).unwrap();
    let data = (key + name.len()).next_multiple_of(2);
    assert_eq!((good[data], be32(&good, data + 26)), (2, 5000));
    let right = open(good.clone()).get("\\Size 5000");
    for (at, value, left) in [(74, 0xFFF0, 0), (76, 0, 0), (76, 3, 3), (76, 0xFFFF, 0)] {
        let mut bad = good.clone();
        put_be16(&mut bad, data + at, value);
        let fs = open(bad);
        match fs.open(&w("\\Size 5000")) {
            Err(Error::Corrupt(_)) if left == 0 => {}
            Ok((h, _)) if left > 0 => {
                // What is still known of it can be read.
                for (i, block) in right.chunks(512).enumerate() {
                    let mut buf = vec![0; block.len()];
                    let r = fs.read(&h, i as u64 * 512, &mut buf);
                    assert!(if i < left { r.is_ok() && buf == block } else { matches!(r, Err(Error::Corrupt(_))) }, "{at}, block {i}");
                }
            }
            r => panic!("{at}, {value}: {:?}", r.map(|_| ())),
        }
        assert!(fs.get("\\Size 513") == content(4, 513));
    }
}

/// Whatever is on the disk, nothing may crash or go on forever.
#[test]
fn random_damage() {
    let good = image("old");
    let nodes: Vec<usize> = (0..).map_while(|n| node(&good, n)).collect();
    let pieces = usize::from(be16(&good, 1024 + 28)) * 512 + usize::from(be16(&good, 1024 + 134)) * 512;
    let mut opened = 0;
    for seed in runs(400) {
        let (mut rng, mut bad) = (Rng(seed * 104_729 + 7), good.clone());
        for _ in 0..1 + rng.below(6) {
            let at = match rng.below(5) { 0 => 1026 + rng.below(160), 1 => pieces + rng.below(4096), 2 => nodes[0] + rng.below(500), _ => nodes[rng.below(nodes.len())] + rng.below(508) };
            match rng.below(3) {
                0 => bad[at] ^= 1 << rng.below(8),
                1 => put_be16(&mut bad, at, [0, 1, 511, 512, 0x7FFF, 0xFFFF][rng.below(6)]),
                _ => put_be32(&mut bad, at, [0, 1, 2, 0x7FFF_FFFF, u32::MAX][rng.below(5)]),
            }
        }
        let Ok(fs) = try_open(&MemDevice::new(bad)) else { continue };
        opened += 1;
        let mut buf = vec![0; 200_000];
        walk_all(&fs, "", &mut |path, _| if let Ok((h, _)) = fs.open(&w(path)) {
            let _ = fs.read(&h, 0, &mut buf);
            fs.close(h).unwrap();
        });
    }
    assert!(opened > 100, "{opened}");
}

/// Lists what is on the images in the folder OLD_IMAGES, for a comparison with other programs.
#[test]
fn list_images() {
    let Some(folder) = std::env::var_os("OLD_IMAGES") else { return };
    let mut all: Vec<_> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()).collect();
    all.sort();
    for path in all {
        let fs = open(std::fs::read(&path).unwrap());
        let i = fs.volume_info().unwrap();
        println!("IMAGE\t{}\t{}\t{}\t{}\t{:?}", path.file_name().unwrap().display(), String::from_utf16_lossy(&i.label), i.total, i.free, fs.read_only());
        walk_all(&fs, "", &mut |path, info| {
            let sum = if info.folder { String::new() } else { sum(&fs, path).unwrap() };
            println!("ITEM\t{path}\t{}\t{}\t{}\t{}\t{sum}", info.size, info.created, info.modified, info.hidden);
        });
    }
}

fn walk_all(fs: &FileSystem, folder: &str, f: &mut dyn FnMut(&str, &Info)) {
    let (h, _) = fs.open(&w(&format!("{folder}\\"))).unwrap();
    for e in fs.list(&h).unwrap().entries {
        let path = format!("{folder}\\{}", String::from_utf16_lossy(&e.name));
        f(&path, &e.info);
        if e.info.folder {
            walk_all(fs, &path, f);
        }
    }
    fs.close(h).unwrap();
}
