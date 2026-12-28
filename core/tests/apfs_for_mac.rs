//! Images that only a real Mac can judge. `mac/run.sh` uses these tests there: this program writes
//! images, the Mac checks and changes them, and then this program reads them again. Without the folders
//! in these variables, nothing happens here:
//! * APFS_FOR_MAC: where the images go. Next to each of them is a list with the checksums of all files.
//! * APFS_IMAGES: containers that a Mac has made or changed, to go on with
//! * APFS_FROM_MAC: what came back from the Mac, with lists of what it has seen
//! * APFS_INTERRUPTED: the containers in APFS_IMAGES are from a Mac that was stopped in the middle of
//!   something, so some of them may be refused
//! * APFS_ENCRYPTED: all volumes that are made here are encrypted
//! * APFS_HALFWAY: copies of a container from before, during and after a Mac has encrypted or decrypted a volume
//! * SEED: a number for everything that is random
mod support;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::partition::scan;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use support::blank::*;
use support::check::{check_from_mac, number, report};
use support::work::*;
use support::*;

/// Does something with every item, several at a time.
fn all_at_once<T: Send>(items: Vec<T>, f: impl Fn(T) + Sync) {
    let items = std::sync::Mutex::new(items);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| while let Some(item) = { items.lock().unwrap().pop() } { f(item) });
        }
    });
}

/// Deletes files until the Mac has enough space for its own work.
fn make_room(fs: &FileSystem, blocks: u64) {
    for path in files(fs, "") {
        if fs.volume_info().unwrap().free >= blocks * SIZE as u64 {
            break;
        }
        fs.rm(&path);
    }
}

/// The contents of a disk if the cable was pulled out in the middle of the work.
fn cut(disk: &Arc<Disk>, run: &mut Run, rng: &mut Rng, before: usize, steps: usize) -> Contents {
    let fs = open_apfs(disk, 0);
    (0..before).for_each(|_| run.step(&fs));
    fs.flush(None).unwrap();
    let mut now = disk.contents();
    disk.start_log();
    (0..steps).for_each(|_| run.step(&fs));
    fs.flush(None).unwrap();
    let log = disk.take_log();
    let cut = 1 + rng.below(log.len());
    let safe = log[..cut].iter().rposition(|o| matches!(o, Op::Flush)).unwrap_or(0);
    log[..safe].iter().for_each(|op| apply(&mut now, op, || true));
    log[safe..cut].iter().for_each(|op| apply(&mut now, op, || rng.below(2) == 0));
    now
}

/// Small volumes after random work. For every third one, the cable was pulled out.
fn random_image(out: &Path, no: u64) {
    let mut rng = Rng(no * 7919 + 1);
    let count = [3000, 4000, 8000, 20_000, 40_000][rng.below(5)];
    let disk = blank(count, &[Wanted { case_sensitive: rng.below(3) == 0, ..volume("Zufall") }]);
    let mut run = Run::new(no + 1_000_000);
    let contents = if no % 3 == 0 {
        let steps = (count / 12) as usize;
        cut(&disk, &mut run, &mut rng, steps, steps)
    } else {
        let fs = open_apfs(&disk, 0);
        (0..200 + rng.below(count as usize / 4)).for_each(|_| run.step(&fs));
        run.finish(&fs);
        make_room(&fs, 1200);
        fs.unmount().unwrap();
        disk.contents()
    };
    save_for_mac(out, &format!("random-{no}"), count, &contents);
}

fn random_images(out: &Path) {
    for (name, count, case_sensitive, steps) in
        [("random-small", 4000, false, 1500), ("random-case", 20_000, true, 4000), ("random-large", 60_000, false, 6000)]
    {
        let disk = blank(count, &[Wanted { case_sensitive, ..volume("Zufall") }]);
        let fs = open_apfs(&disk, 0);
        let mut run = Run::new(seed(7 + count));
        (0..steps).for_each(|_| run.step(&fs));
        run.finish(&fs);
        make_room(&fs, 1200);
        fs.unmount().unwrap();
        save_for_mac(out, name, disk.count(), &disk.contents());
    }
    for n in 0..6 {
        let disk = blank(4000, &[volume("Kabel")]);
        let now = cut(&disk, &mut Run::new(seed(50 + n)), &mut Rng(90 + n), 400, 400);
        save_for_mac(out, &format!("cable-{n}"), 4000, &now);
    }
}

fn many_files(out: &Path) {
    let disk = blank(20_000, &[volume("Viele")]);
    let fs = open_apfs(&disk, 0);
    fs.mkdir("\\Ordner");
    let path = |i| format!("\\Ordner\\Datei Nummer {i}");
    let save = |name| {
        fs.unmount().unwrap();
        save_for_mac(out, name, disk.count(), &disk.contents());
    };
    (0..12_000).for_each(|i| fs.put(&path(i), &vec![i as u8; i % 7 * 100]));
    save("many-files");
    (0..12_000).filter(|i| i % 3 != 0).for_each(|i| fs.rm(&path(i)));
    save("fewer-files");
    (0..12_000).step_by(3).for_each(|i| fs.rm(&path(i)));
    save("no-files");
}

/// Names in folders of their own, on a volume of each kind.
fn names(out: &Path) {
    let characters = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../mac/characters.txt")).unwrap();
    let (every, _, limits) = all_characters();
    let mut rng = Rng(12);
    // In large folders, several names have the same number.
    let mut same: HashMap<u32, Vec<String>> = HashMap::new();
    for _ in 0..150_000 {
        let len = 4 + rng.below(8);
        let name: String = (0..len).map(|_| b"abcdefghijklmnopqrstuvwxyzABCDEFGH0123456789"[rng.below(44)] as char).collect();
        same.entry(number(&name, true) >> 10).or_default().push(name);
    }
    let mut same: Vec<Vec<String>> = same.into_values().filter(|g| g.len() > 1).collect();
    same.sort();
    let same: Vec<String> = same.into_iter().take(300).flatten().collect();
    let mixed = ["Grüße aus Windows.txt", "e\u{301} in zwei Teilen", ".versteckt", "mit  zwei Leerzeichen", "100% & #1 $HOME `x`"];
    for (n, image) in ["names", "names-case"].into_iter().enumerate() {
        let disk = blank(20_000, &[Wanted { case_sensitive: n == 1, ..volume("Namen") }]);
        let fs = open_apfs(&disk, 0);
        let lists = [
            ("gleiche Nummer", same.clone()),
            ("Zeichen", characters.lines().map(String::from).collect()),
            ("alle Zeichen", every.clone()),
            ("Grenzen", limits.clone()),
            ("verschiedene", mixed.map(String::from).to_vec()),
        ];
        for (folder, names) in lists {
            fs.mkdir(&format!("\\{folder}"));
            for name in names {
                // Names that this Mac would not accept are refused, and some only differ in case.
                match fs.create(&w(&format!("\\{folder}\\{name}")), false, &Default::default()) {
                    Ok((h, _)) => fs.close(h).unwrap(),
                    Err(Error::InvalidName | Error::NameTooLong | Error::Exists) => {}
                    Err(e) => panic!("{name}: {e}"),
                }
            }
        }
        fs.unmount().unwrap();
        save_for_mac(out, image, disk.count(), &disk.contents());
    }
}

/// The Mac creates the same names on a volume of its own, see `accepted_names`.
#[test]
fn names_for_a_mac() {
    let Some(out) = folder("APFS_FOR_MAC") else { return };
    let (every, none, limits) = all_characters();
    for (name, list) in [("every", every), ("none", none), ("limits", limits)] {
        std::fs::write(out.join(format!("{name}.txt")), list.join("\n") + "\n").unwrap();
    }
}

/// Every name this program accepts has to be one the Mac accepts too. The Mac has left a list of those
/// it has refused.
#[test]
fn accepted_names() {
    let Some(folder) = folder("APFS_FROM_MAC") else { return };
    let refused = std::fs::read_to_string(folder.join("refused.txt")).unwrap();
    let refused: std::collections::HashSet<&str> = refused.lines().collect();
    let (every, none, limits) = all_characters();
    let fs = open_apfs(&blank(40_000, &[volume("Namen")]), 0);
    let (mut both, mut neither, mut only_mac, mut wrong) = (0, 0, Vec::new(), Vec::new());
    for name in [every, none, limits].concat() {
        let mine = match fs.create(&w(&format!("\\{name}")), false, &Default::default()) {
            Ok((h, _)) => fs.close(h).is_ok(),
            Err(Error::InvalidName | Error::NameTooLong) => false,
            Err(e) => panic!("{name}: {e}"),
        };
        match (mine, !refused.contains(&*name)) {
            (true, true) => both += 1,
            (false, false) => neither += 1,
            (false, true) => only_mac.push(name),
            (true, false) => wrong.push(name),
        }
    }
    let short = |l: &[String]| l.iter().map(|n| n.chars().take(12).collect()).collect::<Vec<String>>();
    println!("names: {both} accepted by both, {neither} by none, {} only by the Mac: {:?}", only_mac.len(), short(&only_mac));
    assert!(wrong.is_empty(), "the Mac refuses {:?}", short(&wrong));
    assert!(both > 2000 && neither > 1000);
}

/// Work on containers that Macs have made or changed.
fn go_on(out: &Path, path: &Path) {
    let data = std::fs::read(path).unwrap();
    let sparse = data.starts_with(b"sprs");
    let disk = if sparse { load_sparse(&data) } else { load(&data) };
    let name = path.file_stem().unwrap().to_string_lossy().trim_end_matches(".after").to_string();
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    let volumes = container.volumes().len();
    if std::env::var_os("APFS_INTERRUPTED").is_some() {
        let fs = volume_in(&container, 0, true);
        if let Some(why) = fs.read_only() {
            println!("{name}: refused, {why:?} {:?}", fs.warning());
            return;
        }
        let (found, problems) = report(disk.count(), &disk.contents());
        println!("{name}: {} files, {} of them unfinished {problems:?}", files(&fs, "").len(), found.unfinished);
    }
    for n in 0..volumes {
        let fs = open_apfs(&disk, n);
        // Some of them have already been here several times.
        let exists = |path: &str| fs.lookup(&w(path)).is_ok();
        let round = (1..).find(|r| !exists(&format!("\\Windows {r}"))).unwrap();
        if exists("\\Mac was here") {
            fs.mv("\\Mac was here", &format!("\\Mac {round}"));
        }
        let mut rng = Rng(seed(round + 3));
        for (i, file) in files(&fs, "").iter().enumerate() {
            match rng.below(9) {
                0 => fs.rm(file),
                1 => _ = done_or_refused(fs.rename(&w(file), &w(&format!("\\umbenannt {round} {i}")), false)),
                2..=4 => {
                    let (h, info) = fs.open(&w(file)).unwrap();
                    let size = info.size as usize;
                    // Links to nowhere cannot be changed, and neither can special files.
                    done_or_refused(match rng.below(4) {
                        0 if size < 1 << 30 => fs.set_size(&h, rng.below(size * 3 / 2 + 1000) as u64).map(|_| ()),
                        1 => fs.write(&h, None, &rng.bytes(5000), false).map(|_| ()),
                        2 => fs.write(&h, Some(rng.below(size + 1) as u64), &rng.bytes(3000), true).map(|_| ()),
                        _ => fs.write(&h, Some(10), &rng.bytes(6000), false).map(|_| ()),
                    });
                    fs.close(h).unwrap();
                }
                _ => {}
            }
        }
        let new = format!("\\Windows {round}");
        if done_or_refused(fs.create(&w(&new), true, &Default::default()).and_then(|(h, _)| fs.close(h))) {
            for i in 0..100 {
                match fs.create(&w(&format!("{new}\\{i}.bin")), false, &Default::default()) {
                    Ok((h, _)) => {
                        done_or_refused(fs.write(&h, None, &vec![i as u8; i * 300], false));
                        fs.close(h).unwrap();
                    }
                    Err(Error::NoSpace) => break,
                    Err(e) => panic!("{e}"),
                }
            }
        }
        if sparse && disk.count() < 1 << 30 && round == 1 {
            // A file with more than 4 GB, on a disk with 2 TB. The zeros do not need any space in the image.
            let h = fs.create(&w("\\Film.mov"), false, &Default::default()).unwrap().0;
            for (at, text) in [(0, "Anfang"), ((4 << 30) - 3, "Grenze"), ((9 << 29) - 4, "Ende")] {
                fs.write(&h, Some(at), text.as_bytes(), false).unwrap();
            }
            fs.close(h).unwrap();
        }
        make_room(&fs, 1200);
        fs.unmount().unwrap();
    }
    save_in(out, &name, disk.count(), &disk.contents(), sparse.then_some(&data));
}

#[test]
fn images_for_a_mac() {
    let Some(out) = folder("APFS_FOR_MAC") else { return };
    let out = &*out;
    let disk = blank(3000, &[volume("Leer")]);
    save_for_mac(out, "empty", disk.count(), &disk.contents());
    // What somebody gets who formats a drive in Windows.
    let (count, contents) = formatted(300 << 20, hfsplus::create::Kind::Apfs);
    save_for_mac(out, "formatted", count, &contents);
    all_at_once(vec![random_images, many_files, names], |f| f(out));

    let disk = blank(140_000, &[volume("Eins"), volume("Zwei")]);
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    let [a, b] = [0, 1].map(|n| volume_in(&container, n, true));
    let mut runs = [Run::new(seed(1)), Run::new(seed(2))];
    for _ in 0..3000 {
        runs[0].step(&a);
        runs[1].step(&b);
    }
    runs[0].finish(&a);
    runs[1].finish(&b);
    a.unmount().unwrap();
    b.unmount().unwrap();
    save_for_mac(out, "two-volumes", disk.count(), &disk.contents());
}

/// Thirty more for each number in SEED.
#[test]
fn random_images_for_a_mac() {
    let Some(out) = folder("APFS_FOR_MAC") else { return };
    all_at_once((0..30).map(seed).collect(), |no| random_image(&out, no));
}

#[test]
fn going_on_for_a_mac() {
    let (Some(out), Some(images)) = (folder("APFS_FOR_MAC"), folder("APFS_IMAGES")) else { return };
    all_at_once(images_in(&images), |path| go_on(&out, &path));
}

/// While a Mac is encrypting or decrypting a volume, nobody else may touch it. Before and after that, everything
/// works as usual, and the Mac judges what was changed.
#[test]
fn volumes_halfway_to_encryption() {
    let (Some(out), Some(images)) = (folder("APFS_FOR_MAC"), folder("APFS_HALFWAY")) else { return };
    let list = std::fs::read_to_string(images.join("list.txt")).unwrap();
    let mut refused = 0;
    for path in images_in(&images) {
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let disk = load(&std::fs::read(&path).unwrap());
        let before = disk.contents();
        let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
        let fs = match try_volume_in(&container, 0, true) {
            Err(Error::HalfEncrypted) => {
                println!("{name}: refused");
                assert!(!name.contains("before") && !name.contains("after"), "{name} is complete");
                assert!(disk.contents() == before, "{name} has changed");
                refused += 1;
                continue;
            }
            fs => fs.unwrap(),
        };
        assert_eq!(fs.read_only(), None, "{name}: {:?}", fs.warning());
        for (expected, file) in list.lines().map(|l| l.split_once("  .").unwrap()) {
            assert_eq!(sum(&fs, &file.replace('/', "\\")).unwrap(), expected, "{name}: {file}");
        }
        check_from_mac(disk.count(), &disk.contents()).unwrap_or_else(|e| panic!("{name}: {e}"));
        for (i, file) in files(&fs, "").iter().enumerate().step_by(5) {
            if i % 2 == 0 {
                fs.rm(file);
                continue;
            }
            let h = fs.at(file);
            fs.write(&h, Some(1), b"halfway", false).unwrap();
            fs.close(h).unwrap();
        }
        (0..50).for_each(|i| fs.put(&format!("\\neu {i}"), &vec![i as u8; i * 500]));
        fs.unmount().unwrap();
        println!("{name}: complete");
        save_for_mac(&out, &name, disk.count(), &disk.contents());
    }
    println!("{refused} copies from the middle were refused");
    assert!(refused > 0, "none of the copies is from the middle");
}

/// What a Mac has done to an image has to be the same here, and work has to go on. Returns what is wrong.
fn look(path: &Path) -> Vec<String> {
    let name = path.file_stem().unwrap().to_string_lossy().trim_end_matches(".after").to_string();
    let data = std::fs::read(path).unwrap();
    let disk = if data.starts_with(b"sprs") { load_sparse(&data) } else { load(&data) };
    let mut problems = Vec::new();
    problems.extend(check_from_mac(disk.count(), &disk.contents()).err());
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    for (n, label) in container.volumes() {
        let label = label.unwrap().to_string();
        let lists = [format!("{name}.{label}.after.txt"), format!("{name}.txt")];
        let Some(list) = lists.iter().find_map(|l| std::fs::read_to_string(path.with_file_name(l)).ok()) else {
            problems.push(format!("no list for {label}"));
            continue;
        };
        let fs = volume_in(&container, n, true);
        if let Some(why) = fs.read_only() {
            problems.push(format!("{label} is read-only: {why:?} {:?}", fs.warning()));
            continue;
        }
        for (expected, file) in list.lines().map(|l| l.split_once("  .").unwrap()) {
            let found = sum(&fs, &file.replace('/', "\\"));
            if found.as_ref().ok() != Some(&expected.into()) {
                problems.push(format!("{label}{file}: {found:?}"));
            }
        }
        for i in 0..200 {
            let path = format!("\\wieder hier {i}");
            match fs.create(&w(&path), false, &Default::default()) {
                Ok((h, _)) => {
                    done_or_refused(fs.write(&h, None, &vec![i as u8; i * 90], false));
                    fs.close(h).unwrap();
                }
                Err(Error::NoSpace) => break,
                Err(e) => panic!("{name}: {e}"),
            }
            if i % 3 == 0 {
                fs.rm(&path);
            }
        }
        fs.unmount().unwrap();
        problems.extend(check_from_mac(disk.count(), &disk.contents()).err().map(|e| format!("after more changes: {e}")));
    }
    problems
}

#[test]
fn images_from_a_mac() {
    let Some(folder) = folder("APFS_FROM_MAC") else { return };
    let bad = std::sync::Mutex::new(0);
    let images = images_in(&folder);
    let count = images.len();
    all_at_once(images, |path| {
        let problems = look(&path);
        if !problems.is_empty() {
            *bad.lock().unwrap() += 1;
            println!("{}: {} problems\n    {}", path.file_name().unwrap().display(), problems.len(), problems[..problems.len().min(6)].join("\n    "));
        }
    });
    let bad = bad.into_inner().unwrap();
    println!("{} of {count} images are right", count - bad);
    assert!(bad == 0 && count > 0);
}
