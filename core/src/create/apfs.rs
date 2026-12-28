//! An empty APFS container with one volume, with the same structures that `newfs_apfs` creates on a Mac.
//!
//! The container keeps its latest states in an area at the beginning. Behind that are the places in which the space manager
//! notes what is in use (the "pool", and a "ring" for the pool itself), and then the few objects of the volume.

use super::{Part, new_id};
use crate::apfs::blocks::{checksum, kind};
use crate::apfs::is_allowed_everywhere;
use crate::bytes::*;
use crate::error::{Error, Result};
use crate::names;

const SIZE: usize = 4096;
/// Blocks that one block of bits describes.
const CHUNK: u64 = 32768;
/// Chunks in one list, and lists in one list of lists.
const PER_LIST: u64 = 126;
const PER_GROUP: u64 = 507;
/// A Mac accepts one volume for so many blocks.
const PER_VOLUME: u64 = 131_072;

/// Where an object is stored: at its number, only in the states, or where the map says.
const PHYSICAL: u32 = 0x4000_0000;
const EPHEMERAL: u32 = 0x8000_0000;

// Numbers of objects.
const CONTAINER: u64 = 1;
const MANAGER: u64 = 1024;
const REAPER: u64 = 1025;
const VOLUME: u64 = 1026;
const POOL_QUEUE: u64 = 1027;
const FILES: u64 = 1028;
const QUEUE: u64 = 1029;
const NEXT: u64 = 1050;

/// What trees are for.
const FOR_QUEUE: u32 = 9;
const FOR_MAP: u32 = 11;
const FOR_FILES: u32 = 14;
const FOR_USED_BLOCKS: u32 = 15;
const FOR_SNAPSHOTS: u32 = 16;

const ROOT: u64 = 2;
const PRIVATE: u64 = 3;
const PROGRAM: &str = concat!("HFS Drive ", env!("CARGO_PKG_VERSION"));

/// Checks the name of a volume and brings it into the form that is stored.
pub fn label(name: &[u16]) -> Result<String> {
    names::check(name)?;
    let name = String::from_utf16(name).map_err(|_| Error::InvalidName)?;
    if !is_allowed_everywhere(&name) {
        return Err(Error::InvalidName);
    }
    if name.len() > 255 { Err(Error::NameTooLong) } else { Ok(name) }
}

/// The most nodes that the queues for the pool and for the whole container may have on a Mac. Two are not possible,
/// because then there has to be another one above them.
fn queue_limits(count: u64, pool: u64) -> [u64; 2] {
    let nodes = |needed: u64| if needed == 2 { 3 } else { needed };
    let share = if count < 262_144 { 32 } else { 16 };
    [nodes(pool.div_ceil(8 * 142)), nodes(count.div_ceil(142 * share)).min(512)]
}

/// Blocks for the superblocks of the latest states, and for the objects in them. There has to be room for many states. The first
/// two and the last one are the numbers of Macs.
fn areas(count: u64, limit: u64) -> (u64, u64) {
    match count {
        ..=32_768 => (8, 36 * limit + 16),
        ..=262_144 => (16, 992),
        ..=4_194_304 => (64, 5904),
        _ => (280, 27_672),
    }
}

fn object(oid: u64, kind: u32, sub: u32) -> Vec<u8> {
    let mut b = vec![0; SIZE];
    put_le64(&mut b, 8, oid);
    // Everything belongs to the first change.
    put_le64(&mut b, 16, 1);
    put_le32(&mut b, 24, kind);
    put_le32(&mut b, 28, sub);
    b
}

/// A tree that is only a root. `fixed` has the size of keys and values.
fn tree(oid: u64, kind: u32, sub: u32, properties: u32, fixed: Option<(usize, usize)>, records: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    const HEAD: usize = 56;
    const END: usize = SIZE - 40;
    const NOTHING: u16 = 0xFFFF;
    let mut b = object(oid, kind, sub);
    let table = match fixed {
        Some((k, v)) => ((END - HEAD) / (k + v + 4)).next_multiple_of(8) * 4,
        None => records.len().next_multiple_of(8).max(8) * 8,
    };
    // It is a root and a leaf at the same time.
    put_le16(&mut b, 32, if fixed.is_some() { 7 } else { 3 });
    put_le32(&mut b, 36, records.len() as u32);
    put_le16(&mut b, 42, table as u16);
    let (mut k, mut v) = (0, 0);
    for (i, (key, value)) in records.iter().enumerate() {
        b[HEAD + table + k..][..key.len()].copy_from_slice(key);
        v += value.len();
        b[END - v..][..value.len()].copy_from_slice(value);
        if fixed.is_some() {
            put_le16(&mut b, HEAD + 4 * i, k as u16);
            put_le16(&mut b, HEAD + 4 * i + 2, v as u16);
        } else {
            [k, key.len(), v, value.len()].iter().enumerate().for_each(|(j, n)| put_le16(&mut b, HEAD + 8 * i + 2 * j, *n as u16));
        }
        k += key.len();
    }
    put_le16(&mut b, 44, k as u16);
    put_le16(&mut b, 46, (END - HEAD - table - k - v) as u16);
    put_le16(&mut b, 48, NOTHING);
    put_le16(&mut b, 52, NOTHING);
    let (fixed_key, fixed_value) = fixed.unwrap_or((0, 0));
    let longest = |all: Option<usize>, fixed: usize| all.unwrap_or(fixed) as u32;
    let numbers = [
        properties,
        SIZE as u32,
        fixed_key as u32,
        fixed_value as u32,
        longest(records.iter().map(|r| r.0.len()).max(), fixed_key),
        longest(records.iter().map(|r| r.1.len()).max(), fixed_value),
    ];
    numbers.into_iter().enumerate().for_each(|(i, n)| put_le32(&mut b, END + 4 * i, n));
    put_le64(&mut b, END + 24, records.len() as u64);
    put_le64(&mut b, END + 32, 1);
    b
}

fn pair(a: u64, b: u64) -> Vec<u8> {
    [a, b].map(u64::to_le_bytes).concat()
}

/// A map with one object in it, and its place. `at` is where the map and its tree are.
fn map(at: [u64; 2], flags: u32, oid: u64, place: u64) -> [Vec<u8>; 2] {
    let mut b = object(at[0], PHYSICAL | u32::from(kind::OBJECT_MAP), 0);
    put_le32(&mut b, 32, flags);
    put_le32(&mut b, 40, PHYSICAL | u32::from(kind::TREE));
    put_le32(&mut b, 44, PHYSICAL | u32::from(kind::TREE));
    put_le64(&mut b, 48, at[1]);
    let entry = (pair(oid, 1), pair((SIZE as u64) << 32, place));
    [b, tree(at[1], PHYSICAL | u32::from(kind::TREE), FOR_MAP, 0x12, Some((16, 16)), &[entry])]
}

/// The top folder and the hidden one next to it, each with an entry and a description.
fn first_folders(date: u64) -> Vec<(Vec<u8>, Vec<u8>)> {
    const NAME: u64 = 9 << 60;
    const INODE: u64 = 3 << 60;
    // The number next to the length depends on the name. It decides about the order.
    let entry = |id: u64, name: &str, number: u32| {
        let key = [&(1 | NAME).to_le_bytes()[..], &(number << 10 | (name.len() as u32 + 1)).to_le_bytes(), name.as_bytes(), &[0]].concat();
        (key, [&id.to_le_bytes()[..], &date.to_le_bytes(), &4u16.to_le_bytes()].concat())
    };
    let folder = |id: u64, name: &str| {
        let mut v = vec![0; 92];
        put_le64(&mut v, 0, 1);
        put_le64(&mut v, 8, id);
        [16, 24, 32, 40].into_iter().for_each(|at| put_le64(&mut v, at, date));
        put_le64(&mut v, 48, 0x8000);
        put_le32(&mut v, 64, 1);
        // Nobody in particular owns them.
        put_le32(&mut v, 72, 99);
        put_le32(&mut v, 76, 99);
        put_le16(&mut v, 80, 0o040_755);
        let used = (name.len() + 1).next_multiple_of(8);
        v.extend([1, 0, used as u8, 0, 4, 2, name.len() as u8 + 1, 0]);
        v.extend(name.as_bytes());
        v.resize(100 + used, 0);
        ((id | INODE).to_le_bytes().to_vec(), v)
    };
    vec![entry(PRIVATE, "private-dir", 0x2B_29A3), entry(ROOT, "root", 0x2D_9C79), folder(ROOT, "root"), folder(PRIVATE, "private-dir")]
}

/// Returns how much of the space the container uses, and what is in it.
pub fn empty(space: u64, label: &str) -> (u64, Part) {
    let count = space / SIZE as u64;
    let date = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let mut part = Part::default();
    let mut put = |no: u64, mut b: Vec<u8>, has_checksum: bool| {
        if has_checksum {
            let sum = checksum(&b);
            put_le64(&mut b, 0, sum);
        }
        part.blocks.push((no * SIZE as u64, b));
    };

    // Who describes how much: bits, lists of them, and lists of those lists if there are too many for the space manager.
    let chunks = count.div_ceil(CHUNK);
    let lists = chunks.div_ceil(PER_LIST);
    let groups = if lists > PER_GROUP { lists.div_ceil(PER_GROUP) } else { 0 };
    let pool = 3 * (chunks + lists + groups);
    let limits = queue_limits(count, pool);
    let (heads, data) = areas(count, limits[1]);
    let maps = pool.div_ceil(CHUNK);
    let ring_at = 1 + heads + data;
    let pool_at = ring_at + 16 * maps;
    let first = pool_at + pool;
    let [map_at, map_tree, superblock, files_map, files_tree, files, used_blocks, snapshots] = std::array::from_fn(|i| first + i as u64);
    let in_use = snapshots + 1;

    put(files, tree(FILES, u32::from(kind::TREE), FOR_FILES, 0x42, None, &first_folders(date)), true);
    for (place, sub) in [(used_blocks, FOR_USED_BLOCKS), (snapshots, FOR_SNAPSHOTS)] {
        put(place, tree(place, PHYSICAL | u32::from(kind::TREE), sub, 0x52, None, &[]), true);
    }
    let [m, t] = map([files_map, files_tree], 0, FILES, files);
    put(files_map, m, true);
    put(files_tree, t, true);

    let mut b = object(VOLUME, kind::VOLUME.into(), 0);
    b[32..36].copy_from_slice(b"APSB");
    let numbers = [
        (40, 2),
        // Upper and lower case are the same.
        (56, 1),
        (64, date),
        (88, 5),
        (128, files_map),
        (136, FILES),
        (144, used_blocks),
        (152, snapshots),
        (176, 16),
        (256, date),
        // Not encrypted.
        (264, 1),
        (304, date),
        (312, 1),
    ];
    numbers.into_iter().for_each(|(at, n)| put_le64(&mut b, at, n));
    [(96, 5), (104, 6), (112, 1)].into_iter().for_each(|(at, n)| put_le16(&mut b, at, n));
    let tree_kind = u32::from(kind::TREE);
    [(116, tree_kind), (120, PHYSICAL | tree_kind), (124, PHYSICAL | tree_kind), (960, 3)].into_iter().for_each(|(at, n)| put_le32(&mut b, at, n));
    b[240..256].copy_from_slice(&new_id());
    b[272..272 + PROGRAM.len()].copy_from_slice(PROGRAM.as_bytes());
    b[704..704 + label.len()].copy_from_slice(label.as_bytes());
    put(superblock, b, true);
    let [m, t] = map([map_at, map_tree], 1, VOLUME, superblock);
    put(map_at, m, true);
    put(map_tree, t, true);

    // What is in use. Everything up to here is, and nothing behind it.
    let used_in = |c: u64| in_use.saturating_sub(c * CHUNK).min(CHUNK);
    let bitmaps = in_use.div_ceil(CHUNK);
    let (groups_at, bits_at) = (pool_at + lists, pool_at + lists + groups);
    for i in 0..lists {
        let place = pool_at + i;
        let mut b = object(place, PHYSICAL | u32::from(kind::CHUNKS), 0);
        let n = (chunks - i * PER_LIST).min(PER_LIST);
        put_le32(&mut b, 32, i as u32);
        put_le32(&mut b, 36, n as u32);
        for j in 0..n {
            let (c, at) = (i * PER_LIST + j, 40 + 32 * j as usize);
            let len = (count - c * CHUNK).min(CHUNK);
            put_le64(&mut b, at, 1);
            put_le64(&mut b, at + 8, c * CHUNK);
            put_le32(&mut b, at + 16, len as u32);
            put_le32(&mut b, at + 20, (len - used_in(c)) as u32);
            // Nobody needs bits for a chunk that is completely free.
            put_le64(&mut b, at + 24, if used_in(c) > 0 { bits_at + c } else { 0 });
        }
        put(place, b, true);
    }
    for i in 0..groups {
        let mut b = object(groups_at + i, PHYSICAL | u32::from(kind::CHUNK_GROUPS), 0);
        let n = (lists - i * PER_GROUP).min(PER_GROUP);
        put_le32(&mut b, 32, i as u32);
        put_le32(&mut b, 36, n as u32);
        (0..n).for_each(|j| put_le64(&mut b, 40 + 8 * j as usize, pool_at + i * PER_GROUP + j));
        put(groups_at + i, b, true);
    }
    let bits = |n: u64| {
        let mut b = vec![0u8; SIZE];
        (0..n as usize).for_each(|i| b[i / 8] |= 1 << (i % 8));
        b
    };
    (0..bitmaps).for_each(|c| put(bits_at + c, bits(used_in(c)), false));
    (0..maps).for_each(|i| put(ring_at + i, bits((lists + groups + bitmaps).saturating_sub(i * CHUNK).min(CHUNK)), false));

    let top: Vec<u64> = if groups > 0 { (0..groups).map(|i| groups_at + i).collect() } else { (0..lists).map(|i| pool_at + i).collect() };
    let manager = space_manager(count, [chunks, lists, groups], (pool, maps), [ring_at, pool_at], limits, count - in_use, &top);
    let mut reaper = object(REAPER, EPHEMERAL | u32::from(kind::REAPER), 0);
    put_le64(&mut reaper, 32, 1);
    put_le32(&mut reaper, 64, 1);
    put_le32(&mut reaper, 108, SIZE as u32 - 112);
    let queue = |oid| tree(oid, EPHEMERAL | u32::from(kind::TREE), FOR_QUEUE, 0xE, Some((16, 8)), &[]);
    let temporary = [manager, reaper, queue(POOL_QUEUE), queue(QUEUE)];

    // The first state: a list of the objects above, and the superblock.
    let mut list = object(1, PHYSICAL | u32::from(kind::CHECKPOINT_MAP), 0);
    put_le32(&mut list, 32, 1);
    put_le32(&mut list, 36, temporary.len() as u32);
    let used_data = (temporary.iter().map(|b| b.len()).sum::<usize>() / SIZE) as u32;
    let mut place = 1 + heads;
    for (i, b) in temporary.into_iter().enumerate() {
        let at = 40 + 40 * i;
        list[at..at + 8].copy_from_slice(&b[24..32]);
        put_le32(&mut list, at + 8, b.len() as u32);
        list[at + 24..at + 32].copy_from_slice(&b[8..16]);
        put_le64(&mut list, at + 32, place);
        let n = (b.len() / SIZE) as u64;
        put(place, b, true);
        place += n;
    }
    put(1, list, true);

    let mut b = object(CONTAINER, EPHEMERAL | u32::from(kind::CONTAINER), 0);
    b[32..36].copy_from_slice(b"NXSB");
    b[72..88].copy_from_slice(&new_id());
    let numbers = [
        (36, SIZE as u32),
        (104, heads as u32),
        (108, data as u32),
        (128, 2),
        (132, used_data),
        (140, 2),
        (148, used_data),
        (180, count.div_ceil(PER_VOLUME).min(100) as u32),
    ];
    numbers.into_iter().for_each(|(at, n)| put_le32(&mut b, at, n));
    let numbers = [
        (40, count),
        (64, 2),
        (88, NEXT),
        (96, 2),
        (112, 1),
        (120, 1 + heads),
        (152, MANAGER),
        (160, map_at),
        (168, REAPER),
        (184, VOLUME),
        (1312, (if count > CHUNK { 8 } else { limits[1] }) << 32 | 0x4_0001),
    ];
    numbers.into_iter().for_each(|(at, n)| put_le64(&mut b, at, n));
    put(2, b.clone(), true);
    put(0, b, true);

    // A later state from an earlier container must never be found here.
    part.zeros.push(0..(1 + heads) * SIZE as u64);
    // The places in the ring that wait for their turn have to be empty.
    part.zeros.push(ring_at * SIZE as u64..pool_at * SIZE as u64);
    // The copy of an HFS+ header should not be found either.
    part.zeros.push((count - 1) * SIZE as u64..count * SIZE as u64);
    (count * SIZE as u64, part)
}

/// The object that knows where everything about the space is.
fn space_manager(count: u64, [chunks, lists, groups]: [u64; 3], (pool, maps): (u64, u64), [ring_at, pool_at]: [u64; 2], limits: [u64; 2], free: u64, top: &[u64]) -> Vec<u8> {
    // Lists of different length follow the fixed part: the changes of the bits for the pool, which places of the ring they are in,
    // which ones come next, and the lists or groups.
    const CHANGES: usize = 2520;
    let m = maps as usize;
    let (current, following) = (CHANGES + 8 * m, CHANGES + 8 * m + (2 * m).next_multiple_of(8));
    let places = following + 32 * m;
    let end = places + 8 * top.len();
    let mut b = object(MANAGER, EPHEMERAL | u32::from(kind::SPACE_MANAGER), 0);
    // On very large disks, it needs several blocks.
    b.resize(end.next_multiple_of(SIZE), 0);
    let numbers = [
        (32, SIZE as u64),
        (36, CHUNK),
        (40, PER_LIST),
        (44, PER_GROUP),
        (64, lists),
        (68, groups),
        (80, places as u64),
        // There is no second disk.
        (128, end as u64),
        (144, 1),
        (148, 16),
        (160, maps),
        (164, 16 * maps),
        (324, CHANGES as u64),
        (328, current as u64),
        (332, following as u64),
        (336, 1),
        (340, CHANGES as u64),
    ];
    numbers.into_iter().for_each(|(at, n)| put_le32(&mut b, at, n as u32));
    let numbers = [(48, count), (56, chunks), (72, free), (152, pool), (168, ring_at), (176, pool_at), (208, POOL_QUEUE), (248, QUEUE)];
    numbers.into_iter().for_each(|(at, n)| put_le64(&mut b, at, n));
    put_le16(&mut b, 224, limits[0] as u16);
    put_le16(&mut b, 264, limits[1] as u16);
    // The first places of the ring are in use, the others wait in a row.
    let slots = 16 * m;
    for i in 0..slots {
        let is_last = i < m || i + 1 == slots;
        put_le16(&mut b, following + 2 * i, if is_last { 0xFFFF } else { i as u16 + 1 });
    }
    for i in 0..m {
        put_le64(&mut b, CHANGES + 8 * i, 1);
        put_le16(&mut b, current + 2 * i, i as u16);
    }
    put_le16(&mut b, 320, maps as u16);
    put_le16(&mut b, 322, slots as u16 - 1);
    top.iter().enumerate().for_each(|(i, n)| put_le64(&mut b, places + 8 * i, *n));
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers are from containers that Macs have made, from 4 MB to 5 TB.
    #[test]
    fn the_same_limits_as_on_a_mac() {
        let known: [(u64, u64, u64); 8] = [
            (1014, 1, 1),
            (8192, 1, 3),
            (20_480, 1, 5),
            (32_256, 1, 8),
            (262_144, 1, 116),
            (15_276_027, 3, 512),
            (536_819_702, 44, 512),
            (1_342_126_070, 110, 512),
        ];
        for (count, pool, all) in known {
            let chunks = count.div_ceil(CHUNK);
            assert_eq!(queue_limits(count, 3 * (chunks + chunks.div_ceil(PER_LIST))), [pool, all], "{count} blocks");
        }
        assert_eq!([1024, 7643, 15_360, 32_256].map(|n| areas(n, queue_limits(n, 6)[1])), [(8, 52), (8, 124), (8, 160), (8, 304)]);
        assert_eq!((areas(262_144, 116), areas(15_276_027, 512)), ((16, 992), (280, 27_672)));
    }

    /// `mkapfs`, another program that does the same, comes to these numbers for very large disks.
    #[test]
    fn the_same_numbers_as_another_program() {
        let known = [
            (8_000_000_000_000, [59_605, 474, 0, 180_237, 159, 512]),
            (8_570_000_000_000, [63_852, 507, 0, 193_077, 170, 512]),
            // From here on, there are too many lists for one object.
            (8_580_000_000_000, [63_926, 508, 2, 193_308, 171, 512]),
            (12_000_000_000_000, [89_407, 710, 2, 270_357, 238, 512]),
        ];
        for (size, numbers) in known {
            let (_, part) = empty(size, "Test");
            let manager = &part.blocks.iter().find(|(_, b)| le16(b, 24) == kind::SPACE_MANAGER && le64(b, 8) == MANAGER).unwrap().1;
            let [chunks, pool] = [56, 152].map(|at| le64(manager, at));
            let [lists, groups] = [64, 68].map(|at| le32(manager, at).into());
            let [first, second] = [224, 264].map(|at| le16(manager, at).into());
            assert_eq!([chunks, lists, groups, pool, first, second], numbers, "{size}");
        }
    }
}
