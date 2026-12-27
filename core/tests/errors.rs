//! Disks that do not always do what they are told. A program that asks has to hear the truth, and what was
//! already safe has to stay that way.
mod support;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::BlockDevice;
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use support::blank::{PASSWORD, Wanted, blank, volume};
use support::work::volume_in;
use support::*;

fn open(kind: &str, dev: Arc<dyn BlockDevice>) -> FileSystem {
    if !["apfs", "encrypted"].contains(&kind) {
        return FileSystem::open_volume(dev, true).unwrap();
    }
    let part = &scan(&*dev).unwrap()[0];
    volume_in(&Container::open(dev.clone(), part).unwrap(), 0, true)
}

fn disk(kind: &str) -> Arc<dyn BlockDevice> {
    match kind {
        "apfs" => blank(6000, &[volume("Mac")]),
        "encrypted" => blank(6000, &[Wanted { password: Some(PASSWORD), ..volume("Mac") }]),
        _ => MemDevice::new(image(kind)),
    }
}

/// Writes for a while, and then only a part of the data arrives, and nothing can be read either.
struct Hiccup {
    dev: Arc<dyn BlockDevice>,
    fine: AtomicI64,
}

impl BlockDevice for Hiccup {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn sector_size(&self) -> u32 {
        self.dev.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let is_fine = self.fine.load(Ordering::Relaxed) > 0;
        if is_fine { self.dev.read_at(offset, buf) } else { Err(io::Error::other("does not answer")) }
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.fine.fetch_sub(1, Ordering::Relaxed) > 0 {
            return self.dev.write_at(offset, buf);
        }
        self.dev.write_at(offset, &buf[..buf.len() / 1024 * 512])?;
        Err(io::Error::other("does not answer"))
    }
}

/// The disk does not answer for a moment, and two writes fail. What they have left behind the end of the file
/// must not appear when it gets longer.
#[test]
fn what_failed_writes_leave_behind() {
    for kind in ["apfs", "encrypted", "journaled", "small512"] {
        for fine in 0..12 {
            let dev = Arc::new(Hiccup { dev: disk(kind), fine: AtomicI64::new(i64::MAX) });
            let fs = open(kind, dev.clone());
            let (h, _) = fs.create(&w("\\a"), false, &Basics::default()).unwrap();
            fs.write(&h, Some(0), &[1; 100], false).unwrap();
            dev.fine.store(fine / 2, Ordering::Relaxed);
            let failed = [
                fs.write(&h, Some(4_000_000), b"weit hinten", false).is_err(),
                fs.write(&h, Some(100), &[7; 500_000], false).is_err(),
            ];
            dev.fine.store(i64::MAX, Ordering::Relaxed);
            if failed == [true, true] {
                assert_eq!(fs.info(&h).size, 100, "{kind} {fine}");
                // There are two ways to make it longer.
                if fine % 2 == 0 {
                    fs.set_size(&h, 1_000_000).unwrap();
                } else {
                    fs.write(&h, Some(999_990), &[0; 10], false).unwrap();
                }
                fs.flush(Some(&h)).unwrap();
            }
            fs.close(h).unwrap();
            fs.unmount().unwrap();
            drop(fs);
            let found = open(kind, dev).get("\\a");
            let wrong = found[100..].iter().filter(|&&b| b != 0).count();
            assert!(failed != [true, true] || found.len() == 1_000_000 && wrong == 0, "{kind} {fine}: {wrong} wrong bytes");
        }
    }
}

/// A file that was deleted while it was still open has no contents any more.
#[test]
fn reading_behind_the_end() {
    for kind in ["apfs", "encrypted", "journaled"] {
        let fs = open(kind, disk(kind));
        fs.put("\\a", &[1; 10_000]);
        let h = fs.at("\\a");
        let mut buf = [0; 100];
        assert_eq!(fs.read(&h, 9950, &mut buf).unwrap(), 50);
        assert_eq!(fs.read(&h, 10_001, &mut buf).unwrap(), 0);
        fs.rm("\\a");
        assert_eq!((fs.read(&h, 0, &mut buf).unwrap(), fs.read(&h, 5000, &mut buf).unwrap()), (0, 0), "{kind}");
        fs.close(h).unwrap();
    }
}

/// A program has written a file and asks whether it is safe. In the meantime, it turned out that the volume is
/// damaged somewhere else. This file can still be finished, but nothing new can begin.
#[test]
fn saving_after_damage_was_found() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open("journaled", dev.clone());
    fs.mkdir("\\Ordner");
    fs.put("\\Ordner\\x", b"x");
    let id = fs.lookup(&w("\\Ordner")).unwrap().id as u32;
    fs.unmount().unwrap();
    drop(fs);
    // The folder claims to be empty.
    let mut data = dev.snapshot();
    let folder = |v: u32| [&[0, 1][..], &[0, 0], &v.to_be_bytes(), &id.to_be_bytes()].concat();
    let places: Vec<usize> = (0..data.len() - 12).step_by(2).filter(|&i| {
        data[i..i + 2] == [0, 1] && data[i + 4..i + 12] == folder(1)[4..]
    }).collect();
    assert!(!places.is_empty());
    places.iter().for_each(|i| data[i + 4..i + 8].fill(0));

    let dev = MemDevice::new(data);
    let fs = open("journaled", dev.clone());
    assert_eq!(fs.read_only(), None);
    let (h, _) = fs.create(&w("\\wichtig"), false, &Basics::default()).unwrap();
    fs.write(&h, None, &[7; 500_000], false).unwrap();
    assert!(matches!(fs.delete(&w("\\Ordner\\x")), Err(Error::Corrupt(_))));
    assert_eq!(fs.read_only(), Some(ReadOnly::MarkedDamaged));
    assert!(matches!(fs.create(&w("\\neu"), false, &Basics::default()), Err(Error::ReadOnly)));
    fs.flush(Some(&h)).unwrap();
    fs.write(&h, None, &[7; 1000], false).unwrap();
    fs.close(h).unwrap();
    fs.unmount().unwrap();
    drop(fs);
    let fs = open("journaled", dev);
    assert_eq!((fs.read_only(), fs.get("\\wichtig")), (Some(ReadOnly::MarkedDamaged), vec![7; 501_000]));
}

/// Some blocks of a file count as free. Then nobody knows any more what could be destroyed by writing, and every program
/// that still wants to save something has to hear about that.
#[test]
fn saving_when_free_space_is_wrong() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open("journaled", dev.clone());
    fs.put("\\alt", &b"where is it?".repeat(4000));
    fs.unmount().unwrap();
    drop(fs);
    let mut data = dev.snapshot();
    let number = |at: usize| data[at..at + 4].iter().fold(0, |n, b| n << 8 | usize::from(*b));
    // Size of a block, and the first piece of the map with one bit for each of them.
    let (block, map) = (number(1024 + 40), number(1024 + 112 + 16));
    let file = data.windows(12).position(|w| w == b"where is it?").unwrap() / block;
    data[map * block + file / 8] &= !(0x80 >> (file % 8));

    let dev = MemDevice::new(data);
    let fs = open("journaled", dev.clone());
    let (h, _) = fs.create(&w("\\wichtig"), false, &Basics::default()).unwrap();
    fs.write(&h, None, &[7; 500_000], false).unwrap();
    assert!(matches!(fs.delete(&w("\\alt")), Err(Error::Corrupt(_))));
    assert_eq!(fs.read_only(), Some(ReadOnly::MarkedDamaged));
    dev.start_log();
    assert!(matches!(fs.write(&h, None, &[7; 1000], false), Err(Error::ReadOnly)));
    assert!(fs.flush(Some(&h)).is_err() && fs.close(h).is_err() && fs.unmount().is_err());
    assert!(!dev.take_log().iter().any(|op| matches!(op, Op::Write(..))));
}

/// Some places cannot be read as long as a switch is on.
struct Spot {
    dev: Arc<dyn BlockDevice>,
    area: Range<u64>,
    /// Only large pieces are a problem.
    from: usize,
    is_bad: AtomicBool,
}

impl BlockDevice for Spot {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn sector_size(&self) -> u32 {
        self.dev.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let is_hit = offset < self.area.end && offset + buf.len() as u64 > self.area.start && buf.len() >= self.from;
        if is_hit && self.is_bad.load(Ordering::Relaxed) {
            return Err(io::Error::other("bad spot"));
        }
        self.dev.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.dev.write_at(offset, buf)
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.dev.time_asleep()
    }
}

/// Without everything that has to be compared after a sleep, nobody can say that the disk is still the same.
#[test]
fn a_disk_that_cannot_be_compared() {
    let disk = blank(140_000, &[volume("Mac")]);
    let dev = Arc::new(Spot { dev: disk.clone(), area: 4096..8192, from: 65536, is_bad: AtomicBool::new(true) });
    let fs = open("apfs", dev.clone());
    dev.is_bad.store(false, Ordering::Relaxed);
    assert_eq!(fs.read_only(), None);
    fs.put("\\a", b"a");
    fs.fall_asleep().unwrap();
    disk.sleep(None);
    assert!(!fs.wake_up().unwrap());
    assert_eq!(open("apfs", dev).get("\\a"), b"a");
}

/// The place with the newest state is damaged. The state before is good enough for reading, but writing would
/// make the loss final.
#[test]
fn the_newest_state_cannot_be_read() {
    let disk = blank(140_000, &[volume("Mac")]);
    let fs = open("apfs", disk.clone());
    fs.put("\\alt", b"alt");
    fs.flush(None).unwrap();
    fs.put("\\wichtig", &[1; 50_000]);
    disk.start_log();
    fs.flush(None).unwrap();
    let writes = disk.take_log().into_iter().filter_map(|op| if let Op::Write(at, _) = op { Some(at) } else { None });
    let last = writes.last().unwrap();
    drop(fs);
    let dev = Arc::new(Spot { dev: disk, area: last..last + 4096, from: 0, is_bad: AtomicBool::new(true) });
    let fs = open("apfs", dev.clone());
    assert_eq!((fs.names("\\"), fs.read_only()), (vec!["alt".to_string()], Some(ReadOnly::ApfsSpecial)));
    dev.is_bad.store(false, Ordering::Relaxed);
    let fs = open("apfs", dev);
    assert_eq!((fs.names("\\"), fs.read_only()), (vec!["alt".to_string(), "wichtig".to_string()], None));
}

/// Programs save a file by writing a new one and putting it in the place of the old one. If the old one is in
/// very many parts, that takes several steps, and the power can fail after each of them.
#[test]
fn a_file_in_many_parts_is_replaced() {
    let dev = MemDevice::new(image("tinyx"));
    let fs = open("tinyx", dev.clone());
    // Only small gaps are left for the file.
    (0..1400).for_each(|i| fs.put(&format!("\\{i}"), b"klein"));
    (0..1400).step_by(2).for_each(|i| fs.rm(&format!("\\{i}")));
    let full = fs.volume_info().unwrap().free - 800 * 1024;
    fs.put("\\voll", &vec![1; full as usize]);
    let old = Rng(4).bytes(620 * 1024);
    fs.put("\\Ziel", &old);
    let h = fs.at("\\voll");
    fs.set_size(&h, full - 300 * 1024).unwrap();
    fs.close(h).unwrap();
    fs.put("\\neu", b"neu");
    fs.unmount().unwrap();
    drop(fs);
    let start = dev.snapshot();
    let hidden = Basics { hidden: Some(true), ..Basics::default() };
    let (mut seen, mut rests, mut results) = ([0, 0], 0, Vec::new());
    // Depending on what else waits to be saved, that happens in the middle of it.
    for others in (0..1400).step_by(70) {
        let dev = MemDevice::new(start.clone());
        let fs = open("tinyx", dev.clone());
        dev.start_log();
        for i in (1..others).step_by(2) {
            let h = fs.at(&format!("\\{i}"));
            fs.set_basics(&h, &hidden).unwrap();
            fs.close(h).unwrap();
        }
        let h = fs.at("\\Ziel");
        fs.rename(&w("\\neu"), &w("\\Ziel"), true).unwrap();
        assert_eq!((fs.get("\\Ziel"), fs.info(&h).size), (b"neu".to_vec(), 0));
        fs.close(h).unwrap();
        assert_eq!(fs.names("\\").len(), 702);
        fs.unmount().unwrap();
        let mut data = start.clone();
        for op in dev.take_log() {
            let Op::Write(at, written) = op else { continue };
            data[at as usize..][..written.len()].copy_from_slice(&written);
            if at % 4096 == 0 && written.len() > 4096 {
                // Only the journal and what it leads to matter here.
                continue;
            }
            let fs = open("tinyx", MemDevice::new(data.clone()));
            assert_eq!(fs.read_only(), None);
            let found = fs.get("\\Ziel");
            assert!(found == old || found == b"neu", "{} bytes", found.len());
            seen[usize::from(found == b"neu")] += 1;
            // At worst, the rest of the old file is still there, and hidden.
            rests += fs.names("\\").iter().filter(|n| n.starts_with(".hfsdrive-replaced-")).count();
        }
        results.push((format!("replaced-{others}"), data));
    }
    assert!(seen[0] > 0 && seen[1] > 0 && rests > 0, "{seen:?} {rests}");
    fsck_all(&results).unwrap_or_else(|e| panic!("{e}"));
}
