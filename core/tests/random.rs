//! Long sequences of random work. A simple model in memory says what the result has to be,
//! and Apple's checker says whether the volume is still in order.
mod support;
use hfsplus::any::FileSystem;
use std::sync::{Arc, Mutex};
use support::blank::{Contents, Disk, PASSWORD, Wanted, blank, store, volume};
use support::check::{check, everything};
use support::work::{Run, compare, open_apfs};
use support::*;

#[test]
fn random_work_matches_the_model() {
    let jobs: Vec<_> = ["plain", "journaled", "sensitive", "small512", "big8k", "nodes", "growing", "tiny"]
        .iter()
        .enumerate()
        .map(|(i, &name)| {
            std::thread::spawn(move || {
                let mut run = Run::new(1000 + i as u64);
                let mut data = image(name);
                let mut images = Vec::new();
                for round in 0..5 {
                    let (dev, fs) = mount(data, true);
                    let fs = FileSystem::Hfs(fs);
                    assert_eq!(fs.read_only(), None);
                    compare(&fs, &run.model, name);
                    for _ in 0..600 {
                        run.step(&fs);
                    }
                    run.finish(&fs);
                    fs.unmount().unwrap();
                    data = dev.snapshot();
                    images.push((format!("{name}-{round}"), data.clone()));
                }
                images
            })
        })
        .collect();
    let images: Vec<_> = jobs.into_iter().flat_map(|j| j.join().unwrap()).collect();
    // Look at the first and the last state of every volume.
    let picked: Vec<_> = images.into_iter().filter(|(n, _)| n.ends_with("-0") || n.ends_with("-4")).collect();
    if let Err(e) = fsck_all(&picked) {
        panic!("{e}");
    }
}

/// With a journal, a volume has to survive every error of the disk.
#[test]
fn random_work_in_trouble() {
    let open = |disk: &Arc<Disk>| {
        let fs = FileSystem::open_volume(disk.clone(), true).unwrap();
        assert_eq!(fs.read_only(), None);
        vec![fs]
    };
    let bytes = |disk: &Disk| {
        let mut out = vec![0; disk.count() as usize * blank::SIZE];
        disk.contents().iter().for_each(|(no, b)| out[*no as usize * blank::SIZE..][..blank::SIZE].copy_from_slice(&b[..]));
        out
    };
    for name in ["tiny", "tinyx"] {
        let data = image(name);
        let disks = [60, 20].map(|files| {
            let mut contents = Contents::new();
            store(&mut contents, 0, &data);
            let disk = Disk::new((data.len() / blank::SIZE) as u64, contents);
            let fs = &open(&disk)[0];
            (0..files).for_each(|i| fs.put(&format!("\\Datei {i}"), &Rng(i + 1).bytes(i as usize * 977 % 30_000)));
            fs.mkdir("\\Ordner");
            (0..5).for_each(|i| fs.put(&format!("\\Ordner\\x{i}"), &Rng(i + 100).bytes(9000)));
            fs.unmount().unwrap();
            (disk.count(), disk.contents())
        });
        // Apple's checker needs a while, so it only gets some of them.
        let (images, count) = (Mutex::new(Vec::new()), std::sync::atomic::AtomicUsize::new(0));
        let in_order = |what: &str, disk: &Disk| {
            let n = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n % 6 == 0 {
                // The first thing a Mac does is to finish what is in the journal.
                let copy = Disk::new(disk.count(), disk.contents());
                open(&copy)[0].unmount().unwrap();
                println!("{name}-{n}: {what}");
                images.lock().unwrap().push((format!("{name}-{n}"), bytes(&copy)));
            }
        };
        trouble::many(&disks, &open, &in_order);
        fsck_all(&images.into_inner().unwrap()).unwrap_or_else(|e| panic!("{e}"));
    }
}

#[test]
fn random_work_on_apfs_matches_the_model() {
    // The largest one needs two lists for its free space.
    let sizes = [
        (1500, false, false), (4000, true, false), (20_000, false, false), (140_000, false, false), (300_000, true, false),
        (6_000_000, false, false), (1500, false, true), (20_000, true, true), (140_000, false, true),
    ];
    let jobs: Vec<_> = sizes
        .into_iter()
        .enumerate()
        .map(|(i, (count, case_sensitive, encrypted))| {
            std::thread::spawn(move || {
                let mut run = Run::new(seed(2000 + i as u64));
                let disk = blank(count, &[Wanted { case_sensitive, password: encrypted.then_some(PASSWORD), ..volume("Zufall") }]);
                let mut images = Vec::new();
                for round in 0..5 {
                    let fs = open_apfs(&disk, 0);
                    compare(&fs, &run.model, "apfs");
                    for step in 0..600 {
                        run.step(&fs);
                        if step % (50 + count as usize / 20_000) == 0 {
                            fs.flush(None).unwrap();
                            check(count, &disk.contents()).unwrap_or_else(|e| panic!("{count}, step {step} of round {round}: {e}"));
                        }
                    }
                    run.finish(&fs);
                    fs.unmount().unwrap();
                    let r = check(count, &disk.contents()).unwrap_or_else(|e| panic!("{count}, after round {round}: {e}"));
                    println!("{count} blocks, round {round}: {} items, {r:?}", run.model.len());
                    // Without the program, everything looks the same.
                    assert!(everything(count, &disk.contents())[0] == run.model, "{count}, after round {round}");
                    images.push((format!("{count}-{round}"), count, disk.contents()));
                }
                images
            })
        })
        .collect();
    let images: Vec<_> = jobs.into_iter().flat_map(|j| j.join().unwrap()).filter(|i| (131_072..1_000_000).contains(&i.1)).collect();
    if let Err(e) = apfsck_all(&images, true) {
        panic!("{e}");
    }
}
