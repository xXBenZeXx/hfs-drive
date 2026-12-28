//! Large files can lie on the disk in hundreds of pieces. Where they are is in a list of its own, and here that list is broken.
//! Every part of a file whose place is still known has to be there. The others lead to an error, and never to anything else.
mod support;
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::BlockDevice;
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use support::blank::{SIZE, Wanted, blank, volume};
use support::damage::Failing;
use support::work::volume_in;
use support::*;

const BLOCK: usize = 4096;
/// Files that grow in turns, one block at a time. So nearly every block is a piece of its own.
const FILES: usize = 14;

fn path(file: usize) -> String {
    format!("\\file {file:02}")
}

/// Every block says where it belongs.
fn block_of(file: usize, block: usize) -> Vec<u8> {
    format!("block {block} of {}\n", path(file)).bytes().cycle().take(BLOCK).collect()
}

fn grow(fs: &FileSystem, blocks: Range<usize>) {
    for block in blocks {
        for file in 0..FILES {
            let name = w(&path(file));
            let h = fs.open(&name).or_else(|_| fs.create(&name, false, &Basics::default())).unwrap().0;
            fs.write(&h, None, &block_of(file, block), false).unwrap();
            fs.close(h).unwrap();
        }
    }
}

/// A disk on which some places are different, or cannot be read. All of them share the rest.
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

#[derive(Clone, Copy, Debug)]
enum How {
    Unreadable,
    Zeros,
    Garbage,
}
const ALL: [How; 3] = [How::Unreadable, How::Zeros, How::Garbage];

fn broken(disk: &Arc<Vec<u8>>, places: &[Range<usize>], how: How, rng: &mut Rng) -> Arc<dyn BlockDevice> {
    let mut new = |p: &Range<usize>| match how {
        How::Unreadable => None,
        How::Zeros => Some(vec![0; p.len()]),
        How::Garbage => Some(rng.bytes(p.len())),
    };
    Arc::new(Broken { disk: disk.clone(), places: places.iter().map(|p| (p.clone(), new(p))).collect() })
}

/// Reads all files block by block, and returns the blocks that cannot be read. Everything else has to be right.
fn missing(what: &str, fs: &FileSystem, blocks: usize) -> BTreeSet<(usize, usize)> {
    let mut out = BTreeSet::new();
    for file in 0..FILES {
        let (h, info) = fs.open(&w(&path(file))).unwrap_or_else(|e| panic!("{what}: {}: {e}", path(file)));
        assert_eq!(info.size, (blocks * BLOCK) as u64, "{what}");
        let mut buf = vec![0; BLOCK];
        for block in 0..blocks {
            match fs.read(&h, (block * BLOCK) as u64, &mut buf) {
                Ok(n) => assert!(n == BLOCK && buf == block_of(file, block), "{what}: wrong contents in block {block} of {}", path(file)),
                Err(hfsplus::Error::Corrupt(_)) => _ = out.insert((file, block)),
                Err(e) => panic!("{what}: block {block} of {}: {e}", path(file)),
            }
        }
        fs.close(h).unwrap();
    }
    out
}

fn number(b: &[u8], at: usize, len: usize) -> usize {
    b[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b))
}

/// The list of pieces on an HFS+ volume, looked at without the help of the program.
struct List {
    node: usize,
    /// Where the nodes are, and which of them are leaves.
    places: Vec<usize>,
    leaves: Vec<usize>,
}

impl List {
    fn of(disk: &[u8]) -> List {
        let (block, fork) = (number(disk, 1024 + 40, 4), 1024 + 192);
        let runs = (0..8).map(|i| (number(disk, fork + 16 + 8 * i, 4), number(disk, fork + 20 + 8 * i, 4)));
        let blocks: Vec<usize> = runs.flat_map(|(start, count)| start..start + count).collect();
        let (node, total) = (number(disk, blocks[0] * block + 32, 2), number(disk, blocks[0] * block + 36, 4));
        let places: Vec<usize> = (0..total).map(|n| blocks[n * node / block] * block + n * node % block).collect();
        let is_leaf = |n: &usize| disk[places[*n] + 8] == 0xFF && number(disk, places[*n] + 10, 2) > 0;
        let leaves = (0..total).filter(is_leaf).collect();
        List { node, places, leaves }
    }
    fn place(&self, n: usize) -> Range<usize> {
        self.places[n]..self.places[n] + self.node
    }
    fn is_empty(&self, disk: &[u8], n: usize) -> bool {
        disk[self.place(n)].iter().all(|&b| b == 0)
    }
    /// What the entries of a leaf are about: a file, the first block and how many follow.
    fn entries(&self, disk: &[u8], n: usize) -> Vec<(u64, usize, usize)> {
        let b = &disk[self.place(n)];
        let at = |i: usize| 14 + 76 * i;
        let blocks = |i: usize| (0..8).map(|k| number(b, at(i) + 12 + 8 * k + 4, 4)).sum();
        (0..number(b, 10, 2)).map(|i| (number(b, at(i) + 4, 4) as u64, number(b, at(i) + 8, 4), blocks(i))).collect()
    }
}

/// Which blocks of the files have their places in a leaf.
fn blocks_in(fs: &FileSystem, entries: &[(u64, usize, usize)]) -> BTreeSet<(usize, usize)> {
    let numbers: BTreeMap<u64, usize> = (0..FILES).map(|f| (fs.lookup(&w(&path(f))).unwrap().id, f)).collect();
    entries.iter().filter_map(|(id, at, n)| Some((*numbers.get(id)?, at, n))).flat_map(|(f, at, n)| (*at..at + n).map(move |b| (f, b))).collect()
}

fn open(dev: Arc<dyn BlockDevice>, write: bool) -> FileSystem {
    FileSystem::open_volume(dev, write).unwrap()
}

const BLOCKS: usize = 200;
const READ: Option<ReadOnly> = Some(ReadOnly::Requested);
const LIST: Option<ReadOnly> = Some(ReadOnly::ListDamaged);
const WAY: Option<ReadOnly> = Some(ReadOnly::MarkedDamaged);

fn in_pieces(name: &str) -> Arc<Vec<u8>> {
    let dev = MemDevice::new(image(name));
    let fs = open(dev.clone(), true);
    for part in 0..BLOCKS / 10 {
        grow(&fs, part * 10..part * 10 + 10);
        if name == "growing" {
            // Then the list of files grows between them, and is in many pieces as well.
            (0..120).for_each(|i| fs.put(&format!("\\{part} {i} with a rather long name so that the list of files grows"), b""));
        }
    }
    fs.unmount().unwrap();
    Arc::new(dev.snapshot())
}

/// Every single part of the list is broken once.
#[test]
fn every_part_of_the_list() {
    for name in ["journaled", "growing"] {
        let disk = in_pieces(name);
        let list = List::of(&disk);
        let healthy = open(broken(&disk, &[], How::Zeros, &mut Rng(1)), false);
        assert!(missing(name, &healthy, BLOCKS).is_empty() && healthy.read_only() == READ && list.leaves.len() > 5);
        let count = healthy.names("\\").len();
        let used: Vec<usize> = (0..list.places.len()).filter(|&n| !list.is_empty(&disk, n)).collect();
        for_all(used.len() * 3, |i| {
            let (n, how) = (used[i / 3], ALL[i % 3]);
            let what = format!("{name}, {how:?} instead of part {n}");
            let fs = open(broken(&disk, &[list.place(n)], how, &mut Rng(i as u64 + 1)), false);
            // The disk loses at least 4 KB at once, and that can be several nodes.
            let is_lost = |m: &&usize| **m == n || matches!(how, How::Unreadable) && list.places[**m] / BLOCK == list.places[n] / BLOCK;
            let entries: Vec<_> = list.leaves.iter().filter(is_lost).flat_map(|&m| list.entries(&disk, m)).collect();
            // The list of files has the number 4.
            let is_blind = entries.iter().any(|e| e.0 == 4);
            if !is_blind {
                assert_eq!(fs.names("\\").len(), count, "{what}");
                let lost = missing(&what, &fs, BLOCKS);
                assert_eq!(lost, blocks_in(&healthy, &entries), "{what}");
                assert_eq!(fs.read_only(), if entries.is_empty() { WAY } else { LIST }, "{what}");
                return;
            }
            // Now nobody knows where parts of the list of files are. What is in the others still counts.
            let (h, _) = fs.open(&w("\\")).unwrap();
            let all = fs.list(&h).unwrap();
            fs.close(h).unwrap();
            assert!(!all.is_whole && all.entries.len() > 100 && fs.read_only() == LIST, "{what}: {} items", all.entries.len());
        });
        println!("{name}: {} parts, {} of them leaves", used.len(), list.leaves.len());
    }
}

/// Only a part of a node is different, and the disk does not say so.
#[test]
fn every_sector_of_the_list() {
    let disk = in_pieces("journaled");
    let list = List::of(&disk);
    let healthy = open(broken(&disk, &[], How::Zeros, &mut Rng(1)), false);
    let sectors: Vec<(usize, usize)> = list.leaves.iter().flat_map(|&n| (0..list.node / 512).map(move |i| (n, i))).collect();
    let (kept, all) = (AtomicUsize::new(0), AtomicUsize::new(0));
    for_all(sectors.len() * 3, |i| {
        let ((n, sector), how) = (sectors[i / 3], ALL[i % 3]);
        let at = list.places[n] + sector * 512;
        let what = format!("{how:?} in sector {sector} of leaf {n}");
        let fs = open(broken(&disk, std::slice::from_ref(&(at..at + 512)), how, &mut Rng(i as u64 + 1)), false);
        let lost = missing(&what, &fs, BLOCKS);
        let there = blocks_in(&healthy, &list.entries(&disk, n));
        assert!(lost.is_subset(&there), "{what}: more is missing than there was in this leaf");
        // Such garbage could be the places of pieces. Most of the right ones are a single block as well, and only the entries
        // that begin in the same sector show that something is wrong.
        let entries = 0..number(&disk, list.places[n] + 10, 2);
        let has_starts = entries.clone().any(|e| (14 + 76 * e) / 512 == sector);
        for longest in [5000, 1].into_iter().filter(|&l| matches!(how, How::Garbage) && (l > 1 || has_starts)) {
            let mut rng = Rng(i as u64 + 100);
            let (mut data, mut leaf) = (disk.to_vec(), rng.bytes(list.node));
            for b in leaf[14..].chunks_exact_mut(76).flat_map(|entry| entry[12..].chunks_exact_mut(8)) {
                b[..4].copy_from_slice(&(rng.below(10_000) as u32).to_be_bytes());
                b[4..].copy_from_slice(&(1 + rng.below(longest) as u32).to_be_bytes());
            }
            data[at..at + 512].copy_from_slice(&leaf[sector * 512..][..512]);
            let what = format!("possible pieces in sector {sector} of leaf {n}, up to {longest}");
            assert!(missing(&what, &open(MemDevice::new(data), false), BLOCKS).is_subset(&there));
        }
        if matches!(how, How::Garbage) && has_starts {
            // All lengths are still right, but the places are others.
            let mut leaf = disk[list.place(n)].to_vec();
            for at in entries.map(|e| 14 + 76 * e) {
                (at + 12..at + 76).step_by(8).filter(|p| number(&disk, list.places[n] + p + 4, 4) > 0).for_each(|p| leaf[p + 3] ^= 1);
                leaf[at] = 0x77;
            }
            let mut data = disk.to_vec();
            data[at..at + 512].copy_from_slice(&leaf[sector * 512..][..512]);
            let what = format!("other places in sector {sector} of leaf {n}");
            assert!(missing(&what, &open(MemDevice::new(data), false), BLOCKS).is_subset(&there));
        }
        if !lost.is_empty() {
            assert_eq!(fs.read_only(), LIST, "{what}");
        }
        if !matches!(how, How::Unreadable) {
            kept.fetch_add(there.len() - lost.len(), Ordering::Relaxed);
            all.fetch_add(there.len(), Ordering::Relaxed);
        }
    });
    let (kept, all) = (kept.into_inner(), all.into_inner());
    println!("{} sectors, {kept} of {all} blocks are still there if only one sector of their leaf is different", sectors.len());
    assert!(kept > all * 8 / 10);
}

/// The start of the list and the head of one of its parts are broken. All other parts still know that they belong together, but
/// without the start, only files of which nothing is missing count.
#[test]
fn every_head_without_the_start_of_the_list() {
    let disk = in_pieces("journaled");
    let list = List::of(&disk);
    let healthy = open(broken(&disk, &[], How::Zeros, &mut Rng(1)), false);
    for_all(list.leaves.len() * 3, |i| {
        let (n, how) = (list.leaves[i / 3], ALL[i % 3]);
        let what = format!("{how:?} in the head of leaf {n}");
        let places = [list.place(0), list.places[n]..list.places[n] + 512];
        let fs = open(broken(&disk, &places, how, &mut Rng(i as u64 + 1)), false);
        let there = blocks_in(&healthy, &list.entries(&disk, n));
        let lost = missing(&what, &fs, BLOCKS);
        let hit: BTreeSet<usize> = there.iter().map(|(file, _)| *file).collect();
        assert!(!lost.is_empty() && lost.iter().all(|(file, _)| hit.contains(file)), "{what}: {lost:?} instead of files {hit:?}");
        assert_eq!(fs.read_only(), LIST, "{what}");
    });
}

/// On some drives, a file claims to have more blocks than it has. All of its contents are there, so nothing is damaged, and it
/// can be changed and deleted like any other.
#[test]
fn a_file_that_claims_too_much() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    let right = [block_of(1, 1), block_of(1, 2)].concat();
    (0..3).for_each(|i| fs.put(&format!("\\odd {i}"), &right));
    fs.put("\\odd 2 fine", &right);
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let files = number(&disk, 1024 + 272 + 16, 4) * BLOCK;
    for i in 0..3 {
        let name: Vec<u8> = format!("odd {i}").encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect();
        let at = files + disk[files..files + 40 * BLOCK].windows(name.len()).position(|x| x == name).unwrap() + name.len() - 2;
        // The number of its blocks.
        assert_eq!(number(&disk, at + 88 + 12, 4), 2);
        disk[at + 88 + 15] = 7;
    }
    for write in [false, true] {
        let fs = open(MemDevice::new(disk.clone()), write);
        let state = fs.read_only();
        assert!((0..3).all(|i| fs.get(&format!("\\odd {i}")) == right));
        if write {
            fs.rm("\\odd 0");
            fs.put("\\odd 1", b"new");
            fs.put("\\another", &right);
        }
        assert_eq!(fs.read_only(), state, "{write}");
        fs.unmount().unwrap();
    }
    // The size can be wrong as well. First Aid corrects that, and a Mac uses such a drive without a word. What is there can be
    // read, the rest is an error, and nothing else on the drive has to do with it.
    for size in [2 * BLOCK + 100, 5 * BLOCK] {
        let at = files + disk[files..files + 40 * BLOCK].windows(10).position(|x| x == utf16("odd 2")).unwrap() + 10;
        disk[at + 88 + 4..at + 88 + 8].copy_from_slice(&(size as u32).to_be_bytes());
        for write in [false, true] {
            let fs = open(MemDevice::new(disk.clone()), write);
            let state = fs.read_only();
            let (h, info) = fs.open(&w("\\odd 2")).unwrap();
            let mut buf = vec![0; 2 * BLOCK];
            assert!(info.size as usize == size && fs.read(&h, 0, &mut buf).unwrap() == buf.len() && buf == right);
            assert!(matches!(fs.read(&h, 2 * BLOCK as u64, &mut buf), Err(hfsplus::Error::Corrupt(_))));
            fs.close(h).unwrap();
            assert_eq!(fs.read_only(), state, "{size}, {write}");
            if write {
                fs.put("\\new", b"new");
                fs.unmount().unwrap();
            }
        }
    }
    // The same if there are so many pieces that the last ones are in the list. First Aid calls that "Incorrect block count".
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    let both = [0, 1].map(|f| fs.create(&w(&path(f)), false, &Basics::default()).unwrap().0);
    for block in 0..20 {
        for (file, h) in both.iter().enumerate() {
            fs.set_size(h, ((block + 1) * BLOCK) as u64).unwrap();
            fs.write(h, Some((block * BLOCK) as u64), &block_of(file, block), false).unwrap();
        }
    }
    both.into_iter().for_each(|h| fs.close(h).unwrap());
    fs.unmount().unwrap();
    let mut many = dev.snapshot();
    let name = [utf16(&path(1)[1..]), vec![0, 2]].concat();
    let at = files + many[files..files + 40 * BLOCK].windows(name.len()).position(|x| x == name).unwrap() + name.len() - 2;
    assert_eq!(number(&many, at + 88 + 12, 4), 20);
    many[at + 88 + 15] = 19;
    let all: Vec<u8> = (0..20).flat_map(|b| block_of(1, b)).collect();
    for write in [false, true] {
        let dev = MemDevice::new(many.clone());
        let fs = open(dev.clone(), write);
        let state = fs.read_only();
        assert!(fs.get(&path(1)) == all && fs.read_only() == state, "{write}");
        if write {
            let h = fs.at(&path(1));
            fs.write(&h, None, &all, false).unwrap();
            fs.close(h).unwrap();
            fs.put("\\new", &[7; 30 * BLOCK]);
            assert!(fs.get(&path(1)) == [&all[..], &all].concat() && fs.get("\\new") == [7; 30 * BLOCK]);
            fs.unmount().unwrap();
            assert_eq!(fs.read_only(), None);
            // The next change has corrected it.
            fsck("a wrong number of blocks", dev.snapshot());
        }
    }
    // If the size is smaller as well, nobody knows whether the list is wrong or the file.
    many[at + 88 + 4..at + 88 + 8].copy_from_slice(&(19 * BLOCK as u32).to_be_bytes());
    let fs = open(MemDevice::new(many), true);
    let (h, mut buf) = (fs.at(&path(1)), vec![0; BLOCK]);
    assert!((0..16).all(|b| fs.read(&h, b * BLOCK as u64, &mut buf).is_ok() && buf == block_of(1, b as usize)));
    assert!((16..19).all(|b| fs.read(&h, b * BLOCK as u64, &mut buf).is_err()) && fs.read_only() == LIST);
    fs.close(h).unwrap();
    // But pieces outside of the volume are real damage.
    let at = files + disk[files..files + 40 * BLOCK].windows(10).position(|x| x == utf16("odd 1")).unwrap() + 10;
    disk[at + 88 + 16..at + 88 + 20].copy_from_slice(&0x00FF_FFFF_u32.to_be_bytes());
    let fs = open(MemDevice::new(disk), true);
    assert!(fs.open(&w("\\odd 1")).is_err() && fs.read_only() == LIST && fs.get("\\odd 2 fine") == right);
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// Several places at once, also in the list of files.
#[test]
fn many_places_in_the_lists() {
    for name in ["journaled", "growing"] {
        let disk = in_pieces(name);
        let list = List::of(&disk);
        let (block, fork) = (number(&disk, 1024 + 40, 4), 1024 + 272);
        let files = number(&disk, fork + 16, 4) * block..(number(&disk, fork + 16, 4) + 60) * block;
        for_all(runs(150).end as usize, |run| {
            let mut rng = Rng(run as u64 * 6007 + 5);
            let mut places: Vec<Range<usize>> = (0..1 + rng.below(8)).map(|_| list.place(rng.below(list.places.len().min(16)))).collect();
            if rng.below(3) == 0 {
                let at = files.start + rng.below(files.len() / BLOCK) * BLOCK;
                places.push(at..at + BLOCK);
            }
            let (how, what) = (ALL[run % 3], format!("{name}, run {run}"));
            let fs = open(broken(&disk, &places, how, &mut rng), rng.below(2) == 0);
            let mut buf = vec![0; BLOCK];
            for file in 0..FILES {
                let Ok((h, info)) = fs.open(&w(&path(file))) else { continue };
                for block in 0..info.size as usize / BLOCK {
                    let r = fs.read(&h, (block * BLOCK) as u64, &mut buf);
                    assert!(r.is_err() || buf == block_of(file, block), "{what}: wrong contents in block {block} of {}", path(file));
                }
                fs.close(h).unwrap();
            }
        });
    }
}

/// Without the start of the list, nobody knows which parts of it are in use. Old ones still lead to places that have long
/// belonged to other files.
#[test]
fn leftovers_of_an_older_list() {
    // With 12 pieces for each file, there is only one leaf.
    [BLOCKS, 12].into_iter().for_each(leftovers);
}

fn leftovers(blocks: usize) {
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    grow(&fs, 0..BLOCKS);
    fs.flush(None).unwrap();
    let old = dev.snapshot();
    // The same files get their contents once more, in other places. Their numbers stay the same.
    let empty = |f: usize| {
        let h = fs.at(&path(f));
        fs.set_size(&h, 0).unwrap();
        fs.close(h).unwrap();
    };
    (0..FILES).for_each(empty);
    fs.put("\\between", &[7; 3 * BLOCK]);
    grow(&fs, 0..blocks);
    fs.unmount().unwrap();
    let (new, before, now) = (dev.snapshot(), List::of(&old), List::of(&dev.snapshot()));
    let free: Vec<usize> = (1..now.places.len()).filter(|&n| now.is_empty(&new, n)).collect();
    let complete = AtomicUsize::new(0);
    for_all(runs(150).end as usize, |run| {
        let mut rng = Rng(run as u64 * 4001 + 7);
        let mut disk = new.clone();
        let mut from = before.leaves.clone();
        for &to in free.iter().take(rng.below(from.len()) + 1) {
            let n = from.swap_remove(rng.below(from.len()));
            disk[now.place(to)].copy_from_slice(&old[before.place(n)]);
            if from.is_empty() {
                break;
            }
        }
        let mut places = vec![now.place(0)];
        (0..rng.below(3)).for_each(|_| places.push(now.place(now.leaves[rng.below(now.leaves.len())])));
        let fs = open(broken(&Arc::new(disk), &places, ALL[run % 3], &mut rng), false);
        let lost = missing(&format!("run {run}, {blocks} blocks"), &fs, blocks);
        assert_ne!(fs.read_only(), READ);
        if places.len() == 1 && blocks == BLOCKS {
            // All of the right ones are there, and they are connected with each other.
            assert!(lost.is_empty(), "run {run}: {} blocks are missing", lost.len());
            complete.fetch_add(1, Ordering::Relaxed);
        }
    });
    assert!(complete.into_inner() > 20 || blocks < BLOCKS);
}

/// A drive was formatted again, and the start of the new list is lost. The old list behind it is complete, and it has entries for
/// files with the same numbers.
#[test]
fn a_list_from_before_formatting() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    grow(&fs, 0..BLOCKS);
    // Without the first files, the old list begins somewhere else, so the new one does not overwrite any part of it.
    fs.rm(&path(0));
    fs.rm(&path(1));
    fs.unmount().unwrap();
    let old = dev.snapshot();
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    grow(&fs, 0..1);
    fs.put("\\between", &[7; 3 * BLOCK]);
    grow(&fs, 1..12);
    fs.put("\\photo", &b"This is a photo. ".repeat(2_000_000));
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let (list, before) = (List::of(&disk), List::of(&old));
    assert!(list.leaves == [1] && before.is_empty(&old, 1) && before.leaves.len() > 5 && list.places == before.places);
    before.leaves.iter().for_each(|&n| disk[list.place(n)].copy_from_slice(&old[list.place(n)]));
    assert!(missing("in order", &open(MemDevice::new(disk.clone()), false), 12).is_empty());
    let disk = Arc::new(disk);
    for (lost, how) in [1, 2].into_iter().flat_map(|lost| ALL.map(|how| (lost, how))) {
        let places: Vec<Range<usize>> = (0..lost).map(|n| list.place(n)).collect();
        let fs = open(broken(&disk, &places, how, &mut Rng(5)), false);
        // Only the first eight pieces are in the list of files.
        let lost = missing(&format!("{how:?} instead of {lost} parts"), &fs, 12);
        assert!(lost.iter().all(|(_, block)| *block > 7) && fs.read_only() == LIST);
    }
}

/// The parts of the list that are not in use any more still have what was in them before, at their own places. Now the start of the
/// list and some others are lost, or the first ones in a row.
#[test]
fn former_parts_of_the_list() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    grow(&fs, 0..BLOCKS);
    fs.flush(None).unwrap();
    let old = dev.snapshot();
    (0..FILES).for_each(|f| _ = { let h = fs.at(&path(f)); fs.set_size(&h, 0).unwrap(); fs.close(h) });
    fs.put("\\between", &[7; 3 * BLOCK]);
    grow(&fs, 0..60);
    fs.unmount().unwrap();
    let mut disk = dev.snapshot();
    let (list, before) = (List::of(&disk), List::of(&old));
    let used: Vec<usize> = (1..list.places.len()).filter(|&n| !list.is_empty(&disk, n)).collect();
    let former: Vec<usize> = before.leaves.iter().copied().filter(|n| !used.contains(n)).collect();
    former.iter().for_each(|&n| disk[list.place(n)].copy_from_slice(&old[list.place(n)]));
    assert!(former.len() > 3 && list.leaves.len() > 2);
    let disk = Arc::new(disk);
    for_all(20 + runs(150).end as usize, |i| {
        let mut rng = Rng(i as u64 * 31 + 7);
        let mut lost: Vec<usize> = (0..if i < 20 { 0 } else { 1 + rng.below(4) }).map(|_| used[rng.below(used.len())]).collect();
        lost.extend(0..if i < 20 { i + 1 } else { 1 });
        let places: Vec<Range<usize>> = lost.iter().map(|&n| list.place(n)).collect();
        let fs = open(broken(&disk, &places, ALL[i % 3], &mut rng), false);
        missing(&format!("{:?} instead of {lost:?}", ALL[i % 3]), &fs, 60);
        assert_ne!(fs.read_only(), READ);
    });
}

/// One piece has a wrong length, and everything around it is in order. Then the places behind it are not right either.
#[test]
fn wrong_lengths() {
    let disk = in_pieces("journaled");
    let list = List::of(&disk);
    let counts = |&n: &usize| (0..number(&disk, list.places[n] + 10, 2)).flat_map(move |e| (0..8).map(move |i| (n, 14 + 76 * e + 12 + 8 * i + 4)));
    let all: Vec<(usize, usize)> = list.leaves.iter().flat_map(counts).filter(|(n, at)| number(&disk, list.places[*n] + at, 4) > 1).collect();
    for_all(all.len() * 2, |i| {
        let ((n, at), more) = (all[i / 2], i % 2 == 1);
        let mut data = disk.to_vec();
        let count = number(&data, list.places[n] + at, 4) as u32;
        let new = if more { count + 1 } else { count - 1 };
        data[list.places[n] + at..][..4].copy_from_slice(&new.to_be_bytes());
        let what = format!("leaf {n}, {new} blocks instead of {count} at {at}");
        let fs = open(MemDevice::new(data), false);
        let lost = missing(&what, &fs, BLOCKS);
        // The very last piece of a file can be longer than the file, and then nothing is missing.
        assert_eq!(fs.read_only(), if lost.is_empty() { READ } else { LIST }, "{what}");
    });
    assert!(all.len() > 30);
}

/// The last writes to one part of the list never arrived, so there is an earlier version of it. Whoever only reads must not get
/// worse contents than somebody who asks the list itself.
#[test]
fn an_earlier_version_of_one_part() {
    const COUNT: usize = 8;
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    // The list as it was from time to time.
    let all = List::of(&dev.snapshot());
    let mut versions: Vec<Vec<u8>> = Vec::new();
    let mut note = |fs: &FileSystem| {
        fs.flush(None).unwrap();
        let mut now = vec![0; all.places.len() * all.node];
        dev.read_at(all.places[0] as u64, &mut now).unwrap();
        versions.push(now);
    };
    // All of them grow in turns. Then some are saved again, a few blocks at a time.
    let block = |file: usize, block: usize, round: usize| block_of(file + 100 * round, block);
    let mut sizes = [(0, 0); COUNT];
    let mut rng = Rng(4711);
    let mut save = |fs: &FileSystem, files: &[usize], round: usize, step: usize, parts: usize| {
        let open_ones: Vec<_> = files.iter().map(|&f| fs.open(&w(&path(f))).or_else(|_| fs.create(&w(&path(f)), false, &Basics::default())).unwrap().0).collect();
        open_ones.iter().for_each(|h| _ = fs.set_size(h, 0).unwrap());
        for part in 0..parts {
            for (h, &file) in open_ones.iter().zip(files) {
                let data: Vec<u8> = (part * step..(part + 1) * step).flat_map(|b| block(file, b, round)).collect();
                fs.set_size(h, ((part + 1) * step * BLOCK) as u64).unwrap();
                fs.write(h, Some((part * step * BLOCK) as u64), &data, false).unwrap();
                sizes[file] = (round, (part + 1) * step);
            }
            if part % 30 == 9 {
                note(fs);
            }
        }
        open_ones.into_iter().for_each(|h| fs.close(h).unwrap());
    };
    save(&fs, &[0, 1, 2, 3, 4, 5, 6, 7], 0, 1, 150);
    for round in 1..9 {
        let one = rng.below(COUNT);
        save(&fs, &[one, (one + 1 + rng.below(COUNT - 1)) % COUNT], round, 1 + rng.below(3), 80);
    }
    fs.unmount().unwrap();
    let disk = dev.snapshot();
    let list = List::of(&disk);
    let of = |v: &[u8], n: usize| v[n * all.node..(n + 1) * all.node].to_vec();
    let mut cases: Vec<(usize, Vec<u8>)> = versions.iter().flat_map(|v| list.leaves.iter().map(move |&n| (n, of(v, n)))).collect();
    cases.retain(|(n, v)| v[8] == 0xFF && *v != disk[list.place(*n)]);
    cases.sort();
    cases.dedup();
    // How many blocks of each file are wrong without an error, after everybody knows that something is wrong.
    let look = |data: Vec<u8>, write: bool| {
        let fs = open(MemDevice::new(data), write);
        (0..COUNT).for_each(|f| fs.open(&w(&path(f))).into_iter().for_each(|(h, _)| fs.close(h).unwrap()));
        std::array::from_fn::<usize, COUNT, _>(|file| {
            let Ok((h, _)) = fs.open(&w(&path(file))) else { return 0 };
            let ((round, count), mut buf) = (sizes[file], vec![0; BLOCK]);
            let wrong = (0..count).filter(|&b| fs.read(&h, (b * BLOCK) as u64, &mut buf).is_ok() && buf != block(file, b, round)).count();
            fs.close(h).unwrap();
            wrong
        })
    };
    assert_eq!((look(disk.clone(), false), look(disk.clone(), true)), ([0; COUNT], [0; COUNT]));
    let odd = AtomicUsize::new(0);
    for_all(cases.len(), |i| {
        let ((n, version), mut data) = (&cases[i], disk.clone());
        data[list.place(*n)].copy_from_slice(version);
        let (reading, writing) = (look(data.clone(), false), look(data, true));
        assert!((0..COUNT).all(|f| writing[f] > 0 || reading[f] == 0), "leaf {n}: {reading:?} wrong blocks for reading, {writing:?} for writing");
        odd.fetch_add(usize::from(reading != [0; COUNT]), Ordering::Relaxed);
    });
    println!("{} versions, {odd:?} of them cannot be told from the right one", cases.len());
    assert!(cases.len() > 30);
}

/// All of the list is in a dead area of the disk. Every attempt there takes seconds, so nobody may try it thousands of times.
#[test]
fn a_dead_area() {
    for blocks in [128, 8192] {
        let mut data = in_pieces("journaled").to_vec();
        // On large drives, the list is a long one. Here it is somewhere in the free part of the volume.
        let start = 16_384 - blocks - 10;
        for (at, len, v) in [(192, 8, blocks * BLOCK), (204, 4, blocks), (208, 4, start), (212, 4, blocks)] {
            data[1024 + at..][..len].copy_from_slice(&v.to_be_bytes()[8 - len..]);
        }
        let dev = Failing::new(data, vec![(start * BLOCK) as u64..((start + blocks) * BLOCK) as u64], 0);
        let fs = open(dev.clone(), false);
        assert_eq!(missing("dead", &fs, BLOCKS).len(), FILES * (BLOCKS - 8));
        println!("{blocks} blocks, {} failed reads", dev.failed_reads());
        assert!(dev.failed_reads() < 200 && fs.read_only() == LIST);
    }
}

/// The end of the last entry in a leaf is wrong, and nothing but its length tells. It would end before the next one begins.
#[test]
fn an_entry_that_ends_too_early() {
    let disk = in_pieces("journaled");
    let list = List::of(&disk);
    let mut checked = 0;
    for &n in &list.leaves {
        let end = 14 + 76 * number(&disk, list.places[n] + 10, 2);
        let sector = (end - 1) / 512 * 512;
        // The first piece that is completely in the last sector.
        let first = (end - 64..end).step_by(8).find(|&at| at >= sector).unwrap();
        if end - 76 >= sector || end - first < 16 {
            continue;
        }
        checked += 1;
        let mut data = disk.to_vec();
        let leaf = &mut data[list.place(n)];
        let start = number(leaf, first, 4) as u32;
        leaf[first..end].fill(0);
        leaf[first..first + 8].copy_from_slice(&[(start ^ 1).to_be_bytes(), 1u32.to_be_bytes()].concat());
        leaf[end..end + 8].fill(7);
        let fs = open(MemDevice::new(data), false);
        assert!(!missing(&format!("leaf {n}"), &fs, BLOCKS).is_empty() && fs.read_only() == LIST);
    }
    assert!(checked > 0);
}

/// Two parts of the list say different things about the same files, and both of them are in use. Nobody can know which one is
/// right, so none of them counts.
#[test]
fn a_list_that_contradicts_itself() {
    let mut disk = in_pieces("journaled").to_vec();
    let list = List::of(&disk);
    let (n, to) = (list.leaves[3], (1..list.places.len()).find(|&n| list.is_empty(&disk, n)).unwrap());
    let mut copy = disk[list.place(n)].to_vec();
    // Other places for the first pieces of every entry.
    for i in 0..number(&copy, 10, 2) {
        let start = number(&copy, 14 + 76 * i + 12, 4) as u32;
        copy[14 + 76 * i + 12..][..4].copy_from_slice(&(start ^ 1).to_be_bytes());
    }
    disk[list.place(to)].copy_from_slice(&copy);
    // The header says that it is in use, and the way to all leaves is lost.
    let head = list.places[0];
    disk[head + 248 + to / 8] |= 0x80 >> (to % 8);
    let free = number(&disk, head + 40, 4) as u32 - 1;
    disk[head + 40..head + 44].copy_from_slice(&free.to_be_bytes());
    let root = number(&disk, head + 16, 4);
    let healthy = open(broken(&in_pieces("journaled"), &[], How::Zeros, &mut Rng(1)), false);
    let wanted = blocks_in(&healthy, &list.entries(&disk, n));
    let fs = open(broken(&Arc::new(disk), &[list.place(root)], How::Zeros, &mut Rng(1)), false);
    assert_eq!(missing("contradiction", &fs, BLOCKS), wanted);
    assert_eq!(fs.read_only(), LIST);
}

/// The disk has no answer for a moment while somebody opens a file. That is no damage.
#[test]
fn a_moment_without_an_answer() {
    struct Hiccup {
        disk: Arc<MemDevice>,
        reads: AtomicI64,
    }
    impl BlockDevice for Hiccup {
        fn size(&self) -> u64 {
            self.disk.size()
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            // The first attempt reads a large part, and the second one only a page.
            let is_silent = [0, 1].contains(&self.reads.fetch_sub(1, Ordering::Relaxed));
            if is_silent { Err(io::Error::other("no answer")) } else { self.disk.read_at(offset, buf) }
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.disk.write_at(offset, buf)
        }
        fn flush(&self) -> io::Result<()> {
            self.disk.flush()
        }
    }
    let disk = in_pieces("journaled");
    let failed = AtomicUsize::new(0);
    for_all(40, |i| {
        let write = i % 2 == 1;
        let dev = Arc::new(Hiccup { disk: MemDevice::new(disk.to_vec()), reads: AtomicI64::new(i64::MAX / 2) });
        let fs = open(dev.clone(), write);
        let before = fs.read_only();
        dev.reads.store(i as i64 / 2 + 1, Ordering::Relaxed);
        failed.fetch_add(usize::from(fs.open(&w(&path(3))).map(|(h, _)| fs.close(h).unwrap()).is_err()), Ordering::Relaxed);
        dev.reads.store(i64::MAX / 2, Ordering::Relaxed);
        assert!(missing(&format!("{i}"), &fs, BLOCKS).is_empty());
        assert_eq!(fs.read_only(), before, "{i}");
    });
    println!("{} times, the file could not be opened at first", failed.into_inner());
}

/// Somebody writes to some files when the damage is found. What still arrives has to be right, and nothing new may begin.
#[test]
fn writing_while_the_damage_is_found() {
    let disk = in_pieces("journaled");
    let list = List::of(&disk);
    let (finished, refused) = (AtomicUsize::new(0), AtomicUsize::new(0));
    for_all(list.leaves.len() * FILES, |i| {
        let (n, file) = (list.leaves[i / FILES], i % FILES);
        let what = format!("leaf {n}, writing to {}", path(file));
        let mut data = disk.to_vec();
        data[list.place(n)].fill(0);
        let dev = MemDevice::new(data);
        let fs = open(dev.clone(), true);
        assert_eq!(fs.read_only(), None, "{what}");
        let (h, _) = fs.open(&w(&path(file))).unwrap();
        let is_late = fs.read_only().is_some();
        // Somebody else needs what is broken.
        let lost = missing(&what, &fs, BLOCKS);
        assert!(fs.read_only() == LIST && !lost.is_empty(), "{what}");
        assert!(matches!(fs.create(&w("\\new"), false, &Basics::default()), Err(hfsplus::Error::ReadOnly)), "{what}");
        let more: Vec<u8> = (BLOCKS..BLOCKS + 40).flat_map(|b| block_of(file, b)).collect();
        let is_written = fs.write(&h, None, &more, false).is_ok();
        let is_closed = fs.close(h).is_ok() && fs.unmount().is_ok();
        assert!(!(is_late && is_written), "{what}: it was already known to be damaged");
        if !(is_written && is_closed) {
            refused.fetch_add(1, Ordering::Relaxed);
            return;
        }
        finished.fetch_add(1, Ordering::Relaxed);
        let fs = open(MemDevice::new(dev.snapshot()), false);
        let mut all = vec![0; (BLOCKS + 40) * BLOCK];
        let (h, info) = fs.open(&w(&path(file))).unwrap();
        assert_eq!((info.size as usize, fs.read(&h, 0, &mut all).unwrap()), (all.len(), all.len()), "{what}");
        assert!(all.chunks(BLOCK).enumerate().all(|(b, d)| d == block_of(file, b)), "{what}");
        fs.close(h).unwrap();
    });
    let (finished, refused) = (finished.into_inner(), refused.into_inner());
    println!("{finished} files were finished, {refused} were not");
    assert!(finished > refused / 4);
}

/// A healthy disk that does not answer to two reads of a place. When somebody looks for what is left after that, something
/// else happens on the volume meanwhile.
struct Meanwhile {
    disk: Arc<MemDevice>,
    place: Mutex<Range<u64>>,
    left: AtomicI64,
    /// How many reads of the search come before that.
    reads: AtomicI64,
    what: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    fs: OnceLock<Weak<FileSystem>>,
}

impl Meanwhile {
    fn open(data: Vec<u8>) -> (Arc<Meanwhile>, Arc<FileSystem>) {
        let (disk, place, left) = (MemDevice::new(data), Mutex::new(0..0), AtomicI64::new(0));
        let dev = Arc::new(Meanwhile { disk, place, left, reads: 0.into(), what: Mutex::default(), fs: OnceLock::new() });
        let fs = Arc::new(open(dev.clone(), true));
        dev.fs.set(Arc::downgrade(&fs)).unwrap();
        (dev, fs)
    }
    fn prepare(&self, place: Range<u64>, reads: i64, what: impl FnOnce() + Send + 'static) {
        *self.place.lock().unwrap() = place;
        *self.what.lock().unwrap() = Some(Box::new(what));
        self.left.store(2, Ordering::Relaxed);
        self.reads.store(reads, Ordering::Relaxed);
    }
    /// Whether it has happened.
    fn is_over(&self) -> bool {
        self.what.lock().unwrap().take().is_none()
    }
}

impl BlockDevice for Meanwhile {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let place = self.place.lock().unwrap().clone();
        if offset < place.end && place.start < offset + buf.len() as u64 && self.left.fetch_sub(1, Ordering::Relaxed) > 0 {
            return Err(io::Error::other("no answer for a moment"));
        }
        let is_searching = self.fs.get().and_then(Weak::upgrade).is_some_and(|fs| fs.searching().is_some());
        if is_searching && self.reads.fetch_sub(1, Ordering::Relaxed) == 0 {
            let what = self.what.lock().unwrap().take();
            what.into_iter().for_each(|f| f());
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

/// The disk has no answer for a moment while somebody opens a file. Meanwhile, another program saves the same file again, and
/// its old place belongs to somebody else now.
#[test]
fn a_file_changes_during_a_search() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    // On such a drive, opening a file also looks where it is.
    fs.mkdir("\\Backups.backupdb");
    fs.mkdir("\\Fotos");
    let name = |i: usize| format!("{i:04} with a rather long name, so that the list of files is a long one as well");
    (0..1500).for_each(|i| fs.put(&format!("\\Fotos\\{}", name(i)), b""));
    fs.unmount().unwrap();
    let empty = dev.snapshot();
    let mut checked = 0;
    for i in (0..1500).step_by(100) {
        let path = format!("\\Fotos\\{}", name(i));
        let dev = MemDevice::new(empty.clone());
        let fs = open(dev.clone(), true);
        fs.put("\\neighbour", &[b'N'; BLOCK]);
        fs.put(&path, &[b'F'; 10 * BLOCK]);
        let id = fs.lookup(&w(&path)).unwrap().id as u32;
        fs.unmount().unwrap();
        let data = dev.snapshot();
        // The record that leads from the number of the file to its name.
        let (first, count) = (number(&data, 1024 + 272 + 16, 4), number(&data, 1024 + 272 + 20, 4));
        let key = [&[0, 6][..], &id.to_be_bytes(), &[0, 0, 0, 4]].concat();
        let at = (first * BLOCK..(first + count) * BLOCK).step_by(2).find(|&at| data[at..].starts_with(&key)).unwrap();
        let page = (at / BLOCK * BLOCK) as u64;
        let (dev, fs) = Meanwhile::open(data);
        let neighbour = fs.at("\\neighbour");
        dev.prepare(page..page + BLOCK as u64, 0, {
            let (fs, path) = (fs.clone(), path.clone());
            move || {
                let h = fs.at(&path);
                fs.overwrite(&h, &Basics::default()).unwrap();
                fs.close(h).unwrap();
                fs.flush(None).unwrap();
                fs.write(&neighbour, None, &[b'N'; 10 * BLOCK], false).unwrap();
                fs.close(neighbour).unwrap();
                fs.flush(None).unwrap();
            }
        });
        let (h, info) = fs.open(&w(&path)).unwrap();
        // If the page was in memory, nothing had to be read.
        if !dev.is_over() {
            continue;
        }
        checked += 1;
        assert_eq!(info.size, 0, "{path}");
        fs.write(&h, Some(0), &[b'X'; 2 * BLOCK], false).unwrap();
        fs.close(h).unwrap();
        for _ in 0..2 {
            assert!(fs.get("\\neighbour") == [b'N'; 11 * BLOCK] && fs.get(&path) == [b'X'; 2 * BLOCK], "{path}");
            assert_eq!(fs.read_only(), None);
            fs.flush(None).unwrap();
        }
        fsck("changed during a search", dev.disk.snapshot());
    }
    println!("{checked} times, there was a search");
    assert!(checked > 3);
}

/// The same with two downloads that go on. The list of pieces is a different one after that, but it is not damaged.
#[test]
fn files_grow_during_a_search() {
    let dev = MemDevice::new(image("journaled"));
    let fs = open(dev.clone(), true);
    let download = |file: usize| format!("\\download {file:02}");
    let new = |file: usize| {
        fs.put(&download(file), &block_of(file, 0));
        fs.create(&w(&path(file)), false, &Basics::default()).unwrap().0
    };
    let all: Vec<_> = (0..FILES).map(new).collect();
    // Nobody asks for more space in advance.
    let write = |fs: &FileSystem, h: &hfsplus::any::Handle, file: usize, block: usize| {
        fs.set_size(h, ((block + 1) * BLOCK) as u64).unwrap();
        fs.write(h, Some((block * BLOCK) as u64), &block_of(file, block), false).unwrap();
    };
    (0..900).for_each(|block| all.iter().enumerate().for_each(|(file, h)| write(&fs, h, file, block)));
    all.into_iter().for_each(|h| fs.close(h).unwrap());
    fs.unmount().unwrap();
    let data = dev.snapshot();
    let list = List::of(&data);
    let list = list.places[0] as u64..(list.places[0] + list.places.len() * list.node) as u64;
    let searches = AtomicUsize::new(0);
    for_all(3 * (FILES - 1), |i| {
        let (reads, one) = (1 + i / (FILES - 1), i % (FILES - 1));
        let what = format!("after {reads} reads, {} and the next one grow", download(one));
        let (dev, fs) = Meanwhile::open(data.clone());
        let both = [one, one + 1].map(|f| (f, fs.at(&download(f))));
        dev.prepare(list.clone(), reads as i64, {
            let fs = fs.clone();
            move || {
                (1..200).for_each(|block| both.iter().for_each(|(file, h)| write(&fs, h, *file, block)));
                both.into_iter().for_each(|(_, h)| fs.close(h).unwrap());
                fs.flush(None).unwrap();
            }
        });
        // Somebody else needs the list.
        let is_opened = fs.open(&w(&path(9))).map(|(h, _)| fs.close(h).unwrap()).is_ok();
        assert!(is_opened && fs.read_only().is_none(), "{what}: {is_opened}, {:?}", fs.describe_damage());
        searches.fetch_add(usize::from(dev.is_over()), Ordering::Relaxed);
        for file in [one, one + 1] {
            let right: Vec<u8> = (0..200).flat_map(|b| block_of(file, b)).collect();
            assert!(!dev.is_over() || fs.get(&download(file)) == right, "{what}");
        }
        fs.put("\\new", b"new");
        fs.unmount().unwrap();
        assert_eq!(open(MemDevice::new(dev.disk.snapshot()), true).read_only(), None, "{what}");
    });
    println!("{} searches", searches.load(Ordering::Relaxed));
    assert!(searches.into_inner() > 2 * FILES);
}

/// Files that were already open when the damage was found can still be finished. What was found about them then is not true any
/// more after that. If the disk fails as well, there is an error, but no wrong contents.
#[test]
fn files_that_are_saved_after_the_search() {
    let disk = in_pieces("journaled");
    let list = List::of(&disk);
    let healthy = open(broken(&disk, &[], How::Zeros, &mut Rng(1)), false);
    // The leaf with the highest numbers is broken. The two files have nothing to do with it.
    let bad = *list.leaves.iter().max_by_key(|&&n| list.entries(&disk, n)[0].0).unwrap();
    let hit: Vec<usize> = blocks_in(&healthy, &list.entries(&disk, bad)).into_iter().map(|(f, _)| f).collect();
    let (one, two) = (1, 2);
    assert!(!hit.contains(&one) && !hit.contains(&two) && !hit.is_empty());
    let mut data = disk.to_vec();
    data[list.place(bad)].fill(0);
    let new = |file: usize, block: usize| block_of(file + 50, block);
    for how in ["nothing else", "writing fails"] {
        let dev = Failing::new(data.clone(), Vec::new(), 0);
        let fs = open(dev.clone(), true);
        let both = [one, two].map(|f| (f, fs.at(&path(f))));
        fs.close(fs.at(&path(hit[0]))).unwrap();
        assert_eq!(fs.read_only(), LIST, "{how}");
        both.iter().for_each(|(_, h)| _ = fs.set_size(h, 0).unwrap());
        fs.flush(None).unwrap();
        for block in 0..BLOCKS {
            both.iter().for_each(|(f, h)| _ = fs.write(h, None, &new(*f, block), false).unwrap());
        }
        fs.flush(None).unwrap();
        if how == "writing fails" {
            fs.write(&both[0].1, None, &new(one, BLOCKS), false).unwrap();
            dev.refuses_writes.store(true, Ordering::Relaxed);
            assert!(fs.flush(None).is_err());
        }
        both.into_iter().for_each(|(_, h)| _ = fs.close(h));
        let mut right = 0;
        for file in [one, two] {
            let Ok((h, info)) = fs.open(&w(&path(file))) else { continue };
            let mut buf = vec![0; BLOCK];
            for block in 0..info.size as usize / BLOCK {
                if fs.read(&h, (block * BLOCK) as u64, &mut buf).is_ok() {
                    assert!(buf == new(file, block), "{how}: wrong contents in block {block} of {}", path(file));
                    right += 1;
                }
            }
            fs.close(h).unwrap();
        }
        println!("{how}: {right} blocks can be read");
        assert!(how != "nothing else" || right == 2 * BLOCKS, "{how}");
    }
}

// ---- other kinds of contents ----

/// What can be read of a file in steps of 512 bytes. The rest has to lead to an error.
fn readable(what: &str, fs: &FileSystem, path: &str, right: &[u8]) -> Vec<bool> {
    let (h, info) = fs.open(&w(path)).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(info.size as usize, right.len(), "{what}");
    let step = |(i, right): (usize, &[u8])| {
        let mut buf = vec![0; right.len()];
        let r = fs.read(&h, i as u64 * 512, &mut buf);
        assert!(r.is_err() || buf == right, "{what}: wrong contents at {}", i * 512);
        r.is_ok()
    };
    let all = right.chunks(512).enumerate().map(step).collect();
    fs.close(h).unwrap();
    all
}

fn put(disk: &mut [u8], at: usize, len: usize, v: usize) {
    disk[at..at + len].copy_from_slice(&v.to_be_bytes()[8 - len..]);
}

const COMPRESSED: &str = "\\gepackt\\lzvn roh";

/// macOS keeps the contents of large compressed files in the resource fork, and here they are in many pieces. Returns where the
/// description of the file is, and the list of pieces, in which there is only one entry about it.
fn compressed_in_pieces() -> (Vec<u8>, usize, List) {
    let mut disk = image("special");
    // The contents stay where they are, but now they count as 13 pieces. The last five are in the list of pieces.
    const ID: usize = 45;
    let files = number(&disk, 1024 + 272 + 16, 4) * BLOCK;
    let is_record = |at: &usize| number(&disk, *at, 2) == 2 && number(&disk, at + 8, 4) == ID && number(&disk, at + 168 + 12, 4) == 25;
    let record = (files..files + 40 * BLOCK).step_by(2).find(is_record).unwrap();
    let runs = record + 168 + 16;
    let start = number(&disk, runs, 4);
    let mut at = 0;
    for (i, len) in [3, 3, 3, 3, 3, 2, 2, 1].into_iter().enumerate() {
        put(&mut disk, runs + 8 * i, 4, start + at);
        put(&mut disk, runs + 8 * i + 4, 4, len);
        at += len;
    }
    let list = List::of(&disk);
    let (header, leaf) = (list.places[0], list.places[1]);
    for (at, len, v) in [(14, 2, 1), (16, 4, 1), (20, 4, 1), (24, 4, 1), (28, 4, 1), (40, 4, 14), (248, 1, 0xC0)] {
        put(&mut disk, header + at, len, v);
    }
    // One entry: length of the key, the resource fork, the file, and which block comes first.
    for (at, len, v) in [(8, 2, 0xFF01), (10, 2, 1), (14, 2, 10), (16, 1, 0xFF), (18, 4, ID), (22, 4, at), (list.node - 2, 2, 14), (list.node - 4, 2, 90)] {
        put(&mut disk, leaf + at, len, v);
    }
    for i in 0..25 - at {
        put(&mut disk, leaf + 26 + 8 * i, 4, start + at + i);
        put(&mut disk, leaf + 30 + 8 * i, 4, 1);
    }
    (disk, record, list)
}

#[test]
fn a_compressed_file_in_pieces() {
    let (disk, _, list) = compressed_in_pieces();
    let right = open(MemDevice::new(image("special")), false).get(COMPRESSED);
    let (header, leaf) = (list.places[0], list.places[1]);
    let disk = Arc::new(disk);
    let of = |place: usize, how: How| {
        let fs = open(broken(&disk, &[place..place + list.node], how, &mut Rng(9)), false);
        let all = readable(&format!("{how:?} at {place}"), &fs, COMPRESSED, &right);
        (all.iter().filter(|r| **r).count() * 512, all.iter().all(|r| *r), fs.read_only())
    };
    assert_eq!(open(broken(&disk, &[], How::Zeros, &mut Rng(1)), false).get(COMPRESSED), right);
    for how in ALL {
        // Only the first 64 KB are complete without the entry.
        assert_eq!(of(leaf, how), (65536, false, LIST), "{how:?}");
    }
    assert_eq!((of(header, How::Zeros).1, of(header, How::Garbage).1), (true, true));
    assert_eq!(of(header, How::Zeros).2, WAY);
}

/// The disk has no answer for a moment while somebody opens a file that macOS has compressed. It must not look empty, because then
/// a program that adds something at its end would write over its beginning.
#[test]
fn a_compressed_file_during_a_silence() {
    const PATH: &str = "\\gepackt\\lzfse";
    // On a real drive, the list with the sizes of such files is a long one. Here a part of it is somewhere else.
    let mut disk = image("special");
    let fork = 1024 + 352 + 16;
    let first = number(&disk, fork, 4);
    assert_eq!(number(&disk, fork + 4, 4), 8);
    for (i, (start, count)) in [(first, 1), (15_000, 1), (first + 2, 6)].into_iter().enumerate() {
        put(&mut disk, fork + 8 * i, 4, start);
        put(&mut disk, fork + 8 * i + 4, 4, count);
    }
    disk.copy_within((first + 1) * BLOCK..(first + 2) * BLOCK, 15_000 * BLOCK);
    let right = open(MemDevice::new(disk.clone()), false).get(PATH);
    let (dev, fs) = Meanwhile::open(disk);
    dev.prepare(15_000 * BLOCK as u64..15_001 * BLOCK as u64, i64::MAX, || ());
    let (h, info) = fs.open(&w(PATH)).or_else(|_| fs.open(&w(PATH))).unwrap();
    assert!(dev.left.load(Ordering::Relaxed) <= 0, "there was no silence");
    let mut buf = vec![0; right.len()];
    assert_eq!((info.size as usize, fs.read(&h, 0, &mut buf).unwrap()), (right.len(), right.len()));
    assert!(buf == right);
    fs.write(&h, None, b"more", false).unwrap();
    fs.close(h).unwrap();
    assert!(fs.get(PATH) == [&right[..], b"more"].concat());
}

/// Whoever deletes a file frees its blocks. If the list of them cannot be right, they could belong to somebody else.
#[test]
fn deleting_a_file_with_impossible_pieces() {
    let (mut disk, record, list) = compressed_in_pieces();
    // Without its mark, this is an ordinary file, and nobody looks at the resource fork when it is opened.
    disk[record + 41] &= !0x20;
    let leaf = list.places[1];
    // At first, nothing is wrong. Then the last piece reaches far into other files.
    for (is_wrong, count) in [(false, 1), (true, 300)] {
        put(&mut disk, leaf + 30 + 8 * 4, 4, count);
        let dev = MemDevice::new(disk.clone());
        let fs = open(dev.clone(), true);
        assert_eq!(fs.read_only(), None);
        let free = fs.volume_info().unwrap().free;
        let result = fs.delete(&w(COMPRESSED));
        assert_eq!((result.is_err(), fs.volume_info().unwrap().free), (is_wrong, free + if is_wrong { 0 } else { 25 * BLOCK as u64 }));
        // Whoever looks for something next finds out what is wrong.
        fs.names("\\gepackt");
        assert_eq!(fs.read_only(), if is_wrong { WAY } else { None });
        fs.unmount().unwrap();
    }
}

/// The format before HFS+ has such a list as well.
#[test]
fn a_list_on_old_hfs() {
    const PATH: &str = "\\In many pieces";
    let disk = Arc::new(image("old"));
    let healthy = open(broken(&disk, &[], How::Zeros, &mut Rng(1)), false);
    let (right, id) = (healthy.get(PATH), healthy.lookup(&w(PATH)).unwrap().id as usize);
    let tree = number(&disk, 1024 + 28, 2) * 512 + number(&disk, 1024 + 134, 2) * number(&disk, 1024 + 20, 4);
    // The entries of the file: where they are on the disk.
    let entries_in = |node: usize| {
        let at = tree + node * 512;
        let place = move |i: usize, disk: &[u8]| at + number(disk, at + 510 - 2 * i, 2);
        (0..number(&disk, at + 10, 2)).map(|i| place(i, &disk)).filter(|&r| number(&disk, r + 2, 4) == id && disk[r + 1] == 0).collect::<Vec<_>>()
    };
    let leaves = [24, 28].map(|at| number(&disk, tree + at, 4));
    for how in ALL {
        for node in [0, leaves[0], leaves[1]] {
            let what = format!("{how:?} instead of node {node}");
            let fs = open(broken(&disk, &[tree + node * 512..tree + node * 512 + 512], how, &mut Rng(node as u64 + 3)), false);
            let all = readable(&what, &fs, PATH, &right);
            let count = all.iter().filter(|r| **r).count();
            assert_eq!(fs.read_only(), Some(ReadOnly::OldDamaged), "{what}");
            let is_hit = node > 0 && !entries_in(node).is_empty();
            assert!(if is_hit { count > 2 && count < all.len() } else { count == all.len() }, "{what}: {count} of {}", all.len());
        }
    }
    // One bit of a length is different. Behind the last entry, nothing tells that.
    let entries: Vec<usize> = leaves.into_iter().flat_map(entries_in).collect();
    let last = *entries.iter().max_by_key(|&&r| number(&disk, r + 6, 2)).unwrap();
    let lengths = entries.iter().flat_map(|r| (0..3).map(move |i| r + 8 + 4 * i + 3)).filter(|&at| number(&disk, at - 1, 2) > 0);
    let bits: Vec<(usize, u8)> = lengths.flat_map(|at| (0..8).map(move |bit| (at, 1 << bit))).collect();
    for_all(bits.len(), |i| {
        let mut data = disk.to_vec();
        data[bits[i].0] ^= bits[i].1;
        let fs = open(MemDevice::new(data), false);
        assert!(readable(&format!("another length at {}", bits[i].0), &fs, PATH, &right).iter().any(|r| *r));
        assert!(fs.read_only() == Some(ReadOnly::OldDamaged) || (last..last + 20).contains(&bits[i].0));
    });
    // One of the entries is lost. Everything behind it is still there.
    assert!(entries.len() > 3);
    let mut one_less = disk.to_vec();
    one_less[entries[entries.len() / 2] + 1] = 0xFF;
    let all = readable("one entry", &open(MemDevice::new(one_less), false), PATH, &right);
    let (first, last) = (all.iter().position(|r| !r).unwrap(), all.iter().rposition(|r| !r).unwrap());
    assert!(first > 3 && last + 3 < all.len() && all[first..=last].iter().all(|r| !r), "{first} to {last} of {}", all.len());
}

// ---- APFS ----

fn apfs_in_pieces(wanted: Wanted) -> Arc<Vec<u8>> {
    const COUNT: usize = 9000;
    let mut data = vec![0; COUNT * SIZE];
    for (no, b) in blank(COUNT as u64, &[wanted]).contents() {
        data[no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]);
    }
    let dev = MemDevice::new(data);
    let fs = open_apfs(dev.clone(), true);
    // Only small gaps are left for the files.
    (0..FILES * BLOCKS * 2).for_each(|i| fs.put(&format!("\\{i}"), &[1; BLOCK]));
    fs.flush(None).unwrap();
    (0..FILES * BLOCKS * 2).step_by(2).for_each(|i| fs.rm(&format!("\\{i}")));
    fs.flush(None).unwrap();
    let room = fs.volume_info().unwrap().free as usize - (FILES * BLOCKS + 700) * BLOCK;
    fs.put("\\large", &vec![1; room]);
    fs.flush(None).unwrap();
    grow(&fs, 0..BLOCKS);
    fs.unmount().unwrap();
    Arc::new(dev.snapshot())
}

fn open_apfs(dev: Arc<dyn BlockDevice>, write: bool) -> FileSystem {
    volume_in(&Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), 0, write)
}

/// On APFS, the places of all contents are in the list of files, and every one of them says which part of a file it is.
#[test]
fn every_part_of_the_list_on_apfs() {
    let disk = apfs_in_pieces(volume("Mac"));
    let little = |b: &[u8], at: usize, len: usize| b[at..at + len].iter().rev().fold(0u64, |n, b| n << 8 | u64::from(*b));
    let is_node = |b: &[u8]| [2, 3].contains(&little(b, 24, 2)) && little(b, 28, 4) == 0xE;
    let nodes: Vec<(usize, &[u8])> = disk.chunks(SIZE).enumerate().filter(|(_, b)| is_node(b)).collect();
    let is_newest = |b: &[u8]| !nodes.iter().any(|(_, o)| little(o, 8, 8) == little(b, 8, 8) && little(o, 16, 8) > little(b, 16, 8));
    let healthy = open_apfs(broken(&disk, &[], How::Zeros, &mut Rng(1)), false);
    // The keys of the pieces of a file begin with its number and their kind.
    let keys: Vec<[u8; 8]> = (0..FILES).map(|f| (healthy.lookup(&w(&path(f))).unwrap().id | 8 << 60).to_le_bytes()).collect();
    let has_pieces = |b: &[u8]| b.windows(8).any(|x| keys.iter().any(|k| x == k));
    let is_wanted = |b: &[u8]| little(b, 34, 2) == 0 && is_newest(b) && has_pieces(b);
    let leaves: Vec<usize> = nodes.iter().filter(|(_, b)| is_wanted(b)).map(|n| n.0).collect();
    assert!(missing("healthy", &healthy, BLOCKS).is_empty() && leaves.len() > 20, "{} leaves", leaves.len());
    let (partly, whole) = (AtomicUsize::new(0), AtomicUsize::new(0));
    for_all(leaves.len() * 3, |i| {
        let (no, how) = (leaves[i / 3], ALL[i % 3]);
        let what = format!("{how:?} instead of block {no}");
        let fs = open_apfs(broken(&disk, &[no * SIZE..(no + 1) * SIZE], how, &mut Rng(i as u64 + 1)), false);
        let mut lost = 0;
        for file in 0..FILES {
            // The description of a file can be lost as well.
            let Ok((h, _)) = fs.open(&w(&path(file))) else { continue };
            let mut buf = vec![0; BLOCK];
            let is_there = (0..BLOCKS).filter(|&b| {
                let r = fs.read(&h, (b * BLOCK) as u64, &mut buf);
                assert!(r.is_err() || buf == block_of(file, b), "{what}: wrong contents in block {b} of {}", path(file));
                r.is_ok()
            });
            let there = is_there.count();
            lost += BLOCKS - there;
            if there < BLOCKS {
                assert!(there > 0, "{what}: nothing is left of {}", path(file));
                partly.fetch_add(1, Ordering::Relaxed);
            } else {
                whole.fetch_add(1, Ordering::Relaxed);
            }
            fs.close(h).unwrap();
        }
        assert!(lost < 200, "{what}: {lost} blocks are lost");
        assert!(lost == 0 || fs.read_only() == LIST, "{what}: {:?}", fs.read_only());
    });
    let (partly, whole) = (partly.into_inner(), whole.into_inner());
    println!("{} leaves, {partly} files could be read in part, {whole} completely", leaves.len());
    assert!(partly > 50);
}
