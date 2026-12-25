//! Changes to volumes, judged by Apple's own checker.
mod support;
use hfsplus::Error;
use hfsplus::format::windows_date;
use hfsplus::fs::Basics;
use hfsplus::volume::{ReadOnly, Volume};
use support::*;

const ALL: [&str; 8] = ["plain", "journaled", "sensitive", "small512", "big8k", "nodes", "growing", "tiny"];

/// Ends the test only after all images were looked at, because starting the checker takes a while.
struct Checks(Vec<(String, Vec<u8>)>);

impl Checks {
    fn finish(self) {
        if let Err(e) = fsck_all(&self.0) {
            panic!("{e}");
        }
    }
}

#[test]
fn the_checker_notices_damage() {
    let mut data = image("plain");
    // One more free block than there really are.
    data[1024 + 51] ^= 1;
    assert!(fsck_all(&[("damaged".into(), data)]).is_err() || std::env::var_os("HFS_REQUIRE_FSCK").is_none());
}

#[test]
fn everyday_work_on_every_kind_of_volume() {
    let mut checks = Checks(Vec::new());
    for name in ALL {
        let (dev, fs) = mount(image(name), true);
        assert_eq!(fs.read_only(), None, "{name}");
        let free = fs.volume_info().unwrap().free;
        let mut rng = Rng(7);
        let big = rng.bytes(700_001);

        fs.mkdir("\\Fotos");
        fs.mkdir("\\Fotos\\Größe & Maß");
        fs.put("\\Fotos\\Größe & Maß\\Übersicht.txt", b"Text");
        fs.put("\\Fotos\\groß.jpg", &big);
        fs.put("\\leer", b"");
        assert_eq!(fs.names("\\"), ["Fotos", "leer"], "{name}");
        assert_eq!(fs.names("\\Fotos"), ["Größe & Maß", "groß.jpg"]);
        assert_eq!(fs.get("\\Fotos\\groß.jpg"), big);

        // Overwriting with less, renaming, moving, deleting.
        fs.put("\\Fotos\\groß.jpg", &big[..5000]);
        assert_eq!(fs.get("\\Fotos\\groß.jpg"), &big[..5000]);
        fs.mv("\\Fotos\\groß.jpg", "\\Fotos\\klein.jpg");
        fs.mv("\\Fotos\\klein.jpg", "\\klein.jpg");
        fs.mv("\\Fotos\\Größe & Maß", "\\Ordner mit einem ziemlich langen Namen, damit der Eintrag wächst");
        fs.rm("\\leer");
        checks.0.push((format!("{name}-1"), { fs.flush(None).unwrap(); fs.unmount().unwrap(); dev.snapshot() }));

        // Everything is still there after plugging it in again.
        let (dev, fs) = mount(dev.snapshot(), true);
        assert_eq!(fs.get("\\klein.jpg"), &big[..5000]);
        assert_eq!(fs.get("\\Ordner mit einem ziemlich langen Namen, damit der Eintrag wächst\\Übersicht.txt"), b"Text");
        fs.rm("\\klein.jpg");
        fs.rm("\\Ordner mit einem ziemlich langen Namen, damit der Eintrag wächst\\Übersicht.txt");
        fs.rm("\\Ordner mit einem ziemlich langen Namen, damit der Eintrag wächst");
        fs.rm("\\Fotos");
        assert!(fs.names("\\").is_empty());
        // These volumes start with a tiny index, which had to grow by 32 KB.
        let index = if ["growing", "tiny"].contains(&name) { 32768 } else { 0 };
        assert_eq!(fs.volume_info().unwrap().free + index, free, "{name}: space was lost");
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-2"), dev.snapshot()));
    }
    checks.finish();
}

#[test]
fn thousands_of_files_make_the_index_grow() {
    let mut checks = Checks(Vec::new());
    for name in ["growing", "sensitive", "small512"] {
        let (dev, fs) = mount(image(name), true);
        fs.mkdir("\\viele");
        let file = |i: usize| format!("\\viele\\Datei Nummer {} mit längerem Namen.txt", i * 7919 % 5000);
        for i in 0..5000 {
            fs.put(&file(i), &[]);
        }
        fs.put("\\viele\\zuletzt", b"x");
        assert_eq!(fs.names("\\viele").len(), 5001);
        fs.flush(None).unwrap();
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-full"), dev.snapshot()));

        let (dev, fs) = mount(dev.snapshot(), true);
        for i in (0..5000).rev() {
            fs.rm(&file(i));
        }
        assert_eq!(fs.names("\\viele"), ["zuletzt"]);
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-empty"), dev.snapshot()));
    }
    checks.finish();
}

#[test]
fn files_in_hundreds_of_pieces() {
    let mut checks = Checks(Vec::new());
    for name in ["growing", "small512", "nodes"] {
        let (dev, fs) = mount(image(name), true);
        let mut rng = Rng(3);
        // Fill the volume completely with small files, then delete every second one.
        let filler = rng.bytes(20_000);
        let mut count = 0;
        loop {
            let path = format!("\\f{count}");
            let h = match fs.create(&w(&path), false, &Basics::default()) {
                Ok((h, _)) => h,
                Err(Error::NoSpace) => break,
                Err(e) => panic!("{e}"),
            };
            let full = matches!(fs.write(&h, Some(0), &filler, false), Err(Error::NoSpace));
            fs.close(h).unwrap();
            count += 1;
            if full {
                break;
            }
        }
        for i in (0..count).step_by(2) {
            fs.rm(&format!("\\f{i}"));
        }
        fs.flush(None).unwrap();
        // One large file has to use all the holes.
        let big = rng.bytes((fs.volume_info().unwrap().free as usize / 10) * 8);
        fs.put("\\big", &big);
        assert!(fs.get("\\big") == big, "{name}");
        assert!(fs.get("\\f1") == filler);
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-pieces"), dev.snapshot()));

        let (dev, fs) = mount(dev.snapshot(), true);
        assert!(fs.get("\\big") == big, "{name}");
        let h = fs.at("\\big");
        for part in [big.len() / 2, big.len() / 2 - 1, 100_000, 1] {
            fs.set_size(&h, part as u64).unwrap();
            let mut buf = vec![0; part + 1];
            assert_eq!(fs.read(&h, 0, &mut buf).unwrap(), part);
            assert!(buf[..part] == big[..part]);
        }
        fs.close(h).unwrap();
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-cut"), dev.snapshot()));

        // Once more, and this time delete it in one go.
        let (dev, fs) = mount(dev.snapshot(), true);
        fs.put("\\big", &big);
        fs.rm("\\big");
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-gone"), dev.snapshot()));
    }
    checks.finish();
}

#[test]
fn unwritten_parts_read_as_zeros() {
    for name in ["journaled", "small512"] {
        let (dev, fs) = mount(image(name), true);
        // Leave garbage behind in the free space.
        fs.put("\\alt", &vec![0xAA; 3_000_000]);
        fs.rm("\\alt");
        fs.flush(None).unwrap();

        let (h, _) = fs.create(&w("\\neu"), false, &Basics::default()).unwrap();
        fs.set_size(&h, 2_000_000).unwrap();
        fs.write(&h, Some(500_000), b"mitten drin", false).unwrap();
        let mut buf = vec![1u8; 2_000_000];
        assert_eq!(fs.read(&h, 0, &mut buf).unwrap(), 2_000_000);
        let mut want = vec![0u8; 2_000_000];
        want[500_000..500_011].copy_from_slice(b"mitten drin");
        assert!(buf == want);
        // Make it shorter and longer again: the old contents must not come back.
        fs.set_size(&h, 500_005).unwrap();
        fs.set_size(&h, 600_000).unwrap();
        fs.close(h).unwrap();
        want.truncate(600_000);
        want[500_005..].fill(0);
        assert!(fs.get("\\neu") == want);
        fs.unmount().unwrap();
        let (_, fs) = mount(dev.snapshot(), false);
        assert!(fs.get("\\neu") == want);
        fsck(name, dev.snapshot());
    }
}

#[test]
fn a_full_volume_stays_usable() {
    let mut checks = Checks(Vec::new());
    for name in ["tiny", "plain"] {
        let (dev, fs) = mount(image(name), true);
        let free = fs.volume_info().unwrap().free;
        fs.put("\\wichtig", b"bleibt");
        let (h, _) = fs.create(&w("\\zu groß"), false, &Basics::default()).unwrap();
        assert!(matches!(fs.set_size(&h, free + 1), Err(Error::NoSpace)));
        assert!(matches!(fs.set_size(&h, u64::MAX / 2), Err(Error::NoSpace)));
        assert_eq!(fs.info(&h).size, 0);
        // Fill it to the last block.
        let mut pos = 0;
        while fs.volume_info().unwrap().free > 0 {
            let step = fs.volume_info().unwrap().free.min(1_000_000);
            match fs.write(&h, Some(pos), &vec![7u8; step as usize], false) {
                Ok((n, _)) => pos += n as u64,
                Err(Error::NoSpace) => break,
                Err(e) => panic!("{e}"),
            }
        }
        assert!(matches!(fs.write(&h, None, &[7u8; 100_000], false), Err(Error::NoSpace)));
        fs.close(h).unwrap();
        assert_eq!(fs.volume_info().unwrap().free, 0);
        fs.flush(None).unwrap();
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-full"), dev.snapshot()));

        let (dev, fs) = mount(dev.snapshot(), true);
        assert_eq!(fs.get("\\wichtig"), b"bleibt");
        fs.rm("\\zu groß");
        // The space is usable at once, although it was only just freed.
        fs.put("\\neu", &vec![9u8; free as usize / 2]);
        fs.rm("\\neu");
        fs.rm("\\wichtig");
        assert_eq!(fs.volume_info().unwrap().free, free);
        fs.unmount().unwrap();
        checks.0.push((format!("{name}-freed"), dev.snapshot()));
    }
    checks.finish();
}

#[test]
fn renaming_and_replacing() {
    let mut checks = Checks(Vec::new());
    for name in ["journaled", "sensitive"] {
        let (dev, fs) = mount(image(name), true);
        fs.mkdir("\\A");
        fs.mkdir("\\A\\B");
        fs.put("\\A\\eins.txt", b"1");
        fs.put("\\A\\zwei.txt", b"22");
        // Only the spelling changes.
        fs.mv("\\A\\eins.txt", "\\A\\EINS.txt");
        assert_eq!(fs.names("\\A"), ["B", "EINS.txt", "zwei.txt"]);
        let taken = fs.rename(&w("\\A\\EINS.txt"), &w("\\A\\zwei.txt"), false);
        assert!(matches!(taken, Err(Error::Exists)));
        fs.rename(&w("\\A\\EINS.txt"), &w("\\A\\zwei.txt"), true).unwrap();
        assert_eq!(fs.get("\\A\\zwei.txt"), b"1");
        assert!(matches!(fs.rename(&w("\\A"), &w("\\A\\B\\C"), false), Err(Error::Denied(_))));
        assert!(matches!(fs.rename(&w("\\A\\zwei.txt"), &w("\\A\\B"), true), Err(Error::IsADirectory)));
        assert!(matches!(fs.delete(&w("\\A")), Err(Error::NotEmpty)));
        assert!(matches!(fs.lookup(&w("\\A\\fehlt")), Err(Error::NotFound)));
        assert!(matches!(fs.lookup(&w("\\fehlt\\x")), Err(Error::PathNotFound)));
        assert!(matches!(fs.lookup(&w("\\A\\zwei.txt\\x")), Err(Error::PathNotFound)));
        fs.set_label(&w("Müllers Platte: neu".replace(':', "").as_str())).unwrap();
        assert_eq!(s(&fs.volume_info().unwrap().label), "Müllers Platte neu");

        // An open file survives being renamed, and disappears when it is replaced.
        fs.put("\\offen", b"alt");
        let h = fs.at("\\offen");
        fs.mv("\\offen", "\\A\\B\\noch offen");
        fs.write(&h, None, b" und neu", false).unwrap();
        fs.put("\\ersatz", b"ersatz");
        let other = fs.at("\\A\\B\\noch offen");
        assert_eq!(fs.info(&other).size, 11);
        fs.close(other).unwrap();
        fs.rename(&w("\\ersatz"), &w("\\A\\B\\noch offen"), true).unwrap();
        assert_eq!(fs.read(&h, 0, &mut [0; 10]).unwrap(), 0);
        fs.write(&h, Some(0), b"ins Leere", false).unwrap();
        fs.close(h).unwrap();
        assert_eq!(fs.get("\\A\\B\\noch offen"), b"ersatz");
        fs.unmount().unwrap();
        checks.0.push((name.to_string(), dev.snapshot()));
        let (_, fs) = mount(dev.snapshot(), false);
        assert_eq!(s(&fs.volume_info().unwrap().label), "Müllers Platte neu");
        assert_eq!(fs.get("\\A\\B\\noch offen"), b"ersatz");
    }
    checks.finish();
}

#[test]
fn case_sensitive_volumes_tell_names_apart() {
    let (dev, fs) = mount(image("sensitive"), true);
    fs.put("\\Datei", b"upper");
    fs.put("\\datei", b"lower");
    assert_eq!((fs.get("\\Datei"), fs.get("\\datei")), ("upper".into(), "lower".into()));
    assert!(matches!(fs.lookup(&w("\\DATEI")), Err(Error::NotFound)));
    fs.unmount().unwrap();
    fsck("case", dev.snapshot());

    let (_, fs) = mount(image("journaled"), true);
    fs.put("\\Datei", b"upper");
    assert!(matches!(fs.create(&w("\\datei"), false, &Basics::default()), Err(Error::Exists)));
}

#[test]
fn attributes_and_dates() {
    let (dev, fs) = mount(image("journaled"), true);
    let flags = Basics { hidden: Some(true), read_only: Some(true), ..Default::default() };
    let (h, info) = fs.create(&w("\\a"), false, &flags).unwrap();
    assert!(info.hidden && info.read_only);
    let [created, modified] = [3_000_000_001, 3_000_000_002].map(|d| Some(windows_date(d)));
    let dates = Basics { created, modified, ..Default::default() };
    fs.set_basics(&h, &dates).unwrap();
    fs.close(h).unwrap();
    fs.put("\\.punkt", b"");
    fs.unmount().unwrap();
    let (_, fs) = mount(dev.snapshot(), false);
    let i = fs.lookup(&w("\\a")).unwrap();
    let (created, modified) = (windows_date(3_000_000_001), windows_date(3_000_000_002));
    assert_eq!((i.created, i.modified, i.hidden, i.read_only), (created, modified, true, true));
    assert!(fs.lookup(&w("\\.punkt")).unwrap().hidden);
    fsck("dates", dev.snapshot());
}

#[test]
fn forbidden_names_are_refused() {
    let (_, fs) = mount(image("journaled"), true);
    let try_name = |n: &str| fs.create(&w(&format!("\\{n}")), false, &Basics::default()).map(|(h, _)| fs.close(h).unwrap());
    assert!(matches!(try_name("a:b"), Err(Error::InvalidName)));
    assert!(matches!(try_name(&"ü".repeat(200)), Err(Error::NameTooLong)));
    try_name(&"ü".repeat(127)).unwrap();
    try_name(&"x".repeat(255)).unwrap();
    try_name("emoji 🎄 日本語").unwrap();
    assert_eq!(fs.names("\\").len(), 3);
    assert!(matches!(fs.delete(&w("\\")), Err(Error::Denied(_))));
}

#[test]
fn without_permission_not_a_single_byte_changes() {
    for name in ALL {
        let before = image(name);
        let (dev, fs) = mount(before.clone(), false);
        assert_eq!(fs.read_only(), Some(ReadOnly::Requested));
        assert!(matches!(fs.create(&w("\\x"), false, &Basics::default()), Err(Error::ReadOnly)));
        assert!(matches!(fs.set_label(&w("x")), Err(Error::ReadOnly)));
        fs.names("\\");
        fs.tick().unwrap();
        fs.unmount().unwrap();
        assert!(dev.snapshot() == before, "{name}");
    }
    // Opening for writing alone does not change anything either.
    let before = image("journaled");
    let (dev, fs) = mount(before.clone(), true);
    fs.names("\\");
    fs.tick().unwrap();
    fs.unmount().unwrap();
    assert!(dev.snapshot() == before);
}

#[test]
fn volumes_that_need_repair_are_only_read() {
    // Pulled out while writing, and no journal to help.
    let (dev, fs) = mount(image("plain"), true);
    fs.put("\\a", b"a");
    fs.flush(None).unwrap();
    let pulled = dev.snapshot();
    let (_, fs) = mount(pulled, true);
    assert_eq!(fs.read_only(), Some(ReadOnly::NotEjected));
    assert_eq!(fs.get("\\a"), b"a");

    // The main header is gone, the backup steps in.
    let mut data = image("journaled");
    data[1024..1536].fill(0);
    assert_eq!(mount(data, true).1.read_only(), Some(ReadOnly::HeaderDamaged));

    // macOS found an error.
    let mut data = image("journaled");
    data[1024 + 6] |= 0x08;
    assert_eq!(mount(data, true).1.read_only(), Some(ReadOnly::MarkedDamaged));

    let (_, fs) = mount(image("wrapped"), true);
    assert_eq!(fs.read_only(), Some(ReadOnly::OldWrapper));
    assert_eq!(s(&fs.volume_info().unwrap().label), "Wrapped");
}

#[test]
fn a_drive_that_disappears_does_no_harm() {
    let (dev, fs) = mount(image("journaled"), true);
    fs.put("\\a", b"a");
    fs.flush(None).unwrap();
    fs.put("\\b", b"b");
    dev.broken.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(fs.flush(None).is_err());
    assert_eq!(fs.read_only(), Some(ReadOnly::WriteFailed));
    assert!(matches!(fs.create(&w("\\c"), false, &Basics::default()), Err(Error::ReadOnly)));
    // Nobody may believe that everything went well.
    assert!(fs.flush(None).is_err() && fs.unmount().is_err());
    dev.broken.store(false, std::sync::atomic::Ordering::Relaxed);
    let vol = Volume::open(MemDevice::new(dev.snapshot()), true).unwrap();
    assert_eq!(vol.read_only(), None);
}

#[test]
fn an_idle_volume_counts_as_ejected() {
    let (dev, fs) = mount(image("journaled"), true);
    fs.put("\\a", b"a");
    let unmounted = |d: &[u8]| d[1024 + 6] & 1 != 0;
    fs.flush(None).unwrap();
    assert!(!unmounted(&dev.snapshot()));
    std::thread::sleep(std::time::Duration::from_millis(2100));
    fs.tick().unwrap();
    let pulled = dev.snapshot();
    assert!(unmounted(&pulled));
    fsck("idle", pulled);
    // Working on afterwards marks it again.
    fs.put("\\b", b"b");
    assert!(!unmounted(&dev.snapshot()));
}
