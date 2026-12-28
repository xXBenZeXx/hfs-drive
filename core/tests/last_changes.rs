//! The place for the last changes to a drive is a bad one. On HFS+ that is the journal, and on APFS the area with the latest
//! states. Everything that was there before still has to be there, and somebody has to say that the last changes may be
//! missing.
mod support;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::BlockDevice;
use hfsplus::journal::Journal;
use hfsplus::partition::{Content, Partition, Scheme, scan};
use hfsplus::volume::ReadOnly;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use support::blank::{SIZE, blank, volume};
use support::damage::Failing;
use support::work::volume_in;
use support::*;

/// How often something was changed before the end.
const STEPS: usize = 6;
const PAGE: usize = 4096;

type Files = BTreeMap<String, Vec<u8>>;

/// A volume on which nothing of the last changes to the lists has reached its place yet. All of them are in the journal, one
/// step after the other.
struct PulledOut {
    disk: Vec<u8>,
    /// The block that says where the journal is.
    info: Range<u64>,
    /// The start of the journal, and where each step is.
    header: Range<u64>,
    steps: Vec<Range<u64>>,
    /// The end of the journal is still empty.
    unused: Range<u64>,
    /// Everything on the volume before the first step and after each of them.
    states: Vec<Files>,
    /// The same as a disk, in case that all of it had been written.
    disks: Vec<Vec<u8>>,
    /// The places of the lists and of the header, and where in there something has changed.
    lists: Vec<Range<usize>>,
    targets: Vec<u64>,
}

fn number(b: &[u8], at: usize, len: usize) -> usize {
    b[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b))
}

fn files(fs: &FileSystem) -> Files {
    let mut out = Files::new();
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        for name in fs.names(&format!("{folder}\\")) {
            let path = format!("{folder}\\{name}");
            if fs.lookup(&w(&path)).unwrap().folder {
                out.insert(path.clone(), Vec::new());
                folders.push(path);
            } else {
                out.insert(path.clone(), fs.get(&path));
            }
        }
    }
    out
}

fn contents(step: usize, n: usize) -> Vec<u8> {
    format!("file {n} of step {step}\n").bytes().cycle().take(3000 + 700 * n).collect()
}

/// Where the header and the lists of a volume are.
fn places_of_lists(disk: &[u8]) -> Vec<Range<usize>> {
    let block = number(disk, 1024 + 40, 4);
    let mut out = vec![0..PAGE, (disk.len() - 1024) / PAGE * PAGE..disk.len()];
    for fork in [112, 192, 272, 352].map(|at| 1024 + at + 16) {
        let run = |i: usize| (number(disk, fork + 8 * i, 4) * block, number(disk, fork + 4 + 8 * i, 4) * block);
        out.extend((0..8).map(run).filter(|r| r.1 > 0).map(|(at, len)| at..at + len));
    }
    out
}

impl PulledOut {
    fn new(name: &str) -> PulledOut {
        PulledOut::with_changes_of(name, PAGE)
    }

    /// `unit` is the size of the pieces that go into the journal. A Mac uses whole nodes, but only 512 bytes for the header.
    fn with_changes_of(name: &str, unit: usize) -> PulledOut {
        let (dev, fs) = mount(image(name), true);
        fs.mkdir("\\before");
        (0..40).for_each(|n| fs.put(&format!("\\before\\{n}"), &contents(99, n % 9)));
        fs.flush(None).unwrap();
        let mut disks = vec![dev.snapshot()];
        for step in 0..STEPS {
            fs.mkdir(&format!("\\step {step}"));
            (0..5).for_each(|n| fs.put(&format!("\\step {step}\\{n}"), &contents(step, n)));
            fs.mv(&format!("\\before\\{step}"), &format!("\\step {step}\\from before"));
            fs.flush(None).unwrap();
            disks.push(dev.snapshot());
        }
        let first = &disks[0];
        let block = number(first, 1024 + 40, 4);
        let info = number(first, 1024 + 12, 4) * block;
        let (start, size) = (number(first, info + 36, 8), number(first, info + 44, 8));
        // The contents of files are written at once. The lists have to wait for their turn.
        let lists = places_of_lists(&disks[STEPS]);
        let mut disk = disks[STEPS].clone();
        lists.iter().chain([&(start..start + size)]).for_each(|r| disk[r.clone()].copy_from_slice(&first[r.clone()]));
        let dev = MemDevice::new(disk);
        let mut journal = Journal::load(&*dev, start as u64, size as u64).unwrap();
        let end = || {
            let mut b = [0; 8];
            dev.read_at(start as u64 + 16, &mut b).unwrap();
            start as u64 + u64::from_le_bytes(b)
        };
        let (mut steps, mut targets) = (Vec::new(), Vec::new());
        for pair in disks.windows(2) {
            let is_new = |at: &usize| pair[0][*at..][..unit] != pair[1][*at..][..unit];
            let places = lists.iter().flat_map(|r| r.clone().step_by(unit)).filter(is_new);
            let changes: BTreeMap<u64, Vec<u8>> = places.map(|at| (at as u64, pair[1][at..][..unit].to_vec())).collect();
            targets.extend(changes.keys());
            let from = end();
            journal.commit(&*dev, &changes.into_iter().collect::<Vec<_>>()).unwrap();
            steps.push(from..end());
        }
        assert!(steps.iter().all(|s| s.start < s.end), "the journal is too small for this test");
        let (start, size) = (start as u64, size as u64);
        let states = disks.iter().map(|d| files(&open(MemDevice::new(d.clone()), false).unwrap())).collect();
        let unused = (steps[STEPS - 1].end + size / 20).next_multiple_of(512)..start + size;
        assert!(unused.end - unused.start > size / 5);
        let info = info as u64..info as u64 + 512;
        PulledOut { disk: dev.snapshot(), info, header: start..start + 512, steps, unused, states, disks, lists, targets }
    }

    /// Opens the drive, and compares it with a state it was in.
    #[track_caller]
    fn check(&self, dev: Arc<dyn BlockDevice>, write: bool, state: usize, reason: Option<ReadOnly>, what: &str) {
        let fs = open(dev, write).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(fs.read_only(), reason, "{what}");
        let now = files(&fs);
        let is_other = |a: &Files, b: &Files| a.iter().filter(|(p, d)| b.get(*p) != Some(*d)).map(|(p, _)| p.clone()).collect::<Vec<_>>();
        let (new, old) = (is_other(&now, &self.states[state]), is_other(&self.states[state], &now));
        assert!(new.is_empty() && old.is_empty(), "{what}: {new:?} instead of {old:?}");
        fs.unmount().unwrap();
    }
}

fn open(dev: Arc<dyn BlockDevice>, write: bool) -> hfsplus::Result<FileSystem> {
    FileSystem::open_volume(dev, write)
}

const LOST: Option<ReadOnly> = Some(ReadOnly::ChangesLost);
const READ: Option<ReadOnly> = Some(ReadOnly::Requested);

/// Everything in the journal counts, and a volume that may be changed gets it.
#[test]
fn an_intact_journal() {
    for name in ["journaled", "tiny512", "big8k", "sensitive"] {
        let p = PulledOut::new(name);
        let dev = MemDevice::new(p.disk.clone());
        p.check(dev.clone(), false, STEPS, READ, name);
        assert!(dev.snapshot() == p.disk, "{name}: nothing may be written");
        p.check(dev.clone(), true, STEPS, None, name);
        fsck(name, dev.snapshot());
        p.check(dev, false, STEPS, READ, name);
    }
}

/// A disk with one other sector. What is written to it only goes into memory, so that many of them can share the rest.
struct OneSector {
    disk: Arc<Vec<u8>>,
    place: Range<u64>,
    /// The other contents, or nothing if it cannot be read.
    new: Option<Vec<u8>>,
    written: Mutex<BTreeMap<u64, Vec<u8>>>,
}

impl BlockDevice for OneSector {
    fn size(&self) -> u64 {
        self.disk.len() as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset + buf.len() as u64;
        buf.copy_from_slice(self.disk.get(offset as usize..end as usize).ok_or(io::ErrorKind::UnexpectedEof)?);
        let mut put = |at: u64, new: &[u8]| {
            let both = at.max(offset)..(at + 512).min(end);
            if both.start < both.end {
                buf[(both.start - offset) as usize..(both.end - offset) as usize]
                    .copy_from_slice(&new[(both.start - at) as usize..(both.end - at) as usize]);
            }
        };
        match &self.new {
            None if self.place.start < end && offset < self.place.end => {
                buf.fill(0xEE);
                return Err(io::Error::other("bad place"));
            }
            None => {}
            Some(new) => put(self.place.start, new),
        }
        self.written.lock().unwrap().iter().for_each(|(at, new)| put(*at, new));
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        assert!(offset % 512 == 0 && buf.len() % 512 == 0);
        let sectors = buf.chunks(512).enumerate().map(|(i, b)| (offset + 512 * i as u64, b.to_vec()));
        self.written.lock().unwrap().extend(sectors);
        Ok(())
    }
}

/// Every single sector of the journal that matters. If the list at the start of a step is lost, nobody can tell whether it
/// belonged to the step before it, so that one does not count either.
#[test]
fn every_bad_place_in_a_journal() {
    for name in ["journaled", "tiny512"] {
        let p = PulledOut::new(name);
        let sectors = |r: &Range<u64>| (r.start..r.end).step_by(512).map(|at| at..at + 512).collect::<Vec<_>>();
        let mut places: Vec<(Range<u64>, usize)> = vec![(p.info.clone(), 0), (p.header.clone(), 0)];
        let list = {
            let at = p.header.start as usize + 32;
            u64::from(u32::from_le_bytes(p.disk[at..at + 4].try_into().unwrap()))
        };
        for (i, step) in p.steps.iter().enumerate() {
            let is_list = |s: &Range<u64>| s.start < step.start + list;
            places.extend(sectors(step).into_iter().map(|s| { let i = i - usize::from(is_list(&s) && i > 0); (s, i) }));
        }
        let (count, found) = (places.len(), [const { AtomicUsize::new(0) }; 2]);
        let disk = Arc::new(p.disk.clone());
        for_all(count * 6, |i| {
            let ((place, before), how, write) = (&places[i / 6], i / 2 % 3, i % 2 == 1);
            let what = format!("{name}, sector at {}, step {before}, {}, writing {write}", place.start, ["unreadable", "zeros", "garbage"][how]);
            let new = [None, Some(vec![0; 512]), Some(Rng(i as u64 + 1).bytes(512))][how].clone();
            let dev = Arc::new(OneSector { disk: disk.clone(), place: place.clone(), new, written: Mutex::default() });
            // A list has some space that nobody uses. Only what is in the rest of it has to be right.
            if how > 0 && open(dev.clone(), false).unwrap().read_only() == READ {
                found[1].fetch_add(1, Ordering::Relaxed);
                return p.check(dev, write, STEPS, if write { None } else { READ }, &what);
            }
            found[0].fetch_add(1, Ordering::Relaxed);
            p.check(dev.clone(), write, *before, LOST, &what);
            assert!(dev.written.lock().unwrap().is_empty(), "{what}: something was written");
        });
        println!("{name}: {count} sectors, {found:?} times it mattered and did not matter");
    }
}

/// The drive was pulled out right after a Mac had begun to use it. Its header still says that it was ejected, and only the
/// journal knows better.
#[test]
fn a_header_that_does_not_know_yet() {
    let mut p = PulledOut::new("journaled");
    p.disk[1024 + 6] |= 1;
    let contents = p.steps[2].start + 4096 * 3;
    for write in [false, true] {
        p.check(MemDevice::new(p.disk.clone()), write, STEPS, if write { None } else { READ }, "in order");
        let dev = Failing::new(p.disk.clone(), vec![contents..contents + 512], 0);
        p.check(dev, write, 2, LOST, "a part of the third step is bad");
    }
}

/// What nobody needs does not matter.
#[test]
fn bad_places_where_nothing_is() {
    let p = PulledOut::new("journaled");
    for write in [false, true] {
        let dev = Failing::new(p.disk.clone(), vec![p.unused.clone()], 0);
        p.check(dev, write, STEPS, if write { None } else { READ }, "the unused part");
    }
}

/// If the drive was ejected properly, nothing was waiting in the journal. It only cannot be used for writing.
#[test]
fn a_bad_journal_after_ejecting() {
    let (dev, fs) = mount(image("journaled"), true);
    fs.put("\\file", &contents(1, 1));
    fs.unmount().unwrap();
    let disk = dev.snapshot();
    let p = PulledOut::new("journaled");
    for (place, zeros) in [(&p.info, false), (&p.info, true), (&p.header, false), (&p.header, true)] {
        let mut data = disk.clone();
        if zeros {
            data[place.start as usize..place.end as usize].fill(0);
        }
        for (write, reason) in [(false, READ), (true, Some(ReadOnly::JournalUnusable))] {
            let dev = Failing::new(data.clone(), if zeros { Vec::new() } else { vec![place.clone()] }, 0);
            let fs = open(dev.clone(), write).unwrap();
            assert_eq!((fs.read_only(), fs.get("\\file")), (reason, contents(1, 1)), "{place:?}, {zeros}");
            fs.unmount().unwrap();
            assert!(dev.snapshot() == data);
        }
    }
}

/// A journal can be on another disk, and then nobody here can use it. Garbage is not the same.
#[test]
fn a_journal_on_another_disk() {
    let (dev, fs) = mount(image("journaled"), true);
    fs.put("\\file", &contents(1, 1));
    fs.unmount().unwrap();
    let ejected = dev.snapshot();
    let p = PulledOut::new("journaled");
    for (flags, reason) in [(2u32, ReadOnly::ExternalJournal), (0x5555_0002, ReadOnly::JournalUnusable), (0, ReadOnly::JournalUnusable)] {
        for (mut data, write, reason) in [(ejected.clone(), true, Some(reason)), (ejected.clone(), false, READ), (p.disk.clone(), true, LOST), (p.disk.clone(), false, LOST)] {
            data[p.info.start as usize..][..4].copy_from_slice(&flags.to_be_bytes());
            assert_eq!(open(MemDevice::new(data), write).unwrap().read_only(), reason, "{flags:#x}, writing {write}");
        }
    }
}

/// The places where the changes belong can be bad as well. If all of a place is in the journal, that is enough.
#[test]
fn the_journal_replaces_bad_places() {
    let p = PulledOut::new("journaled");
    let last = &p.disks[STEPS];
    let is_new = |at: &usize| *at > 0 && *at + PAGE < last.len() && p.disk[*at..][..PAGE] != last[*at..][..PAGE];
    let bad: Vec<Range<u64>> = p.lists.iter().flat_map(|r| r.clone().step_by(PAGE)).filter(is_new).map(|at| at as u64..(at + PAGE) as u64).collect();
    assert!(bad.len() > 3);
    p.check(Failing::new(p.disk.clone(), bad, 0), false, STEPS, READ, "all places of the changes are bad");
}

/// The changes can be read, but the disk does not let anybody write them to their places.
#[test]
fn a_disk_that_refuses_the_changes() {
    let p = PulledOut::new("journaled");
    let dev = Failing::new(p.disk.clone(), Vec::new(), 0);
    dev.refuses_writes.store(true, Ordering::Relaxed);
    p.check(dev.clone(), true, STEPS, Some(ReadOnly::WriteFailed), "writing fails");
    assert!(dev.snapshot() == p.disk);
    dev.refuses_writes.store(false, Ordering::Relaxed);
    p.check(dev, true, STEPS, None, "and works again");
}

/// Changes the end that the header of the journal notes. The last step is behind it now, so only its contents tell that it is
/// complete. Both this program and a Mac count it then.
fn with_unnoted_step(p: &PulledOut) -> Vec<u8> {
    let mut disk = p.disk.clone();
    let at = p.header.start as usize;
    let end = p.steps[STEPS - 1].start - p.header.start;
    disk[at + 16..at + 24].copy_from_slice(&end.to_le_bytes());
    disk[at + 36..at + 40].fill(0);
    let sum = hfsplus::journal::checksum(&disk[at..at + 44]);
    disk[at + 36..at + 40].copy_from_slice(&sum.to_le_bytes());
    disk
}

/// If the place behind the noted end of the journal cannot be read, nobody knows whether there is more. Then nobody may write
/// anything, because that would be the end of the last changes.
#[test]
fn a_bad_place_behind_the_noted_end() {
    let p = PulledOut::new("journaled");
    let disk = with_unnoted_step(&p);
    p.check(MemDevice::new(disk.clone()), true, STEPS, None, "in order");
    let last = p.steps[STEPS - 1].clone();
    // The list at the start of the step, its contents, and what comes after it.
    for (place, name) in [(last.start, "list"), (last.end - 512, "contents"), (last.end, "behind it")] {
        for (write, left) in [(false, 1), (false, 9), (true, 1), (true, 9)] {
            let what = format!("{name}, writing {write}, {left} failed reads");
            let mem = MemDevice::new(disk.clone());
            let dev = Arc::new(Moment { disk: mem.clone(), place: place..place + 512, left: left.into() });
            // One failed read is nothing special.
            let (state, reason) = if left == 1 { (STEPS, if write { None } else { READ }) } else { (STEPS - 1, LOST) };
            p.check(dev, write, state, reason, &what);
            if left > 1 {
                assert!(mem.snapshot() == disk, "{what}: something was written");
                p.check(mem, true, STEPS, None, &format!("{what}, and it works again"));
            }
        }
    }
}

/// A place in the journal can be read when somebody looks whether everything is there, and never again after that. Failing disks
/// do that. Then the changes must not get to their places halfway.
#[test]
fn a_place_in_the_journal_that_dies() {
    struct Dying {
        disk: Arc<MemDevice>,
        place: Range<u64>,
        good: AtomicU64,
    }
    impl BlockDevice for Dying {
        fn size(&self) -> u64 {
            self.disk.size()
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let is_hit = offset < self.place.end && self.place.start < offset + buf.len() as u64;
            if is_hit && self.good.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_err() {
                return Err(io::Error::other("bad place"));
            }
            self.disk.read_at(offset, buf)
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.disk.write_at(offset, buf)
        }
        fn flush(&self) -> io::Result<()> {
            self.disk.flush()
        }
    }
    let p = PulledOut::new("journaled");
    let places: Vec<(usize, u64)> = p.steps.iter().enumerate().flat_map(|(i, s)| s.clone().step_by(PAGE).map(move |at| (i, at))).collect();
    let whole = AtomicUsize::new(0);
    for_all(places.len() * 6, |i| {
        let ((step, at), good, write) = (places[i / 6], i as u64 / 2 % 3, i % 2 == 1);
        let what = format!("step {step}, place {at} is good {good} times, writing {write}");
        let mem = MemDevice::new(p.disk.clone());
        let dev = Arc::new(Dying { disk: mem.clone(), place: at..at + 512, good: good.into() });
        let fs = open(dev, write).unwrap();
        let (state, now) = (fs.read_only(), files(&fs));
        let found = p.states.iter().position(|s| *s == now).unwrap_or_else(|| panic!("{what}: a mixture that never existed, {state:?}"));
        fs.unmount().unwrap();
        drop(fs);
        if found == STEPS {
            assert_eq!(state, if write { None } else { READ }, "{what}");
            whole.fetch_add(1, Ordering::Relaxed);
        } else {
            assert!(found <= step && state == LOST && mem.snapshot() == p.disk, "{what}: state {found}, {state:?}");
        }
        // Somebody else can still read all of it.
        p.check(mem, false, STEPS, READ, &what);
    });
    println!("{} places, {whole:?} times everything was read in time", places.len());
    assert!(whole.into_inner() > places.len());
}

/// One of the places for the changes is far outside of the volume. The checksum of a list does not cover these numbers.
#[test]
fn an_impossible_place_in_a_list_of_the_journal() {
    let p = PulledOut::new("journaled");
    for step in 0..STEPS {
        let mut disk = p.disk.clone();
        let list = p.steps[step].start as usize;
        let count = usize::from(u16::from_le_bytes([disk[list + 2], disk[list + 3]])) - 1;
        disk[list + 32 + 16 * (count / 2) + 5] = 0x40;
        for write in [false, true] {
            let mem = MemDevice::new(disk.clone());
            // Nobody can tell whether this list belongs to the step before it.
            p.check(mem.clone(), write, step.saturating_sub(1), LOST, &format!("step {step}, writing {write}"));
            assert!(mem.snapshot() == disk);
        }
    }
}

/// The last change is a mark of a Mac that something is wrong with the volume, or of somebody who has locked it. So far, only the
/// journal knows about it.
#[test]
fn marks_that_are_only_in_the_journal() {
    for (mark, reason) in [(1u32 << 11, ReadOnly::MarkedDamaged), (1 << 15, ReadOnly::Locked)] {
        let p = PulledOut::new("journaled");
        let mut header = p.disks[STEPS][1024..1536].to_vec();
        let attributes = number(&header, 4, 4) as u32 | mark;
        header[4..8].copy_from_slice(&attributes.to_be_bytes());
        let dev = MemDevice::new(p.disk.clone());
        let size = p.unused.end - p.header.start;
        Journal::load(&*dev, p.header.start, size).unwrap().commit(&*dev, &[(1024, header)]).unwrap();
        for _ in 0..2 {
            p.check(dev.clone(), true, STEPS, Some(reason), "marked");
        }
    }
}

/// The sector with the header can be read, but one next to it never. All changes from the journal still count, and nobody may
/// write the old header over the new one.
#[test]
fn a_bad_place_next_to_the_header() {
    let p = PulledOut::with_changes_of("journaled", 512);
    let free = open(MemDevice::new(p.disks[STEPS].clone()), false).unwrap().volume_info().unwrap().free;
    for bad in [512..1024, 2048..2560] {
        let dev = Failing::new(p.disk.clone(), vec![bad], 0);
        assert_eq!(open(dev.clone(), true).unwrap().volume_info().unwrap().free, free);
        p.check(dev.clone(), true, STEPS, Some(ReadOnly::HeaderDamaged), "next to the header");
        fsck("next to the header", dev.snapshot());
    }
}

/// The disk has no answer for a moment when somebody looks for the backup of the header. It still gets all changes.
#[test]
fn the_backup_of_the_header() {
    for name in ["journaled", "plain", "tiny512"] {
        let mem = MemDevice::new(image(name));
        let backup = mem.size() - 1024;
        let dev = Arc::new(Moment { disk: mem.clone(), place: backup..backup + 512, left: 3.into() });
        let fs = open(dev, true).unwrap();
        (0..150).for_each(|i| fs.put(&format!("\\{i} with a rather long name, so that the list of files has to grow"), b"x"));
        fs.unmount().unwrap();
        let disk = mem.snapshot();
        // Files, folders, free blocks and the places of the list of files.
        let numbers = |at: usize| [32..40, 48..52, 272..352].map(|r| disk[at + r.start..at + r.end].to_vec());
        assert!(numbers(1024) == numbers(backup as usize), "{name}");
        fsck(name, disk);
    }
}

/// Has no answer to the first reads of a place, and works again after that.
struct Moment {
    disk: Arc<MemDevice>,
    place: Range<u64>,
    left: AtomicU64,
}

impl BlockDevice for Moment {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let is_hit = offset < self.place.end && self.place.start < offset + buf.len() as u64;
        if is_hit && self.left.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok() {
            buf.fill(0xEE);
            return Err(io::Error::other("no answer for a moment"));
        }
        self.disk.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.disk.write_at(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.disk.flush()
    }
}

/// Some changes are smaller than what this program reads at once. If the rest of such a place cannot be read, the change still
/// counts, and nobody gets what was there before it.
#[test]
fn a_bad_place_next_to_a_change() {
    for (name, unit) in [("tiny512", 512), ("journaled", 512), ("journaled", 1024)] {
        let p = PulledOut::with_changes_of(name, unit);
        let pages: std::collections::BTreeSet<u64> = p.targets.iter().map(|at| at / PAGE as u64).collect();
        let free = open(MemDevice::new(p.disks[STEPS].clone()), false).unwrap().volume_info().unwrap().free;
        assert_ne!(open(MemDevice::new(p.disks[0].clone()), false).unwrap().volume_info().unwrap().free, free);
        let (whole, partly) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let place = |page: u64| page * PAGE as u64..(page + 1) * PAGE as u64;
        let mut all: Vec<_> = pages.iter().flat_map(|&page| [1, 2, 3, 4, 5, 99].map(|left| (place(page), left))).collect();
        // The header is a change of 512 bytes in the first block. What else is in there does not matter at all, if it has one of
        // its own.
        all.extend([(0..1024, 99), (1536..PAGE as u64, 99)].into_iter().filter(|_| name == "journaled"));
        for_all(all.len(), |i| {
            let (place, left) = all[i].clone();
            let what = format!("{name}, changes of {unit} bytes, {place:?}, {left} failed reads");
            // Everything is tried twice, first with other pages and then alone.
            let is_harmless = left < 3 || place.end - place.start < PAGE as u64;
            let dev = Arc::new(Moment { disk: MemDevice::new(p.disk.clone()), place, left: left.into() });
            let Ok(fs) = open(dev, false) else { return };
            let (now, has_errors) = whatever(&fs);
            let right = &p.states[STEPS];
            let is_old = |(path, data): (&String, &Vec<u8>)| right.get(path) != Some(data);
            // Folders and files with another name can be in "lost+found".
            let old: Vec<&String> = now.iter().filter(|e| !e.0.starts_with("\\lost+found") && is_old(*e)).map(|e| e.0).collect();
            assert!(old.is_empty(), "{what}: {old:?} is not how it was at the end");
            let is_all = now.len() == right.len() && !has_errors;
            assert_eq!(fs.volume_info().unwrap().free, free, "{what}");
            let state = fs.read_only();
            assert!(is_all || state == Some(ReadOnly::ListDamaged), "{what}: {state:?}");
            assert!(!is_harmless || is_all && state == READ, "{what}: {state:?}");
            if is_all { &whole } else { &partly }.fetch_add(1, Ordering::Relaxed);
        });
        println!("{name}, {unit}: {} pages, {whole:?} times everything was there, {partly:?} times a part of it", pages.len());
        assert!(whole.into_inner() > pages.len());
    }
}

/// Everything that can be seen, and whether there was an error.
fn whatever(fs: &FileSystem) -> (Files, bool) {
    let (mut out, mut has_errors) = (Files::new(), false);
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        let Ok((h, _)) = fs.open(&w(&format!("{folder}\\"))) else {
            has_errors = true;
            continue;
        };
        let list = fs.list(&h);
        fs.close(h).unwrap();
        let Ok(list) = list else {
            has_errors = true;
            continue;
        };
        has_errors |= !list.is_whole;
        for e in list.entries {
            let path = format!("{folder}\\{}", s(&e.name));
            if e.info.folder {
                out.insert(path.clone(), Vec::new());
                folders.push(path);
            } else if let Ok((h, info)) = fs.open(&w(&path)) {
                let mut data = vec![0; info.size as usize];
                let is_read = fs.read(&h, 0, &mut data).is_ok();
                fs.close(h).unwrap();
                has_errors |= !is_read;
                is_read.then(|| out.insert(path, data));
            } else {
                has_errors = true;
            }
        }
    }
    (out, has_errors)
}

/// Does not answer to some reads in a row.
struct Silent {
    disk: Arc<MemDevice>,
    reads: AtomicU64,
    from: u64,
    count: u64,
    has_happened: AtomicBool,
    is_over: AtomicBool,
}

impl BlockDevice for Silent {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let n = self.reads.fetch_add(1, Ordering::Relaxed);
        if n >= self.from && n - self.from < self.count && !self.is_over.load(Ordering::Relaxed) {
            self.has_happened.store(true, Ordering::Relaxed);
            return Err(io::Error::other("no answer"));
        }
        self.disk.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.disk.write_at(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.disk.flush()
    }
}

/// Without an answer, nobody knows anything about the last changes, and that is not the same as damage.
#[test]
fn a_silent_disk_is_not_damaged() {
    let (hfs, apfs) = (PulledOut::new("journaled"), States::new());
    // The numbers in the header say how many files there are, and how much space is left.
    let numbers = |disk: &[u8]| [32, 36, 48, 64].map(|at| number(disk, 1024 + at, 4));
    let right = MemDevice::new(hfs.disk.clone());
    open(right.clone(), true).unwrap().unmount().unwrap();
    type Open = fn(Arc<dyn BlockDevice>, bool) -> hfsplus::Result<FileSystem>;
    let cases: [(&str, &[u8], &Files, Option<ReadOnly>, Open); 2] = [
        ("HFS+", &hfs.disk, &hfs.states[STEPS], READ, open),
        ("APFS", &apfs.disks[STEPS], &apfs.states[STEPS], NEW, open_apfs),
    ];
    // Most things are tried twice, so two reads in a row are another case than a single one.
    let ways = [(1, false), (1, true), (2, false), (2, true), (u64::MAX, false)];
    for ((name, disk, all, reason, open), (count, write)) in cases.into_iter().flat_map(|c| ways.map(|w| (c, w))) {
        let (reason, for_good) = (if write { None } else { reason }, count == u64::MAX);
        let (mut opened, mut from) = (0, 0);
        loop {
            let disk = MemDevice::new(disk.to_vec());
            let dev = Arc::new(Silent { disk: disk.clone(), reads: AtomicU64::new(0), from, count, has_happened: AtomicBool::default(), is_over: AtomicBool::default() });
            let result = open(dev.clone(), write);
            dev.is_over.store(!for_good, Ordering::Relaxed);
            if !dev.has_happened.load(Ordering::Relaxed) {
                break;
            }
            match result {
                Err(Error::Io(_)) => {}
                Err(e) => panic!("{name}, read {from}, {for_good}: {e}"),
                Ok(fs) => {
                    // Nobody may write if something could not be read for that.
                    let is_careful = write && name == "APFS" && fs.read_only() == Some(ReadOnly::ApfsSpecial);
                    assert!(fs.read_only() == reason || is_careful, "{name}, read {from}, {for_good}, writing {write}: {:?}", fs.read_only());
                    if !for_good {
                        assert!(files(&fs) == *all, "{name}, read {from}");
                        fs.unmount().unwrap();
                        let is_whole = !write || name == "APFS" || numbers(&disk.snapshot()) == numbers(&right.snapshot());
                        assert!(is_whole, "{name}, {count} silent reads from {from} on: the header is an old one");
                    }
                    opened += 1;
                }
            }
            from += 1;
        }
        println!("{name}: {from} reads, opened {opened} times, silent for {count}, writing: {write}");
        // Without the first few reads, nobody even knows what is on the disk.
        assert!(from > 10 && (count > 1 || opened > from / 3), "{name}");
    }
}

/// Some of the changes had reached their places when the drive was pulled out, and the journal cannot be read. Whatever is
/// in the lists now does not fit together, but the files that are still shown are the right ones.
#[test]
fn some_changes_are_in_their_places() {
    let p = PulledOut::new("journaled");
    let states = Mutex::new(BTreeMap::new());
    for_all(runs(300).end as usize, |run| {
        let mut rng = Rng(run as u64 * 7919 + 3);
        let mut disk = p.disk.clone();
        for at in p.lists.iter().flat_map(|r| r.clone().step_by(PAGE)) {
            let from = if rng.below(2) == 0 { 0 } else { rng.below(STEPS + 1) };
            disk[at..at + PAGE].copy_from_slice(&p.disks[from][at..at + PAGE]);
        }
        let bad = if rng.below(2) == 0 { &p.header } else { &p.info };
        let fs = open(Failing::new(disk, vec![bad.clone()], 0), rng.below(2) == 0).unwrap_or_else(|e| panic!("run {run}: {e}"));
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let Ok((h, _)) = fs.open(&w(&format!("{folder}\\"))) else { continue };
            let list = fs.list(&h).unwrap_or_else(|e| panic!("run {run}, {folder}: {e}"));
            fs.close(h).unwrap();
            for e in list.entries {
                let path = format!("{folder}\\{}", s(&e.name));
                if e.info.folder {
                    folders.push(path);
                } else if let Ok((h, info)) = fs.open(&w(&path)) {
                    let mut data = vec![0; info.size as usize];
                    let is_read = fs.read(&h, 0, &mut data).is_ok();
                    fs.close(h).unwrap();
                    let is_known = p.states.iter().any(|s| s.values().any(|d| *d == data));
                    assert!(!is_read || is_known, "run {run}: {path} has contents that were never there");
                }
            }
        }
        let state = fs.read_only();
        assert!([LOST, Some(ReadOnly::ListDamaged)].contains(&state), "run {run}: {state:?}");
        *states.lock().unwrap().entry(format!("{state:?}")).or_insert(0) += 1;
    });
    println!("{:?}", states.into_inner().unwrap());
}

// ---- APFS ----

/// APFS keeps its latest states in an area that is used again and again. They all lead to the same volumes, and the newest
/// one that is complete counts.
struct States {
    /// The disk after each step, and what was on the volume then.
    disks: Vec<Vec<u8>>,
    states: Vec<Files>,
    /// The first block of the area, and how many there are.
    area: Range<usize>,
}

/// Nobody has asked for write access, and nothing is wrong.
const NEW: Option<ReadOnly> = Some(ReadOnly::Apfs);

fn little(b: &[u8], at: usize, len: usize) -> u64 {
    b[at..at + len].iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
}

fn open_apfs(dev: Arc<dyn BlockDevice>, write: bool) -> hfsplus::Result<FileSystem> {
    // On a real drive, there is a table of the partitions in front of the container, and nobody has to look for it here.
    let (len, scheme) = (dev.size(), Scheme::None);
    let part = Partition { index: 0, offset: 0, len, scheme, content: Content::Apfs, mark: Vec::new() };
    Container::open(dev, &part)?.open_volume(0, None, write)
}

impl States {
    fn new() -> States {
        const COUNT: usize = 2500;
        let mut data = vec![0; COUNT * SIZE];
        for (no, b) in blank(COUNT as u64, &[volume("Mac")]).contents() {
            data[no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]);
        }
        let dev = MemDevice::new(data);
        let fs = volume_in(&Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), 0, true);
        fs.put("\\old", b"old");
        fs.flush(None).unwrap();
        let mut disks = vec![dev.snapshot()];
        for step in 0..STEPS {
            fs.put(&format!("\\{step}"), &contents(step, 3));
            fs.flush(None).unwrap();
            disks.push(dev.snapshot());
        }
        let states = disks.iter().map(|d| files(&open_apfs(MemDevice::new(d.clone()), false).unwrap())).collect();
        let first = little(&disks[0], 112, 8) as usize;
        States { area: first..first + little(&disks[0], 104, 4) as usize, disks, states }
    }
    /// The number of the last change in a block of a disk, if it is the start of a state.
    fn start_of(disk: &[u8], no: usize) -> Option<u64> {
        let b = &disk[no * SIZE..][..SIZE];
        (&b[32..36] == b"NXSB").then(|| little(b, 16, 8))
    }
    fn newest(&self, step: usize) -> usize {
        self.area.clone().max_by_key(|&no| States::start_of(&self.disks[step], no)).unwrap()
    }
}

/// Every single block in the area with the latest states.
#[test]
fn every_bad_place_among_the_states() {
    let s = States::new();
    let (newest, disk) = (s.newest(STEPS), Arc::new(s.disks[STEPS].clone()));
    let next = s.area.start + (newest + 1 - s.area.start) % s.area.len();
    let mut lost = 0;
    for no in s.area.clone() {
        for how in 0..3 {
            let what = format!("block {no}, {}, newest {newest}", ["unreadable", "zeros", "garbage"][how]);
            let place = no as u64 * SIZE as u64..(no as u64 + 1) * SIZE as u64;
            let mut data = disk.to_vec();
            let block = &mut data[no * SIZE..][..SIZE];
            match how {
                1 => block.fill(0),
                2 => block.copy_from_slice(&Rng(no as u64 + 5).bytes(SIZE)),
                _ => {}
            }
            let dev = Failing::new(data, if how == 0 { vec![place] } else { Vec::new() }, 0);
            let fs = open_apfs(dev.clone(), false).unwrap_or_else(|e| panic!("{what}: {e}"));
            let state = if no == newest { STEPS - 1 } else { STEPS };
            // If the place for the start of a state can be read, but there is none, it was never finished.
            let is_told = how == 0 && (no == newest || no == next);
            assert_eq!(fs.read_only(), if is_told { LOST } else { NEW }, "{what}");
            assert!(files(&fs) == s.states[state], "{what}");
            lost += usize::from(is_told);
            // Nobody may write if there could be something newer, or if a part is damaged that only matters for writing.
            let fs = open_apfs(dev, true).unwrap();
            let is_needed = no == newest - 1;
            assert_eq!(fs.read_only().is_none(), how > 0 && !is_needed, "{what}: {:?}", fs.read_only());
            assert!(!is_told || fs.read_only() == LOST, "{what}");
        }
    }
    println!("{} blocks", s.area.len());
    assert_eq!(lost, 2);
}

/// The disk has no answer for a moment when somebody reads the newest state. That is no reason to go back to the one before it.
#[test]
fn a_moment_at_the_newest_state() {
    let s = States::new();
    let place = (s.newest(STEPS) * SIZE) as u64..((s.newest(STEPS) + 1) * SIZE) as u64;
    // It is read several times: to know the disk again later, together with its neighbours, and alone. Only after that comes
    // the second attempt.
    for (left, state, reason) in [(1, STEPS, NEW), (3, STEPS, NEW), (5, STEPS, NEW), (99, STEPS - 1, LOST)] {
        let dev = Arc::new(Moment { disk: MemDevice::new(s.disks[STEPS].clone()), place: place.clone(), left: left.into() });
        let fs = open_apfs(dev, false).unwrap();
        assert!(fs.read_only() == reason && files(&fs) == s.states[state], "{left} failed reads: {:?}", fs.read_only());
    }
}

/// The drive was pulled out while the newest state was being written. Its start always comes last, so nothing that was
/// finished is lost, and there is nothing to tell. If the start cannot be read, somebody has to know.
#[test]
fn a_state_that_was_not_finished() {
    let s = States::new();
    let (before, after) = (&s.disks[STEPS - 1], &s.disks[STEPS]);
    let start = s.newest(STEPS) * SIZE;
    let mut disk = after.clone();
    disk[start..start + SIZE].copy_from_slice(&before[start..start + SIZE]);
    let fs = open_apfs(MemDevice::new(disk.clone()), false).unwrap();
    assert!(fs.read_only() == NEW && files(&fs) == s.states[STEPS - 1]);
    let fs = open_apfs(MemDevice::new(disk.clone()), true).unwrap();
    assert!(fs.read_only().is_none() && files(&fs) == s.states[STEPS - 1]);
    let bad = Failing::new(disk, vec![start as u64..(start + SIZE) as u64], 0);
    for write in [false, true] {
        let fs = open_apfs(bad.clone(), write).unwrap();
        assert!(fs.read_only() == LOST && files(&fs) == s.states[STEPS - 1], "{write}");
    }
}

/// The newest state could not be read for a moment, so a volume is shown in the one before it. The blocks of that one can be used
/// again by any change to the container. So as long as somebody looks at it, nobody may write to the other volumes either.
#[test]
fn nobody_writes_while_an_older_state_is_in_use() {
    const COUNT: usize = 4000;
    let mut data = vec![0; COUNT * SIZE];
    for (no, b) in blank(COUNT as u64, &[volume("One"), volume("Two")]).contents() {
        data[no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]);
    }
    let disk = MemDevice::new(data);
    let part = scan(&*disk).unwrap()[0].clone();
    let fs = volume_in(&Container::open(disk.clone(), &part).unwrap(), 0, true);
    fs.put("\\film", &vec![b'F'; 1500 * SIZE]);
    fs.flush(None).unwrap();
    fs.rm("\\film");
    fs.flush(None).unwrap();
    // The cable is pulled out now.
    let data = disk.snapshot();
    let first = little(&data, 112, 8) as usize;
    let newest = (first..first + little(&data, 104, 4) as usize).max_by_key(|&no| States::start_of(&data, no)).unwrap();
    let dev = Failing::new(data, vec![(newest * SIZE) as u64..((newest + 1) * SIZE) as u64], 0);
    let one = Container::open(dev.clone(), &part).unwrap();
    let old = volume_in(&one, 0, false);
    assert!(old.read_only() == LOST && old.names("\\") == ["film"]);
    dev.fail_at(Vec::new(), 0);
    // This is how the Windows part opens another volume of the same container.
    let new = volume_in(&Container::open_beside(dev.clone(), &part, Some(&one)).unwrap(), 1, true);
    assert_eq!(new.read_only(), Some(ReadOnly::ApfsSpecial));
    drop(new);
    assert!(old.get("\\film") == vec![b'F'; 1500 * SIZE]);
    // After that, everything is as usual.
    old.unmount().unwrap();
    drop((old, one));
    let new = volume_in(&Container::open(dev, &part).unwrap(), 1, true);
    new.put("\\file", b"new");
    assert_eq!(new.read_only(), None);
}

/// A part of the newest state is on a bad place. The state before it is complete, but it is not the newest one.
#[test]
fn a_part_of_the_newest_state_is_bad() {
    let s = States::new();
    let (before, after) = (&s.disks[STEPS - 1], &s.disks[STEPS]);
    let is_new = |no: &usize| before[no * SIZE..][..SIZE] != after[no * SIZE..][..SIZE];
    let (mut older, mut left) = (0, 0);
    for no in (0..after.len() / SIZE).filter(|no| !s.area.contains(no) && *no > 0).filter(is_new) {
        for write in [false, true] {
            let fs = open_apfs(Failing::new(after.clone(), vec![(no * SIZE) as u64..((no + 1) * SIZE) as u64], 0), write).unwrap();
            let names = |step: usize| s.states[step].keys().map(|p| p[1..].to_string()).collect::<Vec<_>>();
            let (h, _) = fs.open(&w("\\")).unwrap();
            let list = fs.list(&h).unwrap();
            fs.close(h).unwrap();
            let mut now: Vec<String> = list.entries.iter().map(|e| support::s(&e.name)).collect();
            now.sort();
            if now == names(STEPS - 1) && fs.read_only() != Some(ReadOnly::ListDamaged) {
                assert_eq!(fs.read_only(), LOST, "block {no}");
                assert!(files(&fs) == s.states[STEPS - 1]);
                older += 1;
            } else {
                // It is the newest state, or what is left of it.
                assert!(now == names(STEPS) || !list.is_whole, "block {no}: {now:?}");
                assert_ne!(fs.read_only(), LOST, "block {no}");
                left += 1;
            }
        }
    }
    println!("the state before was used {older} times, the newest one {left} times");
    assert!(older > 5 && left > 5);
}
