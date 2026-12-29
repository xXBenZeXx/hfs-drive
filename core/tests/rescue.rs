//! The list of files on a volume is broken, in one place or in several ones. Everything that is still in it has to
//! appear with the right contents, and nothing may be missing without a word.
mod support;
use hfsplus::any::{Container, FileSystem, Handle};
use hfsplus::device::BlockDevice;
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use support::blank::{PASSWORD, SIZE, Wanted, blank, volume};
use support::crypt::Encryption;
use support::work::volume_in;
use support::*;

/// A disk with broken places. They either have other contents now, or cannot be read at all.
struct Broken {
    disk: Arc<Vec<u8>>,
    places: Vec<(Range<usize>, Option<Vec<u8>>)>,
}

impl BlockDevice for Broken {
    fn size(&self) -> u64 {
        self.disk.len() as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let all = offset as usize..offset as usize + buf.len();
        buf.copy_from_slice(self.disk.get(all.clone()).ok_or(io::ErrorKind::UnexpectedEof)?);
        for (place, new) in self.places.iter().filter(|(p, _)| p.start < all.end && all.start < p.end) {
            let Some(new) = new else {
                // Nobody may use what a failed attempt leaves behind.
                buf.fill(0xEE);
                return Err(io::Error::other("bad place"));
            };
            let both = place.start.max(all.start)..place.end.min(all.end);
            buf[both.start - all.start..both.end - all.start].copy_from_slice(&new[both.start - place.start..both.end - place.start]);
        }
        Ok(())
    }
}

/// Every file says where it was, so that nothing can be mixed up.
fn contents(path: &str) -> Vec<u8> {
    let len = 60 + path.bytes().map(usize::from).sum::<usize>() * 37 % 9000;
    contents_with(path, len.max(path.len() + 1))
}

fn contents_with(path: &str, len: usize) -> Vec<u8> {
    format!("{path}\n").bytes().cycle().take(len).collect()
}

/// Many files in many folders. They were not created in the order of their names, and some have moved.
fn fill(fs: &FileSystem) {
    let mut rng = Rng(77);
    let mut folders = vec![String::new()];
    let new = |folders: &[String], rng: &mut Rng, kind: &str, n: usize| {
        // Many things are in the folders that were created last.
        let from = if rng.below(3) == 0 { folders.len() - folders.len().min(6) } else { 0 };
        let folder = &folders[from + rng.below(folders.len() - from)];
        let long = ["", " with a rather long name", " ä日本語 und mehr"][rng.below(3)];
        format!("{folder}\\{kind} {:x}{long}{n}", rng.below(4096))
    };
    let mut files = Vec::new();
    for n in 0..600 {
        if n % 9 == 5 {
            let path = new(&folders, &mut rng, "Folder", n);
            let (h, _) = fs.create(&w(&path), true, &Basics::default()).unwrap();
            fs.close(h).unwrap();
            folders.push(path);
        } else {
            files.push(new(&folders, &mut rng, "File", n));
            let (h, _) = fs.create(&w(&files[files.len() - 1]), false, &Basics::default()).unwrap();
            fs.close(h).unwrap();
        }
        if n % 7 == 3 {
            let i = rng.below(files.len());
            fs.delete(&w(&files.swap_remove(i))).unwrap();
        }
        if n % 5 == 1 {
            let i = rng.below(files.len());
            let to = new(&folders, &mut rng, "Moved", n);
            fs.rename(&w(&files[i]), &w(&to), false).unwrap();
            files[i] = to;
        }
    }
    // One folder is much larger than the others.
    let large = format!("{}\\Large", folders[folders.len() / 2]);
    fs.close(fs.create(&w(&large), true, &Basics::default()).unwrap().0).unwrap();
    files.extend((0..150).map(|n| format!("{large}\\{:03} of many", (n * 37) % 150)));
    for path in &files {
        let h = fs.open(&w(path)).or_else(|_| fs.create(&w(path), false, &Basics::default())).unwrap().0;
        fs.write(&h, Some(0), &contents(path), false).unwrap();
        fs.close(h).unwrap();
    }
}

/// Something in a folder, as it appears.
#[derive(Debug)]
enum Seen {
    Folder { is_whole: bool },
    File(Vec<u8>),
    Unreadable,
}

/// Everything by its path, and the number of every folder.
struct All {
    items: BTreeMap<String, Seen>,
    numbers: HashMap<u64, String>,
    files: HashMap<u64, String>,
}

fn all(fs: &FileSystem) -> All {
    look(fs, true)
}

fn look(fs: &FileSystem, reads: bool) -> All {
    fn walk(fs: &FileSystem, folder: &str, reads: bool, out: &mut All) {
        let (h, info) = match fs.open(&w(&format!("{folder}\\"))) {
            Ok(opened) => opened,
            Err(e) => {
                assert!(folder.split('\\').count() == 2, "{folder}: {e}");
                out.items.insert(folder.into(), Seen::Unreadable);
                return;
            }
        };
        let list = fs.list(&h).unwrap_or_else(|e| panic!("{folder}: {e}"));
        fs.close(h).unwrap();
        out.items.insert(folder.into(), Seen::Folder { is_whole: list.is_whole });
        out.numbers.insert(info.id, folder.into());
        for e in list.entries {
            let path = format!("{folder}\\{}", s(&e.name));
            assert!(!out.items.contains_key(&path), "{path} is there twice");
            assert!(path.split('\\').count() < 60, "{path} never ends");
            if e.info.folder {
                walk(fs, &path, reads, out);
                continue;
            }
            out.files.insert(e.info.id, path.clone());
            if !reads {
                continue;
            }
            let read = fs.open(&w(&path)).and_then(|(h, info)| {
                let mut data = vec![0; info.size as usize];
                let n = fs.read(&h, 0, &mut data);
                fs.close(h)?;
                assert_eq!(n?, data.len());
                Ok(data)
            });
            out.items.insert(path, read.map_or(Seen::Unreadable, Seen::File));
        }
    }
    let mut out = All { items: BTreeMap::new(), numbers: HashMap::new(), files: HashMap::new() };
    walk(fs, "", reads, &mut out);
    out
}

fn above(path: &str) -> &str {
    &path[..path.rfind('\\').unwrap_or(0)]
}

/// Compares a broken volume with how it was. `gone` are the files whose descriptions were in the broken places. Returns
/// how many folders say without a reason that something in them is missing.
fn compare(what: &str, before: &All, fs: &FileSystem, gone: &BTreeSet<String>) -> usize {
    // Damage only shows when somebody gets there. Copying everything also goes through all folders first.
    look(fs, false);
    let now = all(fs);
    // The end of a name can be overwritten. If that was the last trace of the item, nobody can tell.
    let is_strange = |path: &str, seen: &Seen| {
        what.contains("Garbage") && !matches!(seen, Seen::File(_)) && !before.items.keys().any(|p| p.rsplit('\\').next() == path.rsplit('\\').next())
    };
    assert!(!before.items.iter().any(|(p, s)| matches!((s, now.items.get(p)), (Seen::Folder { .. }, Some(Seen::Unreadable)))), "{what}: a folder cannot be opened");
    let mut found = BTreeSet::new();
    for (path, seen) in &now.items {
        let has_place = !path.starts_with("\\lost+found");
        assert!(!has_place || before.items.contains_key(path) || is_strange(path, seen), "{what}: {path} was not there before");
        if let Seen::File(data) = seen {
            if data.is_empty() && what.starts_with("sector") && gone.contains(path) {
                LOOK_EMPTY.fetch_add(1, Ordering::Relaxed);
                found.insert(path.clone());
                continue;
            }
            let end = data.iter().position(|&b| b == b'\n').unwrap_or(0);
            let old = String::from_utf8_lossy(&data[..end]).into_owned();
            assert!(!has_place || *path == old, "{what}: {path} has the contents of {old}");
            assert!(contents(&old) == *data, "{what}: wrong contents in {path}");
            assert!(found.insert(old), "{what}: {path} is there twice");
        }
    }
    // Where a folder is now.
    let place = |old: &str| {
        let number = before.numbers.iter().find(|(_, path)| *path == old).unwrap().0;
        now.numbers.get(number)
    };
    let is_whole = |path: &str| matches!(now.items.get(path), Some(Seen::Folder { is_whole: true }));
    let files = before.items.iter().filter(|(_, seen)| matches!(seen, Seen::File(_))).map(|(path, _)| path);
    let mut is_incomplete = BTreeSet::new();
    for path in files.filter(|p| !found.contains(*p)) {
        assert!(gone.contains(path), "{what}: {path} is missing, although nothing about it was broken");
        // Either the file itself is still in its folder, or the folder says that something is missing. If the folder is
        // gone as well, that is up to the one above it.
        let mut item = path.as_str();
        loop {
            let folder = above(item);
            if let Some(now_at) = place(folder) {
                let name = &item[folder.len()..];
                let has_strange = || now.items.iter().any(|(p, s)| above(p) == now_at && is_strange(p, s));
                let is_told = matches!(now.items.get(&format!("{now_at}{name}")), Some(Seen::Unreadable)) || has_strange();
                assert!(is_told || !is_whole(now_at), "{what}: {item} is missing in {now_at} without a word");
                is_incomplete.insert(now_at.clone());
                break;
            }
            item = folder;
        }
    }
    let is_missing = found.len() < before.items.values().filter(|s| matches!(s, Seen::File(_))).count();
    let state = fs.read_only();
    assert!(!is_missing || state == Some(ReadOnly::ListDamaged), "{what}: {state:?}, although something is missing");
    let lost_folders = now.items.keys().filter(|p| p.starts_with("\\lost+found\\") && p.split('\\').count() == 3).count();
    let files = before.items.values().filter(|s| matches!(s, Seen::File(_))).count();
    let mut sums = SUMS.lock().unwrap();
    let sum = sums.entry(format!("{} {state:?}", what.split([' ', ',']).next().unwrap())).or_default();
    let alarms = now.items.iter().filter(|(p, s)| matches!(s, Seen::Folder { is_whole: false }) && !is_incomplete.contains(*p)).count();
    let named = now.items.iter().filter(|(p, s)| matches!(s, Seen::Unreadable) && before.items.contains_key(*p)).count();
    for (sum, n) in sum.iter_mut().zip([1, files - found.len(), named, lost_folders, alarms]) {
        *sum += n;
    }
    alarms
}

/// For every state: volumes, files that were lost, how many of those still have their name, folders in lost+found, folders
/// that say without a reason that something in them is missing.
static SUMS: Mutex<BTreeMap<String, [usize; 5]>> = Mutex::new(BTreeMap::new());

/// If the end of the last record in a leaf is zero now, a file can look empty, and nothing tells that it was not.
static LOOK_EMPTY: AtomicUsize = AtomicUsize::new(0);

fn print_sums() {
    SUMS.lock().unwrap().iter().for_each(|(state, n)| println!("{state}: {n:?}"));
}

// ---- HFS+, looked at without the help of the program ----

fn number(b: &[u8], at: usize, len: usize) -> usize {
    b[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b))
}

struct Catalog {
    node: usize,
    /// Where each node is on the disk.
    places: Vec<usize>,
}

impl Catalog {
    fn of(disk: &[u8]) -> Catalog {
        let (block, fork) = (number(disk, 1024 + 40, 4), 1024 + 272);
        let runs = (0..8).map(|i| (number(disk, fork + 16 + 8 * i, 4), number(disk, fork + 20 + 8 * i, 4)));
        let blocks: Vec<usize> = runs.flat_map(|(start, count)| start..start + count).collect();
        assert_eq!(blocks.len(), number(disk, fork + 12, 4), "the list of files is in too many pieces for this test");
        let node = number(disk, blocks[0] * block + 32, 2);
        let place = |n: usize| blocks[n * node / block] * block + n * node % block;
        let total = number(disk, blocks[0] * block + 36, 4);
        let places = (0..total).map(place).collect();
        Catalog { node, places }
    }
    /// Where the numbers of other nodes are: before and behind a node, and below an index node.
    fn connections(&self, disk: &[u8], n: usize) -> Vec<usize> {
        let at = self.places[n];
        let b = &disk[at..][..self.node];
        let below = |i: usize| at + number(b, self.node - 2 * (i + 2), 2) - 4;
        let count = if b[8] == 0 { number(b, 10, 2) } else { 0 };
        [at, at + 4].into_iter().chain((0..count).map(below)).collect()
    }
    fn is_empty(&self, disk: &[u8], n: usize) -> bool {
        disk[self.places[n]..][..self.node].iter().all(|&b| b == 0)
    }
    /// Every sector of the nodes with something in them.
    fn sectors(&self, disk: &[u8]) -> Vec<usize> {
        let used = (0..self.places.len()).filter(|&n| !self.is_empty(disk, n));
        used.flat_map(|n| (0..self.node / 512).map(move |i| self.places[n] + i * 512)).collect()
    }
    /// The files that are described in a leaf, by folder and name, and where in the leaf.
    fn files(&self, disk: &[u8], n: usize) -> Vec<(usize, String, Range<usize>)> {
        let b = &disk[self.places[n]..][..self.node];
        if n == 0 || b[8] != 0xFF {
            return Vec::new();
        }
        let place = |i: usize| number(b, self.node - 2 * (i + 1), 2);
        let record = |i: usize| {
            let (r, len) = (place(i), number(b, place(i) + 6, 2));
            let name: Vec<u16> = (0..len).map(|c| number(b, r + 8 + 2 * c, 2) as u16).collect();
            (number(b, r + 8 + 2 * len, 2) == 2).then(|| (number(b, r + 2, 4), s(&name), r..place(i + 1)))
        };
        (0..number(b, 10, 2)).filter_map(record).collect()
    }
}

/// How a place is broken.
#[derive(Clone, Copy, Debug)]
enum How {
    Unreadable,
    Zeros,
    Garbage,
}

fn broken(disk: &Arc<Vec<u8>>, places: &[Range<usize>], how: How, rng: &mut Rng) -> Arc<dyn BlockDevice> {
    let mut new = |p: &Range<usize>| match how {
        How::Unreadable => None,
        How::Zeros => Some(vec![0; p.len()]),
        How::Garbage => Some(rng.bytes(p.len())),
    };
    Arc::new(Broken { disk: disk.clone(), places: places.iter().map(|p| (p.clone(), new(p))).collect() })
}

/// The empty test volumes have nodes of 4 KB. On larger drives, a Mac makes them twice as large, and then a bad place of
/// 4 KB only takes one half away.
fn with_large_nodes(mut disk: Vec<u8>) -> Vec<u8> {
    let c = Catalog::of(&disk);
    let (at, old) = (c.places[0], c.node);
    let node = 2 * old;
    let (header, leaf) = (disk[at..at + old].to_vec(), disk[at + old..at + 2 * old].to_vec());
    assert_eq!((number(&header, 36, 4) - number(&header, 40, 4), leaf[8]), (2, 0xFF), "only two nodes are in use");
    let mut new = vec![0; 2 * node];
    let put = |b: &mut [u8], at: usize, len: usize, v: usize| b[at..at + len].copy_from_slice(&v.to_be_bytes()[8 - len..]);
    // Everything up to the map stays where it is. The map becomes longer.
    new[..old - 8].copy_from_slice(&header[..old - 8]);
    for (i, place) in [14, 120, 248, node - 8].into_iter().enumerate() {
        put(&mut new, node - 2 * (i + 1), 2, place);
    }
    let total = number(&header, 36, 4) / 2;
    for (at, len, value) in [(32, 2, node), (36, 4, total), (40, 4, total - 2)] {
        put(&mut new, at, len, value);
    }
    let end = 2 * (number(&leaf, 10, 2) + 1);
    new[node..node + old - end].copy_from_slice(&leaf[..old - end]);
    new[2 * node - end..].copy_from_slice(&leaf[old - end..]);
    disk[at..at + 2 * node].copy_from_slice(&new);
    disk
}

fn hfs_disk(name: &str) -> Arc<Vec<u8>> {
    let dev = MemDevice::new(if name == "large nodes" { with_large_nodes(image("journaled")) } else { image(name) });
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    fill(&fs);
    fs.unmount().unwrap();
    Arc::new(dev.snapshot())
}

/// The files whose descriptions are in broken places. The disk loses at least 4 KB at once.
fn lost_files(c: &Catalog, disk: &[u8], before: &All, places: &[Range<usize>], how: How) -> BTreeSet<String> {
    let is_broken = |r: Range<usize>| {
        let wide = |p: &Range<usize>| if let How::Unreadable = how { p.start / 4096 * 4096..p.end.next_multiple_of(4096) } else { p.clone() };
        places.iter().map(wide).any(|p| p.start < r.end && r.start < p.end)
    };
    let mut out = BTreeSet::new();
    for (n, &at) in c.places.iter().enumerate() {
        // Without the head and the places of the records, nobody can find anything in a leaf.
        let is_hopeless = is_broken(at..at + 14) && is_broken(at + c.node - 4..at + c.node);
        for (folder, name, r) in c.files(disk, n) {
            if is_hopeless || is_broken(at + r.start..at + r.end) {
                let folder = &before.numbers[&(folder as u64)];
                out.insert(format!("{folder}\\{}", s(&hfsplus::names::to_windows(&w(&name)))));
            }
        }
    }
    out
}

/// Every node of the list is broken once in every way.
#[test]
fn every_single_place_in_hfs_plus() {
    for name in ["journaled", "big8k", "small512", "sensitive", "large nodes"] {
        let disk = hfs_disk(name);
        let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
        let c = Catalog::of(&disk);
        let nodes: Vec<usize> = (0..c.places.len()).filter(|&n| !c.is_empty(&disk, n)).collect();
        let (alarms, half) = (AtomicUsize::new(0), c.node / 2);
        assert!(nodes.len() * c.node > 240_000 && before.items.len() > 550, "{name}: {} nodes, {} items", nodes.len(), before.items.len());
        for_all(nodes.len() * 7, |i| {
            let (n, variant) = (nodes[i / 7], i % 7);
            let at = c.places[n];
            let (place, how) = match variant {
                0 => (at..at + c.node, How::Unreadable),
                1 => (at..at + c.node, How::Zeros),
                2 => (at..at + c.node, How::Garbage),
                3 => (at..at + half, How::Unreadable),
                4 => (at + half..at + c.node, How::Unreadable),
                5 => (at..at + half, How::Zeros),
                _ => (at + half..at + c.node, How::Garbage),
            };
            let what = format!("{name}, node {n}, {how:?}, {variant}");
            let gone = lost_files(&c, &disk, &before, std::slice::from_ref(&place), how);
            let dev = broken(&disk, &[place], how, &mut Rng(i as u64 + 1));
            let fs = FileSystem::open_volume(dev, false).unwrap_or_else(|e| panic!("{what}: {e}"));
            alarms.fetch_add(compare(&what, &before, &fs, &gone), Ordering::Relaxed);
        });
        println!("{name}: {} nodes with {} bytes, {} folders were wrongly said to be incomplete", nodes.len(), c.node, alarms.into_inner());
        names_are_known(name.split(' ').next().unwrap(), 80);
    }
    print_sums();
}

/// Many programs that make copies of failing disks put zeros in the place of every sector they could not read. The records
/// around it are still good, and one of them can look like the end of a folder now.
#[test]
fn every_single_sector_in_hfs_plus() {
    for name in ["journaled", "large nodes"] {
        let disk = hfs_disk(name);
        let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
        let c = Catalog::of(&disk);
        let sectors = c.sectors(&disk);
        for_all(sectors.len(), |i| {
            let place = sectors[i]..sectors[i] + 512;
            let what = format!("sector {name} at {}", place.start);
            let gone = lost_files(&c, &disk, &before, std::slice::from_ref(&place), How::Zeros);
            let fs = FileSystem::open_volume(broken(&disk, &[place], How::Zeros, &mut Rng(1)), false).unwrap_or_else(|e| panic!("{what}: {e}"));
            compare(&what, &before, &fs, &gone);
        });
        let empty = LOOK_EMPTY.swap(0, Ordering::Relaxed);
        println!("{name}: {} sectors, {empty} files look empty", sectors.len());
        assert!(sectors.len() > 700 && empty * 30 < sectors.len(), "{empty} of {}", sectors.len());
    }
}

/// The same without the first node. Now only the connections between the leaves tell which of them belong to the list, and they
/// are in the first sector of each.
#[test]
fn every_first_sector_without_the_first_node() {
    let disk = hfs_disk("journaled");
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let c = Catalog::of(&disk);
    let used: Vec<usize> = (1..c.places.len()).filter(|&n| !c.is_empty(&disk, n)).collect();
    for_all(used.len() * 6, |i| {
        let (n, how, len) = (used[i / 6], [How::Unreadable, How::Zeros, How::Garbage][i % 3], [512, 8][i / 3 % 2]);
        let places = [c.places[0]..c.places[0] + c.node, c.places[n]..c.places[n] + len];
        let what = format!("connection {i}, {how:?}, {len} bytes of node {n}");
        let gone = lost_files(&c, &disk, &before, &places, how);
        let fs = FileSystem::open_volume(broken(&disk, &places, how, &mut Rng(i as u64)), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        compare(&what, &before, &fs, &gone);
    });
}

/// If one place is broken, most of the lost files still have their names.
fn names_are_known(kind: &str, percent: usize) {
    let sums = SUMS.lock().unwrap();
    let [_, lost, named, ..] = sums[&format!("{kind} Some(ListDamaged)")];
    assert!(lost > 500 && named * 100 >= lost * percent, "{kind}: {named} of {lost} lost files have a name");
}

/// Several places at once. That takes away more than one record of the same folder.
#[test]
fn many_places_in_hfs_plus() {
    /// These have found mistakes before.
    const KNOWN: [u64; 5] = [515, 705, 720, 1080, 2430];
    let runs: Vec<u64> = runs(100).chain(KNOWN).collect();
    for name in ["journaled", "large nodes"] {
        let disk = hfs_disk(name);
        let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
        let c = Catalog::of(&disk);
        for_all(runs.len(), |i| {
            let run = runs[i];
            let mut rng = Rng(run * 7919 + 3);
            let how = [How::Unreadable, How::Zeros, How::Garbage][rng.below(3)];
            let count = 2 + rng.below(if run % 5 == 0 { 60 } else { 8 });
            let place = |rng: &mut Rng| {
                let at = c.places[rng.below(c.places.len())];
                if rng.below(3) > 0 { at..at + c.node } else { at + rng.below(c.node / 512) * 512..at + c.node }
            };
            let places: Vec<Range<usize>> = (0..count).map(|_| place(&mut rng)).collect();
            let what = format!("many in {name}, run {run}, {how:?}");
            let gone = lost_files(&c, &disk, &before, &places, how);
            let fs = FileSystem::open_volume(broken(&disk, &places, how, &mut rng), false).unwrap_or_else(|e| panic!("{what}: {e}"));
            compare(&what, &before, &fs, &gone);
        });
    }
}

/// The nodes are all good, but they are not connected in the right way. Then nothing may be missing.
#[test]
fn wrong_connections_in_hfs_plus() {
    let disk = hfs_disk("journaled");
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let c = Catalog::of(&disk);
    let nodes: Vec<usize> = (1..c.places.len()).filter(|&n| !c.is_empty(&disk, n)).collect();
    let all_places: Vec<usize> = nodes.iter().flat_map(|&n| c.connections(&disk, n)).collect();
    let noticed = AtomicUsize::new(0);
    for_all(all_places.len() * 2, |i| {
        let mut rng = Rng(i as u64 + 5);
        // Another node, the wrong one of course, or none.
        let new = if i % 4 == 0 { 0 } else { nodes[rng.below(nodes.len())] as u32 };
        let at = all_places[i / 2];
        let dev = Broken { disk: disk.clone(), places: vec![(at..at + 4, Some(new.to_be_bytes().to_vec()))] };
        let what = format!("number {} at {at} is now {new}", number(&disk, at, 4));
        let fs = FileSystem::open_volume(Arc::new(dev), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(compare(&what, &before, &fs, &BTreeSet::new()), 0, "{what}");
        let state = fs.read_only();
        assert!([Some(ReadOnly::Requested), Some(ReadOnly::MarkedDamaged)].contains(&state), "{what}: {state:?}");
        noticed.fetch_add(usize::from(state == Some(ReadOnly::MarkedDamaged)), Ordering::Relaxed);
    });
    println!("{} of {} wrong connections were noticed", noticed.into_inner(), all_places.len() * 2);
}

/// The same as [`compare`] for files that do not say where they were. Returns how many can still be read.
fn compare_by_path(what: &str, before: &All, fs: &FileSystem) -> usize {
    look(fs, false);
    let now = all(fs);
    let mut count = 0;
    for (path, seen) in &now.items {
        if let (Seen::File(data), Some(Seen::File(old))) = (seen, before.items.get(path)) {
            // A link shows where it leads to if there is nothing any more.
            let is_link = data.len() < 100 && String::from_utf8_lossy(data).contains(['/', '.']);
            let is_target = |(p, s): (&String, &Seen)| {
                !p.starts_with("\\lost+found") && matches!((s, before.items.get(p)), (Seen::File(d), Some(Seen::File(b))) if d == old && b == old)
            };
            let is_there = is_link && data != old && now.items.iter().any(is_target);
            assert!(data == old || is_link && !is_there, "{what}: {path} has {} bytes instead of {}, still there: {is_there}", data.len(), old.len());
            count += 1;
        }
    }
    let is_told = |path: &str| matches!(now.items.get(above(path)), None | Some(Seen::Unreadable | Seen::Folder { is_whole: false }));
    // If the latest state cannot be opened at all, there is one before it.
    let is_older = what.starts_with("backups") && !now.items.contains_key("\\2024-06-02-120000.backup") && fs.read_only() == Some(ReadOnly::ChangesLost);
    // Nothing comes back that was deleted, and nothing appears twice.
    let is_new = |p: &&String| !before.items.contains_key(*p) && !p.contains("\\lost+found") && !is_older;
    let new = now.items.iter().filter(|(p, s)| is_new(p) && matches!(s, Seen::File(_))).map(|(p, _)| p).next();
    assert_eq!(new, None, "{what}: this was not there before");
    let missing = before.items.keys().find(|p| !now.items.contains_key(*p) && !is_told(p) && !is_older);
    assert_eq!(missing, None, "{what}");
    count
}

/// Hard links, compressed files and links to other files need more than one record. Whatever can still be read has to
/// be right, and must not look empty.
#[test]
fn special_files_on_broken_volumes() {
    let disk = Arc::new(image("special"));
    let open = |places: &[Range<usize>], how, seed| FileSystem::open_volume(broken(&disk, places, how, &mut Rng(seed)), false);
    let before = all(&open(&[], How::Zeros, 1).unwrap());
    let c = Catalog::of(&disk);
    let places = c.sectors(&disk);
    assert!(before.items.len() > 20 && places.len() > 20, "{} items, {} places", before.items.len(), places.len());
    for_all(places.len() * 3, |i| {
        let (at, how) = (places[i / 3], [How::Unreadable, How::Zeros, How::Garbage][i % 3]);
        let what = format!("special, {how:?} at {at}");
        compare_by_path(&what, &before, &open(&[at..at + 512], how, i as u64 + 1).unwrap_or_else(|e| panic!("{what}: {e}")));
    });
}

/// A program is still writing to a file when the damage is noticed. Everything in it arrives, but nothing new can begin.
fn finish_after_damage(fs: &FileSystem, left_open: Handle) {
    let refused = |r: hfsplus::Result<()>| assert!(matches!(r, Err(hfsplus::Error::ReadOnly)), "{r:?}");
    refused(fs.create(&w("\\later"), false, &Basics::default()).map(|_| ()));
    refused(fs.can_delete(&w("\\new")));
    refused(fs.delete(&w("\\new")));
    refused(fs.rename(&w("\\new"), &w("\\newer"), false));
    refused(fs.set_label(&w("another name")));
    let late = fs.at("\\old");
    refused(fs.write(&late, None, b"x", false).map(|_| ()));
    refused(fs.set_size(&late, 1).map(|_| ()));
    refused(fs.set_basics(&late, &Basics { hidden: Some(true), ..Basics::default() }).map(|_| ()));
    fs.close(late).unwrap();

    let text = b", and more".to_vec();
    let rest = vec![b'.'; 3_000_000];
    // Windows says how long a file is going to be, and writes it later.
    fs.set_size(&left_open, (13 + text.len() + rest.len()) as u64).unwrap();
    fs.write(&left_open, Some(13), &text, true).unwrap();
    for (i, piece) in rest.chunks(100_000).enumerate() {
        fs.write(&left_open, Some((13 + text.len() + i * 100_000) as u64), piece, true).unwrap();
        if i % 7 == 3 {
            fs.flush(None).unwrap();
        }
    }
    let wanted = [&b"still allowed"[..], &text, &rest].concat();
    assert!(read_path(fs, "\\new").unwrap() == wanted);
    fs.set_basics(&left_open, &Basics { modified: Some(126_227_808_000_000_000), ..Basics::default() }).unwrap();
    fs.close(left_open).unwrap();
    // And it is still like that when nobody has it open any more.
    let info = fs.lookup(&w("\\new")).unwrap();
    assert_eq!((info.size, info.modified), (wanted.len() as u64, 126_227_808_000_000_000));
    assert!(read_path(fs, "\\new").unwrap() == wanted);
    assert!(fs.list(&fs.at("\\")).unwrap().entries.iter().any(|e| s(&e.name) == "new" && e.info.size == info.size));
    fs.unmount().unwrap();
}

/// Writing is allowed. As soon as the damage is noticed, only what programs have open can still be written, and the next
/// Mac knows that it has to look.
#[test]
fn damage_while_writing() {
    let disk = hfs_disk("journaled");
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let large = before.items.keys().find(|p| p.ends_with("\\Large")).unwrap().clone();
    let c = Catalog::of(&disk);
    let node = (1..c.places.len()).filter(|&n| c.files(&disk, n).iter().filter(|f| f.1.ends_with("of many")).count() > 5).nth(3).unwrap();
    let mut data = disk.to_vec();
    data[c.places[node]..][..c.node].fill(0);
    let dev = MemDevice::new(data);
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    assert_eq!(fs.read_only(), None);
    fs.put("\\old", b"nothing special");
    fs.put("\\new", b"still allowed");
    let left_open = fs.at("\\new");

    let list = fs.list(&fs.at(&large)).unwrap();
    assert_eq!((list.entries.len(), list.is_whole, fs.read_only()), (150, true, Some(ReadOnly::ListDamaged)));
    let unreadable = list.entries.iter().filter(|e| fs.open(&w(&format!("{large}\\{}", s(&e.name)))).is_err()).count();
    assert_eq!(unreadable, c.files(&disk, node).len());
    finish_after_damage(&fs, left_open);

    let again = FileSystem::open_volume(dev, true).unwrap();
    assert_eq!((again.read_only(), again.lookup(&w("\\new")).unwrap().size), (Some(ReadOnly::MarkedDamaged), 3_000_023));
}

/// If the disk is gone for a moment, that is no damage.
#[test]
fn a_moment_without_an_answer() {
    let disk = hfs_disk("journaled");
    let before = all(&FileSystem::open_volume(MemDevice::new(disk.to_vec()), false).unwrap());
    for write in [false, true] {
        let dev = MemDevice::new(disk.to_vec());
        let fs = FileSystem::open_volume(dev.clone(), write).unwrap();
        let state = fs.read_only();
        for i in 0..5 {
            if write {
                // This is not on the disk yet when it stops to answer.
                fs.put(&format!("\\new {i}"), b"x");
            }
            dev.broken.store(true, Ordering::Relaxed);
            let has_failed = |p: &String| matches!(fs.lookup(&w(p)), Err(hfsplus::Error::Io(_)));
            assert!(before.items.keys().filter(|p| has_failed(p)).count() > 100);
            dev.broken.store(false, Ordering::Relaxed);
        }
        (0..5).filter(|_| write).for_each(|i| fs.rm(&format!("\\new {i}")));
        assert_eq!(compare("a moment", &before, &fs, &BTreeSet::new()), 0);
        assert_eq!(fs.read_only(), state);
    }
}

// ---- APFS, also looked at without the help of the program ----

fn apfs_disk(wanted: Wanted) -> Arc<Vec<u8>> {
    const BLOCKS: usize = 6000;
    let dev = blank(BLOCKS as u64, &[wanted]);
    let fs = volume_in(&Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), 0, true);
    fill(&fs);
    // Older states of the volume have to be the same, because some of the damage leads back to them.
    for _ in 0..12 {
        fs.put("\\again and again", &contents("\\again and again"));
        fs.flush(None).unwrap();
    }
    fs.unmount().unwrap();
    let mut data = vec![0; BLOCKS * SIZE];
    dev.contents().iter().for_each(|(no, b)| data[*no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]));
    Arc::new(data)
}

fn open_apfs(dev: Arc<dyn BlockDevice>, write: bool) -> hfsplus::Result<FileSystem> {
    let container = Container::open(dev.clone(), scan(&*dev)?.first().ok_or(hfsplus::Error::NotFound)?)?;
    match container.open_volume(0, None, write) {
        Err(hfsplus::Error::Encrypted) => container.open_volume(0, Some(&container.unlock(0, PASSWORD)?), write),
        done => done,
    }
}

fn little(b: &[u8], at: usize, len: usize) -> u64 {
    b[at..at + len].iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
}

/// A node of the list of files or of an object map, as it lies on the disk.
struct ApfsNode {
    block: usize,
    is_map: bool,
    level: u64,
    is_root: bool,
    /// The numbers of the object itself, of the change that wrote it, and of everything that has a record in it.
    oid: u64,
    xid: u64,
    owners: BTreeSet<u64>,
}

/// All nodes, also those of older states.
fn apfs_nodes(disk: &[u8]) -> Vec<ApfsNode> {
    let node = |(block, b): (usize, &[u8])| {
        let (kind, tree) = (little(b, 24, 2), little(b, 28, 4));
        if ![2, 3].contains(&kind) || ![0xB, 0xE].contains(&tree) {
            return None;
        }
        let (flags, count) = (little(b, 32, 2), little(b, 36, 4) as usize);
        let table = 56 + little(b, 40, 2) as usize;
        let keys = table + little(b, 42, 2) as usize;
        let entry = if flags & 4 != 0 { 4 } else { 8 };
        let owner = |i: usize| little(b, keys + little(b, table + i * entry, 2) as usize, 8) & 0x0FFF_FFFF_FFFF_FFFF;
        let (is_map, is_root) = (tree == 0xB, flags & 1 != 0);
        Some(ApfsNode { block, is_map, level: little(b, 34, 2), is_root, oid: little(b, 8, 8), xid: little(b, 16, 8), owners: (0..count).map(owner).collect() })
    };
    disk.chunks(SIZE).enumerate().filter_map(node).collect()
}

/// The files of which something is described in broken blocks.
fn lost_in_apfs(nodes: &[ApfsNode], before: &All, broken: &BTreeSet<usize>) -> BTreeSet<String> {
    let map_entries = nodes.iter().filter(|n| n.is_map && n.level == 0 && broken.contains(&n.block)).flat_map(|n| &n.owners);
    let oids: BTreeSet<u64> = map_entries.copied().collect();
    let gone = nodes.iter().filter(|n| !n.is_map && n.level == 0 && (broken.contains(&n.block) || oids.contains(&n.oid)));
    gone.flat_map(|n| &n.owners).filter_map(|id| before.files.get(id)).cloned().collect()
}

#[test]
fn every_single_place_in_apfs() {
    let disk = apfs_disk(volume("Mac"));
    let before = all(&open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let nodes = apfs_nodes(&disk);
    let count = |f: &dyn Fn(&ApfsNode) -> bool| nodes.iter().filter(|n| f(n)).count();
    println!("{} leaves, {} above them, {} in maps", count(&|n| !n.is_map && n.level == 0), count(&|n| !n.is_map && n.level > 0), count(&|n| n.is_map));
    assert!(count(&|n| !n.is_map && n.level == 0) > 60 && count(&|n| !n.is_map && n.level > 0) > 1);
    let alarms = AtomicUsize::new(0);
    for_all(nodes.len() * 3, |i| {
        let (n, how) = (&nodes[i / 3], [How::Unreadable, How::Zeros, How::Garbage][i % 3]);
        let what = format!("block {}, {how:?}, map {}, level {}, root {}", n.block, n.is_map, n.level, n.is_root);
        let lost = lost_in_apfs(&nodes, &before, &BTreeSet::from([n.block]));
        let dev = broken(&disk, &[n.block * SIZE..(n.block + 1) * SIZE], how, &mut Rng(i as u64 + 1));
        let fs = open_apfs(dev, false).unwrap_or_else(|e| panic!("{what}: {e}"));
        alarms.fetch_add(compare(&what, &before, &fs, &lost), Ordering::Relaxed);
    });
    print_sums();
    println!("{} folders were wrongly said to be incomplete", alarms.into_inner());
    names_are_known("block", 80);
}

/// Several places at once, and all roots of the list of files, so that no older state helps.
#[test]
fn many_places_in_apfs() {
    let disk = apfs_disk(volume("Mac"));
    let before = all(&open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let nodes = apfs_nodes(&disk);
    let runs = runs(150);
    for_all(runs.end as usize, |run| {
        if !runs.contains(&(run as u64)) {
            return;
        }
        let mut rng = Rng(run as u64 * 7919 + 3);
        let how = [How::Unreadable, How::Zeros, How::Garbage][rng.below(3)];
        // Without a map, nothing can be found.
        let possible: Vec<usize> = nodes.iter().filter(|n| !(n.is_map && n.is_root)).map(|n| n.block).collect();
        let mut blocks: BTreeSet<usize> = (0..rng.below(if run % 5 == 0 { 40 } else { 6 })).map(|_| possible[rng.below(possible.len())]).collect();
        if run % 2 == 0 {
            blocks.extend(nodes.iter().filter(|n| !n.is_map && n.is_root).map(|n| n.block));
        }
        let what = format!("run {run}, {how:?}");
        let lost = lost_in_apfs(&nodes, &before, &blocks);
        let places: Vec<Range<usize>> = blocks.iter().map(|b| b * SIZE..(b + 1) * SIZE).collect();
        let fs = open_apfs(broken(&disk, &places, how, &mut rng), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        compare(&what, &before, &fs, &lost);
    });
}

/// Nobody can see from outside what is in the nodes of an encrypted volume, so any file could be the one that is
/// lost. Everything else has to be the same.
#[test]
fn broken_places_in_encrypted_apfs() {
    let disk = apfs_disk(Wanted { password: Some(PASSWORD), ..volume("Mac") });
    let before = all(&open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let everything: BTreeSet<String> = before.items.keys().cloned().collect();
    let used: Vec<usize> = (100..disk.len() / SIZE).filter(|b| disk[b * SIZE..][..SIZE].iter().any(|&b| b != 0)).collect();
    let (opened, found, finished) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    for_all(runs(120).end as usize, |run| {
        let mut rng = Rng(run as u64 * 104_729 + 11);
        let how = [How::Unreadable, How::Zeros, How::Garbage][run % 3];
        let places: Vec<Range<usize>> = (0..1 + rng.below(20)).map(|_| used[rng.below(used.len())]).map(|b| b * SIZE..(b + 1) * SIZE).collect();
        let Ok(fs) = open_apfs(broken(&disk, &places, how, &mut rng), false) else { return };
        opened.fetch_add(1, Ordering::Relaxed);
        look(&fs, false);
        let now = all(&fs);
        // The contents of files can be on the broken places as well, and nobody notices that.
        let same = now.items.iter().filter(|(p, s)| matches!((s, before.items.get(*p)), (Seen::File(a), Some(Seen::File(b))) if a == b)).count();
        found.fetch_add(same, Ordering::Relaxed);
        for path in now.items.keys().filter(|p| !p.starts_with("\\lost+found")) {
            assert!(everything.contains(path), "run {run}, {how:?}: {path} was not there before");
        }
    });
    let (opened, files) = (opened.into_inner(), before.items.values().filter(|s| matches!(s, Seen::File(_))).count());
    println!("{opened} volumes could be opened, with {} of {files} files on average", found.into_inner() / opened);
    assert!(opened > 100);
    // Now somebody is writing to a file when the damage is found. If that works, everything has to arrive.
    for_all(runs(120).end as usize, |run| {
        let mut rng = Rng(run as u64 * 7_919 + 1);
        let mut data = disk.to_vec();
        (0..3 + rng.below(12)).map(|_| used[rng.below(used.len())]).for_each(|b| data[b * SIZE..][..SIZE].fill(0));
        let dev = MemDevice::new(data);
        let Ok(fs) = open_apfs(dev.clone(), true) else { return };
        let Ok((h, _)) = fs.create(&w("\\left open"), false, &Basics::default()) else { return };
        let write = |from: usize, to: usize| fs.write(&h, Some(from as u64), &contents_with("x", to)[from..], false).is_ok();
        let begins = write(0, 100_000);
        look(&fs, false);
        let ends = begins && write(100_000, 250_000) && fs.read_only() == Some(ReadOnly::ListDamaged);
        if fs.close(h).is_ok() && fs.unmount().is_ok() && ends {
            finished.fetch_add(1, Ordering::Relaxed);
            drop(fs);
            assert!(read_path(&open_apfs(dev, false).unwrap(), "\\left open").unwrap() == contents_with("x", 250_000), "run {run}");
        }
    });
    let finished = finished.into_inner();
    println!("{finished} files were finished after the damage was found");
    assert!(finished > 15);
}

/// The same as [`damage_while_writing`].
#[test]
fn damage_while_writing_to_apfs() {
    let disk = apfs_disk(volume("Mac"));
    let before = all(&open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let large = before.items.keys().find(|p| p.ends_with("\\Large")).unwrap().clone();
    let nodes = apfs_nodes(&disk);
    // A leaf that describes some of the files in there. New ones do not get their place next to them.
    let is_newest = |n: &ApfsNode| !nodes.iter().any(|o| o.oid == n.oid && o.xid > n.xid && !o.is_map);
    let count = |n: &ApfsNode| n.owners.iter().filter(|o| before.files.get(o).is_some_and(|f| f.contains("of many"))).count();
    let mut leaves: Vec<&ApfsNode> = nodes.iter().filter(|n| !n.is_map && n.level == 0 && is_newest(n) && count(n) > 5).collect();
    leaves.sort_by_key(|n| n.owners.last().copied());
    let leaf = leaves[1];
    let mut data = disk.to_vec();
    data[leaf.block * SIZE..][..SIZE].fill(0);
    let dev = MemDevice::new(data);
    let fs = open_apfs(dev.clone(), true).unwrap();
    assert_eq!(fs.read_only(), None);
    fs.put("\\old", b"nothing special");
    fs.put("\\new", b"still allowed");
    let left_open = fs.at("\\new");

    let list = fs.list(&fs.at(&large)).unwrap();
    assert_eq!((list.entries.len(), list.is_whole, fs.read_only()), (150, true, Some(ReadOnly::ListDamaged)));
    let unreadable = list.entries.iter().filter(|e| fs.open(&w(&format!("{large}\\{}", s(&e.name)))).is_err()).count();
    assert!(unreadable > 5 && unreadable <= leaf.owners.len(), "{unreadable} of {}", leaf.owners.len());
    finish_after_damage(&fs, left_open);
    assert_eq!(open_apfs(dev, false).unwrap().lookup(&w("\\new")).unwrap().size, 3_000_023);
}

#[test]
fn a_moment_without_an_answer_from_apfs() {
    let disk = apfs_disk(volume("Mac"));
    let before = all(&open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    for write in [false, true] {
        let dev = MemDevice::new(disk.to_vec());
        let fs = open_apfs(dev.clone(), write).unwrap();
        let state = fs.read_only();
        for i in 0..5 {
            if write {
                // This is not on the disk yet when it stops to answer.
                fs.put(&format!("\\new {i}"), b"x");
            }
            dev.broken.store(true, Ordering::Relaxed);
            let has_failed = |p: &String| matches!(fs.lookup(&w(p)), Err(hfsplus::Error::Io(_)));
            assert!(before.items.keys().filter(|p| has_failed(p)).count() > 100);
            dev.broken.store(false, Ordering::Relaxed);
        }
        (0..5).filter(|_| write).for_each(|i| fs.rm(&format!("\\new {i}")));
        assert_eq!(compare("a moment", &before, &fs, &BTreeSet::new()), 0);
        assert_eq!(fs.read_only(), state);
    }
}

/// Three backups of Time Machine, and the latest one of them is also the state of today.
fn three_backups(encryption: Option<Encryption>) -> Arc<Vec<u8>> {
    let mut v = support::apfs::Volume::new("Backups");
    v.role = support::apfs::BACKUP;
    v.encryption = encryption;
    let mut c = support::apfs::Container::with(3000, vec![v]);
    for n in 0..3 {
        let (v, folder) = (&mut c.volumes[0], format!("/2024-06-0{n}-120000.backup"));
        if n > 0 {
            v.rename(&format!("/2024-06-0{}-120000.backup", n - 1), &folder[1..]);
        } else {
            v.folder(&folder);
            v.folder(&format!("{folder}/Data"));
            v.folder(&format!("{folder}/Data/Deep"));
        }
        for i in 0..40 {
            let path = format!("{folder}/Data{}/{n} {i}", if i % 3 == 0 { "/Deep" } else { "" });
            match i % 8 {
                1 => v.compressed(&path, 3, path.repeat(20).as_bytes()),
                2 => v.compressed(&path, 4, path.repeat(9000).as_bytes()),
                3 => v.link(&path, &format!("./{n} 1")),
                _ => v.file(&path, path.repeat(1 + i * 9).as_bytes()),
            };
        }
        v.second_name(&format!("{folder}/Data/second {n}"), &format!("{folder}/Data/{n} 4"));
        c.snapshot(0, &format!("com.apple.TimeMachine.2024-06-0{n}-120000.backup"), n * 86_400_000_000_000);
    }
    Arc::new(c.disk)
}

/// Older backups are volumes of their own, but most of their nodes are the same. The volumes come from other code than
/// the one that is tested here, and also have everything that only a Mac creates.
#[test]
fn backups_on_broken_volumes() {
    for (name, encryption) in [("backups", None), ("encrypted backups", Some(Encryption::with(&[PASSWORD])))] {
        let disk = three_backups(encryption);
        let open = |places: &[Range<usize>], how, seed| open_apfs(broken(&disk, places, how, &mut Rng(seed)), false);
        let before = all(&open(&[], How::Zeros, 1).unwrap());
        // Without the contents of files, which have no checksums. In an encrypted volume, all of them look alike.
        let used: Vec<usize> = (0..disk.len() / SIZE).filter(|b| disk[b * SIZE..][..SIZE].iter().any(|&b| b != 0)).collect();
        let is_known = |b: &[u8]| little(b, 0, 8) == hfsplus::apfs::blocks::checksum(b);
        let mut places: Vec<usize> = used.into_iter().filter(|b| name != "backups" || is_known(&disk[b * SIZE..][..SIZE])).collect();
        if name != "backups" {
            // It takes a while to check the password.
            let mut rng = Rng(5);
            places = (0..60).map(|_| places[rng.below(places.len())]).collect();
        }
        let (opened, found) = (AtomicUsize::new(0), AtomicUsize::new(0));
        for_all(places.len() * 2, |i| {
            let (block, how) = (places[i / 2], [How::Unreadable, How::Garbage][i % 2]);
            let Ok(fs) = open(&[block * SIZE..(block + 1) * SIZE], how, i as u64 + 1) else { return };
            if name == "backups" {
                found.fetch_add(compare_by_path(&format!("{name}, {how:?}, block {block}"), &before, &fs), Ordering::Relaxed);
            } else {
                look(&fs, false);
                all(&fs);
            }
            opened.fetch_add(1, Ordering::Relaxed);
        });
        let files = before.items.values().filter(|s| matches!(s, Seen::File(_))).count();
        let opened = opened.into_inner();
        println!("{name}: {opened} of {} could be opened, with {} of {files} files on average", places.len() * 2, found.into_inner() / opened.max(1));
        assert!(opened > places.len() && files > 250, "{files} files");
    }
}

/// Only an older backup is damaged. Nobody has to search the others as well, and least of all the state of today.
#[test]
fn one_damaged_backup() {
    let disk = three_backups(None);
    let nodes: Vec<ApfsNode> = apfs_nodes(&disk).into_iter().filter(|n| !n.is_map).collect();
    // Every state has a root and a leaf with the description of the top folder.
    let newest = nodes.iter().filter(|n| n.is_root).map(|n| n.xid).max().unwrap();
    let is_wanted = |n: &&ApfsNode| (n.is_root || n.level == 0 && n.owners.contains(&2)) && n.xid < newest;
    let mut counts = Vec::new();
    for n in nodes.iter().filter(is_wanted) {
        let fs = open_apfs(broken(&disk, &[n.block * SIZE..(n.block + 1) * SIZE], How::Zeros, &mut Rng(1)), false).unwrap();
        assert_eq!(fs.describe_damage(), None);
        look(&fs, false);
        counts.push(fs.describe_damage().map_or(0, |d| d.split(';').count()));
    }
    println!("{counts:?}");
    assert!(counts.iter().all(|&n| n < 2) && counts.iter().sum::<usize>() > 3, "{counts:?}");
}

// ---- old HFS ----

/// The nodes of the list of files. For the test volume, the first three pieces in the header are enough.
fn old_nodes(disk: &[u8]) -> Vec<usize> {
    let (h, bs) = (&disk[1024..], number(disk, 1024 + 20, 4));
    let pieces = [150, 154, 158].map(|at| (number(h, at, 2), number(h, at + 2, 2)));
    let blocks = pieces.into_iter().flat_map(|(start, count)| start..start + count);
    let all = blocks.flat_map(|b| (0..bs / 512).map(move |i| number(h, 28, 2) * 512 + b * bs + i * 512));
    all.filter(|&at| disk[at..at + 512].iter().any(|&b| b != 0)).collect()
}

/// The numbers of the files that are described in a leaf.
fn old_files(leaf: &[u8]) -> Vec<u64> {
    let place = |i: usize| number(leaf, 512 - 2 * (i + 1), 2);
    let record = |i: usize| {
        let data = place(i) + (1 + usize::from(leaf[place(i)])).next_multiple_of(2);
        (leaf[data] == 2).then(|| number(leaf, data + 20, 4) as u64)
    };
    if leaf[8] == 0xFF { (0..number(leaf, 10, 2)).filter_map(record).collect() } else { Vec::new() }
}

#[test]
fn every_single_place_in_old_hfs() {
    let disk = Arc::new(image("old"));
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let nodes = old_nodes(&disk);
    assert!(nodes.len() > 20 && before.files.len() > 60, "{} nodes, {} files", nodes.len(), before.files.len());
    let runs = runs(300).end as usize;
    let lost = AtomicUsize::new(0);
    for_all(nodes.len() * 3 + runs, |i| {
        let mut rng = Rng(i as u64 * 31 + 1);
        let how = [How::Unreadable, How::Zeros, How::Garbage][i % 3];
        // First every node once, and then several ones.
        let places: BTreeSet<usize> = if i < nodes.len() * 3 { [nodes[i / 3]].into() } else { (0..2 + rng.below(12)).map(|_| nodes[rng.below(nodes.len())]).collect() };
        let what = format!("old, {how:?} at {places:?}");
        let ranges: Vec<Range<usize>> = places.iter().map(|&at| at..at + 512).collect();
        let fs = FileSystem::open_volume(broken(&disk, &ranges, how, &mut rng), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        compare_by_path(&what, &before, &fs);
        let (now, gone) = (all(&fs), places.iter().flat_map(|&at| old_files(&disk[at..at + 512])).collect::<BTreeSet<u64>>());
        for (id, old) in &before.files {
            let is_same = |path: &String| match (&now.items[path], &before.items[old]) {
                (Seen::File(a), Seen::File(b)) => a == b,
                _ => false,
            };
            if !now.files.get(id).is_some_and(is_same) {
                // Without the start of the list, a part between two broken places could also be the remains of an older list.
                let is_uncertain = places.contains(&nodes[0]) && places.len() > 2;
                assert!(gone.contains(id) || is_uncertain, "{what}: {old} is missing, although nothing about it was broken");
                assert_eq!(fs.read_only(), Some(ReadOnly::OldDamaged), "{what}");
                lost.fetch_add(1, Ordering::Relaxed);
            }
        }
        // Deleted files do not come back.
        assert!(now.files.iter().all(|(id, path)| before.files.contains_key(id) || matches!(now.items[path], Seen::Unreadable)), "{what}");
    });
    println!("{} nodes, {} files were lost in all", nodes.len(), lost.into_inner());
}

/// Somebody works on a drive with a broken place, also with several files at the same time. When HFS Drive notices the
/// damage, some of them are still open, and those can be finished. Whatever was said to be written has to be right in the
/// end, and nothing new can begin after that moment.
#[test]
fn working_on_broken_volumes() {
    let (hfs, apfs) = (hfs_disk("large nodes"), apfs_disk(volume("Mac")));
    let open_hfs = |dev: Arc<dyn BlockDevice>, write| FileSystem::open_volume(dev, write);
    type Open<'a> = &'a (dyn Fn(Arc<dyn BlockDevice>, bool) -> hfsplus::Result<FileSystem> + Sync);
    let c = Catalog::of(&hfs);
    let nodes = apfs_nodes(&apfs);
    let used: Vec<usize> = (1..c.places.len()).filter(|&n| !c.is_empty(&hfs, n)).collect();
    let [noticed, worked, refused, finished] = [const { AtomicUsize::new(0) }; 4];
    for_all(runs(200).end as usize * 2, |i| {
        let (run, is_apfs) = (i / 2, i % 2 == 1);
        if !runs(200).contains(&(run as u64)) {
            return;
        }
        let mut rng = Rng(run as u64 * 6151 + 17);
        let (disk, open): (_, Open) = if is_apfs { (&apfs, &open_apfs) } else { (&hfs, &open_hfs) };
        let before = all(&open(broken(disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
        // On APFS, only the latest version of a node counts, and older states would hide the damage to the root.
        let newest = |n: &&ApfsNode| !n.is_map && !n.is_root && !nodes.iter().any(|o| o.oid == n.oid && !o.is_map && o.xid > n.xid);
        let candidates: Vec<&ApfsNode> = nodes.iter().filter(newest).collect();
        let (places, gone) = if is_apfs {
            let n = candidates[rng.below(candidates.len())];
            (n.block * SIZE..(n.block + 1) * SIZE, lost_in_apfs(&nodes, &before, &BTreeSet::from([n.block])))
        } else {
            let at = c.places[used[rng.below(used.len())]];
            let place = at..at + c.node;
            (place.clone(), lost_files(&c, disk, &before, std::slice::from_ref(&place), How::Zeros))
        };
        let what = format!("run {run}, APFS {is_apfs}, broken at {places:?}");
        let mut data = disk.to_vec();
        data[places].fill(0);
        let dev = MemDevice::new(data);
        let fs = open(dev.clone(), true).unwrap_or_else(|e| panic!("{what}: {e}"));

        let folders: Vec<&String> = before.items.iter().filter(|(_, s)| matches!(s, Seen::Folder { .. })).map(|(p, _)| p).collect();
        // How long every file has to be in the end, and the ones that are not certain because the work on them has failed.
        let mut files: BTreeMap<String, usize> = before.items.iter().filter_map(|(p, s)| if let Seen::File(d) = s { Some((p.clone(), d.len())) } else { None }).collect();
        let mut unsure = gone;
        let mut left_open: Vec<(String, Handle)> = Vec::new();
        let mut was_noticed = fs.read_only().is_some();
        for step in 0..90 {
            let folder = folders[rng.below(folders.len())];
            let any = |files: &BTreeMap<String, usize>, rng: &mut Rng| files.keys().nth(rng.below(files.len())).unwrap().clone();
            let done = match rng.below(9) {
                0 | 1 => {
                    let path = format!("{folder}\\New {step}");
                    let done = fs.create(&w(&path), false, &Basics::default());
                    assert!(!was_noticed || done.is_err(), "{what}: {path} was created after the damage was noticed");
                    done.map(|(h, _)| {
                        files.insert(path.clone(), 0);
                        left_open.push((path, h));
                    })
                }
                2..5 if !left_open.is_empty() => {
                    let (path, h) = &left_open[rng.below(left_open.len())];
                    let (len, more) = (files[path], 1 + rng.below(60_000));
                    // Some programs say first how long the file is going to be.
                    let sized = if rng.below(2) == 0 { fs.set_size(h, (len + more) as u64).map(|_| ()) } else { Ok(()) };
                    let done = sized.and_then(|()| fs.write(h, Some(len as u64), &contents_with(path, len + more)[len..], false).map(|_| ()));
                    if done.is_ok() {
                        files.insert(path.clone(), len + more);
                        finished.fetch_add(usize::from(was_noticed), Ordering::Relaxed);
                    } else {
                        unsure.insert(path.clone());
                    }
                    done
                }
                5 if !left_open.is_empty() => {
                    let (path, h) = left_open.swap_remove(rng.below(left_open.len()));
                    let done = fs.close(h);
                    if done.is_err() {
                        unsure.insert(path);
                    }
                    done
                }
                6 => {
                    let path = any(&files, &mut rng);
                    let done = fs.delete(&w(&path));
                    if done.is_ok() {
                        files.remove(&path);
                        left_open.retain(|(p, _)| *p != path);
                    } else if !was_noticed {
                        unsure.insert(path);
                    }
                    done
                }
                7 => fs.open(&w(&format!("{folder}\\"))).and_then(|(h, _)| fs.list(&h).map(|_| ())),
                8 => fs.lookup(&w(&any(&files, &mut rng))).map(|_| ()),
                _ => fs.flush(None),
            };
            worked.fetch_add(usize::from(done.is_ok()), Ordering::Relaxed);
            refused.fetch_add(usize::from(done.is_err()), Ordering::Relaxed);
            if !was_noticed && fs.read_only().is_some() {
                was_noticed = true;
                noticed.fetch_add(1, Ordering::Relaxed);
            }
        }
        // What is still open shows its new contents, also to others.
        for (path, _) in left_open.iter().filter(|(p, _)| !unsure.contains(p)) {
            let now = read_path(&fs, path).unwrap_or_else(|e| panic!("{what}: {path}: {e}"));
            assert!(now == contents_with(path, files[path]), "{what}: {path} has {} bytes instead of {}", now.len(), files[path]);
        }
        for (path, h) in left_open.drain(..) {
            if fs.close(h).is_err() {
                unsure.insert(path);
            }
        }
        let is_right = |now: &All, state: &str| {
            for (path, &len) in files.iter().filter(|(p, _)| !unsure.contains(*p)) {
                let wanted = contents_with(path, len);
                // The folder it was in can be lost.
                let is_there = matches!(now.items.get(path), Some(Seen::File(d)) if *d == wanted) || now.items.values().any(|s| matches!(s, Seen::File(d) if *d == wanted));
                assert!(is_there, "{what}, {state}: {path} is not right: {:?} instead of {len}", now.items.get(path).map(|s| if let Seen::File(d) = s { Some(d.len()) } else { None }));
            }
        };
        look(&fs, false);
        is_right(&all(&fs), "at the end");
        fs.unmount().unwrap_or_else(|e| panic!("{what}: {e}"));
        drop(fs);
        let fs = open(dev, false).unwrap_or_else(|e| panic!("{what}, afterwards: {e}"));
        look(&fs, false);
        is_right(&all(&fs), "afterwards");
    });
    let finished = finished.into_inner();
    println!("noticed {} times, {} steps worked, {} did not, {finished} writes after the damage was noticed", noticed.into_inner(), worked.into_inner(), refused.into_inner());
    assert!(finished > 200);
}

/// Writing is allowed, but nothing was written yet. Then nothing is written because of the damage either.
#[test]
fn damage_before_anything_was_written() {
    let hfs = hfs_disk("journaled");
    let c = Catalog::of(&hfs);
    let before = all(&FileSystem::open_volume(broken(&hfs, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let large = before.items.keys().find(|p| p.ends_with("\\Large")).unwrap();
    let node = (1..c.places.len()).find(|&n| c.files(&hfs, n).iter().filter(|f| f.1.ends_with("of many")).count() > 5).unwrap();
    let mut data = hfs.to_vec();
    data[c.places[node]..][..c.node].fill(0);
    let dev = MemDevice::new(data);
    dev.start_log();
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    assert_eq!(fs.read_only(), None);
    fs.list(&fs.at(large)).unwrap();
    assert_eq!(fs.read_only(), Some(ReadOnly::ListDamaged));
    assert!(matches!(fs.create(&w("\\new"), false, &Basics::default()), Err(hfsplus::Error::ReadOnly)));
    fs.unmount().unwrap();
    assert!(!dev.take_log().iter().any(|op| matches!(op, Op::Write(..))));
}

/// A disk that is gone after some more reads.
struct Leaving {
    disk: Arc<MemDevice>,
    left: AtomicI64,
}

impl BlockDevice for Leaving {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.left.fetch_sub(1, Ordering::Relaxed) > 0 { self.disk.read_at(offset, buf) } else { Err(io::Error::other("gone")) }
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.disk.write_at(offset, buf)
    }
}

/// A small volume is damaged, and the disk disappears in the middle of the search. Only a few parts of the list are missing
/// then. When the disk is back, everything has to be there again that is not really damaged.
#[test]
fn a_disk_that_leaves_during_the_search() {
    let small = |fs: &FileSystem| {
        fs.mkdir("\\Folder");
        (0..230).for_each(|i| fs.put(&format!("\\Folder\\File {i} with a name that takes some space"), format!("{i}").as_bytes()));
        fs.unmount().unwrap();
    };
    let hfs = MemDevice::new(image("plain"));
    small(&FileSystem::open_volume(hfs.clone(), true).unwrap());
    let mut hfs = hfs.snapshot();
    let c = Catalog::of(&hfs);
    let node = (1..c.places.len()).filter(|&n| c.files(&hfs, n).len() > 5).nth(4).unwrap();
    hfs[c.places[node]..][..c.node].fill(0);
    let apfs = blank(3000, &[volume("Mac")]);
    small(&volume_in(&Container::open(apfs.clone(), &scan(&*apfs).unwrap()[0]).unwrap(), 0, true));
    let mut data = vec![0; 3000 * SIZE];
    apfs.contents().iter().for_each(|(no, b)| data[*no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]));
    let nodes = apfs_nodes(&data);
    let is_newest = |n: &&ApfsNode| !nodes.iter().any(|o| o.oid == n.oid && o.xid > n.xid && !o.is_map);
    let leaf = nodes.iter().filter(|n| !n.is_map && n.level == 0 && n.owners.len() > 5).filter(is_newest).nth(3).unwrap();
    data[leaf.block * SIZE..][..SIZE].fill(0);

    let list = |fs: &FileSystem| -> hfsplus::Result<(usize, usize, bool)> {
        let l = fs.open(&w("\\Folder")).and_then(|(h, _)| fs.list(&h))?;
        let can_open = |e: &&hfsplus::fs::Entry| fs.open(&w(&format!("\\Folder\\{}", s(&e.name)))).is_ok();
        Ok((l.entries.len(), l.entries.iter().filter(can_open).count(), l.is_whole))
    };
    let searched = AtomicUsize::new(0);
    for (is_apfs, data) in [(false, hfs), (true, data)] {
        let open = |dev: Arc<dyn BlockDevice>, write| if is_apfs { open_apfs(dev, write) } else { FileSystem::open_volume(dev, write) }.unwrap();
        let right = list(&open(MemDevice::new(data.clone()), false)).unwrap();
        assert!(right.0 == 230 && right.1 < 230 && right.1 > 200, "APFS {is_apfs}: {right:?}");
        for_all(2 * 90, |i| {
            let (write, reads) = (i % 2 == 1, i as i64 / 2);
            let dev = Arc::new(Leaving { disk: MemDevice::new(data.clone()), left: AtomicI64::new(i64::MAX) });
            let fs = open(dev.clone(), write);
            dev.left.store(reads, Ordering::Relaxed);
            let _ = (list(&fs), list(&fs));
            searched.fetch_add(usize::from(fs.read_only() == Some(ReadOnly::ListDamaged)), Ordering::Relaxed);
            dev.left.store(i64::MAX, Ordering::Relaxed);
            let what = format!("writing {write}, APFS {is_apfs}, gone after {reads} reads");
            assert_eq!(list(&fs).unwrap(), right, "{what}");
            assert_eq!(fs.read_only(), Some(ReadOnly::ListDamaged), "{what}");
        });
    }
    let searched = searched.into_inner();
    assert!(searched > 20 && searched < 340, "{searched}");
}

// ---- what two reviews of the program have found ----

/// Everything in a folder, and whether nothing is missing.
fn listing(fs: &FileSystem, path: &str) -> (Vec<String>, bool) {
    let h = fs.at(path);
    let l = fs.list(&h).unwrap();
    fs.close(h).unwrap();
    let mut names: Vec<String> = l.entries.iter().map(|e| s(&e.name)).collect();
    names.sort();
    (names, l.is_whole)
}

fn read_path(fs: &FileSystem, path: &str) -> hfsplus::Result<Vec<u8>> {
    let (h, info) = fs.open(&w(path))?;
    let mut data = vec![0; info.size as usize];
    let n = fs.read(&h, 0, &mut data);
    fs.close(h)?;
    n.map(|_| data)
}

/// If the first node is lost, nobody knows which nodes are in use. Not every program cleans the others, so they can still
/// have what was in them before. Those files must not come back, and must not take the place of the right ones.
#[test]
fn leftovers_of_older_lists() {
    let dev = MemDevice::new(image("journaled"));
    let open = |dev: &Arc<MemDevice>| FileSystem::open_volume(dev.clone(), true).unwrap();
    let fs = open(&dev);
    fill(&fs);
    fs.unmount().unwrap();
    let old = dev.snapshot();
    // Many files are deleted, and others get new contents and new places.
    let fs = open(&dev);
    let files: BTreeMap<u64, String> = all(&fs).files.into_iter().collect();
    for (i, path) in files.values().enumerate() {
        // Many of them have been next to each other in the list.
        if i / 100 % 2 == 1 || path.contains("\\Large") {
            fs.rm(path);
        } else if i % 9 == 4 {
            fs.rm(path);
            fs.put(&format!("{path} new"), &contents(&format!("{path} new")));
        }
    }
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let c = Catalog::of(&disk);
    let unused: Vec<usize> = (1..c.places.len()).filter(|&n| c.is_empty(&disk, n) && old[c.places[n] + 8] == 0xFF).collect();
    println!("{} leaves are not in use any more", unused.len());
    assert!(unused.len() > 10 && c.places == Catalog::of(&old).places);
    for &n in &unused {
        let leaf = c.places[n]..c.places[n] + c.node;
        disk[leaf.clone()].copy_from_slice(&old[leaf]);
    }
    let disk = Arc::new(disk);
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let used: Vec<usize> = (1..c.places.len()).filter(|&n| !unused.contains(&n) && !c.is_empty(&disk, n)).collect();
    for_all(runs(400).end as usize, |i| {
        let how = [How::Unreadable, How::Zeros, How::Garbage][i % 3];
        let mut rng = Rng(i as u64 * 13 + 5);
        // At first only the first node, and then some others as well.
        let mut lost: Vec<usize> = (0..if i < 3 { 0 } else { 1 + rng.below(4) }).map(|_| used[rng.below(used.len())]).collect();
        if lost.iter().any(|&n| lost.contains(&number(&disk, c.places[n], 4))) {
            // Between two lost leaves next to each other, nobody can say what belongs there.
            return;
        }
        lost.push(0);
        let places: Vec<Range<usize>> = lost.into_iter().map(|n| c.places[n]..c.places[n] + c.node).collect();
        let what = format!("leftovers {i}, {how:?}, {places:?}");
        let gone = lost_files(&c, &disk, &before, &places, how);
        let fs = FileSystem::open_volume(broken(&disk, &places, how, &mut rng), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        compare(&what, &before, &fs, &gone);
    });
}

/// A drive was formatted again, and there are only some new files on it. Behind their short list, there is still nearly all of
/// the old one, which is much longer. None of the old files may come back.
#[test]
fn a_drive_that_was_formatted_again() {
    // Sometimes there are so few new files that all of them are in one leaf.
    [(6, true), (0, true), (6, false)].into_iter().for_each(|(folders, is_ejected)| formatted_again(folders, is_ejected));
}

fn formatted_again(folders: usize, is_ejected: bool) {
    let old = hfs_disk("journaled");
    let dev = MemDevice::new(image("journaled"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    fs.put("\\The first one", &contents("\\The first one"));
    for folder in 0..folders {
        fs.mkdir(&format!("\\New {folder}"));
        for path in (0..12).map(|n| format!("\\New {folder}\\{n} of the new files")) {
            fs.put(&path, &contents(&path));
        }
    }
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let (c, before_that) = (Catalog::of(&disk), Catalog::of(&old));
    let count = c.places.len().min(before_that.places.len());
    assert_eq!(c.places[..count], before_that.places[..count]);
    let used: Vec<usize> = (1..c.places.len()).filter(|&n| !c.is_empty(&disk, n)).collect();
    // Some nodes of the new list were in use for a while, and are empty again.
    for n in (1..count).filter(|n| !used.contains(n) && n % 8 != 3) {
        let place = c.places[n]..c.places[n] + c.node;
        disk[place.clone()].copy_from_slice(&old[place]);
    }
    let leftovers = (1..count).filter(|n| !used.contains(n) && disk[c.places[*n] + 8] == 0xFF).count();
    println!("{} nodes are in use, and {leftovers} old leaves are still there", used.len());
    assert!(leftovers > 3 * used.len() && used.len() > folders);
    if !is_ejected {
        // It has no journal, and was pulled out. Then nobody can rely on the numbers in the header.
        disk[1024 + 6] &= !0x21;
    }
    let disk = Arc::new(disk);
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    for_all(if folders > 0 && is_ejected { runs(400).end as usize } else { 3 }, |i| {
        let how = [How::Unreadable, How::Zeros, How::Garbage][i % 3];
        let mut rng = Rng(i as u64 * 17 + 3);
        let mut lost: Vec<usize> = (0..if i < 3 { 0 } else { 1 + rng.below(3) }).map(|_| used[rng.below(used.len())]).collect();
        if lost.iter().any(|&n| lost.contains(&number(&disk, c.places[n], 4))) {
            return;
        }
        lost.push(0);
        let places: Vec<Range<usize>> = lost.into_iter().map(|n| c.places[n]..c.places[n] + c.node).collect();
        let what = format!("formatted {i}, {how:?}, {places:?}");
        let gone = lost_files(&c, &disk, &before, &places, how);
        let fs = FileSystem::open_volume(broken(&disk, &places, how, &mut rng), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        compare(&what, &before, &fs, &gone);
    });
}

/// Files from an archive often have the oldest date there is, and many projects have empty files. In a damaged leaf, only
/// the records on the broken place itself are lost.
#[test]
fn intact_files_next_to_a_broken_place() {
    // Dates as Windows counts them: 1 January 1970, 1980 and 2001. 0 stands for an empty file.
    const DATES: [u64; 4] = [116_444_736_000_000_000, 119_600_064_000_000_000, 126_227_808_000_000_000, 0];
    let dev = MemDevice::new(image("journaled"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    fs.mkdir("\\Folder");
    for i in 0..200 {
        let (path, date) = (format!("\\Folder\\file {i:03}.txt"), DATES[i % 4]);
        fs.put(&path, if date == 0 { b"" } else { path.as_bytes() });
        let h = fs.at(&path);
        fs.set_basics(&h, &Basics { modified: Some(date).filter(|&d| d != 0), ..Basics::default() }).unwrap();
        fs.close(h).unwrap();
    }
    fs.unmount().unwrap();
    let disk = Arc::new(dev.snapshot());
    let c = Catalog::of(&disk);
    let is_only = |files: &[(usize, String, Range<usize>)]| files.len() > 5 && files.iter().all(|f| f.1.starts_with("file "));
    let nodes: Vec<usize> = (1..c.places.len()).filter(|&n| is_only(&c.files(&disk, n))).collect();
    assert!(nodes.len() > 10);
    // Without the first and the last sector, because of the head and the places of the records.
    let sectors = c.node / 512 - 2;
    let (uncertain, hit) = (AtomicUsize::new(0), AtomicUsize::new(0));
    for_all(nodes.len() * sectors * 2, |i| {
        let (n, sector, how) = (nodes[i / 2 / sectors], 1 + i / 2 % sectors, [How::Zeros, How::Garbage][i % 2]);
        let at = c.places[n] + sector * 512;
        let fs = FileSystem::open_volume(broken(&disk, &[at..at + 512], how, &mut Rng(i as u64)), false).unwrap();
        look(&fs, false);
        let files = c.files(&disk, n);
        for (k, (_, name, r)) in files.iter().enumerate() {
            let path = format!("\\Folder\\{name}");
            let is_hit = c.places[n] + r.start < at + 512 && at < c.places[n] + r.end;
            let is_empty = name[5..8].parse::<usize>().unwrap() % 4 == 3;
            match read_path(&fs, &path) {
                Ok(data) => assert_eq!(data, if is_empty { b"" } else { path.as_bytes() }, "{path}"),
                Err(_) if is_hit => _ = hit.fetch_add(1, Ordering::Relaxed),
                // Nobody can say whether the end of this one is right.
                Err(_) if is_empty && k + 1 == files.len() => _ = uncertain.fetch_add(1, Ordering::Relaxed),
                Err(e) => panic!("{how:?} in sector {sector} of node {n}: {path}, {r:?}: {e}"),
            }
        }
    });
    println!("{} files were hit, {} were uncertain", hit.into_inner(), uncertain.into_inner());
}

/// Without the first node, nothing says any more that upper and lower case matter on this volume. The order does.
#[test]
fn upper_and_lower_case_without_the_first_node() {
    let dev = MemDevice::new(image("sensitive"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    let names = ["Makefile", "makefile", "README", "Readme", "readme", "a", "B", "c", "D", "Zebra", "apple", "x_MARK.h", "x_mark.h", "__init__"];
    let more = (0..60).map(|i| if i % 2 == 0 { format!("Upper {i}") } else { format!("lower {i}") });
    let names: Vec<String> = names.into_iter().map(String::from).chain(more).collect();
    let data = |n: &str| if n.starts_with('_') { Vec::new() } else { n.repeat(30).into_bytes() };
    names.iter().for_each(|n| fs.put(&format!("\\{n}"), &data(n)));
    fs.unmount().unwrap();
    let disk = Arc::new(dev.snapshot());
    let first = Catalog::of(&disk).places[0];
    for how in [How::Unreadable, How::Zeros, How::Garbage] {
        let fs = FileSystem::open_volume(broken(&disk, &[first..first + 512], how, &mut Rng(1)), false).unwrap();
        assert!(fs.is_case_sensitive());
        names.iter().for_each(|n| assert_eq!(read_path(&fs, &format!("\\{n}")).unwrap(), data(n), "{n}"));
        assert_eq!((listing(&fs, "\\").1, fs.read_only()), (true, Some(ReadOnly::MarkedDamaged)));
    }
}

/// Some characters do not count when a Mac compares names. A name that only has such ones is no name at all.
#[test]
fn a_name_that_counts_as_empty() {
    let fs = FileSystem::open_volume(MemDevice::new(image("journaled")), true).unwrap();
    for name in ["\u{200E}", "\u{FEFF}\u{202A}"] {
        assert!(matches!(fs.lookup(&w(&format!("\\{name}"))), Err(hfsplus::Error::NotFound)));
        assert!(fs.create(&w(&format!("\\{name}")), false, &Basics::default()).is_err());
    }
    fs.put("\\still writable", b"x");
    assert_eq!(fs.read_only(), None);
}

/// Something says that it was in the folder for lost ones.
#[test]
fn lost_and_found_is_not_in_itself() {
    let dev = MemDevice::new(image("journaled"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    (0..10).for_each(|i| fs.put(&format!("\\{i}.txt"), b"x"));
    let id = fs.lookup(&w("\\3.txt")).unwrap().id as u32;
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let c = Catalog::of(&disk);
    let file = (1..c.places.len()).find_map(|n| c.files(&disk, n).into_iter().find(|f| f.1 == "3.txt").map(|f| (n, f.2))).unwrap();
    disk[c.places[file.0]..][file.1].fill(0);
    // Its second record: length of the key, number, length of the name, kind, nothing, and the folder.
    let head = [&6u16.to_be_bytes()[..], &id.to_be_bytes(), &[0, 0, 0, 4, 0, 0]].concat();
    let find = |&at: &usize| disk[at..at + c.node].windows(head.len()).position(|b| b == head).map(|i| at + i + head.len());
    let at = c.places.iter().find_map(find).unwrap();
    disk[at..at + 4].copy_from_slice(&12u32.to_be_bytes());
    let fs = FileSystem::open_volume(MemDevice::new(disk), false).unwrap();
    let now = look(&fs, true);
    assert!(!now.items.keys().any(|p| p.contains("Folder 12")), "{:?}", now.items.keys());
    assert_eq!(fs.read_only(), Some(ReadOnly::ListDamaged));
}

/// The leaves of the old format are a chain, and nothing else says where the files are.
#[test]
fn a_wrong_chain_in_old_hfs() {
    let disk = Arc::new(image("old"));
    let before = all(&FileSystem::open_volume(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let (h, bs) = (&disk[1024..], number(&disk, 1024 + 20, 4));
    let pieces = [150, 154, 158].map(|at| (number(h, at, 2), number(h, at + 2, 2)));
    let blocks = pieces.into_iter().flat_map(|(start, count)| start..start + count);
    let places: Vec<usize> = blocks.flat_map(|b| (0..bs / 512).map(move |i| number(h, 28, 2) * 512 + b * bs + i * 512)).collect();
    let next = |n: &usize| Some(number(&disk, places[*n], 4)).filter(|&n| n != 0);
    let chain: Vec<usize> = std::iter::successors(Some(number(&disk, places[0] + 24, 4)), next).collect();
    assert!(chain.len() > 40);
    let is_same = |what: &str, at: usize, new: usize| {
        let place = (at..at + 4, Some((new as u32).to_be_bytes().to_vec()));
        let fs = FileSystem::open_volume(Arc::new(Broken { disk: disk.clone(), places: vec![place] }), false).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(compare_by_path(what, &before, &fs), before.files.len(), "{what}");
        assert_eq!(all(&fs).items.len(), before.items.len(), "{what}");
        assert_eq!(fs.read_only(), Some(ReadOnly::OldDamaged), "{what}");
    };
    for i in 0..chain.len() {
        let (other, node) = (chain[(i + 3) % chain.len()], places[chain[i]]);
        if i + 1 < chain.len() {
            is_same(&format!("leaf {i} is the last one"), node, 0);
            is_same(&format!("leaf {i} leads to the wrong one"), node, other);
            is_same(&format!("leaf {i} is the last one in the head"), places[0] + 28, chain[i]);
        }
        if i > 0 {
            is_same(&format!("leaf {i} is behind the wrong one"), node + 4, other);
            is_same(&format!("leaf {i} is the first one in the head"), places[0] + 24, chain[i]);
        }
    }
    // One piece of the list is not known any more, but everything in the others is.
    let place = (1024 + 158..1024 + 162, Some(vec![0; 4]));
    let fs = FileSystem::open_volume(Arc::new(Broken { disk: disk.clone(), places: vec![place] }), false).unwrap();
    let count = compare_by_path("without the third piece", &before, &fs);
    assert!(count > before.files.len() / 2 && count < before.files.len(), "{count} of {}", before.files.len());
    assert_eq!(fs.read_only(), Some(ReadOnly::OldDamaged));
}

/// A volume as a Mac writes it: files have several additional attributes, and some of those are in different leaves.
fn with_attributes(folders: usize, files: usize, numbers: u64) -> Arc<Vec<u8>> {
    let mut v = support::apfs::Volume::new("Mac");
    v.numbers = numbers;
    for d in 0..folders {
        v.folder(&format!("/d{d}"));
        for i in 0..files {
            let path = format!("/d{d}/file {i}");
            let f = v.file(&path, path.as_bytes());
            f.attributes.push(("com.apple.quarantine", vec![b'q'; 57], false));
            f.attributes.push(("com.apple.metadata:kMDItemWhereFroms", vec![b'w'; 150 + i % 60], false));
            f.attributes.push(("com.apple.lastuseddate#PS", vec![b'l'; 16], false));
        }
    }
    Arc::new(support::apfs::Container::with(20_000, vec![v]).disk)
}

/// All leaves are good, but some of the nodes above them are lost. Then nothing is missing.
#[test]
fn only_the_way_to_the_files_is_lost() {
    for numbers in [0, 0x0800_0000_0000_0000] {
        let disk = with_attributes(20, 100, numbers);
        let nodes = apfs_nodes(&disk);
        let above: Vec<&ApfsNode> = nodes.iter().filter(|n| !n.is_map && n.level > 0).collect();
        assert!(above.len() > 2);
        // One after the other, and then all of them.
        for_all(above.len() + 1, |i| {
            let lost = if i < above.len() { &above[i..=i] } else { &above[..] };
            let places: Vec<Range<usize>> = lost.iter().map(|n| n.block * SIZE..(n.block + 1) * SIZE).collect();
            let fs = open_apfs(broken(&disk, &places, How::Garbage, &mut Rng(1)), false).unwrap();
            look(&fs, false);
            for path in (0..20).flat_map(|d| (0..100).map(move |i| format!("\\d{d}\\file {i}"))) {
                let data = read_path(&fs, &path).unwrap_or_else(|e| panic!("{i}, {path}: {e}"));
                assert_eq!(data, path.replace('\\', "/").as_bytes());
            }
            assert_eq!(listing(&fs, "\\").0.len(), 20);
        });
    }
}

/// On a system volume that belongs together with a data volume, all numbers are larger, and also that of the top folder.
#[test]
fn lost_folders_on_a_system_volume() {
    for numbers in [0, 0x0800_0000_0000_0000] {
        let disk = with_attributes(4, 150, numbers);
        let nodes = apfs_nodes(&disk);
        let id = |fs: &FileSystem| fs.lookup(&w("\\d2")).unwrap().id;
        let folder = id(&open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).unwrap());
        // The root, and every leaf that knows something about the folder itself, but not the ones with what is in it.
        let is_about = |n: &&ApfsNode| {
            let b = &disk[n.block * SIZE..][..SIZE];
            let table = 56 + little(b, 40, 2) as usize;
            let keys = table + little(b, 42, 2) as usize;
            (0..little(b, 36, 4) as usize).any(|i| {
                let key = little(b, keys + little(b, table + i * 8, 2) as usize, 8);
                let end = if n.is_root { SIZE - 40 } else { SIZE };
                let value = end - little(b, table + i * 8 + 4, 2) as usize;
                key == folder | 3 << 60 || key >> 60 == 9 && little(b, value, 8) == folder
            })
        };
        let lost = nodes.iter().filter(|n| !n.is_map).filter(|n| n.is_root || n.level == 0 && is_about(n));
        let places: Vec<Range<usize>> = lost.map(|n| n.block * SIZE..(n.block + 1) * SIZE).collect();
        let fs = open_apfs(broken(&disk, &places, How::Zeros, &mut Rng(1)), false).unwrap();
        look(&fs, false);
        // Something about the first folder is in the same leaves.
        assert_eq!(listing(&fs, "\\").0, ["d1", "d3", "lost+found"]);
        let (names, _) = listing(&fs, &format!("\\lost+found\\Folder {folder}"));
        assert!(names.len() > 100, "{} files", names.len());
    }
}

/// How often the places are read that a disk cannot read. Every time can take many seconds.
struct Counting {
    disk: Broken,
    tries: Mutex<HashMap<usize, usize>>,
}

impl BlockDevice for Counting {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let all = offset as usize..offset as usize + buf.len();
        for (p, _) in self.disk.places.iter().filter(|(p, _)| p.start < all.end && all.start < p.end) {
            *self.tries.lock().unwrap().entry(p.start).or_default() += 1;
        }
        self.disk.read_at(offset, buf)
    }
}

#[test]
fn bad_places_are_not_tried_again_and_again() {
    let hfs = hfs_disk("large nodes");
    let c = Catalog::of(&hfs);
    let node = (1..c.places.len()).filter(|&n| c.files(&hfs, n).len() > 5).nth(8).unwrap();
    let mut v = support::apfs::Volume::new("Mac");
    (0..60).for_each(|i| _ = v.folder(&format!("/d{i}")));
    (0..9000).for_each(|i| _ = v.file(&format!("/d{}/file {i}", i % 60), b"x"));
    let apfs = Arc::new(support::apfs::Container::with(40_000, vec![v]).disk);
    let nodes = apfs_nodes(&apfs);
    let block = |f: &dyn Fn(&&ApfsNode) -> bool| nodes.iter().filter(f).map(|n| n.block * SIZE..(n.block + 1) * SIZE).nth(1).unwrap();
    // A leaf of the map leads to more than a hundred leaves with files.
    let (map, leaf) = (block(&|n| n.is_map && n.level == 0 && !n.is_root), block(&|n| !n.is_map && n.level == 0));
    for (what, disk, place, most) in [("HFS+", &hfs, c.places[node]..c.places[node] + c.node, 8), ("map", &apfs, map, 8), ("leaf", &apfs, leaf, 8)] {
        let dev = Arc::new(Counting { disk: Broken { disk: disk.clone(), places: vec![(place, None)] }, tries: Mutex::default() });
        let fs = if what == "HFS+" { FileSystem::open_volume(dev.clone(), false) } else { open_apfs(dev.clone(), false) }.unwrap();
        look(&fs, false);
        let tries = dev.tries.lock().unwrap().values().sum::<usize>();
        println!("{what}: {tries} times");
        assert!(tries <= most, "{what}: {tries} times");
        assert_eq!(fs.read_only(), Some(ReadOnly::ListDamaged));
    }
}

/// An entry in the map of all objects has no value.
#[test]
fn an_impossible_entry_in_the_map() {
    let mut v = support::apfs::Volume::new("Mac");
    (0..300).for_each(|i| _ = v.file(&format!("/file {i}"), b"x"));
    let disk = support::apfs::Container::with(3000, vec![v]).disk;
    let nodes = apfs_nodes(&disk);
    let map = nodes.iter().filter(|n| n.is_map && n.level == 0).max_by_key(|n| n.owners.len()).unwrap();
    for entry in 0..map.owners.len() {
        let mut disk = disk.to_vec();
        let b = &mut disk[map.block * SIZE..][..SIZE];
        b[56 + entry * 4 + 2..56 + entry * 4 + 4].copy_from_slice(&[0xFF, 0xFF]);
        support::apfs::seal(b);
        // Whatever comes of it, nothing may crash.
        if let Ok(fs) = open_apfs(MemDevice::new(disk), false) {
            look(&fs, false);
        }
    }
}

/// A disk that does not answer to some of the reads, counted from a certain moment on.
struct Hiccups {
    disk: Arc<MemDevice>,
    count: AtomicI64,
    /// The first ones of two reads in a row that fail.
    fails: [i64; 2],
}

impl BlockDevice for Hiccups {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        let has_answer = !self.fails.iter().any(|f| (*f..f + 2).contains(&n));
        if has_answer { self.disk.read_at(offset, buf) } else { Err(io::Error::other("no answer")) }
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.disk.write_at(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.disk.flush()
    }
}

/// Two short moments without an answer, the second one in the middle of the search. That is no damage.
#[test]
fn a_disk_with_hiccups() {
    let disks = [hfs_disk("journaled"), apfs_disk(volume("Mac"))];
    let before = all(&FileSystem::open_volume(broken(&disks[0], &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let folder = before.items.keys().find(|p| p.ends_with("\\Large")).unwrap();
    let failed = AtomicUsize::new(0);
    for_all(2 * 2 * 60, |i| {
        let (is_apfs, write, second) = (i % 2 == 1, i / 2 % 2 == 1, 2 + i as i64 / 4);
        let disk = MemDevice::new(disks[i % 2].to_vec());
        let dev = Arc::new(Hiccups { disk, count: AtomicI64::new(i64::MIN / 2), fails: [0, second] });
        let fs = if is_apfs { open_apfs(dev.clone(), write) } else { FileSystem::open_volume(dev.clone(), write) }.unwrap();
        let state = fs.read_only();
        dev.count.store(0, Ordering::Relaxed);
        let list = || fs.open(&w(folder)).and_then(|(h, _)| fs.list(&h));
        failed.fetch_add(usize::from(list().is_err()), Ordering::Relaxed);
        dev.count.store(i64::MIN / 2, Ordering::Relaxed);
        let now = list().unwrap();
        let what = format!("APFS {is_apfs}, writing {write}, the second time after {second} reads");
        assert_eq!((now.entries.len(), now.is_whole, fs.read_only()), (150, true, state), "{what}");
    });
    println!("{} times, the folder could not be opened at first", failed.into_inner());
}

/// A disk that tries for a while before it gives up on a bad place, as real ones do.
struct Trying {
    disk: Arc<MemDevice>,
    bad: Range<u64>,
    pause: Duration,
    /// It has begun with that.
    is_trying: AtomicBool,
}

impl BlockDevice for Trying {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset < self.bad.end && self.bad.start < offset + buf.len() as u64 {
            self.is_trying.store(true, Ordering::Relaxed);
            std::thread::sleep(self.pause);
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

/// Both formats with a leaf that cannot be read, and the folder in which that shows.
fn disks_with_a_bad_leaf() -> [(Arc<Vec<u8>>, Range<u64>, String); 2] {
    let (hfs, apfs) = (hfs_disk("journaled"), apfs_disk(volume("Mac")));
    let c = Catalog::of(&hfs);
    let node = (1..c.places.len()).filter(|&n| c.files(&hfs, n).iter().filter(|f| f.1.ends_with("of many")).count() > 5).nth(3).unwrap();
    let before = all(&open_apfs(broken(&apfs, &[], How::Zeros, &mut Rng(1)), false).unwrap());
    let large = before.items.keys().find(|p| p.ends_with("\\Large")).unwrap().clone();
    let nodes = apfs_nodes(&apfs);
    let is_newest = |n: &ApfsNode| !nodes.iter().any(|o| o.oid == n.oid && o.xid > n.xid && !o.is_map);
    let count = |n: &ApfsNode| n.owners.iter().filter(|o| before.files.get(o).is_some_and(|f| f.contains("of many"))).count();
    let mut leaves: Vec<&ApfsNode> = nodes.iter().filter(|n| !n.is_map && n.level == 0 && is_newest(n) && count(n) > 5).collect();
    leaves.sort_by_key(|n| n.owners.last().copied());
    let block = leaves[1].block;
    [
        (hfs, c.places[node] as u64..(c.places[node] + c.node) as u64, large.clone()),
        (apfs, (block * SIZE) as u64..((block + 1) * SIZE) as u64, large),
    ]
}

/// The search takes a while on a bad disk. Everybody who only reads, or who finishes a file, can go on meanwhile. What was
/// written before is safe at once, and only new files have to wait.
#[test]
fn others_go_on_during_the_search() {
    for (is_apfs, (disk, bad, large)) in disks_with_a_bad_leaf().into_iter().enumerate().map(|(i, d)| (i == 1, d)) {
        let mem = MemDevice::new(disk.to_vec());
        let dev = Arc::new(Trying { disk: mem.clone(), bad, pause: Duration::from_millis(700), is_trying: AtomicBool::new(false) });
        let fs = if is_apfs { open_apfs(dev.clone(), true) } else { FileSystem::open_volume(dev.clone(), true) }.unwrap();
        fs.put("\\before", b"written before");
        let left_open = fs.create(&w("\\open"), false, &Basics::default()).unwrap().0;
        let is_over = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let list = fs.list(&fs.at(&large)).unwrap();
                assert_eq!((list.entries.len(), fs.read_only()), (150, Some(ReadOnly::ListDamaged)));
                is_over.store(true, Ordering::Relaxed);
            });
            // The first attempt belongs to the program that wants to see the folder. Then the search begins.
            while fs.searching().is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
            // Somebody else who comes to the same place only has to wait for the result, and does not hold up the others.
            s.spawn(|| assert_eq!(fs.list(&fs.at(&large)).unwrap().entries.len(), 150));
            // What was written before is on the disk already.
            let copy = MemDevice::new(mem.snapshot());
            let copy = if is_apfs { open_apfs(copy, false) } else { FileSystem::open_volume(copy, false) }.unwrap();
            assert_eq!(copy.get("\\before"), b"written before");
            let created = s.spawn(|| fs.create(&w("\\new"), false, &Basics::default()).map(|_| is_over.load(Ordering::Relaxed)));
            let (mut steps, mut longest, mut len) = (0, Duration::ZERO, 0);
            while !is_over.load(Ordering::Relaxed) {
                let start = Instant::now();
                fs.read_only();
                fs.is_unfinished();
                fs.lookup(&w("\\before")).unwrap();
                fs.list(&fs.at("\\")).unwrap();
                fs.write(&left_open, Some(len as u64), &contents_with("open", len + 1000)[len..], false).unwrap();
                (steps, len) = (steps + 1, len + 1000);
                longest = longest.max(start.elapsed());
                std::thread::sleep(Duration::from_millis(2));
            }
            println!("APFS {is_apfs}: {steps} steps during the search, the longest one took {longest:?}");
            // The second one who came to the bad place can have tried it once.
            assert!(steps > 50 && longest < Duration::from_millis(1100));
            // It had to wait, and then it was too late.
            assert!(matches!(created.join().unwrap(), Err(hfsplus::Error::ReadOnly)));
            assert_eq!(read_path(&fs, "\\open").unwrap(), contents_with("open", len));
        });
        fs.close(left_open).unwrap();
        fs.unmount().unwrap();
        drop(fs);
        let again = if is_apfs { open_apfs(mem, false) } else { FileSystem::open_volume(mem, false) }.unwrap();
        let len = again.lookup(&w("\\open")).unwrap().size as usize;
        assert!(len > 50_000 && read_path(&again, "\\open").unwrap() == contents_with("open", len));
    }
}

/// Several programs copy files to the volume while others look around on it. Every copy that was successful is right.
#[test]
fn many_programs_at_once_on_a_broken_volume() {
    let disks = disks_with_a_bad_leaf();
    let (copied, refused) = (AtomicUsize::new(0), AtomicUsize::new(0));
    for run in 0..runs(12).end as usize {
        let is_apfs = run % 2 == 1;
        let (disk, bad, large) = &disks[run % 2];
        let mem = MemDevice::new(disk.to_vec());
        let pause = Duration::from_millis([0, 20, 60][run / 2 % 3]);
        let dev = Arc::new(Trying { disk: mem.clone(), bad: bad.clone(), pause, is_trying: AtomicBool::new(false) });
        let fs = if is_apfs { open_apfs(dev.clone(), true) } else { FileSystem::open_volume(dev.clone(), true) }.unwrap();
        let done: Mutex<Vec<(String, usize)>> = Mutex::default();
        let is_over = AtomicBool::new(false);
        let copy = |path: &str, len: usize| -> hfsplus::Result<()> {
            let (h, _) = fs.create(&w(path), false, &Basics::default())?;
            // As Windows does it: first the size, then the contents, and the date.
            let written = fs.set_size(&h, len as u64).and_then(|_| {
                contents_with(path, len).chunks(9000).enumerate().try_for_each(|(i, c)| fs.write(&h, Some(i as u64 * 9000), c, true).map(|_| ()))
            });
            let dated = fs.set_basics(&h, &Basics { modified: Some(126_227_808_000_000_000), ..Basics::default() }).map(|_| ());
            written.and(dated).and(fs.close(h))
        };
        std::thread::scope(|s| {
            for thread in 0..3 {
                let (fs, copy, done, copied, refused, is_over) = (&fs, &copy, &done, &copied, &refused, &is_over);
                s.spawn(move || {
                    let mut rng = Rng(run as u64 * 100 + thread + 1);
                    for i in 0.. {
                        let (path, len) = (format!("\\copy {thread} {i}"), rng.below(150_000));
                        match copy(&path, len) {
                            Ok(()) => {
                                copied.fetch_add(1, Ordering::Relaxed);
                                done.lock().unwrap().push((path, len));
                            }
                            Err(hfsplus::Error::ReadOnly) => {
                                refused.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            // A fast computer can fill the volume before the search is over. Then there is less left than all three may want.
                            Err(hfsplus::Error::NoSpace) if fs.volume_info().unwrap().free < 3 * 150_000 => std::thread::sleep(Duration::from_millis(5)),
                            Err(e) => panic!("run {run}: {path}: {e}"),
                        }
                    }
                    is_over.store(true, Ordering::Relaxed);
                });
            }
            for thread in 0..3 {
                let (fs, is_over, large) = (&fs, &is_over, &large);
                s.spawn(move || {
                    std::thread::sleep(Duration::from_millis(30));
                    // Two of them come to the damaged folder at the same time.
                    let list = |path: &str| fs.open(&w(path)).and_then(|(h, _)| { let l = fs.list(&h); fs.close(h)?; l });
                    if thread < 2 {
                        assert_eq!(list(large).unwrap_or_else(|e| panic!("run {run}: {e}")).entries.len(), 150);
                    }
                    while !is_over.load(Ordering::Relaxed) {
                        list("\\").unwrap_or_else(|e| panic!("run {run}: {e}"));
                        let _ = fs.flush(None);
                    }
                });
            }
        });
        assert_eq!(fs.read_only(), Some(ReadOnly::ListDamaged), "run {run}");
        let is_right = |fs: &FileSystem, state: &str| {
            for (path, len) in done.lock().unwrap().iter() {
                let now = read_path(fs, path).unwrap_or_else(|e| panic!("run {run}, {state}: {path}: {e}"));
                assert!(now == contents_with(path, *len), "run {run}, {state}: {path} has {} bytes instead of {len}", now.len());
            }
        };
        is_right(&fs, "at the end");
        fs.unmount().unwrap();
        drop(fs);
        is_right(&if is_apfs { open_apfs(mem, false) } else { FileSystem::open_volume(mem, false) }.unwrap(), "afterwards");
    }
    println!("{} copies, {} were refused", copied.into_inner(), refused.into_inner());
}

/// A folder with many links to files whose descriptions cannot be read. Nobody has to wait for every single one of them.
#[test]
fn many_links_to_a_bad_place() {
    let dev = MemDevice::new(image("journaled"));
    let fs = FileSystem::open_volume(dev.clone(), true).unwrap();
    fs.mkdir("\\Links");
    fs.mkdir("\\Ziele");
    for i in 0..60 {
        fs.put(&format!("\\Links\\{i:02}"), format!("../Ziele/{i:02}").as_bytes());
        fs.put(&format!("\\Ziele\\{i:02}"), &[b'x'; 1000]);
    }
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let c = Catalog::of(&disk);
    let files: Vec<_> = (1..c.places.len()).flat_map(|n| c.files(&disk, n).into_iter().map(move |f| (n, f))).filter(|(_, f)| f.1.len() == 2).collect();
    let numbers: BTreeSet<usize> = files.iter().map(|(_, f)| f.0).collect();
    let (links, targets) = (*numbers.first().unwrap(), *numbers.last().unwrap());
    for (n, (_, _, r)) in files.iter().filter(|(_, f)| f.0 == links) {
        // The mode says that it is a link.
        let mode = c.places[*n] + r.start + 8 + 4 + 42;
        disk[mode..mode + 2].copy_from_slice(&0o120_755u16.to_be_bytes());
    }
    let bad = files.iter().filter(|(_, f)| f.0 == targets).map(|(n, _)| *n).nth(30).unwrap();
    assert!(files.iter().all(|(n, f)| f.0 != links || *n != bad), "the links themselves are good");
    let place = c.places[bad]..c.places[bad] + c.node;
    let dev = Arc::new(Counting { disk: Broken { disk: Arc::new(disk), places: vec![(place, None)] }, tries: Mutex::default() });
    let fs = FileSystem::open_volume(dev.clone(), false).unwrap();
    let list = fs.list(&fs.at("\\Links")).unwrap();
    let (right, all) = (list.entries.iter().filter(|e| e.info.size == 1000).count(), list.entries.len());
    assert!(all == 60 && right > 30 && right < 60, "{right} of {all}");
    let tries = dev.tries.lock().unwrap().values().sum::<usize>();
    assert!(tries <= 8, "{tries} times");
}

/// The last record in a leaf has lost its end. If that shows in any way, the file must not look as if it was empty.
#[test]
fn a_file_without_the_end_of_its_description() {
    let disk = hfs_disk("journaled");
    let c = Catalog::of(&disk);
    let (mut without_mode, mut without_date) = (0, 0);
    for n in 1..c.places.len() {
        let Some((folder, name, r)) = c.files(&disk, n).pop() else { continue };
        let leaf = c.places[n];
        let count = number(&disk, leaf + 10, 2);
        if r.end != number(&disk, leaf + c.node - 2 * (count + 1), 2) {
            continue;
        }
        let data = r.start + 8 + 2 * w(&name).len();
        let cut = (data / 512 + 1) * 512;
        // A Mac also notes when a file was added to its folder, and says so.
        for has_date in [false, true] {
            let mut disk = disk.to_vec();
            if has_date {
                disk[leaf + data + 3] |= 0x80;
                disk[leaf + data + 68..leaf + data + 72].copy_from_slice(&3_800_000_000u32.to_be_bytes());
            }
            // The end of what tells something: the mode, or this date.
            let shows = cut < r.end && cut > data + 12 && cut < data + if has_date { 72 } else { 44 };
            if !shows {
                continue;
            }
            *if has_date { &mut without_date } else { &mut without_mode } += 1;
            disk[leaf + cut..leaf + cut + 512].fill(0);
            let fs = FileSystem::open_volume(MemDevice::new(disk), false).unwrap();
            look(&fs, false);
            let what = format!("node {n}, folder {folder}, {name}, cut at {} of its data, date {has_date}", cut - data);
            assert_eq!(fs.read_only(), Some(ReadOnly::ListDamaged), "{what}");
            let now = all(&fs);
            let shown = s(&hfsplus::names::to_windows(&w(&name)));
            let seen = now.items.iter().find(|(p, _)| p.rsplit('\\').next() == Some(&shown)).map(|(_, s)| s);
            assert!(matches!(seen, Some(Seen::Unreadable)), "{what}: {seen:?}");
        }
    }
    println!("{without_mode} without a mode, {without_date} without a date");
    assert!(without_mode > 1 && without_date > 3);
}
