//! An empty HFS+ volume with a journal, as Disk Utility calls "Mac OS Extended (Journaled)".
//!
//! The sizes of the lists are close to those that Apple's own program chooses. They only decide when a list has to grow
//! for the first time.

use super::{Part, random};
use crate::bytes::*;
use crate::format::*;

/// With more blocks than this, they get larger, as on a Mac.
const MOST_BLOCKS: u64 = 1 << 29;
const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

/// Attributes of the volume: the parts of lists that are not in use are empty.
const ATTR_UNUSED_NODES_FIXED: u32 = 1 << 31;
/// "10.0", what a volume says before a system has used it.
const NEW: u32 = 0x3130_2E30;

/// The journal is on the volume itself, and whoever comes first has to set it up.
const JOURNAL_FLAGS: u32 = 1 | 4;
const JOURNAL: &str = ".journal";
const JOURNAL_INFO: &str = ".journal_info_block";
const TYPE_JOURNAL: u32 = 0x6A72_6E6C; // "jrnl"
const HIDDEN_AND_NAME_LOCKED: u16 = 0x5000;

/// One of the lists before anything was added.
struct List {
    node: u16,
    max_key: u16,
    /// Keys have different lengths, and that also goes for the nodes above the leaves.
    attributes: u32,
    /// How names are compared.
    compare: u8,
    /// The records of the first leaf.
    records: Vec<Vec<u8>>,
}

impl List {
    /// The nodes that are in use.
    fn nodes(&self, size: u64) -> Vec<u8> {
        let (n, total) = (usize::from(self.node), (size / u64::from(self.node)) as u32);
        let used = 1 + u32::from(!self.records.is_empty());
        let mut b = vec![0u8; n * used as usize];
        // The first node describes the list.
        b[8] = 1;
        put_be16(&mut b, 10, 3);
        let h = &mut b[14..];
        if used > 1 {
            put_be16(h, 0, 1);
            [2, 10, 14].into_iter().for_each(|at| put_be32(h, at, 1));
            put_be32(h, 6, self.records.len() as u32);
        }
        put_be16(h, 18, self.node);
        put_be16(h, 20, self.max_key);
        put_be32(h, 22, total);
        put_be32(h, 26, total - used);
        put_be32(h, 32, size as u32);
        h[37] = self.compare;
        put_be32(h, 38, self.attributes);
        // One bit for every node. There are never so many that they need another place.
        assert!(total as usize <= (n - 256) * 8, "too many nodes");
        b[248] = if used > 1 { 0xC0 } else { 0x80 };
        for (i, at) in [14, 120, 248, n - 8].into_iter().enumerate() {
            put_be16(&mut b, n - 2 * (i + 1), at as u16);
        }
        if used > 1 {
            let leaf = &mut b[n..];
            (leaf[8], leaf[9]) = (0xFF, 1);
            put_be16(leaf, 10, self.records.len() as u16);
            let mut at = 14;
            for (i, r) in self.records.iter().map(|r| &r[..]).chain([&[][..]]).enumerate() {
                put_be16(leaf, n - 2 * (i + 1), at as u16);
                leaf[at..at + r.len()].copy_from_slice(r);
                at += r.len();
            }
        }
        b
    }
}

/// The key of an item: the number of its folder and its name.
fn key(parent: u32, name: &[u16]) -> Vec<u8> {
    let mut k = vec![0u8; 8];
    put_be16(&mut k, 0, 6 + 2 * name.len() as u16);
    put_be32(&mut k, 2, parent);
    put_be16(&mut k, 6, name.len() as u16);
    k.extend(name.iter().flat_map(|c| c.to_be_bytes()));
    k
}

/// The second record of an item, which leads back to its folder.
fn thread(kind: u16, id: u32, parent: u32, name: &[u16]) -> Vec<u8> {
    // Behind the number of the folder, it is the same as in the key.
    [&key(id, &[])[..], &kind.to_be_bytes(), &[0; 2], &key(parent, name)[2..]].concat()
}

/// One of the two files for the journal. Nobody ever gets to see them.
fn hidden_file(id: u32, name: &[u16], now: u32, contents: &ForkData) -> Vec<u8> {
    let mut r = vec![0u8; FILE_RECORD_SIZE];
    put_be16(&mut r, 0, REC_FILE);
    put_be16(&mut r, 2, FLAG_THREAD_EXISTS);
    put_be32(&mut r, 8, id);
    [12, 16, 20].into_iter().for_each(|at| put_be32(&mut r, at, now));
    put_be16(&mut r, 42, MODE_FILE);
    put_be32(&mut r, 44, 1);
    put_be32(&mut r, 48, TYPE_JOURNAL);
    put_be32(&mut r, 52, CREATOR_HARD_LINK);
    put_be16(&mut r, 56, HIDDEN_AND_NAME_LOCKED);
    contents.write(&mut r[88..]);
    [key(ID_ROOT, name), r].concat()
}

/// Sizes of the journal, the list of pieces, and the lists of attributes and files.
fn sizes(size: u64) -> [u64; 4] {
    let journal = if size < 160 * MB { 512 << 10 } else { (8 * MB * (1 + size / (100 * GB))).min(512 * MB) };
    let list = if size < 4 * GB { (size / 128).clamp(128 << 10, 4 * MB) } else { (size / 1024).clamp(4 * MB, 256 * MB) };
    [journal, list.min(8 * MB), list, list]
}

/// Returns how much of the space the volume uses, and what is in it.
pub fn empty(space: u64, label: &[u16], time_zone: i32) -> (u64, Part) {
    let mut bs = 4096;
    while space / bs > MOST_BLOCKS {
        bs *= 2;
    }
    let total = space / bs;
    let size = total * bs;
    let mut part = Part::default();

    // Everything has its place, one after the other.
    let mut next = 1;
    let mut place = |bytes: u64| {
        let count = bytes.div_ceil(bs);
        next += count;
        let first = Extent { start: (next - count) as u32, count: count as u32 };
        let mut extents = ExtentRecord::default();
        extents[0] = first;
        ForkData { size: count * bs, clump: (count * bs) as u32, blocks: first.count, extents }
    };
    let at = |f: &ForkData| u64::from(f.extents[0].start) * bs;
    let [journal, pieces, attributes, files] = sizes(size);
    let bitmap = place(total.div_ceil(8));
    let info = place(bs);
    let [journal, pieces, attributes, files] = [journal, pieces, attributes, files].map(|n| place(n.next_multiple_of(8192)));
    let used = next;

    let now = mac_now();
    let name = |n: &str| n.encode_utf16().collect::<Vec<u16>>();
    let (first, second) = (ID_FIRST_USER, ID_FIRST_USER + 1);
    let mut root = vec![0u8; FOLDER_RECORD_SIZE];
    put_be16(&mut root, 0, REC_FOLDER);
    put_be32(&mut root, 4, 2);
    put_be32(&mut root, 8, ID_ROOT);
    [12, 16, 20].into_iter().for_each(|at| put_be32(&mut root, at, now));
    let clump = |f: &ForkData| ForkData { clump: 0, ..f.clone() };
    let records = vec![
        [key(ID_ROOT_PARENT, label), root].concat(),
        thread(REC_FOLDER_THREAD, ID_ROOT, ID_ROOT_PARENT, label),
        hidden_file(first, &name(JOURNAL), now, &clump(&journal)),
        hidden_file(second, &name(JOURNAL_INFO), now, &clump(&info)),
        thread(REC_FILE_THREAD, first, ID_ROOT, &name(JOURNAL)),
        thread(REC_FILE_THREAD, second, ID_ROOT, &name(JOURNAL_INFO)),
    ];
    let node = if size < GB { 4096 } else { 8192 };
    let list = |node, max_key, attributes, compare, records| List { node, max_key, attributes, compare, records };
    let lists = [
        (&pieces, list(4096, 10, 2, 0, Vec::new())),
        (&attributes, list(8192, 266, 6, 0, Vec::new())),
        // This number means that upper and lower case are the same.
        (&files, list(node, 516, 6, 0xCF, records)),
    ];
    for (fork, l) in lists {
        part.zeros.push(at(fork)..at(fork) + fork.size);
        part.blocks.push((at(fork), l.nodes(fork.size)));
    }

    let mut b = vec![0u8; bs as usize];
    put_be32(&mut b, 0, JOURNAL_FLAGS);
    put_be64(&mut b, 36, at(&journal));
    put_be64(&mut b, 44, journal.size);
    part.blocks.push((at(&info), b));
    // Whatever is behind it belongs to an earlier journal and does not matter.
    part.zeros.push(at(&journal)..at(&journal) + 4096);

    // The copy of the header is always at the same distance from the end.
    let copy = size - 1024;
    let mut bits = vec![0u8; bitmap.size as usize];
    for n in (0..used).chain(copy / bs..total) {
        bits[(n / 8) as usize] |= 0x80 >> (n % 8);
    }
    let free = total - used - (total - copy / bs);
    part.blocks.push((at(&bitmap), bits));

    let mut h = vec![0u8; VOLUME_HEADER_SIZE];
    put_be16(&mut h, 0, SIG_HFS_PLUS);
    put_be16(&mut h, 2, 4);
    put_be32(&mut h, 4, ATTR_UNMOUNTED | ATTR_JOURNALED | ATTR_UNUSED_NODES_FIXED);
    put_be32(&mut h, 8, NEW);
    put_be32(&mut h, 12, info.extents[0].start);
    put_be32(&mut h, 16, now.saturating_add_signed(time_zone));
    [20, 28].into_iter().for_each(|at| put_be32(&mut h, at, now));
    put_be32(&mut h, 32, 2);
    put_be32(&mut h, 40, bs as u32);
    put_be32(&mut h, 44, total as u32);
    put_be32(&mut h, 48, free as u32);
    // New files begin a little later, so that the list of files can grow in one piece.
    let room = 4 * u64::from(files.blocks);
    put_be32(&mut h, 52, (used + if room < total / 8 { room } else { 0 }) as u32);
    // Files grow by so much, and that has to be a number of whole blocks.
    [56, 60].into_iter().for_each(|at| put_be32(&mut h, at, bs.max(65536) as u32));
    put_be32(&mut h, 64, second + 1);
    // Names only have characters that every Mac has.
    put_be64(&mut h, 72, 1);
    h[104..112].copy_from_slice(&random::<8>());
    for (at, fork) in [(112, &bitmap), (192, &pieces), (272, &files), (352, &attributes)] {
        fork.write(&mut h[at..]);
    }
    // Old programs look for a system at the start.
    part.zeros.push(0..bs);
    part.zeros.push(size - bs..size);
    part.blocks.push((VOLUME_HEADER_OFFSET, h.clone()));
    part.blocks.push((copy, h));
    (size, part)
}
