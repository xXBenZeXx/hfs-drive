// Changing APFS volumes. A checker of our own looks at every block afterwards. All of this runs a second time
// with encrypted volumes, see apfs_write_encrypted.rs.
mod support;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::collections::BTreeMap;
use std::sync::Arc;
use support::blank::*;
use support::check::{Report, check, everything, report};
use support::work::volume_in;
use support::*;

#[track_caller]
fn in_order(disk: &Disk) -> Report {
    check(disk.count(), &disk.contents()).unwrap_or_else(|e| panic!("{e}"))
}

fn open(disk: &Arc<Disk>, number: usize) -> FileSystem {
    let container = Container::open(disk.clone(), &scan(&**disk).unwrap()[0]).unwrap();
    let fs = volume_in(&container, number, true);
    assert_eq!(fs.read_only(), None, "{:?}", fs.warning());
    fs
}

#[test]
fn an_empty_container_is_in_order() {
    for count in [1024, 9000, 32768, 40_000, 400_000, 6_000_000] {
        let disk = blank(count, &[volume("Eins"), Wanted { case_sensitive: true, ..volume("Zwei") }]);
        in_order(&disk);
        let fs = open(&disk, 1);
        assert_eq!(s(&fs.volume_info().unwrap().label), "Zwei");
        assert!(fs.names("\\").is_empty());
    }
}

/// The numbers are from containers that Macs have made, from 4 MB to 5 TB.
#[test]
fn empty_containers_have_the_limits_of_a_mac() {
    let known = [
        (1014, 1, 1),
        (7643, 1, 3),
        (8192, 1, 3),
        (13_558, 1, 3),
        (15_360, 1, 4),
        (20_480, 1, 5),
        (32_256, 1, 8),
        (262_144, 1, 116),
        (15_276_027, 3, 512),
        (536_819_702, 44, 512),
        (1_342_126_070, 110, 512),
    ];
    for (count, pool, all) in known {
        assert_eq!(queue_limits(count), (pool, all), "{count} blocks");
    }
}

#[test]
fn a_new_name_for_the_volume() {
    let disk = blank(1024, &[volume("Alt")]);
    let fs = open(&disk, 0);
    fs.set_label(&w("Neuer Name")).unwrap();
    fs.unmount().unwrap();
    in_order(&disk);
    assert_eq!(s(&open(&disk, 0).volume_info().unwrap().label), "Neuer Name");
}

#[test]
fn a_few_files() {
    let disk = blank(2048, &[volume("Test")]);
    let fs = open(&disk, 0);
    fs.put("\\Grüße.txt", b"Hallo");
    fs.mkdir("\\Ordner");
    fs.put("\\Ordner\\groß", &vec![7; 300_000]);
    fs.put("\\leer", b"");
    fs.flush(None).unwrap();
    in_order(&disk);
    fs.mv("\\Ordner\\groß", "\\klein");
    fs.rm("\\Ordner");
    fs.rm("\\leer");
    fs.put("\\klein", b"12345");
    fs.unmount().unwrap();
    let r = in_order(&disk);
    eprintln!("{r:?}");
    let fs = open(&disk, 0);
    assert_eq!(fs.names("\\"), ["Grüße.txt", "klein"]);
    assert_eq!((fs.get("\\klein"), fs.get("\\Grüße.txt")), (b"12345".to_vec(), b"Hallo".to_vec()));
    // Somebody who knows nothing about this program finds the same.
    let found = &everything(disk.count(), &disk.contents())[0];
    let wanted = [("\\Grüße.txt", b"Hallo"), ("\\klein", b"12345")].map(|(n, c)| (n.to_string(), Some(c.to_vec())));
    assert_eq!(found, &BTreeMap::from(wanted));
}

#[test]
fn another_program_agrees() {
    let mut images = Vec::new();
    let disk = blank(140_000, &[volume("Eins"), Wanted { case_sensitive: true, ..volume("Zwei") }]);
    images.push(("empty".to_string(), disk.count(), disk.contents()));
    let fs = open(&disk, 0);
    fs.put("\\Grüße.txt", b"Hallo");
    fs.mkdir("\\Ordner");
    fs.put("\\Ordner\\groß", &vec![7; 300_000]);
    fs.unmount().unwrap();
    images.push(("files".to_string(), disk.count(), disk.contents()));
    for i in 0..500 {
        fs.put(&format!("\\Ordner\\Datei {i}"), &vec![i as u8; 100 * i]);
    }
    fs.unmount().unwrap();
    in_order(&disk);
    images.push(("many".to_string(), disk.count(), disk.contents()));
    for i in 0..400 {
        fs.rm(&format!("\\Ordner\\Datei {}", (i * 7) % 500));
    }
    fs.unmount().unwrap();
    in_order(&disk);
    images.push(("fewer".to_string(), disk.count(), disk.contents()));
    if let Err(e) = apfsck_all(&images, true) {
        panic!("{e}");
    }
}

/// macOS refuses names with characters it does not know. It must not find such names on a drive either.
#[test]
fn only_names_that_a_mac_accepts() {
    let disk = blank(4000, &[volume("Test")]);
    let fs = open(&disk, 0);
    fs.put("\\alt.txt", b"bleibt");
    fs.put("\\neu \u{1FAEA}.txt", b"von einem neuen Mac");
    let refused = |fs: &FileSystem, name: &str| {
        let before = fs.names("\\");
        for folder in [false, true] {
            assert!(matches!(fs.create(&w(&format!("\\{name}")), folder, &Basics::default()), Err(Error::InvalidName)));
        }
        assert!(matches!(fs.rename(&w("\\alt.txt"), &w(&format!("\\{name}")), false), Err(Error::InvalidName)));
        assert!(matches!(fs.set_label(&w(name)), Err(Error::InvalidName)));
        assert_eq!(fs.names("\\"), before);
        assert_eq!(s(&fs.volume_info().unwrap().label), "Test");
    };
    // There is no such character. The other name has too many accents on one letter.
    refused(&fs, "gibt es \u{378} nicht");
    refused(&fs, &format!("a{}", "\u{301}".repeat(31)));
    fs.unmount().unwrap();
    in_order(&disk);

    // Only Macs with macOS 13 have opened this one. What is there can still be used.
    opened_by(&disk, 2142140009000000);
    let fs = open(&disk, 0);
    refused(&fs, "neuer \u{1FAEA}.txt");
    refused(&fs, "🩷.txt");
    fs.put("\\🫶.txt", b"kennt er");
    fs.put("\\neu \u{1FAEA}.txt", b"geaendert");
    fs.mkdir("\\Ordner");
    fs.mv("\\neu \u{1FAEA}.txt", "\\Ordner\\neu \u{1FAEA}.txt");
    assert_eq!(fs.get("\\Ordner\\neu \u{1FAEA}.txt"), b"geaendert");
    fs.mv("\\Ordner\\neu \u{1FAEA}.txt", "\\lesbar.txt");
    fs.rm("\\lesbar.txt");
    fs.unmount().unwrap();
    in_order(&disk);
    assert_eq!(open(&disk, 0).names("\\"), ["Ordner", "alt.txt", "🫶.txt"]);
}

/// Above 4 GB, lengths and places do not fit into 32 bits any more.
#[test]
fn a_file_with_more_than_4_gb() {
    const GB: u64 = 1 << 30;
    if ENCRYPTED.get() {
        // Only zeros fit into the memory in such amounts, and encrypted ones are none any more.
        return;
    }
    let disk = blank(2_000_000, &[volume("Filme")]);
    let fs = open(&disk, 0);
    fs.put("\\Film.mov", b"Anfang");
    let h = fs.at("\\Film.mov");
    fs.write(&h, Some(4 * GB - 3), b"Grenze", false).unwrap();
    fs.write(&h, Some(5 * GB - 4), b"Ende", false).unwrap();
    fs.close(h).unwrap();
    fs.put("\\danach", &[7; 5000]);
    fs.flush(None).unwrap();
    in_order(&disk);

    let fs = open(&disk, 0);
    let look = |at: u64, expected: &[u8]| {
        let h = fs.at("\\Film.mov");
        let mut found = vec![1; expected.len()];
        assert_eq!(fs.read(&h, at, &mut found).unwrap(), expected.len());
        assert_eq!(found, expected, "at {at}");
        fs.close(h).unwrap();
    };
    assert_eq!(fs.lookup(&w("\\Film.mov")).unwrap().size, 5 * GB);
    look(0, b"Anfang\0\0");
    look(4 * GB - 5, b"\0\0Grenze\0\0");
    look(5 * GB - 6, b"\0\0Ende");

    let h = fs.at("\\Film.mov");
    fs.set_size(&h, 4 * GB + 1).unwrap();
    fs.close(h).unwrap();
    fs.flush(None).unwrap();
    in_order(&disk);
    look(4 * GB - 5, b"\0\0Gren");
    assert_eq!(fs.lookup(&w("\\Film.mov")).unwrap().size, 4 * GB + 1);
    fs.rm("\\Film.mov");
    fs.unmount().unwrap();
    in_order(&disk);
    assert_eq!(open(&disk, 0).get("\\danach"), [7; 5000]);
}

/// Between 3 and 8 TB, the space manager has two blocks. They always stay next to each other, also where
/// the ring with the checkpoints starts again from the beginning.
#[test]
fn a_very_large_drive() {
    let disk = blank(1_342_126_070, &[volume("Riese")]);
    in_order(&disk);
    let fs = open(&disk, 0);
    let mut torn = 0;
    for i in 0..640 {
        fs.put(&format!("\\Datei {}", i % 9), &vec![i as u8; 9000]);
        fs.flush(None).unwrap();
        if i % 20 == 0 || i > 560 {
            // Here, the space manager does not fit in front of the end any more.
            torn += u32::from(in_order(&disk).before_end == 1);
        }
    }
    // With an encrypted volume, the number of blocks is always even.
    assert!(torn > 0 || ENCRYPTED.get(), "the end of the ring was never in the way");
    fs.unmount().unwrap();
    assert_eq!(open(&disk, 0).get("\\Datei 0"), vec![639u32 as u8; 9000]);
}

/// The volumes of a container share its space and its checkpoints.
#[test]
fn two_volumes_in_one_container() {
    let limited = Wanted { quota: 300, ..volume("Zwei") };
    let disk = blank(140_000, &[volume("Eins"), limited]);
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    let [a, b] = [0, 1].map(|n| volume_in(&container, n, true));
    let free = |fs: &FileSystem| fs.volume_info().unwrap().free;
    let before = free(&a);
    for i in 0..60 {
        a.put(&format!("\\a{i}"), &vec![1; 5000 * i]);
        b.put(&format!("\\b{i}"), &[2; 3000]);
        if i % 20 == 10 {
            a.flush(None).unwrap();
            in_order(&disk);
        }
        if i > 30 {
            a.rm(&format!("\\a{}", i - 30));
            b.rm(&format!("\\b{}", i - 30));
        }
    }
    assert!(free(&a) < before - 6_000_000);
    // The second volume must not grow any further than this.
    assert!(free(&b) < 300 * 4096);
    let (h, _) = b.create(&w("\\zu groß"), false, &Basics::default()).unwrap();
    assert!(matches!(b.write(&h, Some(0), &vec![0; 1_100_000], false), Err(Error::NoSpace)));
    b.close(h).unwrap();
    a.unmount().unwrap();
    b.unmount().unwrap();
    in_order(&disk);
    assert_eq!((a.names("\\").len(), b.names("\\").len()), (31, 32));
    drop((a, b));
    let b = open(&disk, 1);
    assert_eq!(b.get("\\b59"), [2; 3000]);
    apfsck_all(&[("two".into(), disk.count(), disk.contents())], true).unwrap_or_else(|e| panic!("{e}"));
}

/// One volume is closed and opened again, for example because writing was switched off and on, while another one
/// goes on. In the meantime, everything has moved.
#[test]
fn a_volume_is_opened_again_next_to_another_one() {
    let disk = blank(4000, &[volume("Eins"), volume("Zwei")]);
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    let other = volume_in(&container, 1, true);
    for round in 0..6 {
        let fs = volume_in(&container, 0, true);
        assert_eq!((fs.read_only(), fs.names("\\").len()), (None, 10 * round));
        for i in 0..10 {
            fs.put(&format!("\\{round} {i}"), &[i as u8; 5000]);
            fs.flush(None).unwrap();
        }
        fs.unmount().unwrap();
        other.put(&format!("\\{round}"), &[1; 3000]);
    }
    other.unmount().unwrap();
    in_order(&disk);
}

/// Some sticks say too early that everything has arrived. If they are pulled out then, the newest superblock can
/// be there, but not everything it leads to. The state before that is still complete, so it has to open. Then
/// nobody may write, because that would need the blocks of this state.
#[test]
fn a_block_that_never_arrived() {
    let disk = blank(4000, &[volume("Eins"), Wanted { password: None, ..volume("Zwei") }]);
    let fs = open(&disk, 0);
    (0..120).for_each(|i| fs.put(&format!("\\{i}"), &[i as u8; 3000]));
    fs.flush(None).unwrap();
    let before = disk.contents();
    disk.start_log();
    fs.put("\\neu", b"neu");
    fs.flush(None).unwrap();
    let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
    for op in disk.take_log() {
        if let Op::Write(at, data) = op {
            writes.extend((at..).step_by(SIZE).zip(data.chunks(SIZE).map(<[u8]>::to_vec)));
        }
    }
    let (mut older, mut hidden) = (0, 0);
    for missing in 0..writes.len() - 1 {
        let mut now = before.clone();
        writes.iter().enumerate().filter(|(i, _)| *i != missing).for_each(|(_, (at, b))| store(&mut now, *at, b));
        let after = Disk::new(disk.count(), now);
        let container = Container::open(after.clone(), &scan(&*after).unwrap()[0]).unwrap();
        let fs = volume_in(&container, 0, false);
        // Deeper nodes are only looked at when somebody needs them.
        let Ok(all) = fs.open(&w("\\")).and_then(|(h, _)| fs.list(&h)) else { continue };
        if all.is_whole && all.entries.len() == 120 {
            older += 1;
            assert!(matches!(fs.lookup(&w("\\neu")), Err(Error::NotFound)), "block {missing}");
            let [first, second] = [0, 1].map(|n| volume_in(&container, n, true).read_only());
            assert_eq!(first, Some(ReadOnly::ChangesLost), "block {missing}");
            // Without the key of the first one, the other one can still be in its newest state. But nobody may write to it either.
            let is_newest = ENCRYPTED.get() && second == Some(ReadOnly::ApfsSpecial);
            assert!(is_newest || second == Some(ReadOnly::ChangesLost), "block {missing}: {second:?}");
            // Without the key, nobody can know that there is something missing. Then it is too late for the older
            // state, and an error is better than contents that are not from this file any more.
            drop(fs);
            let again = Container::open(after.clone(), &scan(&*after).unwrap()[0]).unwrap();
            let other = volume_in(&again, 1, true);
            if ENCRYPTED.get() && other.read_only().is_none() {
                hidden += 1;
                let key = again.unlock(0, PASSWORD).unwrap();
                assert!([false, true].iter().all(|&write| matches!(again.open_volume(0, Some(&key), write), Err(Error::Corrupt(_)))));
                drop(other);
                drop(again.open_volume(1, None, false).unwrap());
            } else {
                assert_eq!(other.read_only(), Some(ReadOnly::ChangesLost));
            }
        }
    }
    assert!(older >= 3, "only {older} of {} blocks matter", writes.len());
    assert_eq!(hidden, usize::from(ENCRYPTED.get()), "only the root of the tree with the files");
}

/// Somebody pulls the cable, or the disk breaks. There must not be any crash, and what is on the disk
/// has to be complete.
#[test]
fn a_drive_that_disappears() {
    for seed in 1..60 {
        let disk = blank(2000, &[volume("Weg")]);
        let mut rng = Rng(seed);
        let fs = open(&disk, 0);
        fs.put("\\sicher", b"sicher");
        fs.flush(None).unwrap();
        let (h, _) = fs.create(&w("\\offen"), false, &Basics::default()).unwrap();
        let mut writes = rng.below(12);
        let mut failed = false;
        for i in 0..20 {
            disk.broken.store(writes == 0, std::sync::atomic::Ordering::Relaxed);
            writes = writes.saturating_sub(1);
            let results = [
                fs.write(&h, None, &vec![i; 3000 * i as usize + 1], false).map(|_| ()),
                fs.create(&w(&format!("\\neu {i}")), i % 3 == 0, &Basics::default()).and_then(|(h, _)| fs.close(h)),
                fs.flush(None),
                fs.tick(),
            ];
            failed |= results.iter().any(|r| r.is_err());
        }
        let _ = fs.close(h);
        // Nobody may believe that everything went well.
        assert!(fs.flush(None).is_err() && fs.unmount().is_err());
        assert!(failed && fs.read_only() == Some(ReadOnly::WriteFailed), "{:?}", fs.read_only());
        disk.broken.store(false, std::sync::atomic::Ordering::Relaxed);
        in_order(&disk);
        assert_eq!(open(&disk, 0).get("\\sicher"), b"sicher");
        // Even if the drive comes back, nothing is written by somebody who does not know what happened.
        assert!(matches!(fs.create(&w("\\zu spät"), false, &Basics::default()), Err(Error::ReadOnly)));
        assert!(!fs.is_unfinished());
    }
}

/// While the computer slept, a Mac may have used the drive.
#[test]
fn a_drive_that_was_used_elsewhere() {
    let disk = blank(2000, &[volume("Schlaf")]);
    let fs = open(&disk, 0);
    fs.put("\\a", b"1");
    fs.fall_asleep().unwrap();
    in_order(&disk);
    assert!(fs.wake_up().unwrap());
    fs.put("\\b", b"2");
    fs.fall_asleep().unwrap();
    let mac = open(&disk, 0);
    mac.put("\\vom Mac", b"3");
    mac.unmount().unwrap();
    assert!(!fs.wake_up().unwrap());
    assert_eq!(fs.read_only(), Some(ReadOnly::WriteFailed));
    assert!(matches!(fs.delete(&w("\\a")), Err(Error::ReadOnly)));
    assert!(fs.unmount().is_err());
    in_order(&disk);
    assert_eq!(open(&disk, 0).names("\\"), ["a", "b", "vom Mac"]);
}

/// The volumes share everything, so they fall asleep and wake up together.
#[test]
fn two_volumes_fall_asleep() {
    let disk = blank(3000, &[volume("Eins"), volume("Zwei")]);
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    let [a, b] = [0, 1].map(|n| volume_in(&container, n, true));
    let (h, _) = b.create(&w("\\offen"), false, &Basics::default()).unwrap();
    b.write(&h, None, &[1; 5000], false).unwrap();
    b.set_size(&h, 10_000).unwrap();
    for i in 0..3 {
        a.put(&format!("\\a{i}"), b"a");
        b.put(&format!("\\b{i}"), b"b");
        // It does not matter which one is the first.
        let [first, second] = if i == 1 { [&b, &a] } else { [&a, &b] };
        first.fall_asleep().unwrap();
        in_order(&disk);
        let asleep = disk.contents();
        assert_eq!(open(&Disk::new(disk.count(), asleep.clone()), 1).lookup(&w("\\offen")).unwrap().size, 5000);
        std::thread::scope(|s| {
            let waiting = s.spawn(|| second.put("\\dazwischen", &[i; 100]));
            std::thread::sleep(std::time::Duration::from_millis(20));
            second.fall_asleep().unwrap();
            assert!(!waiting.is_finished() && disk.contents() == asleep);
            disk.sleep(None);
            assert!(first.wake_up().unwrap() && second.wake_up().unwrap());
            waiting.join().unwrap();
        });
        assert_eq!(second.get("\\dazwischen"), [i; 100]);
    }
    b.close(h).unwrap();
    assert_eq!(b.get("\\offen"), [vec![1; 5000], vec![0; 5000]].concat());
    a.fall_asleep().unwrap();
    b.fall_asleep().unwrap();
    let mac = open(&disk, 1);
    mac.put("\\vom Mac", b"3");
    mac.unmount().unwrap();
    assert!(!a.wake_up().unwrap() && !b.wake_up().unwrap());
    assert!(!container.is_writing());
    in_order(&disk);
}

#[test]
fn an_unfinished_copy_never_shows_foreign_data() {
    let disk = blank(4000, &[volume("Kopie")]);
    let fs = open(&disk, 0);
    fs.put("\\geheim", &vec![0xEE; 8_000_000]);
    fs.rm("\\geheim");
    // The file gets its full size first and its contents afterwards, as Explorer does it.
    let (h, _) = fs.create(&w("\\kopie"), false, &Basics::default()).unwrap();
    let before = fs.volume_info().unwrap().free;
    fs.set_size(&h, 5_000_000).unwrap();
    // The space is taken from now on, so that the copy cannot fail in the middle.
    assert!(fs.volume_info().unwrap().free <= before - 4_990_000);
    assert!(matches!(fs.create(&w("\\zweite"), false, &Basics::default()).and_then(|(h, _)| fs.set_size(&h, 12_000_000)), Err(Error::NoSpace)));
    fs.write(&h, Some(0), &[1; 100_000], false).unwrap();
    let mut buf = [7; 200_000];
    assert_eq!(fs.read(&h, 0, &mut buf).unwrap(), 200_000);
    assert!(buf[..100_000].iter().all(|&b| b == 1) && buf[100_000..].iter().all(|&b| b == 0));
    fs.flush(None).unwrap();
    // Power off here.
    let found = open(&Disk::new(disk.count(), disk.contents()), 0).get("\\kopie");
    assert!(found.len() == 100_000 && found.iter().all(|&b| b == 1));
    // Without a power failure, the rest consists of zeros.
    fs.close(h).unwrap();
    fs.unmount().unwrap();
    in_order(&disk);
    let found = open(&disk, 0).get("\\kopie");
    assert!(found.len() == 5_000_000 && found[100_000..].iter().all(|&b| b == 0));
}

/// Several programs at once, each in its own folder, and one that looks at everything.
#[test]
fn many_programs_at_once() {
    let disk = blank(20_000, &[volume("Viele"), volume("Andere")]);
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    let volumes = Arc::new([0, 1].map(|n| volume_in(&container, n, true)));
    let (done, wait) = std::sync::mpsc::channel();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(4);
    for no in 0..8usize {
        let (volumes, done) = (volumes.clone(), done.clone());
        std::thread::spawn(move || {
            let (fs, mut rng) = (&volumes[no % 2], Rng(no as u64 + 1));
            let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            fs.mkdir(&format!("\\{no}"));
            let mut steps = 0;
            while std::time::Instant::now() < end {
                steps += 1;
                let path = format!("\\{no}\\{}", rng.below(30));
                match rng.below(6) {
                    0 | 1 => {
                        let len = rng.below(60_000);
                        let data = rng.bytes(len);
                        fs.put(&path, &data);
                        model.insert(path, data);
                    }
                    2 => if model.remove(&path).is_some() {
                        fs.rm(&path);
                    },
                    3 => if let Some(old) = model.get(&path) {
                        assert!(fs.get(&path) == *old, "{path}");
                    },
                    4 => {
                        let to = format!("\\{no}\\{}", rng.below(30));
                        if let Some(old) = model.remove(&path) {
                            fs.rename(&w(&path), &w(&to), true).unwrap();
                            model.insert(to, old);
                        }
                    }
                    _ => {
                        // Whatever the others are doing right now, nothing may get stuck or crash.
                        for other in fs.names("\\") {
                            let h = fs.at(&format!("\\{other}"));
                            for e in fs.list(&h).unwrap().entries {
                                let path = [w(&format!("\\{other}\\")), e.name].concat();
                                if let Ok((f, _)) = fs.open(&path) {
                                    let _ = fs.read(&f, 0, &mut [0; 5000]);
                                    fs.close(f).unwrap();
                                }
                            }
                            fs.close(h).unwrap();
                        }
                        fs.tick().unwrap();
                    }
                }
            }
            for (path, data) in &model {
                assert!(fs.get(path) == *data, "{path}");
            }
            assert_eq!(fs.names(&format!("\\{no}")).len(), model.len());
            done.send(steps).unwrap();
        });
    }
    let steps: usize = (0..8).map(|_| wait.recv_timeout(std::time::Duration::from_secs(40)).expect("somebody got stuck")).sum();
    println!("{steps} steps");
    volumes.iter().for_each(|v| v.unmount().unwrap());
    in_order(&disk);
}

/// The number in front of a name is short, so in large folders several names have the same one.
#[test]
fn names_with_the_same_number() {
    let pairs = [
        ("DmSSa", "sfnZD"), ("Ppdom", "dZaiy"), ("IUgAw", "TjewZWlwE"),
        ("RrbwA", "mbFRVvUbW"), ("Ypqnw", "YYTlqoPKW"), ("xvOTe", "vepBdOvGo"),
    ];
    let images: Vec<_> = pairs.iter().map(|(a, b)| {
        let disk = blank(140_000, &[volume("Gleich")]);
        let fs = open(&disk, 0);
        fs.put(&format!("\\{a}"), b"1");
        fs.put(&format!("\\{b}"), b"2");
        fs.unmount().unwrap();
        assert_eq!((fs.get(&format!("\\{a}")), fs.get(&format!("\\{b}"))), (b"1".to_vec(), b"2".to_vec()));
        (format!("{a} {b}"), disk.count(), disk.contents())
    }).collect();
    if let Err(e) = apfsck_all(&images, true) {
        panic!("{e}");
    }
}

/// Creates and deletes many files, so that the trees grow by several levels and shrink again.
#[test]
fn many_files_in_one_folder() {
    let disk = blank(140_000, &[volume("Viele")]);
    let fs = open(&disk, 0);
    let mut rng = Rng(5);
    let name = |i: usize| format!("\\Ordner\\{}-{i}", &"Datei mit langem Namen"[..1 + i * 7 % 21]);
    fs.mkdir("\\Ordner");
    let mut names: Vec<String> = (0..15_000).map(name).collect();
    let mut images = Vec::new();
    for n in &names {
        let (h, _) = fs.create(&w(n), false, &Basics::default()).unwrap();
        if rng.below(4) == 0 {
            fs.write(&h, None, n.as_bytes(), false).unwrap();
        }
        fs.close(h).unwrap();
    }
    fs.unmount().unwrap();
    let r = in_order(&disk);
    assert!(r.levels >= 3, "{r:?}");
    images.push(("full".to_string(), disk.count(), disk.contents()));
    assert_eq!(fs.names("\\Ordner").len(), names.len());
    for left in [7000, 300, 0] {
        while names.len() > left {
            fs.rm(&names.swap_remove(rng.below(names.len())));
        }
        fs.unmount().unwrap();
        let r = in_order(&disk);
        images.push((format!("{left} left"), disk.count(), disk.contents()));
        let mut found = fs.names("\\Ordner");
        let mut wanted: Vec<String> = names.iter().map(|n| n["\\Ordner\\".len()..].to_string()).collect();
        found.sort();
        wanted.sort();
        assert_eq!(found, wanted);
        println!("{left} files left: {r:?}");
    }
    assert_eq!(in_order(&disk).nodes, 1);
    if let Err(e) = apfsck_all(&images, true) {
        panic!("{e}");
    }
}

/// Everything in a folder with its contents. `None` stands for a folder.
fn walk(fs: &FileSystem, folder: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
    for name in fs.names(&format!("{folder}\\")) {
        let path = format!("{folder}\\{name}");
        let is_folder = fs.lookup(&w(&path)).unwrap().folder;
        out.insert(path.clone(), if is_folder { None } else { Some(fs.get(&path)) });
        if is_folder {
            walk(fs, &path, out);
        }
    }
}

/// Containers from real Macs that cannot be part of this project, in the folder APFS_IMAGES. First, they
/// have to follow all rules the checker knows. Then everything in them is changed and deleted.
#[test]
fn containers_from_macs() {
    let Some(folder) = std::env::var_os("APFS_IMAGES") else { return };
    let jobs: Vec<_> = std::fs::read_dir(folder).unwrap().map(|entry| std::thread::spawn(move || {
        let path = entry.unwrap().path();
        let disk = load(&std::fs::read(&path).unwrap());
        let is_encrypted = disk.contents()[&0][1296..1304] != [0; 8];
        // When macOS makes APFS out of HFS+, some blocks stay in use for nothing. There must not be more of them.
        let known = report(disk.count(), &disk.contents()).1;
        let in_order = |disk: &Disk| {
            let (r, mut problems) = report(disk.count(), &disk.contents());
            problems.retain(|p| !known.contains(p) && !p.ends_with(" items"));
            assert!(problems.is_empty(), "{path:?}: {} new problems: {:?}", problems.len(), &problems[..problems.len().min(12)]);
            r
        };
        println!("{path:?}: {} oddities, {:?}", known.len(), in_order(&disk));
        // The checker of Linux knows nothing about encryption, not even if it is long gone.
        let is_for_linux = disk.count() >= 131_072 && apfsck_all(&[("untouched".into(), disk.count(), disk.contents())], true).is_ok();
        let (mut images, volumes) = (Vec::new(), Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap().volumes().len());
        for number in 0..volumes {
            let fs = open(&disk, number);
            let (mut model, mut rng) = (BTreeMap::new(), Rng(3));
            walk(&fs, "", &mut model);
            if is_encrypted {
                // What the program shows is right: somebody who does not use it finds the same contents.
                let found = &everything(disk.count(), &disk.contents())[number];
                let full = model.values().flatten().filter(|c| !c.is_empty()).count();
                let same = model.iter().filter(|(path, c)| c.as_ref().is_some_and(|c| !c.is_empty()) && found.get(*path) == Some(c)).count();
                assert!(same > 3 || same == full, "{path:?}: only {same} of {full} files are the same");
            }
            fs.set_label(&w("Neu")).unwrap();
            fs.unmount().unwrap();
            in_order(&disk);
            let mut no = 0;
            while !model.is_empty() {
                let mut keys: Vec<String> = model.keys().cloned().collect();
                // Folders last, so that they are empty by then.
                keys.sort_by_key(|k| std::cmp::Reverse(k.len()));
                for path in keys {
                    no += 1;
                    match (&model[&path], rng.below(5)) {
                        (None, _) if model.range(format!("{path}\\")..format!("{path}]")).next().is_some() => {}
                        (Some(_), 0) => {
                            let to = format!("\\neu {no}");
                            fs.mv(&path, &to);
                            let content = model.remove(&path).unwrap();
                            model.insert(to, content);
                        }
                        (Some(old), 1) if old.len() < 10_000_000 => {
                            let h = fs.at(&path);
                            let data = rng.bytes(5000);
                            let off = rng.below(old.len() + 1);
                            match fs.write(&h, Some(off as u64), &data, false) {
                                Ok(_) => {
                                    let mut new = old.clone();
                                    new.resize(new.len().max(off + data.len()), 0);
                                    new[off..off + data.len()].copy_from_slice(&data);
                                    // Through a link, the contents of another file can change.
                                    model.clear();
                                    walk(&fs, "", &mut model);
                                    assert!(model[&path].as_ref() == Some(&new), "{path}");
                                }
                                Err(hfsplus::Error::Denied(_)) => {}
                                Err(e) => panic!("{path}: {e}"),
                            }
                            fs.close(h).unwrap();
                            break;
                        }
                        _ => {
                            fs.rm(&path);
                            model.remove(&path);
                        }
                    }
                    if no % 40 == 0 {
                        fs.flush(None).unwrap();
                        in_order(&disk);
                    }
                }
                if no % 7 == 0 {
                    let mut now = BTreeMap::new();
                    walk(&fs, "", &mut now);
                    // Without the file behind it, a link only shows where it leads to.
                    let keys = |m: &BTreeMap<String, Option<Vec<u8>>>| m.keys().cloned().collect::<Vec<_>>();
                    assert_eq!(keys(&now), keys(&model));
                    model = now;
                }
                if images.len() < 3 && is_for_linux {
                    fs.unmount().unwrap();
                    images.push((format!("{} {no}", path.file_stem().unwrap().display()), disk.count(), disk.contents()));
                }
            }
            fs.unmount().unwrap();
            println!("{path:?}, volume {number}, after {no} steps: {:?}", in_order(&disk));
        }
        images
    })).collect();
    let images: Vec<_> = jobs.into_iter().flat_map(|j| j.join().unwrap()).collect();
    if let Err(e) = apfsck_all(&images, true) {
        panic!("{e}");
    }
}
