//! Makes empty APFS containers of any size, with the same structures `newfs_apfs` creates on a Mac.
//! Only the date and the name of the program differ.

use super::crypt::{self, Encryption};
use hfsplus::apfs::blocks::checksum;
use hfsplus::device::BlockDevice;
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use super::Op;

pub const SIZE: usize = 4096;
type Block = Arc<[u8; SIZE]>;
/// Everything on a disk that is not zero.
pub type Contents = HashMap<u64, Block>;

/// A disk in memory that only needs space for what is on it.
pub struct Disk {
    count: u64,
    blocks: RwLock<Contents>,
    log: Mutex<Option<Vec<Op>>>,
    pub broken: AtomicBool,
    /// Fails after that many reads. Zero means never.
    pub reads_left: AtomicU64,
    /// This write fails, counted from now on, and only this one. Zero means none.
    pub write_fails_in: AtomicU64,
    /// After that, nothing can be read either, until `reads_left` is zero again.
    pub reads_fail_then: AtomicBool,
    /// Seconds the computer has slept.
    slept: AtomicU64,
}

impl Disk {
    pub fn new(count: u64, blocks: Contents) -> Arc<Disk> {
        Arc::new(Disk {
            count,
            blocks: RwLock::new(blocks),
            log: Mutex::new(None),
            broken: AtomicBool::new(false),
            reads_left: AtomicU64::new(0),
            write_fails_in: AtomicU64::new(0),
            reads_fail_then: AtomicBool::new(false),
            slept: AtomicU64::new(0),
        })
    }
    /// The computer sleeps. In the meantime, somebody else may put other contents on the disk.
    pub fn sleep(&self, new: Option<Contents>) {
        self.slept.fetch_add(60, Ordering::Relaxed);
        if let Some(new) = new {
            *self.blocks.write().unwrap() = new;
        }
    }
    pub fn count(&self) -> u64 {
        self.count
    }
    pub fn contents(&self) -> Contents {
        self.blocks.read().unwrap().clone()
    }
    pub fn start_log(&self) {
        *self.log.lock().unwrap() = Some(Vec::new());
    }
    pub fn take_log(&self) -> Vec<Op> {
        self.log.lock().unwrap().take().unwrap_or_default()
    }
    fn check(&self, offset: u64, len: usize) -> io::Result<()> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(io::Error::other("the drive is gone"));
        }
        let inside = offset.checked_add(len as u64).is_some_and(|end| end <= self.size());
        if inside { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    }
}

/// Writes into the contents of a disk. Zeros only need space where there was something else.
pub fn store(blocks: &mut Contents, offset: u64, data: &[u8]) {
    static ZEROS: [u8; SIZE] = [0; SIZE];
    let mut done = 0;
    while done < data.len() {
        let (no, at) = ((offset + done as u64) / SIZE as u64, (offset + done as u64) as usize % SIZE);
        let n = (SIZE - at).min(data.len() - done);
        let part = &data[done..done + n];
        if part != &ZEROS[..n] || blocks.contains_key(&no) {
            let b = blocks.entry(no).or_insert_with(|| Arc::new([0; SIZE]));
            Arc::make_mut(b)[at..at + n].copy_from_slice(part);
        }
        done += n;
    }
}

impl BlockDevice for Disk {
    fn size(&self) -> u64 {
        self.count * SIZE as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(offset, buf.len())?;
        if self.reads_left.load(Ordering::Relaxed) > 0 && self.reads_left.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.reads_left.store(1, Ordering::Relaxed);
            return Err(io::Error::other("bad spot"));
        }
        let blocks = self.blocks.read().unwrap();
        let mut done = 0;
        while done < buf.len() {
            let (no, at) = ((offset + done as u64) / SIZE as u64, (offset + done as u64) as usize % SIZE);
            let n = (SIZE - at).min(buf.len() - done);
            match blocks.get(&no) {
                Some(b) => buf[done..done + n].copy_from_slice(&b[at..at + n]),
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.check(offset, buf.len())?;
        if self.write_fails_in.load(Ordering::Relaxed) > 0 && self.write_fails_in.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.reads_left.store(self.reads_fail_then.load(Ordering::Relaxed).into(), Ordering::Relaxed);
            return Err(io::Error::other("bad spot"));
        }
        store(&mut self.blocks.write().unwrap(), offset, buf);
        if let Some(log) = &mut *self.log.lock().unwrap() {
            log.push(Op::Write(offset, buf.to_vec()));
        }
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.check(0, 0)?;
        if let Some(log) = &mut *self.log.lock().unwrap() {
            log.push(Op::Flush);
        }
        Ok(())
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        let t = Duration::from_secs(self.slept.load(Ordering::Relaxed));
        (t, t)
    }
}

/// Finds the container in an image and takes it out.
pub fn load(image: &[u8]) -> Arc<Disk> {
    let start = (0..image.len()).step_by(512).find(|&at| &image[at + 32..at + 36] == b"NXSB").unwrap();
    let count = u64::from_le_bytes(image[start + 40..start + 48].try_into().unwrap());
    let mut contents = Contents::new();
    let blocks = image[start..].chunks_exact(SIZE).take(count as usize).enumerate();
    for (no, b) in blocks.filter(|(_, b)| b.iter().any(|&x| x != 0)) {
        store(&mut contents, (no * SIZE) as u64, b);
    }
    Disk::new(count, contents)
}

/// The same for a `.sparseimage`, which only has the parts of a disk that were ever used.
pub fn load_sparse(image: &[u8]) -> Arc<Disk> {
    let be = |at: usize| u32::from_be_bytes(image[at..at + 4].try_into().unwrap());
    assert_eq!(&image[..4], b"sprs");
    let part = be(8) as u64 * 512;
    // Every entry of the table says which part of the disk comes next in the file.
    let mut parts: Vec<(u64, usize)> = (0..1008)
        .filter(|&i| be(64 + 4 * i) != 0)
        .map(|i| ((be(64 + 4 * i) as u64 - 1) * part, 4096 + i * part as usize))
        .collect();
    parts.sort();
    let find = |(at, file): &(u64, usize)| {
        let data = &image[*file..(*file + part as usize).min(image.len())];
        let start = (0..data.len()).step_by(512).find(|&o| data.len() >= o + 48 && &data[o + 32..o + 36] == b"NXSB")?;
        Some((at + start as u64, u64::from_le_bytes(data[start + 40..start + 48].try_into().unwrap())))
    };
    let (start, count) = parts.iter().find_map(find).unwrap();
    let mut contents = Contents::new();
    for (at, file) in parts {
        let data = &image[file..(file + part as usize).min(image.len())];
        for (i, b) in data.chunks(512).enumerate().filter(|(_, b)| b.iter().any(|&x| x != 0)) {
            let place = at + i as u64 * 512;
            if place >= start && place < start + count * SIZE as u64 {
                store(&mut contents, place - start, b);
            }
        }
    }
    Disk::new(count, contents)
}

/// Puts changed contents back into the `.sparseimage` they come from. New parts follow at its end.
pub fn save_sparse(image: &[u8], contents: &Contents) -> Vec<u8> {
    let mut out = image.to_vec();
    let be = |b: &[u8], at: usize| u32::from_be_bytes(b[at..at + 4].try_into().unwrap());
    let part = be(image, 8) as u64 * 512;
    let mut parts: HashMap<u64, usize> = (0..1008).map(|i| (be(image, 64 + 4 * i) as u64, i)).filter(|p| p.0 != 0).collect();
    out.resize(4096 + parts.len() * part as usize, 0);
    let start = sparse_start(image);
    let mut list: Vec<_> = contents.iter().collect();
    list.sort_by_key(|b| b.0);
    for (no, b) in list {
        for (i, sector) in b.chunks(512).enumerate() {
            let at = start + no * SIZE as u64 + i as u64 * 512;
            let next = parts.len();
            let known = *parts.entry(at / part + 1).or_insert_with(|| {
                assert!(next < 1008);
                out[64 + 4 * next..68 + 4 * next].copy_from_slice(&((at / part + 1) as u32).to_be_bytes());
                out.resize(out.len() + part as usize, 0);
                next
            });
            let place = 4096 + known * part as usize + (at % part) as usize;
            out[place..place + 512].copy_from_slice(sector);
        }
    }
    out
}

/// Where the container begins on the disk in a `.sparseimage`.
fn sparse_start(image: &[u8]) -> u64 {
    let part = u32::from_be_bytes(image[8..12].try_into().unwrap()) as u64 * 512;
    let mut found: Vec<u64> = (4096..image.len() - 48)
        .step_by(512)
        .filter(|&o| &image[o + 32..o + 36] == b"NXSB")
        .map(|o| {
            let nth = (o - 4096) / part as usize;
            let entry = u32::from_be_bytes(image[64 + 4 * nth..68 + 4 * nth].try_into().unwrap()) as u64;
            (entry - 1) * part + ((o - 4096) as u64 % part)
        })
        .collect();
    found.sort();
    found[0]
}

fn p16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn p32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn p64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Completes a block and encrypts it for its place.
fn closed(mut b: Vec<u8>, no: u64, key: &[u8; 32]) -> Vec<u8> {
    let sum = checksum(&b);
    p64(&mut b, 0, sum);
    crypt::encrypt(key, no * SIZE as u64 / 512, 512, &mut b);
    b
}

const PHYSICAL: u32 = 0x4000_0000;
const EPHEMERAL: u32 = 0x8000_0000;
const ENCRYPTED_NODE: u32 = 0x1000_0000;
/// 2 January 2024 in nanoseconds since 1970.
const DATE: u64 = 1_704_200_000_000_000_000;

fn object(oid: u64, kind: u32, sub: u32) -> Vec<u8> {
    let mut b = vec![0; SIZE];
    p64(&mut b, 8, oid);
    p64(&mut b, 16, 1);
    p32(&mut b, 24, kind);
    p32(&mut b, 28, sub);
    b
}

/// A tree that is only a root. `fixed` has the size of keys and values.
fn tree(oid: u64, kind: u32, sub: u32, properties: u32, fixed: Option<(usize, usize)>, records: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut b = object(oid, kind, sub);
    let end = SIZE - 40;
    let table = match fixed {
        Some((k, v)) => ((end - 56) / (k + v + 4)).next_multiple_of(8) * 4,
        None => records.len().next_multiple_of(8).max(8) * 8,
    };
    p16(&mut b, 32, if fixed.is_some() { 7 } else { 3 });
    p32(&mut b, 36, records.len() as u32);
    p16(&mut b, 42, table as u16);
    let (mut k, mut v) = (0, 0);
    for (i, (key, value)) in records.iter().enumerate() {
        b[56 + table + k..][..key.len()].copy_from_slice(key);
        v += value.len();
        b[end - v..][..value.len()].copy_from_slice(value);
        match fixed {
            Some(_) => {
                p16(&mut b, 56 + 4 * i, k as u16);
                p16(&mut b, 58 + 4 * i, v as u16);
            }
            None => [k, key.len(), v, value.len()].iter().enumerate().for_each(|(j, n)| p16(&mut b, 56 + 8 * i + 2 * j, *n as u16)),
        }
        k += key.len();
    }
    p16(&mut b, 44, k as u16);
    p16(&mut b, 46, (end - 56 - table - k - v) as u16);
    p16(&mut b, 48, 0xFFFF);
    p16(&mut b, 52, 0xFFFF);
    p32(&mut b, end, properties);
    p32(&mut b, end + 4, SIZE as u32);
    let (fk, fv) = fixed.unwrap_or((0, 0));
    p32(&mut b, end + 8, fk as u32);
    p32(&mut b, end + 12, fv as u32);
    p32(&mut b, end + 16, records.iter().map(|r| r.0.len()).max().unwrap_or(fk) as u32);
    p32(&mut b, end + 20, records.iter().map(|r| r.1.len()).max().unwrap_or(fv) as u32);
    p64(&mut b, end + 24, records.len() as u64);
    p64(&mut b, end + 32, 1);
    b
}

/// A volume that is going to be created.
#[derive(Clone)]
pub struct Wanted {
    pub name: &'static str,
    pub case_sensitive: bool,
    /// The most it may take up, in blocks.
    pub quota: u64,
    /// For an encrypted volume.
    pub password: Option<&'static str>,
}

/// Opens all encrypted volumes that tests make.
pub const PASSWORD: &str = "geheim";

thread_local! {
    /// Whether [`volume`] makes encrypted ones. Some tests run a second time like that, in a program of their
    /// own or one by one. `mac/run.sh` asks for it with a variable.
    pub static ENCRYPTED: Cell<bool> = Cell::new(env!("CARGO_CRATE_NAME").ends_with("encrypted") || only_encrypted());
}

pub fn only_encrypted() -> bool {
    std::env::var_os("APFS_ENCRYPTED").is_some()
}

pub fn volume(name: &'static str) -> Wanted {
    Wanted { name, case_sensitive: false, quota: 0, password: ENCRYPTED.get().then_some(PASSWORD) }
}

/// The most nodes that the queues for the pool and for the whole container may have on a Mac. There have
/// to be enough of them for a certain share of all blocks, with 142 entries each. If one node is not
/// enough, there are at least three, because two of them need another one above. macOS does not open
/// containers with a limit of two.
pub fn queue_limits(count: u64) -> (u64, u64) {
    let nodes = |needed: u64| if needed == 2 { 3 } else { needed };
    let chunks = count.div_ceil(32768);
    let pool = 3 * (chunks + chunks.div_ceil(126));
    let share = if count < 262_144 { 32 } else { 16 };
    (nodes(pool.div_ceil(8 * 142)), nodes(count.div_ceil(142 * share)).min(512))
}

/// An empty container with this many blocks, as if a current Mac had already opened it. A Mac only
/// accepts one volume for every 512 MB, rounded up.
pub fn blank(count: u64, volumes: &[Wanted]) -> Arc<Disk> {
    let mut blocks = Contents::new();
    let mut put = |no: u64, mut b: Vec<u8>, sealed: bool| {
        if sealed {
            let sum = checksum(&b);
            p64(&mut b, 0, sum);
        }
        store(&mut blocks, no * SIZE as u64, &b);
    };
    let chunks = count.div_ceil(32768);
    let lists = chunks.div_ceil(126);
    assert!(lists <= 500, "lists of lists are only in containers from real Macs");
    let (pool_limit, limit) = queue_limits(count);
    // A checkpoint
    // has to have room for all of them several times, otherwise macOS refuses to mount the volumes.
    let (area, data) = if count > 32768 { (16, 992) } else { (8, 36 * limit + 16) };
    let pool = 3 * (chunks + lists);
    let maps = pool.div_ceil(32768);
    let ring_at = 1 + area + data;
    let pool_at = ring_at + 16 * maps;
    let mut next = pool_at + pool;
    let mut new = || {
        next += 1;
        next - 1
    };

    // A keybag is only hidden with the number of its owner.
    let keybag = |no: u64, kind: u32, id: &crypt::Id, entries: &[(crypt::Id, u16, Vec<u8>)]| {
        let mut b = [object(no, kind, 0)[..32].to_vec(), crypt::keybag(entries)].concat();
        b.resize(SIZE, 0);
        closed(b, no, &[*id, *id].concat().try_into().unwrap())
    };
    let mut keys = Vec::new();

    let (map, map_tree) = (new(), new());
    let mut objects = Vec::new();
    for (i, v) in volumes.iter().enumerate() {
        let oid = 1026 + 10 * i as u64;
        let [superblock, vol_map, vol_tree, files, used, snapshots] = [(); 6].map(|()| new());
        let id = [0x40 + i as u8; 16];
        let key = v.password.map(|p| {
            let encryption = Encryption::with(&[p]);
            let (volume_key, users) = encryption.records(&id);
            let place = new();
            put(place, keybag(place, crypt::FOR_VOLUME, &id, &users), false);
            keys.push((id, 3, [place, 1].map(u64::to_le_bytes).concat()));
            keys.push((id, 2, volume_key));
            encryption.key(&id)
        });
        objects.push(([oid, 1].map(u64::to_le_bytes).concat(), [(SIZE as u64) << 32, superblock].map(u64::to_le_bytes).concat()));

        let name = |id: u64, n: &str, number: u32| {
            let key = [&(id | 9 << 60).to_le_bytes()[..], &(number << 10 | (n.len() as u32 + 1)).to_le_bytes(), n.as_bytes(), &[0]].concat();
            let to = if n == "root" { 2u64 } else { 3 };
            (key, [&to.to_le_bytes()[..], &DATE.to_le_bytes(), &4u16.to_le_bytes()].concat())
        };
        let folder = |id: u64, n: &str| {
            let mut v = vec![0; 92];
            p64(&mut v, 0, 1);
            p64(&mut v, 8, id);
            [16, 24, 32, 40].into_iter().for_each(|at| p64(&mut v, at, DATE));
            p64(&mut v, 48, 0x8000);
            p32(&mut v, 64, 1);
            p32(&mut v, 72, 99);
            p32(&mut v, 76, 99);
            p16(&mut v, 80, 0o040_755);
            let used = (n.len() + 1).next_multiple_of(8);
            v.extend([1, 0, used as u8, 0, 4, 2, n.len() as u8 + 1, 0]);
            v.extend(n.as_bytes());
            v.resize(100 + used, 0);
            ((id | 3 << 60).to_le_bytes().to_vec(), v)
        };
        let mut records = vec![name(1, "private-dir", 0x2B_29A3), name(1, "root", 0x2D_9C79), folder(2, "root"), folder(3, "private-dir")];
        if let Some(key) = &key {
            // macOS adds this with the first file. All fields but the number of users are empty.
            records.push(((4u64 | 7 << 60).to_le_bytes().to_vec(), [vec![1], vec![0; 23]].concat()));
            put(files, closed(tree(oid + 2, ENCRYPTED_NODE | 2, 14, 0x42, None, &records), files, key), false);
        } else {
            put(files, tree(oid + 2, 2, 14, 0x42, None, &records), true);
        }
        put(used, tree(used, PHYSICAL | 2, 15, 0x52, None, &[]), true);
        put(snapshots, tree(snapshots, PHYSICAL | 2, 16, 0x52, None, &[]), true);
        let marks = if key.is_some() { 4 } else { 0 };
        let entry = ([oid + 2, 1].map(u64::to_le_bytes).concat(), [(SIZE as u64) << 32 | marks, files].map(u64::to_le_bytes).concat());
        put(vol_tree, tree(vol_tree, PHYSICAL | 2, 11, 0x12, Some((16, 16)), &[entry]), true);
        let mut b = object(vol_map, PHYSICAL | 11, 0);
        p32(&mut b, 40, PHYSICAL | 2);
        p32(&mut b, 44, PHYSICAL | 2);
        p64(&mut b, 48, vol_tree);
        put(vol_map, b, true);

        let mut b = object(oid, 13, 0);
        b[32..36].copy_from_slice(b"APSB");
        p32(&mut b, 36, i as u32);
        p64(&mut b, 40, 2);
        // macOS 26 first creates such a volume and then encrypts it, and notes that this has happened.
        p64(&mut b, 56, if v.case_sensitive { 8 } else { 1 } | if key.is_some() { 4 } else { 0 });
        p64(&mut b, 64, DATE);
        p64(&mut b, 80, v.quota);
        p64(&mut b, 88, 5);
        for (at, n) in [(96, 5), (104, 6), (112, 1)] {
            p16(&mut b, at, n);
        }
        for (at, n) in [(116, 2), (120, PHYSICAL | 2), (124, PHYSICAL | 2)] {
            p32(&mut b, at, n);
        }
        for (at, n) in [(128, vol_map), (136, oid + 2), (144, used), (152, snapshots), (176, 16), (256, DATE), (264, if key.is_some() { 8 } else { 1 })] {
            p64(&mut b, at, n);
        }
        b[240..256].copy_from_slice(&id);
        b[272..272 + 9].copy_from_slice(b"test 1.0\0");
        p64(&mut b, 304, DATE);
        p64(&mut b, 312, 1);
        b[704..704 + v.name.len()].copy_from_slice(v.name.as_bytes());
        p32(&mut b, 960, 3);
        put(superblock, b, true);
    }
    put(map_tree, tree(map_tree, PHYSICAL | 2, 11, 0x12, Some((16, 16)), &objects), true);
    let mut b = object(map, PHYSICAL | 11, 0);
    p32(&mut b, 32, 1);
    p32(&mut b, 40, PHYSICAL | 2);
    p32(&mut b, 44, PHYSICAL | 2);
    p64(&mut b, 48, map_tree);
    put(map, b, true);
    let container_id = [0x31; 16];
    let keys = (!keys.is_empty()).then(|| {
        let place = new();
        put(place, keybag(place, crypt::FOR_CONTAINER, &container_id, &keys), false);
        place
    });

    // Everything up to here is in use, and the first two parts of the pool and more are for telling so.
    let in_use = next;
    assert!(in_use < count);
    let used_in = |c: u64| in_use.saturating_sub(c * 32768).min(32768);
    let bitmaps = in_use.div_ceil(32768);
    let mut free = 0;
    for i in 0..lists {
        let place = pool_at + i;
        let mut b = object(place, PHYSICAL | 7, 0);
        let n = (chunks - i * 126).min(126);
        p32(&mut b, 32, i as u32);
        p32(&mut b, 36, n as u32);
        for j in 0..n {
            let (c, at) = (i * 126 + j, 40 + 32 * j as usize);
            let len = (count - c * 32768).min(32768);
            let unused = len - used_in(c);
            p64(&mut b, at, 1);
            p64(&mut b, at + 8, c * 32768);
            p32(&mut b, at + 16, len as u32);
            p32(&mut b, at + 20, unused as u32);
            p64(&mut b, at + 24, if used_in(c) > 0 { pool_at + lists + c } else { 0 });
            free += unused;
        }
        put(place, b, true);
    }
    let bits = |n: u64| {
        let mut b = vec![0u8; SIZE];
        (0..n as usize).for_each(|i| b[i / 8] |= 1 << (i % 8));
        b
    };
    (0..bitmaps).for_each(|c| put(pool_at + lists + c, bits(used_in(c)), false));
    (0..maps).for_each(|i| put(ring_at + i, bits((lists + bitmaps).saturating_sub(i * 32768).min(32768)), false));

    // Above 3 TB, there are too many lists for a single block.
    let manager_blocks = (2520 + 48 * maps as usize + 8 * lists as usize).next_multiple_of(SIZE) / SIZE;
    let mut b = object(1024, EPHEMERAL | 5, 0);
    b.resize(manager_blocks * SIZE, 0);
    // Lists of different length follow the fixed part.
    let (changes, m) = (2520, maps as usize);
    let (current, following) = (changes + 8 * m, changes + 8 * m + (2 * m).next_multiple_of(8));
    let places = following + 32 * m;
    let second = places as u32 + 8 * lists as u32;
    for (at, n) in [(32, SIZE as u32), (36, 32768), (40, 126), (44, 507), (64, lists as u32), (80, places as u32), (128, second)] {
        p32(&mut b, at, n);
    }
    for (at, n) in [(48, count), (56, chunks), (72, free), (152, pool), (168, ring_at), (176, pool_at), (208, 1027), (248, 1028)] {
        p64(&mut b, at, n);
    }
    for (at, n) in [(144, 1), (148, 16), (160, maps as u32), (164, 16 * maps as u32), (336, 1), (340, changes as u32)] {
        p32(&mut b, at, n);
    }
    p32(&mut b, 324, changes as u32);
    p32(&mut b, 328, current as u32);
    p32(&mut b, 332, following as u32);
    p16(&mut b, 224, pool_limit as u16);
    p16(&mut b, 264, limit as u16);
    // The first places of the ring are in use, the others wait in a row.
    let slots = 16 * maps as usize;
    for i in 0..slots {
        let is_last = i < maps as usize || i + 1 == slots;
        p16(&mut b, following + 2 * i, if is_last { 0xFFFF } else { i as u16 + 1 });
    }
    for i in 0..maps as usize {
        p64(&mut b, changes + 8 * i, 1);
        p16(&mut b, current + 2 * i, i as u16);
    }
    p16(&mut b, 320, maps as u16);
    p16(&mut b, 322, slots as u16 - 1);
    (0..lists).for_each(|i| p64(&mut b, places + 8 * i as usize, pool_at + i));
    let mut reaper = object(1025, EPHEMERAL | 17, 0);
    p64(&mut reaper, 32, 1);
    p32(&mut reaper, 64, 1);
    p32(&mut reaper, 108, SIZE as u32 - 112);
    let queue = |oid| tree(oid, EPHEMERAL | 2, 9, 0xE, Some((16, 8)), &[]);
    let mut temporary = vec![b, reaper, queue(1027), queue(1028)];
    if keys.is_some() {
        // What was needed for that is already deleted, but the list of what has to be deleted stays.
        let reaper = &mut temporary[1];
        for (at, n) in [(32, 2), (40, 1), (48, 1030), (56, 1030), (80, 1026), (96, 1)] {
            p64(reaper, at, n);
        }
        for (at, n) in [(68, 1), (72, PHYSICAL | 0x19), (76, SIZE as u32), (104, 3)] {
            p32(reaper, at, n);
        }
        let mut b = object(1030, EPHEMERAL | 18, 0);
        for (at, n) in [(44, 100), (52, u32::MAX), (56, u32::MAX)] {
            p32(&mut b, at, n);
        }
        (0..100).for_each(|i| p32(&mut b, 64 + 40 * i, if i == 99 { u32::MAX } else { i as u32 + 1 }));
        temporary.push(b);
    }
    let mut list = object(1, PHYSICAL | 12, 0);
    p32(&mut list, 32, 1);
    p32(&mut list, 36, temporary.len() as u32);
    let used_data = (temporary.len() - 1 + manager_blocks) as u32;
    let mut place = 1 + area;
    for (i, b) in temporary.into_iter().enumerate() {
        let at = 40 + 40 * i;
        list[at..at + 8].copy_from_slice(&b[24..32]);
        p32(&mut list, at + 8, b.len() as u32);
        list[at + 24..at + 32].copy_from_slice(&b[8..16]);
        p64(&mut list, at + 32, place);
        place += (b.len() / SIZE) as u64;
        put(place - (b.len() / SIZE) as u64, b, true);
    }
    put(1, list, true);

    let mut b = object(1, EPHEMERAL | 1, 0);
    b[32..36].copy_from_slice(b"NXSB");
    b[72..88].copy_from_slice(&container_id);
    if let Some(place) = keys {
        // Encrypted without the help of a chip, and where the keys are.
        [(1264, 4), (1296, place), (1304, 1)].into_iter().for_each(|(at, n)| p64(&mut b, at, n));
    }
    for (at, n) in [(36, SIZE as u32), (104, area as u32), (108, data as u32), (128, 2), (132, used_data), (140, 2), (148, used_data), (180, count.div_ceil(131_072).min(100) as u32)] {
        p32(&mut b, at, n);
    }
    let first_free = 1040 + 10 * volumes.len() as u64;
    for (at, n) in [(40, count), (64, 2), (88, first_free), (96, 2), (112, 1), (120, 1 + area), (152, 1024), (160, map), (168, 1025)] {
        p64(&mut b, at, n);
    }
    (0..volumes.len()).for_each(|i| p64(&mut b, 184 + 8 * i, 1026 + 10 * i as u64));
    p64(&mut b, 1312, (if count > 32768 { 8 } else { limit }) << 32 | 0x4_0001);
    put(2, b.clone(), true);
    put(0, b, true);
    let disk = Disk::new(count, blocks);
    // The Mac that is going to judge the container can be another one.
    let version = std::env::var("APFS_VERSION").ok().and_then(|v| v.parse().ok());
    opened_by(&disk, version.unwrap_or(2811160007000004));
    disk
}

/// Notes the version of APFS on the newest Mac that has opened a container.
pub fn opened_by(disk: &Disk, version: u64) {
    edit_blocks(disk, |b| &b[32..36] == b"NXSB", |b| p64(b, 1384, version));
}

/// Changes all blocks that are of a certain kind.
pub fn edit_blocks(disk: &Disk, which: impl Fn(&[u8]) -> bool, edit: impl Fn(&mut [u8])) {
    for b in disk.blocks.write().unwrap().values_mut().filter(|b| which(&b[..])) {
        let b = &mut Arc::make_mut(b)[..];
        edit(b);
        let sum = checksum(b);
        p64(b, 0, sum);
    }
}
