//! The power fails, or someone pulls the cable. Whatever was written since the last flush may
//! have reached the disk or not, in any order and in parts. With a journal, the volume must
//! come back in the state of the last commit or the one that was in progress.
mod support;
use hfsplus::any::{Container, FileSystem};
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use std::collections::BTreeMap;
use std::sync::Arc;
use support::blank::{Disk, PASSWORD, Wanted, blank, volume};
use support::check::check;
use support::corestorage::{Partition, Plan};
use support::crypt::Encryption;
use support::work::{apply, volume_in};
use support::*;

type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn tree(fs: &FileSystem, folder: &str, out: &mut Tree) {
    for name in fs.names(&format!("{folder}\\")) {
        let path = format!("{folder}\\{name}");
        if fs.lookup(&w(&path)).unwrap().folder {
            out.insert(path.clone(), None);
            tree(fs, &path, out);
        } else {
            out.insert(path.clone(), Some(fs.get(&path)));
        }
    }
}

/// One change that never overwrites contents that are already safe on disk. Those are not
/// protected by the journal, neither here nor on a Mac.
fn change(fs: &FileSystem, model: &mut Tree, rng: &mut Rng, no: usize) {
    let files: Vec<String> = model.iter().filter(|(_, c)| c.is_some()).map(|(p, _)| p.clone()).collect();
    let folders: Vec<String> = model.iter().filter(|(_, c)| c.is_none()).map(|(p, _)| p.clone()).collect();
    let folder = if folders.is_empty() { String::new() } else { folders[rng.below(folders.len())].clone() };
    match rng.below(10) {
        0 => {
            let path = format!("{folder}\\Ordner {no}");
            fs.mkdir(&path);
            model.insert(path, None);
        }
        1..=4 => {
            let path = format!("{folder}\\Datei {no} mit einem Namen.txt");
            let len = [0, 300, 5000, 90_000][rng.below(4)];
            let data = rng.bytes(len);
            fs.put(&path, &data);
            model.insert(path, Some(data));
        }
        5 if !files.is_empty() => {
            let path = &files[rng.below(files.len())];
            let more = rng.bytes(9000);
            let h = fs.at(path);
            fs.write(&h, None, &more, false).unwrap();
            fs.close(h).unwrap();
            model.get_mut(path).unwrap().as_mut().unwrap().extend(more);
        }
        6 if !files.is_empty() => {
            let path = &files[rng.below(files.len())];
            let content = model.get_mut(path).unwrap().as_mut().unwrap();
            let half = content.len() / 2;
            let h = fs.at(path);
            fs.set_size(&h, half as u64).unwrap();
            fs.close(h).unwrap();
            content.truncate(half);
        }
        7 if !files.is_empty() => {
            let from = &files[rng.below(files.len())];
            let to = format!("{folder}\\verschoben {no}");
            fs.mv(from, &to);
            let content = model.remove(from).unwrap();
            model.insert(to, content);
        }
        _ if !files.is_empty() => {
            let path = &files[rng.below(files.len())];
            fs.rm(path);
            model.remove(path);
        }
        _ => {}
    }
}

/// The disk after the power failed at position `cut` of the log.
fn crash(before: &[u8], log: &[Op], cut: usize, rng: &mut Rng) -> Vec<u8> {
    let mut disk = before.to_vec();
    let safe = log[..cut].iter().rposition(|o| matches!(o, Op::Flush)).unwrap_or(0);
    // Sometimes everything made it, sometimes nothing, mostly a wild mixture.
    let luck = [0, 25, 50, 75, 100][rng.below(5)];
    for (i, op) in log[..cut].iter().enumerate() {
        let Op::Write(off, data) = op else { continue };
        let mut at = 0;
        while at < data.len() {
            let pos = *off as usize + at;
            let n = (512 - pos % 512).min(data.len() - at);
            if i < safe || rng.below(100) < luck {
                disk[pos..pos + n].copy_from_slice(&data[at..at + n]);
            }
            at += n;
        }
    }
    disk
}

/// Opens the volume on a disk, which can be encrypted.
fn open_any(drive: &Option<Partition>, dev: &Arc<MemDevice>, write: bool) -> FileSystem {
    if drive.is_none() {
        return FileSystem::open_volume(dev.clone(), write).unwrap();
    }
    let c = Container::open(dev.clone(), &scan(&**dev).unwrap()[0]).unwrap();
    c.open_volume(0, Some(&c.unlock(0, "geheim").unwrap()), write).unwrap()
}

fn mount_any(drive: &Option<Partition>, disk: Vec<u8>, write: bool) -> (Arc<MemDevice>, FileSystem) {
    let dev = MemDevice::new(disk);
    let fs = open_any(drive, &dev, write);
    (dev, fs)
}

#[test]
fn power_loss_at_any_moment() {
    let jobs: Vec<_> = [("tiny", 60, false), ("tiny512", 60, false), ("tinyx", 60, false), ("tiny", 60, true)]
        .into_iter()
        .enumerate()
        .map(|(seed, (name, commits, encrypted))| {
            std::thread::spawn(move || {
                let mut rng = Rng(77 + seed as u64);
                let plain = image(name);
                let encryption = Some(Encryption { rounds: 1, ..Encryption::with(&["geheim"]) });
                let drive = encrypted.then(|| Plan { with_base: true, ..Plan::new(&plain, encryption) }.build());
                let before = drive.as_ref().map_or(plain, |d| d.bytes());
                let name = if encrypted { "encrypted" } else { name };
                let (dev, fs) = mount_any(&drive, before.clone(), true);
                dev.start_log();
                let mut model = Tree::new();
                // (length of the log, contents of the volume that are guaranteed from there on)
                let mut states = vec![(0usize, model.clone())];
                let mut length = 0;
                let mut log = Vec::new();
                for i in 0..commits {
                    for k in 0..1 + rng.below(6) {
                        change(&fs, &mut model, &mut rng, i * 10 + k);
                    }
                    match rng.below(4) {
                        0 => fs.unmount().unwrap(),
                        _ => fs.flush(None).unwrap(),
                    }
                    let part = dev.take_log();
                    dev.start_log();
                    length += part.len();
                    log.extend(part);
                    states.push((length, model.clone()));
                }
                let mut images = Vec::new();
                for no in 0..250 {
                    let cut = rng.below(log.len()) + 1;
                    let disk = crash(&before, &log, cut, &mut rng);
                    let last = states.iter().rposition(|(at, _)| *at <= cut).unwrap();
                    let allowed: Vec<&Tree> = states[last..(last + 2).min(states.len())].iter().map(|(_, t)| t).collect();
                    let context = format!("{name}, crash {no} after {cut} of {} steps", log.len());

                    // Looking at it without write access must work and change nothing.
                    let (dev, fs) = mount_any(&drive, disk.clone(), false);
                    let mut seen = Tree::new();
                    tree(&fs, "", &mut seen);
                    assert!(allowed.contains(&&seen), "{context}: read-only view shows a mixture");
                    assert!(dev.snapshot() == disk);

                    // The repair itself can be interrupted as well.
                    let dev = MemDevice::new(disk.clone());
                    dev.start_log();
                    drop(open_any(&drive, &dev, true));
                    let repair = dev.take_log();
                    let disk = if repair.is_empty() || no % 2 == 0 {
                        disk
                    } else {
                        let cut = rng.below(repair.len()) + 1;
                        crash(&disk, &repair, cut, &mut rng)
                    };

                    let (dev, fs) = mount_any(&drive, disk, true);
                    assert_eq!(fs.read_only(), None, "{context}");
                    let mut found = Tree::new();
                    tree(&fs, "", &mut found);
                    assert!(found == seen, "{context}: repaired volume differs from the read-only view");
                    // It must be possible to go on working.
                    for k in 0..4 {
                        change(&fs, &mut found, &mut rng, 100_000 + k);
                    }
                    fs.unmount().unwrap();
                    if no % 5 == 0 {
                        let disk = dev.snapshot();
                        assert!(drive.as_ref().is_none_or(|d| d.is_untouched(&disk)));
                        images.push((format!("{name}-{no}"), drive.as_ref().map_or_else(|| disk.clone(), |d| d.open(&disk))));
                    }
                }
                images
            })
        })
        .collect();
    let images: Vec<_> = jobs.into_iter().flat_map(|j| j.join().unwrap()).collect();
    if let Err(e) = fsck_all(&images) {
        panic!("{e}");
    }
}

#[test]
fn an_unfinished_copy_never_shows_foreign_data() {
    // The file gets its full size first and its contents afterwards, as Explorer does it.
    let before = {
        let (dev, fs) = mount(image("tiny"), true);
        fs.put("\\geheim", &vec![0xEE; 2_000_000]);
        fs.rm("\\geheim");
        fs.unmount().unwrap();
        dev.snapshot()
    };
    let (dev, fs) = mount(before, true);
    let (h, _) = fs.create(&w("\\kopie"), false, &Basics::default()).unwrap();
    fs.set_size(&h, 1_000_000).unwrap();
    fs.write(&h, Some(0), &[1; 100_000], false).unwrap();
    fs.flush(None).unwrap();
    // Power off here.
    let (_, fs) = mount(dev.snapshot(), true);
    let found = fs.get("\\kopie");
    assert_eq!(found.len(), 100_000);
    assert!(found.iter().all(|&b| b == 1));
}

/// Also overwrites contents. APFS never does that in place, so the old ones have to survive.
fn change_apfs(fs: &FileSystem, model: &mut Tree, rng: &mut Rng, no: usize) {
    let files: Vec<String> = model.iter().filter(|(_, c)| c.is_some()).map(|(p, _)| p.clone()).collect();
    if files.is_empty() || rng.below(4) != 0 {
        return change(fs, model, rng, no);
    }
    let path = &files[rng.below(files.len())];
    let content = model.get_mut(path).unwrap().as_mut().unwrap();
    let off = rng.below(content.len() + 1);
    let len = [1, 700, 4096, 30_000][rng.below(4)];
    let data = rng.bytes(len);
    let h = fs.at(path);
    assert_eq!(fs.write(&h, Some(off as u64), &data, false).unwrap().0, data.len());
    fs.close(h).unwrap();
    content.resize(content.len().max(off + data.len()), 0);
    content[off..off + data.len()].copy_from_slice(&data);
}

fn open_apfs(disk: &Arc<Disk>, write: bool) -> FileSystem {
    let fs = volume_in(&Container::open(disk.clone(), &scan(&**disk).unwrap()[0]).unwrap(), 0, write);
    assert_eq!(fs.read_only().is_none(), write, "{:?}", fs.warning());
    fs
}

/// The volume always comes back in a state it had: that of the last checkpoint, or of a later one.
/// Nothing has to be repaired for that.
#[test]
fn power_loss_on_apfs_at_any_moment() {
    let jobs: Vec<_> = [(1500, false, false), (4000, true, false), (20_000, false, false), (140_000, false, false), (2000, true, true), (20_000, false, true)]
        .into_iter()
        .enumerate()
        .map(|(seed, (count, case_sensitive, encrypted))| {
            std::thread::spawn(move || {
                let mut rng = Rng(support::seed(177 + seed as u64));
                let disk = blank(count, &[Wanted { case_sensitive, password: encrypted.then_some(PASSWORD), ..volume("Kabel") }]);
                let mut base = disk.contents();
                let fs = open_apfs(&disk, true);
                disk.start_log();
                // Every state the volume had, and which of them were safe at which length of the log.
                let (mut states, mut safe, mut log) = (vec![Tree::new()], vec![(0, 0)], Vec::new());
                for i in 0..60 {
                    for k in 0..1 + rng.below(6) {
                        let mut model = states.last().unwrap().clone();
                        change_apfs(&fs, &mut model, &mut rng, i * 10 + k);
                        states.push(model);
                    }
                    if rng.below(4) == 0 { fs.unmount().unwrap() } else { fs.flush(None).unwrap() }
                    log.extend(disk.take_log());
                    disk.start_log();
                    safe.push((log.len(), states.len() - 1));
                }
                let mut cuts: Vec<usize> = (0..400).map(|_| rng.below(log.len()) + 1).collect();
                cuts.sort();
                let (mut images, mut done) = (Vec::new(), 0);
                for (no, &cut) in cuts.iter().enumerate() {
                    // Everything before the last flush is on the disk for sure.
                    let sure = log[..cut].iter().rposition(|o| matches!(o, Op::Flush)).unwrap_or(0).max(done);
                    log[done..sure].iter().for_each(|op| apply(&mut base, op, || true));
                    done = sure;
                    let mut now = base.clone();
                    let luck = [0, 25, 50, 75, 100][rng.below(5)];
                    log[sure..cut].iter().for_each(|op| apply(&mut now, op, || rng.below(100) < luck));

                    let context = format!("{count} blocks, crash {no} after {cut} of {} steps", log.len());
                    check(count, &now).unwrap_or_else(|e| panic!("{context}: {e}"));
                    let last = safe.iter().rposition(|s| s.0 <= cut).unwrap();
                    let allowed = safe[last].1..=safe.get(last + 1).map_or(states.len() - 1, |s| s.1);
                    let after = Disk::new(count, now.clone());
                    let mut seen = Tree::new();
                    tree(&open_apfs(&after, false), "", &mut seen);
                    let nth = states[allowed.clone()].iter().position(|s| *s == seen);
                    assert!(nth.is_some(), "{context}: this state never existed");

                    // It must be possible to go on working.
                    let fs = open_apfs(&after, true);
                    for k in 0..4 {
                        change_apfs(&fs, &mut seen, &mut rng, 100_000 + k);
                    }
                    fs.unmount().unwrap();
                    check(count, &after.contents()).unwrap_or_else(|e| panic!("{context}, then changed: {e}"));
                    let mut found = Tree::new();
                    tree(&open_apfs(&after, false), "", &mut found);
                    assert!(found == seen, "{context}: later changes are wrong");
                    if count >= 131_072 && no % 20 == 0 {
                        images.push((format!("crash {no}"), count, now));
                        images.push((format!("after crash {no}"), count, after.contents()));
                    }
                }
                images
            })
        })
        .collect();
    let images: Vec<_> = jobs.into_iter().flat_map(|j| j.join().unwrap()).collect();
    if let Err(e) = apfsck_all(&images, false) {
        panic!("{e}");
    }
}
