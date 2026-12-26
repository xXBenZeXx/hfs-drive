//! The same as in apfs_write.rs with encrypted volumes, see `ENCRYPTED` in support/blank.rs. And what only
//! concerns those.
include!("apfs_write.rs");

fn container(disk: &Arc<Disk>) -> Container {
    Container::open(disk.clone(), &scan(&**disk).unwrap()[0]).unwrap()
}

/// Names and contents must never get to the disk as they are.
#[test]
fn nobody_can_read_anything_without_the_password() {
    let disk = blank(3000, &[volume("Geheim"), Wanted { password: None, ..volume("Offen") }]);
    let c = container(&disk);
    assert!(matches!(c.open_volume(0, None, true), Err(Error::Encrypted)));
    assert!(matches!(c.unlock(0, "falsch"), Err(Error::WrongPassword)));
    let (secret, open) = (volume_in(&c, 0, true), c.open_volume(1, None, true).unwrap());
    let text = "Das ist nur für mich bestimmt. ".repeat(3000);
    let holds = |what: &str| disk.contents().values().filter(|b| b.windows(what.len()).any(|w| w == what.as_bytes())).count();
    // The volume that is not encrypted shows that this would find something.
    for (fs, is_secret) in [(&secret, true), (&open, false)] {
        let name = "\\Tagebuch";
        fs.put(name, text.as_bytes());
        // The first blocks are overwritten where they are, the others get new ones.
        let h = fs.at(name);
        fs.write(&h, Some(1000), b"kurz", false).unwrap();
        fs.flush(None).unwrap();
        fs.write(&h, Some(50_000), b"und noch einmal", false).unwrap();
        fs.close(h).unwrap();
        fs.unmount().unwrap();
        in_order(&disk);
        let found = ["mich bestimmt", "kurz", "und noch einmal", "Tagebuch"].map(|t| holds(t) > 0);
        assert_eq!(found, [!is_secret; 4]);
    }

    // While changes wait for the disk, the volume is not open for everybody either.
    secret.put("\\noch eins", b"1");
    assert!(matches!(c.open_volume(0, None, true), Err(Error::Encrypted)));
    let again = volume_in(&c, 0, true);
    assert_eq!(again.names("\\"), ["Tagebuch", "noch eins"]);
    drop((secret, again, open));
    let found = everything(disk.count(), &disk.contents());
    assert_eq!(found[0].len(), 1, "the last file was never saved");
}

/// Contents are encrypted in units of 512 bytes. Writes that begin or end inside of one have to keep the rest
/// of it, no matter whether the block is already there or not.
#[test]
fn writes_of_every_size_at_every_place() {
    let disk = blank(4000, &[volume("Klein")]);
    let mut rng = Rng(77);
    let mut model: Vec<Vec<u8>> = vec![Vec::new(); 6];
    let mut fs = open(&disk, 0);
    for round in 0..60 {
        for _ in 0..40 {
            let most = [3, 511, 513, 1025, 5000, 30_000][rng.below(6)];
            let (i, len) = (rng.below(model.len()), 1 + rng.below(most));
            let path = format!("\\{i}");
            let h = fs.create(&w(&path), false, &Basics::default()).map_or_else(|_| fs.at(&path), |(h, _)| h);
            let file = &mut model[i];
            if rng.below(8) == 0 {
                // Whatever was behind the new end must not come back.
                let size = rng.below(file.len() + 700);
                fs.set_size(&h, size as u64).unwrap();
                file.resize(size, 0);
            }
            let unit = rng.below(file.len() / 512 + 2) * 512;
            let off = [rng.below(file.len() + 1), unit, unit + 1, unit.saturating_sub(1), file.len()][rng.below(5)];
            let data = rng.bytes(len);
            fs.write(&h, Some(off as u64), &data, false).unwrap();
            file.resize(file.len().max(off + len), 0);
            file[off..off + len].copy_from_slice(&data);
            fs.close(h).unwrap();
            assert!(fs.get(&path) == *file, "round {round}: {len} bytes at {off} of {path}");
        }
        fs.flush(None).unwrap();
        in_order(&disk);
        let found = &everything(disk.count(), &disk.contents())[0];
        for (i, file) in model.iter().enumerate().filter(|(i, _)| found.contains_key(&format!("\\{i}"))) {
            assert!(found[&format!("\\{i}")].as_ref() == Some(file), "round {round}: file {i} on the disk");
        }
        if round % 7 == 0 {
            fs.unmount().unwrap();
            fs = open(&disk, 0);
        }
    }
}

/// When a Mac has encrypted a new volume, it deletes what it needed for that. If the drive was pulled out
/// before, that is still to be done, and only a Mac can do it.
#[test]
fn a_mac_has_to_clean_up_first() {
    const LIST: u32 = 0x8000_0012;
    let number = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let is_list = |b: &[u8]| number(b, 24) == LIST;
    let is_reaper = |b: &[u8]| number(b, 24) == 0x8000_0011;
    for is_done in [true, false] {
        let disk = blank(3000, &[volume("Neu")]);
        if !is_done {
            edit_blocks(&disk, is_list, |b| b[48] = 1);
            edit_blocks(&disk, is_reaper, |b| b[40] = 0);
        }
        let fs = volume_in(&container(&disk), 0, true);
        let expected = (!is_done).then_some(ReadOnly::ApfsSpecial);
        assert_eq!(fs.read_only(), expected, "{:?}", fs.warning());
        if is_done {
            for i in 0..30 {
                fs.put(&format!("\\{i}"), &[i; 5000]);
                fs.flush(None).unwrap();
            }
            // The empty list is still there, and part of the newest state.
            in_order(&disk);
            let newest = |which: &dyn Fn(&[u8]) -> bool| disk.contents().values().filter(|b| which(&b[..])).map(|b| number(&b[..], 16)).max();
            assert_eq!(newest(&is_list), newest(&is_reaper));
        }
    }
}
