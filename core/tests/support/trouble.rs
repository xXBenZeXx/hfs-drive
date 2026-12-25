//! Random work with a disk that has errors or no space left, and with a computer that falls asleep all the
//! time. Whatever happens, only what was meant to change may change.

use super::blank::{Contents, Disk};
use super::*;
use hfsplus::any::Handle;
use hfsplus::{Error, Result};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;

/// Opens all volumes on a disk.
pub type Open<'a> = &'a (dyn Fn(&Arc<Disk>) -> Vec<any::FileSystem> + Sync);
/// Fails if the disk is not in order. The first part says what has happened before.
pub type InOrder<'a> = &'a (dyn Fn(&str, &Disk) + Sync);

/// What is on the volumes: the number and the contents of every file, and nothing for folders.
type Files = BTreeMap<(usize, String), Option<(u64, Vec<u8>)>>;

fn everything(volumes: &[any::FileSystem]) -> Files {
    fn walk(fs: &any::FileSystem, nth: usize, folder: &str, out: &mut Files) {
        for name in fs.names(&format!("{folder}\\")) {
            let path = format!("{folder}\\{name}");
            let info = fs.lookup(&w(&path)).unwrap();
            let file = (!info.folder).then(|| {
                let h = fs.at(&path);
                let mut data = vec![0; fs.info(&h).size as usize];
                assert_eq!(fs.read(&h, 0, &mut data).unwrap(), data.len());
                // Something about the file can be unfinished, and stay like that.
                assert!(fs.close(h).is_ok() || fs.read_only().is_some());
                (info.id, data)
            });
            if info.folder {
                walk(fs, nth, &path, out);
            }
            out.insert((nth, path), file);
        }
    }
    let mut out = Files::new();
    volumes.iter().enumerate().for_each(|(nth, fs)| walk(fs, nth, "", &mut out));
    out
}

/// What can go wrong.
#[derive(Clone, Copy, Debug, Default)]
struct Trouble {
    reads: bool,
    writes: bool,
    full: bool,
    sleep: bool,
}

/// Dozens of random changes. After each one, every other file has to be as it was, and after each checkpoint
/// the disk has to be in order, even if the checkpoint has failed. Returns how often that was the case.
fn work(seed: u64, (blocks, start): &(u64, Contents), trouble: Trouble, open: Open, in_order: InOrder) -> usize {
    let mut rng = Rng(seed * 7919 + 13);
    let disk = Disk::new(*blocks, start.clone());
    let mut volumes = open(&disk);
    let mut left_open: Vec<(usize, Handle, String)> = Vec::new();
    let mut failed = 0;
    if trouble.full {
        let fs = volumes.last().unwrap();
        let (h, _) = fs.create(&w("\\voll"), false, &Basics::default()).unwrap();
        for size in [1 << 20, 1 << 18, 1 << 16, 1 << 14, 1 << 12] {
            while fs.write(&h, None, &vec![3; size], false).is_ok() {}
        }
        fs.close(h).unwrap();
    }
    let mut before = everything(&volumes);
    for step in 0..60 {
        let mut any_file = |volume: Option<usize>| {
            let all: Vec<_> = before.iter().filter(|f| f.1.is_some() && volume.is_none_or(|v| v == f.0.0)).collect();
            (!all.is_empty()).then(|| {
                let ((nth, path), file) = all[rng.below(all.len())];
                (*nth, path.clone(), file.as_ref().map_or((0, 0), |(id, data)| (*id, data.len())))
            })
        };
        let (mut nth, path, (id, len)) = any_file(None).unwrap();
        let mut touched = vec![(nth, id)];
        let target = any_file(Some(nth)).unwrap();
        let new = format!("{}\\neu {step}", if nth == 0 && rng.below(2) == 0 { "\\Ordner" } else { "" });
        if trouble.reads && rng.below(2) == 0 {
            disk.reads_left.store(1 + rng.below(14) as u64, Ordering::Relaxed);
        }
        if trouble.writes && rng.below(6) == 0 {
            disk.write_fails_in.store(1 + rng.below(6) as u64, Ordering::Relaxed);
        }
        if trouble.sleep && rng.below(4) == 0 {
            // Sometimes there was no time to say so.
            let is_announced = rng.below(2) == 0;
            if is_announced {
                let _ = volumes[rng.below(volumes.len())].fall_asleep();
            }
            disk.sleep(None);
            if is_announced && volumes[0].wake_up().is_err() {
                disk.reads_left.store(0, Ordering::Relaxed);
                volumes[0].wake_up().unwrap();
            }
        }
        let kind = rng.below(12);
        let with_handle = |f: &mut dyn FnMut(&any::FileSystem, &Handle) -> Result<()>| {
            let fs = &volumes[nth];
            let (h, _) = fs.open(&w(&path))?;
            let r = f(fs, &h);
            fs.close(h).and(r)
        };
        let result: Result<()> = match kind {
            0..=2 => volumes[nth].open(&w(&path)).and_then(|(h, _)| {
                let size = [1, 700, 4096, 9000, 70_000][rng.below(5)];
                let off = if rng.below(3) == 0 { len + rng.below(20_000) } else { rng.below(len + 1) };
                let r = volumes[nth].write(&h, Some(off as u64), &rng.bytes(size), false).map(|_| ());
                if rng.below(4) == 0 && left_open.len() < 5 {
                    left_open.push((nth, h, path.clone()));
                    return r;
                }
                volumes[nth].close(h).and(r)
            }),
            3 | 4 => {
                let size = rng.below(len * 3 / 2 + 5000) as u64;
                with_handle(&mut |fs, h| fs.set_size(h, size).map(|_| ()))
            }
            5 => with_handle(&mut |fs, h| fs.overwrite(h, &Basics::default()).map(|_| ())),
            6 | 7 => volumes[nth].delete(&w(&path)),
            8 => volumes[nth].rename(&w(&path), &w(&new), false),
            9 => {
                touched.push((nth, target.2.0));
                volumes[nth].rename(&w(&path), &w(&target.1), true)
            }
            10 => {
                nth = rng.below(volumes.len());
                let name = format!("\\noch mehr {step}");
                volumes[nth].create(&w(&name), rng.below(2) == 0, &Basics::default()).and_then(|(h, _)| volumes[nth].close(h))
            }
            _ => with_handle(&mut |fs, h| fs.set_basics(h, &Basics { hidden: Some(true), ..Basics::default() }).map(|_| ())),
        };
        disk.reads_left.store(0, Ordering::Relaxed);
        disk.write_fails_in.store(0, Ordering::Relaxed);
        let what = format!("{trouble:?}, seed {seed}, step {step}, kind {kind} with {path} on volume {nth}: {result:?}");
        assert!(
            matches!(result, Ok(()) | Err(Error::Io(_) | Error::NoSpace | Error::ReadOnly | Error::Denied(_) | Error::Exists)),
            "{what}"
        );
        assert!(!matches!(result, Err(Error::NoSpace)) || trouble.full, "{what}");
        // Even if a checkpoint has failed, everything can still be read.
        let now = everything(&volumes);
        for (file, old) in before.iter().filter(|(_, old)| old.is_some()) {
            let is_meant = old.as_ref().is_some_and(|(id, _)| touched.contains(&(file.0, *id)));
            assert!(is_meant || now.get(file) == Some(old), "{what}: {file:?}");
        }
        assert!(before.len().abs_diff(now.len()) <= 1, "{what}");
        before = now;
        let mut has_failed = volumes[0].read_only().is_some();
        if step % 9 == 8 || has_failed {
            if trouble.writes && rng.below(2) == 0 {
                disk.write_fails_in.store(1 + rng.below(5) as u64, Ordering::Relaxed);
            }
            let r = volumes[rng.below(volumes.len())].flush(None);
            disk.write_fails_in.store(0, Ordering::Relaxed);
            has_failed |= r.is_err();
            in_order(&what, &disk);
            assert!(everything(&volumes) == before, "{what}");
        }
        if has_failed {
            // It goes on with what is on the disk.
            assert!(trouble.reads || trouble.writes, "{what}");
            failed += 1;
            left_open.drain(..).for_each(|(nth, h, _)| _ = volumes[nth].close(h));
            assert!(volumes.iter().all(|v| v.unmount().is_err()), "{what}");
            in_order(&what, &disk);
            volumes = open(&disk);
            before = everything(&volumes);
        } else if step % 9 == 8 {
            // What is on the disk has to be the same, except for files that are not finished.
            let saved = everything(&open(&Disk::new(*blocks, disk.contents())));
            let is_open = |f: &(usize, String)| {
                let id = |f: &(usize, String)| before.get(f).and_then(|c| c.as_ref()).map(|c| (f.0, c.0));
                left_open.iter().any(|(nth, _, path)| id(&(*nth, path.clone())) == id(f))
            };
            assert!(saved.keys().eq(before.keys()), "{what}");
            assert!(before.iter().all(|(f, c)| saved[f] == *c || is_open(f)), "{what}");
            if rng.below(2) == 0 {
                left_open.drain(..).for_each(|(nth, h, _)| volumes[nth].close(h).unwrap());
                volumes.iter().for_each(|v| v.unmount().unwrap());
                volumes = open(&disk);
                before = everything(&volumes);
            }
        }
    }
    left_open.drain(..).for_each(|(nth, h, _)| volumes[nth].close(h).unwrap());
    volumes.iter().for_each(|v| v.unmount().unwrap());
    in_order("the end", &disk);
    failed
}

/// Runs that differ in what goes wrong. The first disk has enough space, the second one gets full.
pub fn many(disks: &[(u64, Contents); 2], open: Open, in_order: InOrder) {
    // More of them can be asked for, or a single one that has failed.
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let (first, seeds) = number("HFS_SEED").map_or((0, number("HFS_SEEDS").unwrap_or(6)), |n| (n, 1));
    let kinds = [
        Trouble { reads: true, sleep: true, ..Trouble::default() },
        Trouble { reads: true, writes: true, sleep: true, ..Trouble::default() },
        Trouble { full: true, sleep: true, ..Trouble::default() },
        Trouble { full: true, reads: true, writes: true, ..Trouble::default() },
    ];
    let (next, failed) = (AtomicU64::new(0), AtomicUsize::new(0));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let n = next.fetch_add(1, Ordering::Relaxed);
                let Some(&trouble) = kinds.get(n as usize % 4).filter(|_| n < 4 * seeds) else { break };
                let disk = &disks[usize::from(trouble.full)];
                failed.fetch_add(work(first + n / 4, disk, trouble, open, in_order), Ordering::Relaxed);
            });
        }
    });
    assert!(failed.into_inner() as u64 > seeds || seeds == 1, "hardly anything went wrong");
}
