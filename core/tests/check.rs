//! Looking for errors on a whole volume. A healthy one must never count as damaged, whatever is broken has to be found, and
//! meanwhile, everybody can go on using the volume.
mod support;
use hfsplus::any::{Container, FileSystem};
use hfsplus::apfs::blocks::checksum;
use hfsplus::check::{Ended, Problem, Progress, Report};
use hfsplus::device::SubDevice;
use hfsplus::fs::Basics;
use hfsplus::image::Image;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use support::blank::{Contents, Disk, PASSWORD, SIZE, Wanted, blank, volume};
use support::crypt::Encryption;
use support::damage::Failing;
use support::forks::{WithFork, with_forks};
use support::work::{self, Model, Run, volume_in};
use support::*;

fn check(fs: &FileSystem) -> Report {
    fs.begin_check(&[]).unwrap().run(&Progress::default()).unwrap()
}

/// How many files and folders somebody sees who goes through all of them.
fn count(fs: &FileSystem) -> (u64, u64) {
    let mut all = Model::new();
    work::tree(fs, "", &mut all);
    let files = all.values().filter(|c| c.is_some()).count() as u64;
    (files, all.len() as u64 - files)
}

/// What was found, without how much of it.
fn problems(r: &Report) -> Vec<Problem> {
    r.problems.keys().copied().collect()
}

fn names(r: &Report, p: Problem) -> Vec<&str> {
    r.problems.get(&p).map_or(Vec::new(), |f| f.names.iter().map(|n| n.as_str()).collect())
}

#[track_caller]
fn assert_fine(fs: &FileSystem, what: &str) {
    let r = check(fs);
    assert!(r.is_fine(), "{what}: {}", r.describe());
    assert_eq!((r.files, r.folders), count(fs), "{what}");
}

/// Fills a volume with everything that a list can contain: folders in folders, files in many pieces, and empty ones.
fn fill(fs: &FileSystem, files: usize) {
    let mut rng = Rng(4711);
    let mut folders = vec![String::new()];
    for n in 0..files / 8 {
        let path = format!("{}\\Ordner {n}", folders[rng.below(folders.len())]);
        fs.mkdir(&path);
        folders.push(path);
    }
    let small: Vec<String> = (0..files).map(|n| format!("{}\\Datei {n:03}", folders[rng.below(folders.len())])).collect();
    for path in &small {
        let len = [0, 300, 5000, 9000][rng.below(4)];
        fs.put(path, &rng.bytes(len));
    }
    // Now the space between the others is free.
    small.iter().step_by(2).for_each(|path| fs.rm(path));
    for n in 0..3 {
        let len = 60_000 + 30_000 * n;
        fs.put(&format!("\\in vielen Teilen {n}"), &rng.bytes(len));
    }
}

// ---- volumes that are in order ----

const HFS: [&str; 11] = ["plain", "journaled", "sensitive", "small512", "tiny", "tiny512", "tinyx", "nodes", "big8k", "growing", "special"];

#[test]
fn healthy_hfs_plus() {
    for_all(HFS.len() + 1, |i| {
        let name = HFS.get(i).copied().unwrap_or("wrapped");
        let dev = MemDevice::new(image(name));
        assert_fine(&FileSystem::open_volume(dev.clone(), false).unwrap(), name);
        if name == "wrapped" {
            return;
        }
        let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
        fill(&fs, if name.starts_with("tiny") { 200 } else { 600 });
        // While it is open for writing, after it was ejected, and as if it was pulled out.
        assert_fine(&fs, name);
        fs.flush(None).unwrap();
        let pulled = FileSystem::open_volume(MemDevice::new(dev.snapshot()), false).unwrap();
        assert_fine(&pulled, &format!("{name}, pulled out"));
        fs.unmount().unwrap();
        assert_fine(&FileSystem::open_volume(dev, false).unwrap(), &format!("{name}, ejected"));
    });
}

fn containers() -> Vec<(&'static str, u64, Vec<Wanted>)> {
    let encrypted = || Wanted { password: Some(PASSWORD), ..volume("Geheim") };
    vec![
        ("one", 5000, vec![volume("Eins")]),
        ("case", 5000, vec![Wanted { case_sensitive: true, ..volume("Groß") }]),
        ("encrypted", 5000, vec![encrypted()]),
        ("both", 9000, vec![volume("Offen"), encrypted()]),
        ("limited", 9000, vec![Wanted { quota: 4000, ..volume("Begrenzt") }, volume("Nachbar")]),
        ("large", 300_000, vec![volume("Groß")]),
    ]
}

#[test]
fn healthy_apfs() {
    let all = containers();
    for_all(all.len(), |i| {
        let (name, blocks, wanted) = &all[i];
        let disk = blank(*blocks, wanted);
        for number in 0..wanted.len() {
            let fs = work::open_apfs(&disk, number);
            assert_fine(&fs, name);
            fill(&fs, 300);
            assert_fine(&fs, name);
            fs.unmount().unwrap();
        }
        let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
        for number in 0..wanted.len() {
            assert_fine(&volume_in(&container, number, false), &format!("{name}, ejected"));
        }
        // If nobody knows the password of one volume, the others can be checked all the same.
        if *name == "both" {
            assert_fine(&container.open_volume(0, None, false).unwrap(), "the other one is closed");
        }
    });
}

#[test]
fn healthy_old_hfs() {
    for (name, least) in [("old", 11), ("forks", 6)] {
        let r = check(&FileSystem::open_volume(MemDevice::new(image(name)), false).unwrap());
        assert!(r.is_fine() && r.files >= least, "{name}: {} files, {}", r.files, r.describe());
    }
}

/// If nobody can tell whether a file has a resource fork, the volume is not in order.
#[test]
fn lists_with_resource_forks() {
    let (dev, fs) = mount(image("plain"), true);
    let names: Vec<String> = (0..120).map(|i| format!("\\{i:03}{}", " Name".repeat(if i % 5 == 0 { 30 + i % 20 } else { i % 9 }))).collect();
    names.iter().for_each(|n| fs.put(n, b"Inhalt"));
    fs.unmount().unwrap();
    let forks: Vec<Vec<u8>> = (0..120).map(|i| Rng(i + 1).bytes(if i < 4 { 60_000 } else { 300 })).collect();
    let files: Vec<WithFork> = names.iter().zip(&forks).step_by(2).map(|(n, f)| (n.as_str(), b"TEXTttxt", &f[..])).collect();
    let good = with_forks(dev.snapshot(), 1, &files);
    let look = |disk: Vec<u8>| FileSystem::open_volume(MemDevice::new(disk), false).unwrap();
    assert_fine(&look(good.clone()), "with resource forks");
    let bs = number(&good, 1024 + 40, 4);
    let (start, len) = (number(&good, 1024 + 272 + 16, 4) * bs, number(&good, 1024 + 272 + 20, 4) * bs);
    let places: Vec<usize> = (start..start + len).step_by(512).filter(|&at| good[at..at + 512].iter().any(|&b| b != 0)).collect();
    let doubtful = AtomicUsize::new(0);
    for_all(places.len(), |i| {
        let mut disk = good.clone();
        disk[places[i]..places[i] + 512].fill(0);
        let Ok(fs) = FileSystem::open_volume(MemDevice::new(disk), false) else { return };
        let Ok((h, _)) = fs.open(&w("\\")) else { return };
        let has_doubt = fs.resource_forks(&h).map_or(true, |l| l.iter().any(|f| f.1.is_none()));
        let r = check(&fs);
        assert!(!has_doubt || !r.is_fine(), "sector {}: {}", places[i], r.describe());
        doubtful.fetch_add(has_doubt.into(), Ordering::Relaxed);
    });
    assert!(doubtful.into_inner() > 5);
}

/// Links, copies, packed files and backups, as only a Mac makes them. These containers do not say which blocks are in use, and
/// that is all that is wrong with them.
#[test]
fn healthy_backups() {
    for encryption in [None, Some(Encryption::with(&[PASSWORD]))] {
        let mut c = support::apfs::time_machine(encryption);
        let disk = MemDevice::new(std::mem::take(&mut c.disk));
        let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
        let r = check(&volume_in(&container, 0, false));
        assert_eq!(problems(&r), [Problem::Broken], "{}", r.describe());
        let found = &r.problems[&Problem::Broken];
        let is_expected = found.notes[0].starts_with("free space") && found.notes[1].starts_with("list of used blocks");
        assert!(found.count == 2 && is_expected, "{}", r.describe());
    }
}

// ---- damage on HFS+ ----

fn number(b: &[u8], at: usize, len: usize) -> usize {
    b[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b))
}

/// An ejected volume with a journal, and where its lists are.
struct Volume {
    disk: Vec<u8>,
}

/// Where the descriptions of the special files are in the header.
const SPACE: usize = 1024 + 112;
const PIECES: usize = 1024 + 192;
const FILES: usize = 1024 + 272;
const ATTRIBUTES: usize = 1024 + 352;

impl Volume {
    fn new(name: &str) -> Volume {
        let dev = MemDevice::new(image(name));
        let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
        fill(&fs, 260);
        fs.unmount().unwrap();
        Volume { disk: dev.snapshot() }
    }
    /// The first piece of a special file.
    fn file(&self, fork: usize) -> Range<usize> {
        let (bs, start, count) = (number(&self.disk, 1064, 4), number(&self.disk, fork + 16, 4), number(&self.disk, fork + 20, 4));
        start * bs..(start + count) * bs
    }
    fn node_size(&self, fork: usize) -> usize {
        number(&self.disk, self.file(fork).start + 32, 2)
    }
    /// The node of the list of files in which a file has its record, and where that begins.
    fn record(&self, name: &str) -> (Range<usize>, usize) {
        let list = self.file(FILES);
        let text: Vec<u8> = name.encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect();
        let at = list.start + self.disk[list.clone()].windows(text.len()).position(|x| x == text).unwrap();
        let (size, record) = (self.node_size(FILES), at + text.len() - 2);
        let node = list.start + (at - list.start) / size * size;
        (node..node + size, record)
    }
    fn check(&self) -> Report {
        check(&FileSystem::open_volume(MemDevice::new(self.disk.clone()), false).unwrap())
    }
    fn put(&mut self, at: usize, len: usize, n: usize) {
        self.disk[at..at + len].copy_from_slice(&n.to_be_bytes()[8 - len..]);
    }
    fn add(&mut self, at: usize, len: usize, n: usize) {
        self.put(at, len, number(&self.disk, at, len) + n);
    }
    /// The nodes of a list that are in use, of one kind: 0xFF for leaves, 0 for those above them.
    fn nodes(&self, fork: usize, kind: u8) -> Vec<usize> {
        let (list, size) = (self.file(fork), self.node_size(fork));
        let is_used = |no: usize| self.disk[list.start + 248 + no / 8] & (0x80 >> (no % 8)) != 0;
        let all = (0..list.len() / size).filter(|&no| is_used(no)).map(|no| list.start + no * size);
        all.filter(|&at| self.disk[at + 8] == kind && number(&self.disk, at + 10, 2) > 0).collect()
    }
    /// The records of a node, with their keys.
    fn records(&self, node: usize, size: usize) -> Vec<Vec<u8>> {
        let place = |i: usize| node + number(&self.disk, node + size - 2 * (i + 1), 2);
        (0..number(&self.disk, node + 10, 2)).map(|i| self.disk[place(i)..place(i + 1)].to_vec()).collect()
    }
    fn set_records(&mut self, node: usize, size: usize, records: &[Vec<u8>]) {
        self.disk[node + 14..node + size].fill(0);
        let mut at = 14;
        for (i, r) in records.iter().map(|r| &r[..]).chain([&[][..]]).enumerate() {
            self.put(node + size - 2 * (i + 1), 2, at);
            self.disk[node + at..node + at + r.len()].copy_from_slice(r);
            at += r.len();
        }
        self.put(node + 10, 2, records.len());
    }
}

/// The number of the folder and the name in the key of an item, as text.
fn item_key(record: &[u8]) -> (usize, String) {
    let len = number(record, 6, 2);
    (number(record, 2, 4), record[8..8 + 2 * len].chunks(2).map(|c| char::from(c[1])).collect())
}

/// The first blocks of a file with contents, by its record.
fn first_piece(v: &Volume, record: usize) -> (usize, usize) {
    (number(&v.disk, record + 88 + 16, 4), number(&v.disk, record + 88 + 20, 4))
}

#[test]
fn every_kind_of_damage_on_hfs_plus() {
    use Problem::*;
    let (good, wrong) = (Volume::new("tiny"), RefCell::new(Vec::new()));
    let look = |what: &str, expected: &[Problem], f: &dyn Fn(&mut Volume)| {
        let mut v = Volume { disk: good.disk.clone() };
        f(&mut v);
        let r = v.check();
        if problems(&r) != expected {
            wrong.borrow_mut().push(format!("{what}: {expected:?} expected, but {}", r.describe()));
        }
        r
    };
    look("nothing", &[], &|_| {});
    let file = "in vielen Teilen 1";
    let path = "\\in vielen Teilen 1";

    // A leaf has other contents, is empty, or leads somewhere else.
    let r = look("a leaf with zeros", &[Broken, Lost, Incomplete], &|v| { let n = v.record(file).0; v.disk[n].fill(0) });
    assert!(names(&r, Incomplete).contains(&path), "{}", r.describe());
    look("a wrong connection", &[Broken], &|v| { let n = v.record(file).0; v.put(n.start, 4, 3) });
    // The end of the last record of a node.
    look("a longer record", &[Broken], &|v| {
        let n = v.record(file).0;
        let end = n.end - 2 * (number(&v.disk, n.start + 10, 2) + 1);
        let longer = number(&v.disk, end, 2) + 600;
        v.put(end, 2, longer);
    });
    look("the first node", &[Broken], &|v| { let n = v.file(FILES).start; v.disk[n..n + 512].fill(0) });
    look("the list of pieces", &[Broken], &|v| { let n = v.file(PIECES).start; v.disk[n..n + 512].fill(0) });
    look("the list of attributes", &[Broken], &|v| { let n = v.file(ATTRIBUTES).start; v.disk[n..n + 512].fill(0) });

    // The two records of a file say different things.
    let r = look("another number", &[Broken, Lost, Numbers], &|v| { let (_, at) = v.record(file); let id = number(&v.disk, at + 8, 4); v.put(at + 8, 4, id + 5000) });
    assert_eq!(names(&r, Lost), ["\\"]);

    // Its kind is one that does not exist, or it claims to have something that nobody has stored.
    look("a strange kind", &[Broken], &|v| { let (_, at) = v.record(file); v.put(at + 42, 2, 0o110644) });
    for mark in [4, 8, 0x20] {
        look("a mark", &[Numbers], &|v| { let (_, at) = v.record(file); let n = number(&v.disk, at + 2, 2); v.put(at + 2, 2, n | mark) });
    }

    // The numbers about the contents.
    let r = look("too long", &[Incomplete], &|v| { let (_, at) = v.record(file); v.put(at + 88, 8, 10_000_000) });
    assert_eq!(names(&r, Incomplete), [path]);
    let r = look("behind the end", &[Incomplete, Wasted], &|v| { let (_, at) = v.record(file); v.put(at + 88 + 16, 4, 0x7FFF_0000) });
    assert_eq!(names(&r, Incomplete), [path]);
    let r = look("the same place twice", &[Overlapping, Wasted], &|v| {
        let (one, two) = (v.record(file).1, v.record("in vielen Teilen 2").1);
        let (start, _) = first_piece(v, one);
        v.put(two + 88 + 16, 4, start);
    });
    assert!(names(&r, Overlapping).contains(&path) && names(&r, Overlapping).contains(&"\\in vielen Teilen 2"), "{}", r.describe());

    // Which blocks are in use.
    let r = look("a used block is free", &[Unprotected, Numbers], &|v| {
        let block = first_piece(v, v.record(file).1).0;
        let at = v.file(SPACE).start + block / 8;
        v.disk[at] &= !(0x80 >> (block % 8));
    });
    assert_eq!((r.problems[&Unprotected].count, names(&r, Unprotected)), (4096, vec![path]));
    let r = look("a free block is used", &[Numbers, Wasted], &|v| {
        let space = v.file(SPACE);
        // The last one that is free.
        let block = (0..number(&v.disk, 1068, 4)).rev().find(|b| v.disk[space.start + b / 8] & (0x80 >> (b % 8)) == 0).unwrap();
        v.disk[space.start + block / 8] |= 0x80 >> (block % 8);
    });
    // Two of the empty files have a sector in the middle of their records. The disk could have lost it, and then the block
    // would belong to one of them.
    assert!(!r.has_damage() && r.problems[&Wasted].count == 4096 && (1..4).contains(&names(&r, Wasted).len()));

    // Everything else in the header, and its copy.
    for (what, at) in [("files", 32), ("folders", 36), ("free blocks", 48)] {
        let r = look(what, &[Numbers], &|v| { let n = number(&v.disk, 1024 + at, 4); v.put(1024 + at, 4, n + 1) });
        assert!(!r.has_damage() && r.problems[&Numbers].count == 1, "{what}");
    }
    look("the next number", &[Numbers], &|v| v.put(1024 + 64, 4, 17));
    look("marked", &[Marked], &|v| { let n = number(&v.disk, 1028, 4); v.put(1028, 4, n | 1 << 11) });
    look("no copy", &[NoCopy], &|v| { let n = v.disk.len() - 1024; v.disk[n..n + 512].fill(0) });
    look("no start", &[StartLost], &|v| v.disk[1024 + 4..1024 + 512].fill(0));
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Everything that Apple's checker looks at in the nodes of a list, one after the other.
#[test]
fn every_comparison_of_nodes() {
    use Problem::*;
    let (good, wrong) = (Volume::new("tiny"), RefCell::new(Vec::new()));
    let look = |what: &str, is_right: &dyn Fn(&Report) -> bool, f: &dyn Fn(&mut Volume)| {
        let mut v = Volume { disk: good.disk.clone() };
        f(&mut v);
        let r = v.check();
        if !is_right(&r) {
            wrong.borrow_mut().push(format!("{what}: {}", r.describe()));
        }
    };
    let only = |p: Problem, count: u64| move |r: &Report| problems(r) == [p] && r.problems[&p].count == count;
    // What the log says about it is the only thing that tells some of them apart.
    let says = |note: &'static str| move |r: &Report| r.problems.get(&Broken).is_some_and(|f| f.notes.iter().any(|n| n.contains(note)));
    let (start, size) = (good.file(FILES).start, good.node_size(FILES));
    let (leaves, above) = (good.nodes(FILES, 0xFF), good.nodes(FILES, 0)[0]);
    let (nodes, counted) = (number(&good.disk, start + 36, 4), number(&good.disk, start + 40, 4));
    assert!(leaves.len() > 5 && counted > 3);

    // The first node.
    look("the longest key", &only(Broken, 1), &|v| v.add(start + 34, 2, 2));
    look("the first leaf", &only(Broken, 1), &|v| v.add(start + 24, 4, 1));
    look("the last leaf", &only(Broken, 1), &|v| v.add(start + 28, 4, 1));
    look("the number of records", &only(Numbers, 1), &|v| v.add(start + 20, 4, 1));
    look("the number of free nodes", &only(Numbers, 1), &|v| v.put(start + 40, 4, counted - 1));
    look("a mark behind the end", &only(Numbers, 1), &|v| v.disk[start + 248 + nodes / 8 + 1] |= 1);
    look("its height", &says("its start is not as usual"), &|v| v.disk[start + 9] = 1);
    let is_used = |no: usize| good.disk[start + 248 + no / 8] & (0x80 >> (no % 8)) != 0;
    let free = (0..nodes).find(|&no| !is_used(no)).unwrap();
    look("a node nobody needs", &only(Numbers, 2), &|v| v.disk[start + 248 + free / 8] |= 0x80 >> (free % 8));
    let last = (*leaves.last().unwrap() - start) / size;
    look("a node counts as free", &|r| problems(r) == [Unprotected, Numbers] && r.problems[&Unprotected].count == size as u64, &|v| {
        v.disk[start + 248 + last / 8] &= !(0x80 >> (last % 8));
    });

    // The records in a node, and the keys above it.
    look("the wrong order", &says("it is not in order"), &|v| {
        let mut all = v.records(leaves[2], size);
        all.swap(1, 2);
        v.set_records(leaves[2], size, &all);
    });
    look("a record less", &says("contradictions"), &|v| {
        let n = number(&v.disk, leaves[2] + 10, 2);
        v.put(leaves[2] + 10, 2, n - 1);
    });
    // Zeros from one of the sectors on, and that is in the middle of the last record.
    let first_records = leaves.iter().flat_map(|&n| (2..=good.records(n, size).len()).map(move |count| (n, count)));
    let (node, mut all, from) = { first_records }.find_map(|(n, count)| {
        let all = good.records(n, size)[..count].to_vec();
        let (last, at) = (&all[count - 1], 14 + all[..count - 1].iter().map(|r| r.len()).sum::<usize>());
        let data = 2 + number(last, 0, 2);
        let sector = ((at + data) / 512 + 1) * 512 - at;
        let has_kind = |r: &Vec<u8>| { let data = 2 + number(r, 0, 2); number(r, data, 2) > 2 || number(r, data + 42, 2) != 0 };
        (number(last, data, 2) == 2 && sector < data + 42 && all.iter().all(has_kind)).then(|| (n, all.clone(), sector))
    }).unwrap();
    all.last_mut().unwrap()[from..].fill(0);
    look("a lost end", &says("its end is lost"), &|v| v.set_records(node, size, &all));
    // Zeros at the end of the last record, and there is no other sector behind it.
    let (node, mut all) = leaves.iter().map(|&n| (n, good.records(n, size))).find(|(_, all)| all.len() < 70 && number(all.last().unwrap(), 6, 2) == 0).unwrap();
    let count = all.len();
    all[count - 1].resize(8 + 100, 0);
    let room = size - 14 - 2 * (count + 1) - all.iter().map(|r| r.len()).sum::<usize>();
    all[count - 2].extend(vec![0; room]);
    look("zeros up to the end of a node", &says("longer than it can be"), &|v| v.set_records(node, size, &all));
    let mut keys = good.records(above, size);
    let end = 2 + number(&keys[1], 0, 2);
    for (what, note, change) in [("a larger key", "it begins too early", 1), ("a smaller key", "the key above it is wrong", -1i8)] {
        let before = keys[1][end - 1];
        keys[1][end - 1] = before.wrapping_add_signed(change);
        look(what, &says(note), &|v| v.set_records(above, size, &keys));
        keys[1][end - 1] = before;
    }
    // Now some of the items in the node before it would have to be in this one. Behind the key is the number of the node.
    let first = number(&keys[0], keys[0].len() - 4, 4);
    let middle = &good.records(start + first * size, size)[1];
    keys[1] = [&middle[..2 + number(middle, 0, 2)], &keys[1][end..]].concat();
    look("a much smaller key", &says("it reaches into the next one"), &|v| v.set_records(above, size, &keys));

    // The pieces of files.
    let with_contents = (0..260).map(|n| format!("Datei {n:03}")).find(|n| {
        let is_there = good.disk[good.file(FILES)].windows(20).any(|x| x == n.encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect::<Vec<u8>>());
        is_there && first_piece(&good, good.record(n).1).1 > 0
    });
    let small = good.record(&with_contents.unwrap()).1;
    look("something behind the pieces", &only(Numbers, 1), &|v| v.put(small + 88 + 16 + 7 * 8, 4, 77));
    look("the number of blocks", &only(Numbers, 1), &|v| v.add(small + 88 + 12, 4, 1));
    look("the number of links", &only(Numbers, 1), &|v| v.put(small + 44, 4, 5));
    // Without a folder for shared contents, a file with this kind is one like any other.
    look("a link without a folder", &|r| r.is_fine(), &|v| v.disk[small + 48..small + 56].copy_from_slice(b"hlnkhfs+"));
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The list with the pieces of files that are in more than eight of them.
#[test]
fn a_file_in_many_pieces() {
    use Problem::*;
    let dev = MemDevice::new(image("tiny"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    (0..120).for_each(|n| fs.put(&format!("\\klein {n:03}"), &[1; 4096]));
    // Only the space of every second one is free.
    let free = fs.volume_info().unwrap().free as usize;
    fs.put("\\groß", &vec![2; free - 200_000]);
    fs.put("\\Rest", &vec![2; fs.volume_info().unwrap().free as usize]);
    (0..120).step_by(2).for_each(|n| fs.rm(&format!("\\klein {n:03}")));
    fs.put("\\Teile", &[3; 40 * 4096]);
    fs.unmount().unwrap();
    let good = Volume { disk: dev.snapshot() };
    assert!(good.check().is_fine(), "{}", good.check().describe());
    let (node, size) = (good.nodes(PIECES, 0xFF)[0], good.node_size(PIECES));
    let change = |f: &dyn Fn(&mut Vec<u8>)| {
        let (mut v, mut all) = (Volume { disk: good.disk.clone() }, good.records(node, size));
        assert!(all.len() > 2);
        f(all.last_mut().unwrap());
        v.set_records(node, size, &all);
        v.check()
    };
    // They begin one block later than they should.
    let r = change(&|last| last[11] += 1);
    assert_eq!((problems(&r), names(&r, Incomplete)), (vec![Incomplete], vec!["\\Teile"]), "{}", r.describe());
    // They belong to a file that does not exist.
    let r = change(&|last| last[7] += 1);
    assert!(r.problems.contains_key(&Remains) && names(&r, Incomplete) == ["\\Teile"], "{}", r.describe());
    // The record has something behind its end.
    let r = change(&|last| last.extend([0; 40]));
    assert_eq!(problems(&r), [Broken], "{}", r.describe());
}

/// Folders that contradict each other. All records fit into one node here.
#[test]
fn folders_that_no_way_leads_to() {
    let dev = MemDevice::new(image("tiny"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    ["\\A", "\\A\\B", "\\A\\B\\C"].iter().for_each(|p| fs.mkdir(p));
    fs.put("\\A\\B\\x.txt", b"x");
    fs.unmount().unwrap();
    let good = Volume { disk: dev.snapshot() };
    let (node, size) = (good.nodes(FILES, 0xFF)[0], good.node_size(FILES));
    let change = |f: &dyn Fn(&mut Vec<Vec<u8>>)| {
        let (mut v, mut all) = (Volume { disk: good.disk.clone() }, good.records(node, size));
        f(&mut all);
        all.sort_by_key(|r| item_key(r));
        v.set_records(node, size, &all);
        v.put(good.file(FILES).start + 20, 4, all.len());
        v.check()
    };
    let find = |all: &[Vec<u8>], key: (usize, &str)| all.iter().position(|r| item_key(r) == (key.0, key.1.into())).unwrap();
    let id = |all: &[Vec<u8>], parent: usize, name: &str| { let r = &all[find(all, (parent, name))]; number(r, 2 + number(r, 0, 2) + 8, 4) };
    assert!(change(&|_| {}).is_fine());
    // A is in B, and B in A.
    let r = change(&|all| {
        let a = id(all, 2, "A");
        let b = id(all, a, "B");
        let (item, second) = (find(all, (2, "A")), find(all, (a, "")));
        all[item][2..6].copy_from_slice(&(b as u32).to_be_bytes());
        // The number of the folder in the second record.
        all[second][8 + 4..8 + 8].copy_from_slice(&(b as u32).to_be_bytes());
    });
    assert_eq!(problems(&r), [Problem::Broken, Problem::Numbers], "{}", r.describe());
    // B is gone, but not what is in it.
    let r = change(&|all| {
        let a = id(all, 2, "A");
        let b = id(all, a, "B");
        all.retain(|r| item_key(r) != (a, "B".into()) && item_key(r) != (b, String::new()));
    });
    assert_eq!(problems(&r), [Problem::Broken, Problem::Numbers], "{}", r.describe());
}

/// Attributes, packed files, and contents with several names.
#[test]
fn damage_to_special_files() {
    use Problem::*;
    let good = Volume { disk: image("special") };
    assert!(good.check().is_fine());
    let (node, size) = (good.nodes(ATTRIBUTES, 0xFF)[0], good.node_size(ATTRIBUTES));
    let named = |name: &str| {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let all = good.records(node, size);
        let i = all.iter().position(|r| r.windows(name.len()).any(|x| x == name)).unwrap();
        // The end of the key.
        (all.clone(), i, 2 + number(&all[i], 0, 2))
    };
    let check = |all: &[Vec<u8>]| {
        let mut v = Volume { disk: good.disk.clone() };
        v.set_records(node, size, all);
        v.check()
    };
    // A packed file has no description any more, because that has another name now.
    let (mut all, i, end) = named("com.apple.decmpfs");
    all[i][end - 1] += 1;
    let r = check(&all);
    assert_eq!((problems(&r), names(&r, Incomplete).len()), (vec![Incomplete], 1), "{}", r.describe());
    assert!(names(&r, Incomplete)[0].starts_with("\\gepackt\\"), "{}", names(&r, Incomplete)[0]);
    // A large one does not have enough blocks.
    let (mut all, i, end) = named("grosses Attribut");
    all[i][end + 8 + 5] += 1;
    assert_eq!(problems(&check(&all)), [Broken]);
    // The last one belongs to a file that does not exist.
    let (mut all, ..) = named("com.apple.decmpfs");
    all.last_mut().unwrap()[5] += 1;
    let r = check(&all);
    assert!(problems(&r) == [Remains] && !r.has_damage(), "{}", r.describe());

    // Contents with three names: 70,000 bytes.
    let at = |v: &Volume, name: &str| {
        let list = v.file(FILES);
        let text: Vec<u8> = name.encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect();
        list.start + v.disk[list].windows(text.len()).position(|x| x == text).unwrap() + text.len() - 2
    };
    let link = at(&good, "Link A");
    let contents = at(&good, &format!("iNode{}", number(&good.disk, link + 44, 4)));
    assert_eq!(number(&good.disk, contents + 44, 4), 3);
    let change = |place: usize, n: usize| {
        let mut v = Volume { disk: good.disk.clone() };
        v.put(place, 4, n);
        v.check()
    };
    // With fewer links than there are, deleting some would take the contents from the others.
    assert_eq!(problems(&change(contents + 44, 2)), [Broken]);
    assert_eq!(problems(&change(contents + 44, 4)), [Numbers]);
    // One of the names leads nowhere, and then the contents have a link less.
    let r = change(link + 44, 9999);
    assert_eq!((problems(&r), names(&r, Incomplete)), (vec![Incomplete, Numbers], vec!["\\Dokumente\\Link A"]), "{}", r.describe());
    // Nobody knows the contents by their own name.
    let r = change(contents + 88 + 4, 10_000_000);
    assert_eq!((problems(&r), names(&r, Incomplete)), (vec![Incomplete], vec!["\\Dokumente\\Link A"]), "{}", r.describe());
}

/// A volume can have its journal on another drive. If it was ejected, nothing is missing.
#[test]
fn the_journal() {
    let mut v = Volume::new("journaled");
    assert!(v.check().is_fine());
    let info = number(&v.disk, 1024 + 12, 4) * number(&v.disk, 1064, 4);
    let first_block = number(&v.disk, info + 36, 8);
    // Its own mark is gone.
    let good = v.disk[first_block..first_block + 512].to_vec();
    v.disk[first_block..first_block + 512].fill(0);
    let r = v.check();
    assert_eq!((problems(&r), r.has_damage()), (vec![Problem::Journal], false), "{}", r.describe());
    v.disk[first_block..first_block + 512].copy_from_slice(&good);
    v.put(info, 4, 2);
    assert!(v.check().is_fine(), "{}", v.check().describe());
    // Now it was not ejected, so there may have been something in it.
    let marks = number(&v.disk, 1028, 4);
    v.put(1028, 4, marks & !(1 << 8));
    let r = v.check();
    assert_eq!((problems(&r), r.has_damage()), (vec![Problem::ChangesLost], true), "{}", r.describe());
}

/// Every folder says how many items it has, and on case-sensitive volumes also how many of them are folders.
#[test]
fn a_folder_with_another_number_of_items() {
    for (base, place) in [("tiny", 4), ("tinyx", 4), ("tinyx", 84)] {
        let mut v = Volume::new(base);
        // The folder has its record behind its name as well, but of another kind.
        let list = v.file(FILES);
        let text: Vec<u8> = "Ordner 3".encode_utf16().chain([1]).flat_map(u16::to_be_bytes).collect();
        let at = list.start + v.disk[list].windows(text.len()).position(|x| x == text).unwrap() + text.len() - 2;
        let n = number(&v.disk, at + place, 4);
        v.put(at + place, 4, n + 3);
        let r = v.check();
        // Nothing else is wrong, so nothing is missing either.
        assert_eq!((problems(&r), r.has_damage()), (vec![Problem::Numbers], false), "{base}: {}", r.describe());
        assert_eq!(r.problems[&Problem::Numbers].count, 1);
    }
}

/// In every folder it is written down how many items it has. If a part of the list is gone, that says how many of them are lost.
#[test]
fn how_much_is_lost() {
    let mut v = Volume::new("tiny");
    let (before, list, size) = (v.check(), v.file(FILES), v.node_size(FILES));
    // Every leaf that has a file with contents, so that both records of many files are gone.
    let leaves: Vec<usize> = (list.start..list.end).step_by(size).filter(|&n| v.disk[n + 8] == 0xFF).collect();
    leaves.iter().skip(1).step_by(2).for_each(|&n| v.disk[n..n + size].fill(0));
    let r = v.check();
    let lost = r.problems[&Problem::Lost].count;
    assert!(lost > 10 && r.files < before.files && !names(&r, Problem::Lost).is_empty(), "{}", r.describe());
    let fs = FileSystem::open_volume(MemDevice::new(v.disk), false).unwrap();
    // The volume itself comes to the same conclusion as soon as somebody uses it.
    assert!(names(&r, Problem::Lost).iter().any(|folder| {
        let h = fs.at(folder);
        let is_whole = fs.list(&h).unwrap().is_whole;
        fs.close(h).unwrap();
        !is_whole
    }));
}

/// A disk that cannot read some places, in every list and in the map of free space.
#[test]
fn unreadable_places() {
    let v = Volume::new("tiny");
    let leaf = v.record("in vielen Teilen 1").0;
    let node = |fork: usize| v.file(fork).start..v.file(fork).start + 512;
    for (what, place) in [("leaf", leaf), ("files", node(FILES)), ("pieces", node(PIECES)), ("attributes", node(ATTRIBUTES)), ("space", node(SPACE))] {
        let dev = Failing::new(v.disk.clone(), vec![place.start as u64..place.end as u64], 0);
        let r = check(&FileSystem::open_volume(dev.clone(), false).unwrap());
        assert!(problems(&r)[0] == Problem::Unreadable && r.has_damage(), "{what}: {}", r.describe());
        assert!(!r.problems.contains_key(&Problem::Broken), "{what}: {}", r.describe());
        // Every attempt can take many seconds.
        assert!(dev.failed_reads() < 60, "{what}: {} attempts", dev.failed_reads());
    }
}

/// Damages volumes at random and lets Apple's own checker judge as well. What it finds has to be found here, too.
#[test]
fn as_strict_as_apples_checker() {
    let bases = ["tiny", "tinyx", "tiny512"];
    let results: Vec<(String, Report, Vec<u8>)> = runs(45).map(|seed| {
        static GOOD: std::sync::OnceLock<Vec<Volume>> = std::sync::OnceLock::new();
        let good = &GOOD.get_or_init(|| bases.map(Volume::new).into())[seed as usize % 3];
        let (mut rng, mut v) = (Rng(seed * 77 + 5), Volume { disk: good.disk.clone() });
        let which = [SPACE, PIECES, PIECES, FILES, FILES, FILES, FILES, ATTRIBUTES][rng.below(8)];
        let used: Vec<usize> = v.file(which).step_by(512).filter(|&at| v.disk[at..at + 512].iter().any(|&b| b != 0)).collect();
        let at = used[rng.below(used.len())];
        let what = match rng.below(5) {
            0 => { v.disk[at..at + 512].fill(0); "zeros" }
            1 => { let b = rng.bytes(512); v.disk[at..at + 512].copy_from_slice(&b); "garbage" }
            2 => { let from = used[rng.below(used.len())]; v.disk.copy_within(from..from + 512, at); "another sector" }
            _ => {
                let some: Vec<usize> = (at..at + 512).filter(|&i| v.disk[i] != 0).collect();
                let i = some[rng.below(some.len())];
                v.disk[i] ^= 1 << rng.below(8);
                "a bit"
            }
        };
        let r = check(&FileSystem::open_volume(MemDevice::new(v.disk.clone()), false).unwrap());
        (format!("{seed}-{}-at-{at}", what.replace(' ', "-")), r, v.disk)
    }).collect();
    let (fine, broken): (Vec<_>, Vec<_>) = results.into_iter().partition(|r| r.1.is_fine());
    println!("{} of them count as fine, {} do not", fine.len(), broken.len());
    fsck_all(&fine.into_iter().map(|(name, _, disk)| (name, disk)).collect::<Vec<_>>()).unwrap();
    assert!(broken.len() > 10);
}

/// Every single sector of the list of files with zeros. If that is in the middle of a record, its file can look empty.
#[test]
fn sectors_with_zeros() {
    for base in ["tiny", "tiny512"] {
        let good = Volume::new(base);
        let before = contents(&FileSystem::open_volume(MemDevice::new(good.disk.clone()), false).unwrap());
        let size = good.node_size(FILES);
        let sectors: Vec<usize> = good.nodes(FILES, 0xFF).into_iter().flat_map(|n| (n..n + size).step_by(512)).collect();
        assert!(sectors.len() > 80);
        nothing_is_missing(sectors.len() as u64, &|r, path| names(r, Problem::Wasted).contains(&path), |n| {
            let mut disk = good.disk.clone();
            let at = sectors[n as usize % sectors.len()];
            disk[at..at + 512].fill(0);
            (FileSystem::open_volume(MemDevice::new(disk), false).ok(), &before)
        });
    }
}

/// Whatever is broken: either everything is still there, or the check says that there is damage. The only exception are files that
/// are empty now. If just their size is 0, but they still have their space, nobody can know that anything is wrong, because Macs
/// also reserve space in advance.
#[test]
fn nothing_is_missing_without_a_word() {
    let good = ["tiny", "tinyx", "journaled"].map(Volume::new);
    let all = good.each_ref().map(|v| contents(&FileSystem::open_volume(MemDevice::new(v.disk.clone()), false).unwrap()));
    nothing_is_missing(400, &|_, _| true, |seed| {
        let (good, before) = (&good[seed as usize % 3], &all[seed as usize % 3]);
        let (mut rng, mut disk) = (Rng(seed * 31 + 7), good.disk.clone());
        for _ in 0..1 + rng.below(4) {
            let list = good.file([PIECES, FILES, FILES, FILES, ATTRIBUTES][rng.below(5)]);
            let len = [1, 2, 512, 4096, 20_000][rng.below(5)];
            let at = list.start + rng.below(list.len().min(400_000));
            let end = (at + len).min(list.end);
            match rng.below(3) {
                0 => disk[at..end].fill(0),
                1 => { let b = rng.bytes(end - at); disk[at..end].copy_from_slice(&b) }
                _ => { let from = list.start + rng.below(list.len() - (end - at)); disk.copy_within(from..from + (end - at), at) }
            }
        }
        (FileSystem::open_volume(MemDevice::new(disk), false).ok(), before)
    });
}

/// Whether the check has said enough about a file that is empty now, by its path.
type Excuse<'a> = &'a (dyn Fn(&Report, &str) -> bool + Sync);

/// Breaks something, checks the volume, and compares it with how it was before.
fn nothing_is_missing<'a>(usual: u64, excuse: Excuse, break_it: impl Fn(u64) -> (Option<FileSystem>, &'a BTreeMap<String, Option<Vec<u8>>>) + Sync) {
    let (missed, found) = (Mutex::new(Vec::new()), AtomicUsize::new(0));
    let runs = runs(usual);
    for_all(runs.clone().count(), |i| {
        let seed = runs.start + i as u64;
        // Sometimes, nothing is left that could be opened.
        let (Some(fs), before) = break_it(seed) else { return };
        let r = check(&fs);
        if r.has_damage() {
            found.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let now = contents(&fs);
        // Nobody can know that a file was longer, as long as its blocks fit to that. But then it is not empty.
        let is_same = |old: &Option<Vec<u8>>, new: &Option<Vec<u8>>| match (old, new) {
            (Some(old), Some(new)) => old.is_empty() == new.is_empty() && old.iter().zip(new).all(|(a, b)| a == b),
            (old, new) => old == new,
        };
        let is_empty = |path: &str| now.get(path).is_some_and(|c| c.as_ref().is_some_and(|c| c.is_empty()));
        let is_mentioned = |path: &str| is_empty(path) && excuse(&r, path);
        let is_gone = |path: &str, old: &Option<Vec<u8>>| !now.get(path).is_some_and(|new| is_same(old, new)) && !is_mentioned(path);
        let gone: Vec<&String> = before.iter().filter(|(p, old)| is_gone(p, old)).map(|b| b.0).collect();
        if !gone.is_empty() {
            missed.lock().unwrap().push(format!("{seed}: {} files or folders, for example {:?}, {}", gone.len(), gone[0], r.describe()));
        }
    });
    let missed = missed.into_inner().unwrap();
    println!("{} of {} are damaged", found.into_inner(), runs.count());
    assert!(missed.is_empty(), "{missed:#?}");
}

/// All files with what is in them, and all folders. Files that cannot be read count as folders.
fn contents(fs: &FileSystem) -> BTreeMap<String, Option<Vec<u8>>> {
    fn read(fs: &FileSystem, path: &str) -> Option<Vec<u8>> {
        let (h, info) = fs.open(&w(path)).ok()?;
        let mut data = vec![0; info.size.min(1 << 20) as usize];
        let n = if info.folder { Ok(0) } else { fs.read(&h, 0, &mut data) };
        fs.close(h).unwrap();
        data.truncate(n.ok().filter(|_| !info.folder)?);
        Some(data)
    }
    fn walk(fs: &FileSystem, folder: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        let Ok((h, _)) = fs.open(&w(&format!("{folder}\\"))) else { return };
        let list = fs.list(&h).map_or(Vec::new(), |l| l.entries);
        fs.close(h).unwrap();
        for e in list {
            let path = format!("{folder}\\{}", s(&e.name));
            let data = read(fs, &path);
            // Garbage can lead back to a folder that was already there.
            if out.insert(path.clone(), data).is_none() && e.info.folder && path.split('\\').count() < 40 {
                walk(fs, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(fs, "", &mut out);
    out
}

// ---- damage on APFS ----

fn le(b: &[u8], at: usize, len: usize) -> u64 {
    b[at..at + len].iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
}

/// A container whose blocks can be changed as if a program had made a mistake.
struct Apfs {
    count: u64,
    blocks: Contents,
}

/// The number of an item in a key. The kind of the record is behind it.
const ID: u64 = (1 << 60) - 1;
/// Kinds of objects, and of trees.
const NODE: [u64; 2] = [2, 3];
const LIST_OF_FILES: u64 = 0xE;
const USED_BLOCKS: u64 = 0xF;

impl Apfs {
    fn new(volumes: &[Wanted]) -> Apfs {
        const COUNT: u64 = 9000;
        let disk = blank(COUNT, volumes);
        for number in 0..volumes.len() {
            let fs = work::open_apfs(&disk, number);
            fill(&fs, 260);
            fs.unmount().unwrap();
        }
        Apfs { count: COUNT, blocks: disk.contents() }
    }
    fn open(&self, number: usize) -> FileSystem {
        let disk = Disk::new(self.count, self.blocks.clone());
        volume_in(&Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap(), number, false)
    }
    fn check(&self) -> Report {
        check(&self.open(0))
    }
    /// The newest version of every object that fits, sorted by their blocks.
    fn find(&self, fits: impl Fn(&[u8]) -> bool) -> Vec<u64> {
        let mut newest: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for (no, b) in self.blocks.iter().filter(|(_, b)| le(&b[..], 0, 8) == checksum(&b[..]) && fits(&b[..])) {
            let (oid, xid) = (le(&b[..], 8, 8), le(&b[..], 16, 8));
            if newest.get(&oid).is_none_or(|n| n.0 < xid) {
                newest.insert(oid, (xid, *no));
            }
        }
        let mut all: Vec<u64> = newest.values().map(|n| n.1).collect();
        all.sort();
        all
    }
    fn leaves(&self, kind: u64) -> Vec<u64> {
        self.find(|b| NODE.contains(&le(b, 24, 2)) && le(b, 28, 4) == kind && le(b, 34, 2) == 0)
    }
    fn edit(&mut self, no: u64, is_sealed: bool, f: impl FnOnce(&mut [u8])) {
        let b = &mut Arc::make_mut(self.blocks.get_mut(&no).unwrap())[..];
        f(b);
        if is_sealed {
            let sum = checksum(b);
            b[..8].copy_from_slice(&sum.to_le_bytes());
        }
    }
    /// Where the records of a kind are in the list of files: block, start of the key and start of the value.
    fn records(&self, kind: u64) -> Vec<(u64, usize, usize)> {
        let in_leaf = |no: u64| records_in(&self.blocks[&no][..], kind).into_iter().map(move |(key, value)| (no, key, value));
        self.leaves(LIST_OF_FILES).into_iter().flat_map(in_leaf).collect()
    }
}

/// Where the records of a kind are in a leaf of the list of files: start of the key and start of the value.
fn records_in(b: &[u8], kind: u64) -> Vec<(usize, usize)> {
    let (keys, end) = (56 + le(b, 42, 2) as usize, SIZE - if le(b, 32, 2) & 1 != 0 { 40 } else { 0 });
    let all = (0..le(b, 36, 4) as usize).map(|i| (keys + le(b, 56 + 8 * i, 2) as usize, end - le(b, 56 + 8 * i + 4, 2) as usize));
    all.filter(|(key, _)| le(b, *key, 8) >> 60 == kind).collect()
}

#[test]
fn every_kind_of_damage_on_apfs() {
    use Problem::*;
    let (good, wrong) = (Apfs::new(&[volume("Eins"), volume("Zwei")]), RefCell::new(Vec::new()));
    let changed = |f: &dyn Fn(&mut Apfs)| {
        let mut a = Apfs { count: good.count, blocks: good.blocks.clone() };
        f(&mut a);
        a.check()
    };
    let look = |what: &str, expected: &[Problem], f: &dyn Fn(&mut Apfs)| {
        let r = changed(f);
        if problems(&r) != expected {
            wrong.borrow_mut().push(format!("{what}: {expected:?} expected, but {}", r.describe()));
        }
        r
    };
    look("nothing", &[], &|_| {});
    // Leaves that belong to the first volume, and that are still in use.
    let is_own = |no: &u64| changed(&|a| a.edit(*no, false, |b| b[2000] ^= 1)).problems.contains_key(&Broken);
    let own: Vec<u64> = good.leaves(LIST_OF_FILES).into_iter().filter(is_own).collect();
    assert!(own.len() > 5, "{own:?}");
    let extents: Vec<(u64, usize, usize)> = good.records(8).into_iter().filter(|r| own.contains(&r.0)).collect();
    let inodes: Vec<(u64, usize, usize)> = good.records(3).into_iter().filter(|r| own.contains(&r.0)).collect();

    // A node is not what was written.
    let r = look("a damaged leaf", &[Broken, Incomplete], &|a| a.edit(extents[0].0, false, |b| b[2000] ^= 1));
    assert!(!names(&r, Incomplete).is_empty());
    look("a leaf with zeros", &[Broken, Incomplete], &|a| a.edit(extents[0].0, false, |b| b.fill(0)));

    // Everything else is what only a program can do wrong: the checksums are right.
    let r = look("a part of a file is missing", &[Incomplete], &|a| {
        // The place in the file where it belongs.
        let last = extents.iter().max_by_key(|r| le(&a.blocks[&r.0][..], r.1 + 8, 8)).unwrap();
        a.edit(last.0, true, |b| { let at = le(b, last.1 + 8, 8); b[last.1 + 8..last.1 + 16].copy_from_slice(&(at + SIZE as u64).to_le_bytes()) });
    });
    assert_eq!((r.problems[&Incomplete].count, names(&r, Incomplete).len()), (1, 1), "{}", r.describe());
    look("a place behind the end", &[Incomplete, Numbers, Wasted], &|a| {
        let r = extents[0];
        a.edit(r.0, true, |b| b[r.2 + 8..r.2 + 16].copy_from_slice(&(1u64 << 40).to_le_bytes()));
    });
    let r = look("the contents of another file", &[Broken, Numbers, Wasted], &|a| {
        // Two parts of the same length.
        let len = |r: &(u64, usize, usize)| le(&a.blocks[&r.0][..], r.2, 7);
        let one = extents[0];
        let two = *extents.iter().find(|r| len(r) == len(&one) && **r != one).unwrap();
        let place = a.blocks[&one.0][one.2 + 8..one.2 + 16].to_vec();
        a.edit(two.0, true, |b| b[two.2 + 8..two.2 + 16].copy_from_slice(&place));
    });
    assert!(r.has_damage());
    look("a folder with another number of items", &[Numbers], &|a| {
        let folder = inodes.iter().find(|r| le(&a.blocks[&r.0][..], r.2 + 80, 2) >> 12 == 4).unwrap();
        a.edit(folder.0, true, |b| b[folder.2 + 56] += 1);
    });
    look("another name in the file itself", &[Broken], &|a| {
        let r = inodes.iter().find(|r| a.blocks[&r.0][r.2..(r.2 + 200).min(SIZE)].windows(5).any(|t| t == b"Datei")).unwrap();
        a.edit(r.0, true, |b| { let at = r.2 + b[r.2..].windows(5).position(|t| t == b"Datei").unwrap(); b[at] = b'd' });
    });
    look("an entry that nobody finds", &[Broken], &|a| {
        let r = good.records(9).into_iter().find(|r| own.contains(&r.0)).unwrap();
        // The number in front of a name, but not so much that the order changes.
        a.edit(r.0, true, |b| { let n = le(b, r.1 + 8, 4) + (1 << 10); b[r.1 + 8..r.1 + 12].copy_from_slice(&(n as u32).to_le_bytes()) });
    });
    look("an entry without a file", &[Broken, Incomplete], &|a| {
        let r = good.records(9).into_iter().find(|r| own.contains(&r.0) && a.blocks[&r.0][r.2 + 16] & 15 == 8).unwrap();
        a.edit(r.0, true, |b| b[r.2 + 5] = 7);
    });

    // Which blocks are in use.
    let map = {
        let list = good.find(|b| le(b, 24, 2) == 7);
        le(&good.blocks[list.last().unwrap()][..], 40 + 24, 8)
    };
    let block = le(&good.blocks[&extents[0].0][..], extents[0].2 + 8, 8) as usize;
    let r = look("a used block is free", &[Unprotected, Numbers], &|a| a.edit(map, false, |b| b[block / 8] &= !(1 << (block % 8))));
    assert_eq!((r.problems[&Unprotected].count, names(&r, Unprotected).len()), (4096, 1));
    let r = look("a free block is used", &[Numbers, Wasted], &|a| a.edit(map, false, |b| b[(good.count / 8 - 1) as usize] |= 0x80));
    assert!(!r.has_damage());

    // The other volume, the newest state, and the block at the start.
    let results: BTreeSet<Vec<Problem>> = good.leaves(USED_BLOCKS).iter().map(|no| problems(&changed(&|a| a.edit(*no, false, |b| b[1000] ^= 1)))).collect();
    assert!(results.contains(&vec![Neighbour]) && results.contains(&vec![Broken]), "{results:?}");
    look("the newest state", &[ChangesLost], &|a| {
        let states = a.blocks.iter().filter(|(no, b)| **no > 0 && &b[32..36] == b"NXSB");
        // Without this, nobody finds the volumes in it.
        let map = le(&states.max_by_key(|(_, b)| le(&b[..], 16, 8)).unwrap().1[..], 160, 8);
        a.edit(map, false, |b| b[100] ^= 1);
    });
    look("the block at the start", &[Broken], &|a| a.edit(0, false, |b| b[1300] ^= 1));
    look("the next number", &[Broken], &|a| {
        let superblock = a.find(|b| &b[32..36] == b"APSB")[0];
        a.edit(superblock, true, |b| { let n = le(b, 176, 8) - 20; b[176..184].copy_from_slice(&n.to_le_bytes()) });
    });
    look("the number of files", &[Numbers], &|a| {
        let superblock = a.find(|b| &b[32..36] == b"APSB")[0];
        a.edit(superblock, true, |b| b[184] ^= 1);
    });
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Where a field of an inode begins, by its kind: the place of the kind itself, and that of the contents.
fn field(b: &[u8], value: usize, kind: u8) -> Option<(usize, usize)> {
    let count = le(b, value + 92, 2) as usize;
    let mut at = value + 96 + 4 * count;
    for i in 0..count {
        let e = value + 96 + 4 * i;
        if b[e] == kind {
            return Some((e, at));
        }
        at += (le(b, e + 2, 2) as usize).next_multiple_of(8);
    }
    None
}

/// Everything that is compared, one after the other. What the log says is the only thing that tells some of them apart.
#[test]
fn every_comparison_on_apfs() {
    use Problem::*;
    let (good, wrong) = (Apfs::new(&[volume("Eins")]), RefCell::new(Vec::new()));
    let look = |what: &str, expected: Problem, note: &str, f: &dyn Fn(&mut Apfs)| {
        let mut a = Apfs { count: good.count, blocks: good.blocks.clone() };
        f(&mut a);
        let r = a.check();
        if !r.problems.get(&expected).is_some_and(|f| f.notes.iter().any(|n| n.contains(note))) {
            wrong.borrow_mut().push(format!("{what}: {}", r.describe()));
        }
    };
    let in_use = |all: Vec<u64>| -> Vec<u64> {
        let is_needed = |no: &u64| {
            let mut a = Apfs { count: good.count, blocks: good.blocks.clone() };
            a.edit(*no, false, |b| b[2000] ^= 1);
            !a.check().is_fine()
        };
        all.into_iter().filter(is_needed).collect()
    };
    let block = |no: u64| &good.blocks[&no][..];
    let leaves = in_use(good.leaves(LIST_OF_FILES));
    // The first record of a kind that fits.
    let first = |kind: u64, fits: &dyn Fn(&[u8], usize, usize) -> bool| {
        let all = leaves.iter().flat_map(|&no| records_in(block(no), kind).into_iter().map(move |r| (no, r.0, r.1)));
        { all }.find(|&(no, key, value)| fits(block(no), key, value)).unwrap()
    };

    // The nodes.
    look("the wrong order", Broken, "it is not in order", &|a| a.edit(leaves[1], true, |b| {
        let (one, two) = (b[56..64].to_vec(), b[64..72].to_vec());
        b[56..64].copy_from_slice(&two);
        b[64..72].copy_from_slice(&one);
    }));
    let streams = |no: u64| (0..le(block(no), 36, 4) as usize).filter(|i| {
        let key = 56 + le(block(no), 42, 2) as usize + le(block(no), 56 + 8 * i, 2) as usize;
        le(block(no), key, 8) >> 60 == 6
    }).collect::<Vec<_>>();
    let (no, two) = leaves.iter().map(|&no| (no, streams(no))).find(|s| s.1.len() > 1).unwrap();
    look("records at the same place", Broken, "its records overlap", &|a| a.edit(no, true, |b| {
        // Both have the same value, so nothing else is wrong.
        let place = b[56 + 8 * two[0] + 4..56 + 8 * two[0] + 6].to_vec();
        b[56 + 8 * two[1] + 4..56 + 8 * two[1] + 6].copy_from_slice(&place);
    }));
    let above = in_use(good.find(|b| NODE.contains(&le(b, 24, 2)) && le(b, 28, 4) == LIST_OF_FILES && le(b, 34, 2) == 1))[0];
    look("a much smaller key", Broken, "it reaches into the next one", &|a| {
        // The second key gets a number from the middle of the first leaf.
        let keys = 56 + le(block(above), 42, 2) as usize;
        let key = |i: usize| keys + le(block(above), 56 + 8 * i, 2) as usize;
        let (from, to) = (le(block(above), key(0), 8) & ID, le(block(above), key(1), 8) & ID);
        assert!(to - from > 2);
        a.edit(above, true, |b| { let k = le(b, key(1), 8) - (to - from) / 2; b[key(1)..key(1) + 8].copy_from_slice(&k.to_le_bytes()) });
    });
    let heads = good.blocks.iter().filter(|(_, b)| &b[32..36] == b"NXSB").map(|(no, b)| (le(&b[..], 16, 8), *no));
    let newest = { heads.clone() }.max().unwrap().0;
    // Its place among the others, and the copy at the start.
    let newest: Vec<u64> = heads.filter(|h| h.0 == newest).map(|h| h.1).collect();
    assert!(newest.len() == 2 && newest.contains(&0));
    let both = |a: &mut Apfs, at: usize, n: u64| newest.iter().for_each(|&no| a.edit(no, true, |b| b[at..at + 8].copy_from_slice(&n.to_le_bytes())));
    look("the next object", Broken, "the next object is", &|a| both(a, 88, 1030));
    look("the next change", Broken, "checkpoint:", &|a| both(a, 96, 1));

    // The root of the list of files: what it counts, and one of its leaves that it does not know any more.
    let index = |b: &[u8]| (le(b, SIZE - 16, 8), le(b, SIZE - 8, 8));
    let set = |b: &mut [u8], (records, nodes): (u64, u64)| {
        b[SIZE - 16..SIZE - 8].copy_from_slice(&records.to_le_bytes());
        b[SIZE - 8..].copy_from_slice(&nodes.to_le_bytes());
    };
    let (records, nodes) = index(block(above));
    look("the number of records", Broken, "records and nodes", &|a| a.edit(above, true, |b| set(b, (records + 1, nodes))));
    look("the number of nodes", Broken, "records and nodes", &|a| a.edit(above, true, |b| set(b, (records, nodes - 1))));
    let last = {
        let i = le(block(above), 36, 4) as usize - 1;
        let number = le(block(above), SIZE - 40 - le(block(above), 56 + 8 * i + 4, 2) as usize, 8);
        *leaves.iter().find(|&&no| le(block(no), 8, 8) == number).unwrap()
    };
    look("a leaf that nobody knows", Broken, "no way leads to some nodes", &|a| {
        let missing = le(block(last), 36, 4);
        a.edit(above, true, |b| {
            b[36] -= 1;
            set(b, (records - missing, nodes - 1));
        });
    });
    look("an older version of a node", Broken, "it is another version", &|a| a.edit(leaves[1], true, |b| b[16] -= 1));

    // Files and their entries.
    let (no, _, value) = first(9, &|b, _, v| b[v + 16] & 15 == 8);
    look("the kind of an entry", Broken, "contradictions", &|a| a.edit(no, true, |b| b[value + 16] = b[value + 16] & 0xF0 | 10));
    let (no, _, value) = first(3, &|b, _, v| field(b, v, 8).is_some_and(|f| le(b, f.1, 8) > 5000));
    let (kind, size) = field(block(no), value, 8).unwrap();
    look("the size of the fields", Broken, "contradictions", &|a| a.edit(no, true, |b| b[value + 94] += 8));
    look("too long", Incomplete, "0 of them only have a name", &|a| a.edit(no, true, |b| b[size + 2] += 1));
    // Nobody can open the file then, although nothing is missing.
    look("a wrong mark for compression", Incomplete, "0 of them only have a name", &|a| a.edit(no, true, |b| b[value + 68] |= 0x20));
    look("a wrong mark for iCloud", Broken, "contradictions", &|a| a.edit(no, true, |b| b[value + 71] |= 0x40));
    // The first number is the size, and the second one is how many bytes its parts have together.
    look("an empty file with parts", Incomplete, "0 of them only have a name", &|a| a.edit(no, true, |b| b[size..size + 16].fill(0)));
    look("an empty file with a part more", Incomplete, "0 of them only have a name", &|a| a.edit(no, true, |b| {
        b[size..size + 16].fill(0);
        b[size + 8] = 1;
    }));
    look("another number of bytes", Numbers, "bytes,", &|a| a.edit(no, true, |b| b[size + 10] += 1));
    // The field with its name becomes the one for the number of bytes that were never written.
    let (name, _) = field(block(no), value, 4).unwrap();
    look("another number of holes", Numbers, "bytes of holes", &|a| a.edit(no, true, |b| b[name] = 13));
    look("contents that nobody knows", Incomplete, "0 of them only have a name", &|a| a.edit(no, true, |b| b[kind] = 99));
    let (no, _, value) = first(6, &|_, _, _| true);
    look("no users", Broken, "contradictions", &|a| a.edit(no, true, |b| b[value] = 0));
    look("a user more", Numbers, "users instead of 1", &|a| a.edit(no, true, |b| b[value] = 2));
    let used = in_use(good.leaves(USED_BLOCKS))[0];
    let value = records_in(block(used), 2)[3].1;
    look("shared blocks", Numbers, "are shared 0 times", &|a| a.edit(used, true, |b| b[value + 16] = 2));
    let several = records_in(block(used), 2).into_iter().find(|r| le(block(used), r.1, 8) & ID > 1).unwrap().1;
    look("a block that is not noted", Broken, "1 blocks with contents are not noted", &|a| a.edit(used, true, |b| b[several] -= 1));
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{wrong:#?}");

    // The objects of the checkpoints can be in several places. That is unusual, but nothing is wrong with it.
    let mut a = Apfs { count: good.count, blocks: good.blocks.clone() };
    newest.iter().for_each(|&no| a.edit(no, true, |b| b[111] |= 0x80));
    assert!(!a.check().has_damage(), "{}", a.check().describe());

    // The container is larger than the disk.
    let disk = Disk::new(good.count - 50, good.blocks.clone());
    if let Ok(c) = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]) {
        let r = check(&volume_in(&c, 0, false));
        assert!(r.problems[&Broken].notes.iter().any(|n| n.contains("behind the end of the disk")), "{}", r.describe());
    }
}

/// Folders that contradict each other. All records fit into one node here.
#[test]
fn folders_that_no_way_leads_to_on_apfs() {
    let disk = blank(5000, &[volume("Eins")]);
    let fs = work::open_apfs(&disk, 0);
    ["\\A", "\\A\\B", "\\A\\B\\C"].iter().for_each(|p| fs.mkdir(p));
    let id = |path: &str| fs.lookup(&w(path)).unwrap().id;
    let (a, b) = (id("\\A"), id("\\A\\B"));
    // A number that no item has any more.
    fs.mkdir("\\D");
    let gone = id("\\D");
    fs.rm("\\D");
    fs.unmount().unwrap();
    let good = Apfs { count: 5000, blocks: disk.contents() };
    let (node, root) = (*good.leaves(LIST_OF_FILES).last().unwrap(), 2);
    // Moves a folder somewhere else, without telling the folders about it.
    let after_move = |item: u64, from: u64, to: u64| {
        let mut changed = Apfs { count: good.count, blocks: good.blocks.clone() };
        changed.edit(node, true, |b| {
            let entry = records_in(b, 9).into_iter().find(|r| le(b, r.0, 8) & ID == from && le(b, r.1, 8) == item).unwrap().0;
            b[entry..entry + 8].copy_from_slice(&(to | 9 << 60).to_le_bytes());
            let inode = records_in(b, 3).into_iter().find(|r| le(b, r.0, 8) & ID == item).unwrap().1;
            b[inode..inode + 8].copy_from_slice(&to.to_le_bytes());
            let keys = 56 + le(b, 42, 2) as usize;
            let mut entries: Vec<Vec<u8>> = b[56..56 + 8 * le(b, 36, 4) as usize].chunks(8).map(|e| e.to_vec()).collect();
            entries.sort_by_key(|e| { let k = keys + le(e, 0, 2) as usize; (le(b, k, 8) & ID, le(b, k, 8) >> 60, le(b, k + 8, 4)) });
            b[56..56 + 8 * entries.len()].copy_from_slice(&entries.concat());
        });
        changed.check()
    };
    assert!(good.check().is_fine());
    for (item, from, to) in [(a, root, b), (b, a, gone)] {
        let r = after_move(item, from, to);
        assert_eq!(problems(&r), [Problem::Broken, Problem::Numbers], "{}", r.describe());
    }
}

/// The same as on HFS+. Damage by the disk always shows, because every block has a checksum. So these are changes as if a program
/// had made a mistake.
#[test]
fn nothing_is_missing_without_a_word_on_apfs() {
    let good = Apfs::new(&[volume("Eins")]);
    let before = contents(&good.open(0));
    // The lists of a volume, and those that say where its parts are.
    let is_list = |b: &[u8]| NODE.contains(&le(b, 24, 2)) && [LIST_OF_FILES, 0xB].contains(&le(b, 28, 4));
    let lists = good.find(is_list);
    nothing_is_missing(400, &|_, _| true, |seed| {
        let (mut rng, mut a) = (Rng(seed * 37 + 11), Apfs { count: good.count, blocks: good.blocks.clone() });
        for _ in 0..1 + rng.below(3) {
            let (no, from) = (lists[rng.below(lists.len())], lists[rng.below(lists.len())]);
            let other = a.blocks[&from].clone();
            a.edit(no, true, |b| {
                // Everything in front of it describes the node, and that is tried less often.
                let first = [32, 56, 56, 56][rng.below(4)];
                let used: Vec<usize> = (first..SIZE).filter(|&i| b[i] != 0).collect();
                let at = used[rng.below(used.len())];
                let end = (at + [1, 1, 8, 200][rng.below(4)]).min(SIZE);
                match rng.below(4) {
                    0 => b[at] ^= 1 << rng.below(8),
                    1 => b[at..end].fill(0),
                    2 => { let new = rng.bytes(end - at); b[at..end].copy_from_slice(&new) }
                    _ => b[at..end].copy_from_slice(&other[at..end]),
                }
            });
        }
        let disk = Disk::new(a.count, a.blocks);
        let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).ok();
        (container.and_then(|c| c.open_volume(0, None, false).ok()), &before)
    });
}

/// Parts of the list of files that the disk cannot read. Every file has its own name and folder with it, so the names in the
/// folders are not needed. Nothing is ever overwritten in this format, so there are often older copies as well.
#[test]
fn unreadable_places_on_apfs() {
    let p = support::damage::Photos::on_one_apfs_volume();
    let files = |b: &[u8]| -> BTreeSet<u64> { records_in(b, 3).iter().map(|r| le(b, r.0, 8)).collect() };
    let is_leaf = |b: &[u8]| NODE.contains(&le(b, 24, 2)) && le(b, 28, 4) == LIST_OF_FILES && le(b, 34, 2) == 0;
    let block = |r: &Range<u64>| &p.data[r.start as usize..r.end as usize];
    let names_only = p.leaves.iter().find(|r| files(block(r)).is_empty()).expect("a leaf with names").clone();
    let wanted = files(block(p.leaves.iter().max_by_key(|r| files(block(r)).len()).unwrap()));
    let copies = p.data.chunks(SIZE).enumerate().filter(|(_, b)| is_leaf(b) && !files(b).is_disjoint(&wanted));
    let copies: Vec<Range<u64>> = copies.map(|(no, _)| (no * SIZE) as u64..((no + 1) * SIZE) as u64).collect();
    for (bad, is_lost) in [(vec![names_only], false), (copies, true)] {
        let dev = Failing::new(p.data.clone(), bad, 0);
        let r = check(&support::damage::open(dev.clone(), false));
        let expected = if is_lost { vec![Problem::Unreadable, Problem::Incomplete] } else { vec![Problem::Unreadable] };
        assert_eq!(problems(&r), expected, "{}", r.describe());
        assert!(r.problems[&Problem::Unreadable].count == 1 && dev.failed_reads() < 60, "{}, {} attempts", r.describe(), dev.failed_reads());
        let incomplete = names(&r, Problem::Incomplete);
        assert!(incomplete.len() >= if is_lost { wanted.len() - 1 } else { 0 }, "{} of {}: {incomplete:?}", incomplete.len(), wanted.len());
        assert!(incomplete.iter().all(|n| n.starts_with("\\Fotos\\Bild 0")), "{incomplete:?}");
    }
}

/// Older backups only have nodes of their own if something was changed since then.
#[test]
fn damage_in_an_older_backup() {
    let mut c = support::apfs::time_machine(None);
    let mut disk = std::mem::take(&mut c.disk);
    // Nodes that only an older version of the list needs.
    let mut versions: BTreeMap<u64, Vec<(u64, usize)>> = BTreeMap::new();
    for (no, b) in disk.chunks(SIZE).enumerate().filter(|(_, b)| NODE.contains(&le(b, 24, 2)) && le(b, 28, 4) == LIST_OF_FILES) {
        versions.entry(le(b, 8, 8)).or_default().push((le(b, 16, 8), no));
    }
    let older = versions.values_mut().find_map(|v| { v.sort(); (v.len() > 1).then(|| v[0].1) }).expect("a node with several versions");
    let look = |disk: &[u8]| {
        let dev = MemDevice::new(disk.to_vec());
        check(&volume_in(&Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), 0, false))
    };
    assert!(!look(&disk).problems.contains_key(&Problem::Backups));
    disk[older * SIZE + 3000] ^= 1;
    let r = look(&disk);
    assert!(r.problems[&Problem::Backups].count == 1 && r.has_damage(), "{}", r.describe());

    // Changes the entries of the root in the map of the volume. It has one version for every backup.
    let number = le(&disk, older * SIZE + 8, 8);
    let with = |change: &dyn Fn(&mut [u8], usize, usize)| {
        let mut disk = disk.clone();
        for b in disk.chunks_mut(SIZE).filter(|b| NODE.contains(&le(b, 24, 2)) && le(b, 28, 4) == 0xB && le(b, 34, 2) == 0) {
            let (keys, end) = (56 + le(b, 42, 2) as usize, SIZE - if le(b, 32, 2) & 1 != 0 { 40 } else { 0 });
            for i in 0..le(b, 36, 4) as usize {
                let (key, value) = (keys + le(b, 56 + 4 * i, 2) as usize, end - le(b, 58 + 4 * i, 2) as usize);
                if le(b, key, 8) == number {
                    change(b, key, value);
                }
            }
            let sum = checksum(b);
            b[..8].copy_from_slice(&sum.to_le_bytes());
        }
        look(&disk)
    };
    let of_backups = |r: &Report| r.problems.get(&Problem::Backups).map_or(0, |f| f.count);
    // The first two versions belong to another node, and it does not exist any more. But a backup still needs it.
    let r = with(&|b, key, value| if le(b, key + 8, 8) < 3 {
        b[key..key + 8].copy_from_slice(&(number - 1).to_le_bytes());
        b[value] |= if le(b, key + 8, 8) == 2 { 1 } else { 0 };
    });
    assert_eq!(of_backups(&r), 1, "{}", r.describe());
    // Nobody can tell whether a node without a checksum is in order.
    let r = with(&|b, key, value| b[value] |= if le(b, key + 8, 8) == 1 { 8 } else { 0 });
    assert_eq!(of_backups(&r), 0, "{}", r.describe());
}

#[test]
fn damage_on_old_hfs() {
    let good = image("old");
    let fine = check(&FileSystem::open_volume(MemDevice::new(good.clone()), false).unwrap());
    // Every single place of the two lists.
    let (mut found, mut silent) = (0, 0);
    let bs = number(&good, 1024 + 20, 4);
    let first = number(&good, 1024 + 28, 2) * 512;
    for list in [130, 146] {
        let (start, count) = (number(&good, 1024 + list + 4, 2), number(&good, 1024 + list + 6, 2));
        for at in (first + start * bs..first + (start + count) * bs).step_by(512).filter(|&at| good[at..at + 512].iter().any(|&b| b != 0)) {
            let mut disk = good.clone();
            disk[at..at + 512].fill(0);
            let Ok(fs) = FileSystem::open_volume(MemDevice::new(disk), false) else { continue };
            let (r, is_damaged) = (check(&fs), fs.read_only() == Some(ReadOnly::OldDamaged));
            assert_eq!(r.problems.contains_key(&Problem::Broken), is_damaged, "{at}: {}", r.describe());
            assert!(is_damaged || r.files == fine.files, "{at}: {}", r.describe());
            (found, silent) = (found + usize::from(!r.is_fine()), silent + usize::from(r.is_fine()));
        }
    }
    assert!(found > 5 && found > silent, "{found} found, {silent} not");
}

/// Everything that is compared on such a volume, one after the other.
#[test]
fn every_comparison_on_old_hfs() {
    use Problem::*;
    let good = image("old");
    // Where the record of an item begins, behind its key. That has its length, the number of the folder and the name.
    let record = |name: &str| {
        let (len, name) = ((7 + name.len()).next_multiple_of(2), [&[name.len() as u8], name.as_bytes()].concat());
        good.windows(len).position(|b| usize::from(b[0]) == len - 1 && b[6..].starts_with(&name)).unwrap() + len
    };
    let look = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut disk = good.clone();
        f(&mut disk);
        check(&FileSystem::open_volume(MemDevice::new(disk), false).unwrap())
    };
    let (small, large, folder) = (record(".dot"), record("Size 5000"), record("Inside"));
    // The first piece of a file is behind these bytes.
    const PIECE: usize = 74;
    let r = look(&|d| d.copy_within(large + PIECE..large + PIECE + 2, small + PIECE));
    assert_eq!((problems(&r), names(&r, Overlapping)), (vec![Overlapping], vec!["\\.dot", "\\Size 5000"]), "{}", r.describe());
    let r = look(&|d| d[large + PIECE] = 0xFF);
    assert_eq!((problems(&r), names(&r, Incomplete)), (vec![Incomplete], vec!["\\Size 5000"]), "{}", r.describe());
    let r = look(&|d| d[folder + 5] += 1);
    assert_eq!((problems(&r), r.problems[&Numbers].count), (vec![Numbers], 1), "{}", r.describe());
    // A node that only has some of the files in this folder is lost.
    let node = record("Number 60") / 512 * 512;
    let r = look(&|d| d[node..node + 512].fill(0));
    let is_there = |r: &Report| names(r, Lost).len() == 1 && names(r, Lost)[0].ends_with("\\Inside");
    assert!(problems(&r) == [Broken, Lost] && is_there(&r) && r.problems[&Lost].count > 1, "{} {:?}", r.describe(), names(&r, Lost));
}

/// Old fonts and programs keep their contents in a second part. It has a place of its own.
#[test]
fn resource_forks_on_old_hfs() {
    use Problem::*;
    let good = image("forks");
    let record = |name: &str| {
        let name = [&[name.len() as u8], name.as_bytes()].concat();
        (good.windows(name.len()).position(|b| b == name).unwrap() + name.len()).next_multiple_of(2)
    };
    let look = |f: &dyn Fn(&mut Vec<u8>)| {
        let mut disk = good.clone();
        f(&mut disk);
        check(&FileSystem::open_volume(MemDevice::new(disk), false).unwrap())
    };
    let (font, program) = (record("Font"), record("Program"));
    // The first piece of the contents is behind so many bytes, and that of the resource fork.
    const PIECES: [usize; 2] = [74, 86];
    let r = look(&|d| d[font + PIECES[1]] = 0xFF);
    assert_eq!((problems(&r), names(&r, Incomplete)), (vec![Incomplete], vec!["\\Fonts\\Font"]), "{}", r.describe());
    let r = look(&|d| d.copy_within(program + PIECES[0]..program + PIECES[0] + 2, font + PIECES[1]));
    assert_eq!((problems(&r), names(&r, Overlapping)), (vec![Overlapping], vec!["\\Fonts\\Font", "\\Fonts\\Program"]), "{}", r.describe());
    // The rest of one with many pieces is in a list of its own.
    let many = record("In many pieces");
    let key = [&[7, 0xFF], &good[many + 20..many + 24]].concat();
    let piece = good.windows(6).position(|b| b == key).unwrap() + 8;
    let r = look(&|d| d[piece] = 0xFF);
    assert_eq!((problems(&r), names(&r, Incomplete)), (vec![Incomplete], vec!["\\In many pieces"]), "{}", r.describe());
}

// ---- while somebody uses the volume ----

/// The check shows the volume as it was when it began, whatever happens meanwhile.
#[test]
fn everybody_can_go_on() {
    const KINDS: [&str; 6] = ["journaled", "plain", "small512", "tinyx", "apfs", "encrypted"];
    const BLOCKS: u64 = 140_000;
    let runs = runs(24);
    let (hfs, apfs) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()));
    for_all(runs.clone().count(), |i| {
        let seed = runs.start + i as u64;
        let kind = KINDS[seed as usize % KINDS.len()];
        let is_apfs = ["apfs", "encrypted"].contains(&kind);
        let wanted = Wanted { password: (kind == "encrypted").then_some(PASSWORD), ..volume("Mac") };
        let disk = blank(BLOCKS, &[wanted]);
        let dev = MemDevice::new(if is_apfs { Vec::new() } else { image(kind) });
        let fs = if is_apfs { work::open_apfs(&disk, 0) } else { FileSystem::open_volume(dev.clone(), true).unwrap() };
        let mut run = Run::new(seed * 131 + 9);
        for round in 0..4 {
            (0..60).for_each(|_| run.step(&fs));
            fs.flush(None).unwrap();
            let expected = count(&fs);
            let check = fs.begin_check(&[]).unwrap();
            std::thread::scope(|s| {
                let result = s.spawn(|| check.run(&Progress::default()));
                for n in 0..80 {
                    run.step(&fs);
                    if n % 7 == 0 {
                        fs.flush(None).unwrap();
                    }
                }
                match result.join().unwrap() {
                    Ok(r) => assert!(r.is_fine() && (r.files, r.folders) == expected, "{kind} {seed} {round}: {} instead of {expected:?}", r.describe()),
                    // Writing is more important.
                    Err(Ended::Disturbed) => assert!(is_apfs, "{kind} {seed}"),
                    Err(e) => panic!("{kind} {seed} {round}: {e:?}"),
                }
            });
        }
        run.finish(&fs);
        work::compare(&fs, &run.model, kind);
        assert_fine(&fs, kind);
        fs.unmount().unwrap();
        // Everything that was kept for the check is free again.
        let name = format!("{kind}-{seed}");
        if is_apfs { apfs.lock().unwrap().push((name, BLOCKS, disk.contents())) } else { hfs.lock().unwrap().push((name, dev.snapshot())) }
    });
    fsck_all(&hfs.into_inner().unwrap()).unwrap();
    apfsck_all(&apfs.into_inner().unwrap(), true).unwrap();
}

/// All changes happen between the beginning of the check and its first look at the disk.
#[test]
fn a_check_that_starts_late() {
    for kind in ["journaled", "tiny512", "apfs", "encrypted"] {
        let wanted = Wanted { password: (kind == "encrypted").then_some(PASSWORD), ..volume("Mac") };
        let fs = match kind {
            "apfs" | "encrypted" => work::open_apfs(&blank(60_000, &[wanted]), 0),
            _ => FileSystem::open_volume(MemDevice::new(image(kind)), true).unwrap(),
        };
        fill(&fs, 200);
        let expected = count(&fs);
        let check = fs.begin_check(&[]).unwrap();
        // Everything goes away, and something else comes.
        let mut all = Model::new();
        work::tree(&fs, "", &mut all);
        all.keys().rev().for_each(|path| fs.rm(path));
        fs.flush(None).unwrap();
        (0..80).for_each(|n| fs.put(&format!("\\neu {n}"), &[n as u8; 6000]));
        fs.flush(None).unwrap();
        let r = check.run(&Progress::default()).unwrap();
        assert!(r.is_fine() && (r.files, r.folders) == expected, "{kind}: {}", r.describe());
        assert_fine(&fs, kind);
        // And it does not need the open volume.
        let check = fs.begin_check(&[]).unwrap();
        fs.unmount().unwrap();
        drop(fs);
        let r = check.run(&Progress::default()).unwrap();
        assert!(r.is_fine() && r.files == 80, "{kind}: {}", r.describe());
    }
}

/// On a full disk, the space of the state that is being checked is needed. The check has to give it up.
#[test]
fn writing_comes_first() {
    let fs = work::open_apfs(&blank(3000, &[volume("Voll")]), 0);
    let free = || fs.volume_info().unwrap().free as usize;
    fs.put("\\groß", &vec![1; free() * 3 / 4]);
    let check = fs.begin_check(&[]).unwrap();
    // This only fits if the space of the old file can be used again.
    for n in 0..4 {
        fs.rm("\\groß");
        fs.put("\\groß", &vec![n; free() * 3 / 4]);
    }
    assert!(matches!(check.run(&Progress::default()), Err(Ended::Disturbed)));
    assert_fine(&fs, "afterwards");
    // The same goes for the list of all places that wait until nobody needs them any more.
    let fs = work::open_apfs(&blank(3000, &[volume("Klein")]), 0);
    let names: Vec<String> = (0..300).map(|n| format!("\\{n:03}")).collect();
    names.iter().for_each(|n| fs.put(n, &[1; 4096]));
    let check = fs.begin_check(&[]).unwrap();
    names.iter().step_by(2).for_each(|n| fs.rm(n));
    assert!(matches!(check.run(&Progress::default()), Err(Ended::Disturbed)));
    assert_fine(&fs, "many places");
}

/// One volume is only read, and somebody writes to another one in the same container.
#[test]
fn a_neighbour_that_writes() {
    let disk = blank(60_000, &[volume("Eins"), volume("Zwei")]);
    let first = work::open_apfs(&disk, 0);
    fill(&first, 200);
    first.unmount().unwrap();
    drop(first);
    let part = &scan(&*disk).unwrap()[0];
    let container = Arc::new(Container::open(disk.clone(), part).unwrap());
    let writes = volume_in(&container, 1, true);
    let other = Arc::new(Container::open_beside(disk.clone(), part, Some(&container)).unwrap());
    let reads = other.open_volume(0, None, false).unwrap();
    let expected = count(&reads);
    let check = reads.begin_check(&[other.clone(), container.clone()]).unwrap();
    for n in 0..60 {
        writes.put("\\a", &vec![n; 100_000]);
        writes.flush(None).unwrap();
    }
    let r = check.run(&Progress::default()).unwrap();
    assert!(r.is_fine() && (r.files, r.folders) == expected, "{}", r.describe());
}

// ---- how it ends ----

#[test]
fn stopping_and_unplugging() {
    let v = Volume::new("tiny");
    let dev = MemDevice::new(v.disk.clone());
    let fs = FileSystem::open_volume(dev.clone(), false).unwrap();
    let progress = Progress::default();
    progress.stop();
    assert!(matches!(fs.begin_check(&[]).unwrap().run(&progress), Err(Ended::Stopped)));
    let progress = Progress::default();
    assert!(fs.begin_check(&[]).unwrap().run(&progress).unwrap().is_fine());
    let (done, all) = progress.now();
    assert!(all > 0 && done == all, "{done} of {all}");
    let check = fs.begin_check(&[]).unwrap();
    dev.broken.store(true, Ordering::Relaxed);
    assert!(matches!(check.run(&Progress::default()), Err(Ended::Failed(_))));

    let disk = blank(5000, &[volume("Mac")]);
    let fs = work::open_apfs(&disk, 0);
    fill(&fs, 100);
    fs.flush(None).unwrap();
    let progress = Progress::default();
    progress.stop();
    assert!(matches!(fs.begin_check(&[]).unwrap().run(&progress), Err(Ended::Stopped)));
    let progress = Progress::default();
    assert!(fs.begin_check(&[]).unwrap().run(&progress).unwrap().is_fine());
    let (done, all) = progress.now();
    assert!(all > 0 && done * 100 >= all * 90, "{done} of {all}");
    let check = fs.begin_check(&[]).unwrap();
    disk.broken.store(true, Ordering::Relaxed);
    assert!(matches!(check.run(&Progress::default()), Err(Ended::Failed(_))));
}

/// A check leaves no mark for the next Mac. But if the volume then comes across the damage by itself, it does that as always.
#[test]
fn the_mark_for_the_next_mac() {
    let photos = support::damage::Photos::on_hfs("journaled");
    for finds_it in [false, true] {
        let dev = MemDevice::new(photos.with_damage());
        let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
        fs.put("\\neu.txt", b"x");
        assert!(check(&fs).has_damage());
        fs.stop_because_of_damage();
        if finds_it {
            let folder = fs.at("\\Fotos");
            fs.list(&folder).unwrap();
            fs.close(folder).unwrap();
            assert!(fs.describe_damage().is_some());
        }
        fs.unmount().unwrap();
        assert_eq!(number(&dev.snapshot(), 1028, 4) & 1 << 11 != 0, finds_it);
    }
}

/// After a check has found damage, nothing new is written. What is open can still be finished. But a check never changes
/// anything itself, so there is no mark for the next Mac either.
#[test]
fn nothing_new_after_damage() {
    let (dev, disk) = (MemDevice::new(Volume::new("tiny").disk), blank(5000, &[volume("Mac")]));
    let hfs = FileSystem::open_volume(dev.clone(), true).unwrap();
    for (is_apfs, fs) in [(false, hfs), (true, work::open_apfs(&disk, 0))] {
        let (h, _) = fs.create(&w("\\offen"), false, &Basics::default()).unwrap();
        fs.write(&h, Some(0), &[7; 5000], false).unwrap();
        fs.stop_because_of_damage();
        assert_eq!(fs.read_only(), Some(ReadOnly::MarkedDamaged));
        assert!(fs.is_open_for_writing() && fs.create(&w("\\neu"), false, &Basics::default()).is_err());
        fs.write(&h, Some(5000), &[8; 5000], false).unwrap();
        fs.close(h).unwrap();
        assert_eq!(fs.get("\\offen"), [[7; 5000], [8; 5000]].concat());
        fs.unmount().unwrap();
        let again = if is_apfs { work::open_apfs(&disk, 0) } else { FileSystem::open_volume(dev.clone(), true).unwrap() };
        assert_eq!(again.read_only(), None);
        assert_fine(&again, "afterwards");
    }
}

// ---- drives from others ----

/// How many files and folders are in a folder and below, without looking into the files.
fn visible(fs: &FileSystem, folder: Vec<u16>) -> (u64, u64) {
    let h = fs.open(&if folder.is_empty() { w("\\") } else { folder.clone() }).unwrap().0;
    let all = fs.list(&h).unwrap().entries;
    fs.close(h).unwrap();
    all.into_iter().fold((0, 0), |(files, folders), e| {
        if !e.info.folder {
            return (files + 1, folders);
        }
        let below = visible(fs, [&folder[..], &[u16::from(b'\\')], &e.name].concat());
        (files + below.0, folders + 1 + below.1)
    })
}

/// Looks at images of real drives: `HFS_IMAGES="C:/one.img;C:/two.dmg" cargo test --test check real_drives -- --nocapture`. If they
/// need a password, `HFS_PASSWORDS` has some to try.
#[test]
fn real_drives() {
    let Ok(all) = std::env::var("HFS_IMAGES") else { return };
    let passwords = std::env::var("HFS_PASSWORDS").unwrap_or_default();
    let look = |what: String, fs: hfsplus::Result<FileSystem>| {
        let fs = match fs {
            Ok(fs) => fs,
            Err(e) => return println!("{what}: not opened: {e}"),
        };
        let start = std::time::Instant::now();
        let r = check(&fs);
        println!("{what}: {} {} in {:?}", fs.format(), r.describe(), start.elapsed());
        r.problems.iter().filter(|(_, f)| !f.names.is_empty()).for_each(|(p, f)| println!("    {p:?}: {:?}", &f.names[..f.names.len().min(8)]));
        let seen = visible(&fs, Vec::new());
        if !r.has_damage() && seen != (r.files, r.folders) {
            println!("    WRONG NUMBERS: somebody sees {} files and {} folders", seen.0, seen.1);
        }
    };
    for path in all.split(';') {
        let name = path.rsplit(['/', '\\']).next().unwrap();
        let image = match Image::open(Path::new(path)) {
            Ok(image) => image,
            Err(e) => { println!("{name}: {e}"); continue }
        };
        if image.disk().is_err() {
            passwords.split(';').any(|p| image.unlock(p).is_ok());
        }
        let Ok(disk) = image.disk() else { println!("{name}: not opened: no password"); continue };
        for (i, part) in scan(&*disk).unwrap().into_iter().enumerate().filter(|(_, p)| p.content.is_readable()) {
            if !Container::is_in(&part) {
                let dev = Arc::new(SubDevice::new(disk.clone(), part.offset, part.len));
                look(format!("{name} {i}"), FileSystem::open_volume(dev, false));
                continue;
            }
            let c = match Container::open(disk.clone(), &part) {
                Ok(c) => c,
                Err(e) => { println!("{name} {i}: not opened: {e}"); continue }
            };
            for (n, label) in c.volumes() {
                let key = passwords.split(';').find_map(|p| c.unlock(n, p).ok());
                look(format!("{name} {i}.{n} {label:?}"), c.open_volume(n, key.as_ref(), false));
            }
        }
    }
}
