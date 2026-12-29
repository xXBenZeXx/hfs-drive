//! Helpers for tests with disk images. The images were made with Apple's own `mkfs.hfsplus`,
//! and Apple's `fsck.hfsplus` judges the results if it is installed (in WSL on Windows).
#![allow(dead_code)]

pub mod apfs;
pub mod blank;
pub mod check;
pub mod corestorage;
pub mod crypt;
pub mod damage;
pub mod exfat;
pub mod forks;
pub mod image;
pub mod trouble;
pub mod work;

use hfsplus::device::BlockDevice;
use hfsplus::any;
use hfsplus::fs::{Basics, FileSystem, Handle};
use hfsplus::volume::Volume;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

/// A disk in memory that can remember every single write and can break.
pub struct MemDevice {
    data: RwLock<Vec<u8>>,
    log: Mutex<Option<Vec<Op>>>,
    pub broken: AtomicBool,
    /// Seconds the computer has slept.
    slept: AtomicU64,
}

impl MemDevice {
    pub fn new(data: Vec<u8>) -> Arc<Self> {
        let (log, broken, slept) = (Mutex::new(None), AtomicBool::new(false), AtomicU64::new(0));
        Arc::new(MemDevice { data: RwLock::new(data), log, broken, slept })
    }
    pub fn start_log(&self) {
        *self.log.lock().unwrap() = Some(Vec::new());
    }
    pub fn take_log(&self) -> Vec<Op> {
        self.log.lock().unwrap().take().unwrap_or_default()
    }
    /// Puts other contents on the disk, as if somebody else had used it.
    pub fn replace(&self, data: Vec<u8>) {
        *self.data.write().unwrap() = data;
    }
    /// The computer sleeps. In the meantime, somebody else may put other contents on the disk.
    pub fn sleep(&self, new: Option<Vec<u8>>) {
        self.slept.fetch_add(60, Ordering::Relaxed);
        if let Some(new) = new {
            self.replace(new);
        }
    }
    pub fn snapshot(&self) -> Vec<u8> {
        self.data.read().unwrap().clone()
    }
    fn check(&self, offset: u64, len: usize) -> io::Result<std::ops::Range<usize>> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(io::Error::other("the drive is gone"));
        }
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.size() => Ok(offset as usize..end as usize),
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

impl BlockDevice for MemDevice {
    fn size(&self) -> u64 {
        self.data.read().unwrap().len() as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let r = self.check(offset, buf.len())?;
        buf.copy_from_slice(&self.data.read().unwrap()[r]);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let r = self.check(offset, buf.len())?;
        self.data.write().unwrap()[r].copy_from_slice(buf);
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

pub fn image(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../core/tests/images").join(format!("{name}.z"));
    let packed = std::fs::read(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    miniz_oxide::inflate::decompress_to_vec_zlib(&packed).expect("valid test image")
}

pub fn mount(data: Vec<u8>, write: bool) -> (Arc<MemDevice>, FileSystem) {
    let dev = MemDevice::new(data);
    let vol = Volume::open(dev.clone(), write).unwrap();
    (dev, FileSystem::new(vol))
}

pub fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub fn s(n: &[u16]) -> String {
    String::from_utf16_lossy(n)
}

/// Shortcuts for paths written as ordinary text.
pub trait Easy {
    type Handle;
    fn put(&self, path: &str, data: &[u8]);
    fn get(&self, path: &str) -> Vec<u8>;
    fn mkdir(&self, path: &str);
    fn names(&self, path: &str) -> Vec<String>;
    fn at(&self, path: &str) -> Self::Handle;
    fn mv(&self, from: &str, to: &str);
    fn rm(&self, path: &str);
}

macro_rules! easy {
    ($fs:ty, $handle:ty) => {
impl Easy for $fs {
    type Handle = $handle;
    fn put(&self, path: &str, data: &[u8]) {
        let h = match self.create(&w(path), false, &Basics::default()) {
            Ok((h, _)) => h,
            Err(hfsplus::Error::Exists) => {
                let h = self.at(path);
                self.overwrite(&h, &Basics::default()).unwrap();
                h
            }
            Err(e) => panic!("{path}: {e}"),
        };
        for (i, part) in data.chunks(300_000).enumerate() {
            assert_eq!(self.write(&h, Some(i as u64 * 300_000), part, false).unwrap().0, part.len());
        }
        self.close(h).unwrap();
    }
    fn get(&self, path: &str) -> Vec<u8> {
        let h = self.at(path);
        let size = self.info(&h).size;
        let mut buf = vec![0u8; size as usize + 10];
        let n = self.read(&h, 0, &mut buf).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(n as u64, size, "{path}");
        buf.truncate(n);
        self.close(h).unwrap();
        buf
    }
    fn mkdir(&self, path: &str) {
        let (h, _) = self.create(&w(path), true, &Basics::default()).unwrap_or_else(|e| panic!("{path}: {e}"));
        self.close(h).unwrap();
    }
    fn names(&self, path: &str) -> Vec<String> {
        let h = self.at(path);
        let all = self.list(&h).unwrap();
        assert!(all.is_whole, "{path}");
        let mut list: Vec<String> = all.entries.iter().map(|e| s(&e.name)).collect();
        self.close(h).unwrap();
        list.sort();
        list
    }
    fn at(&self, path: &str) -> $handle {
        self.open(&w(path)).unwrap_or_else(|e| panic!("{path}: {e}")).0
    }
    fn mv(&self, from: &str, to: &str) {
        self.rename(&w(from), &w(to), false).unwrap_or_else(|e| panic!("{from} -> {to}: {e}"));
    }
    fn rm(&self, path: &str) {
        self.can_delete(&w(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        self.delete(&w(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
}
    };
}
easy!(FileSystem, Handle);
easy!(any::FileSystem, any::Handle);

/// Compresses a file like macOS does: the description of it, and the resource fork if the
/// method keeps the contents there.
pub fn packed(method: u32, data: &[u8], pack: impl Fn(&[u8]) -> Vec<u8>) -> (Vec<u8>, Vec<u8>) {
    const CHUNK: usize = 65536;
    let mut head = b"fpmc".to_vec();
    head.extend(method.to_le_bytes());
    head.extend((data.len() as u64).to_le_bytes());
    let chunks: Vec<Vec<u8>> = data.chunks(CHUNK).map(pack).collect();
    let mut fork = Vec::new();
    match method {
        3 | 7 | 11 => head.extend(&chunks[0]),
        4 => {
            let mut body = (chunks.len() as u32).to_le_bytes().to_vec();
            let mut at = 4 + chunks.len() * 8;
            for c in &chunks {
                body.extend((at as u32).to_le_bytes());
                body.extend((c.len() as u32).to_le_bytes());
                at += c.len();
            }
            body.extend(chunks.concat());
            let len = body.len() as u32;
            fork.extend([256, 256 + 4 + len, 4 + len, 50].map(u32::to_be_bytes).concat());
            fork.resize(256, 0);
            fork.extend(len.to_be_bytes());
            fork.extend(body);
            // A list that only says that there is one resource, called "cmpf".
            fork.extend([0; 24]);
            fork.extend([0, 28, 0, 50, 0, 0]);
            fork.extend(b"cmpf");
            fork.extend([0, 0, 0, 10, 0, 1, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        _ => {
            let mut at = (chunks.len() as u32 + 1) * 4;
            fork.extend(at.to_le_bytes());
            for c in &chunks {
                at += c.len() as u32;
                fork.extend(at.to_le_bytes());
            }
            fork.extend(chunks.concat());
        }
    }
    (head, fork)
}

// ---- partition tables ----

pub const EFI: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const HFS: &str = "48465300-0000-11AA-AA11-00306543ECAC";
pub const APFS: &str = "7C3457EF-0000-11AA-AA11-00306543ECAC";
pub const CORE_STORAGE: &str = "53746F72-6167-11AA-AA11-00306543ECAC";
pub const APPLE_RAID: &str = "52414944-0000-11AA-AA11-00306543ECAC";
pub const APPLE_BOOT: &str = "426F6F74-0000-11AA-AA11-00306543ECAC";
pub const WINDOWS_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

/// A type number the way it is stored on disk.
fn guid(text: &str) -> Vec<u8> {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    let mut b: Vec<u8> = (0..16).map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap()).collect();
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    b
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut c, &b| {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 };
        }
        c
    })
}

/// A disk with the partition table of current Macs. Windows accepts it as well.
pub fn gpt(sector: usize, parts: &[(&str, &[u8])]) -> Vec<u8> {
    let entries = 128 * 128 / sector;
    let first = (2 + entries).next_multiple_of(8);
    let mut table = vec![0u8; 128 * 128];
    let mut disk = vec![0u8; first * sector];
    for (i, (kind, data)) in parts.iter().enumerate() {
        let start = disk.len() / sector;
        disk.extend_from_slice(data);
        disk.resize(disk.len().next_multiple_of(4096), 0);
        let e = &mut table[i * 128..(i + 1) * 128];
        e[..16].copy_from_slice(&guid(kind));
        e[16..32].copy_from_slice(&Rng(77 + i as u64 + disk.len() as u64).bytes(16));
        e[32..40].copy_from_slice(&(start as u64).to_le_bytes());
        e[40..48].copy_from_slice(&((start + data.len().div_ceil(sector)) as u64 - 1).to_le_bytes());
    }
    let usable = disk.len() / sector;
    disk.extend_from_slice(&table);
    disk.resize(disk.len() + sector, 0);
    let last = disk.len() / sector - 1;
    for (here, other, at) in [(1, last, 2), (last, 1, usable)] {
        let mut h = [0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x10000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        for (o, v) in [(24, here), (32, other), (40, 2 + entries), (48, usable - 1), (72, at)] {
            h[o..o + 8].copy_from_slice(&(v as u64).to_le_bytes());
        }
        h[56..72].copy_from_slice(&Rng(99 + last as u64).bytes(16));
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32(&table).to_le_bytes());
        let sum = crc32(&h);
        h[16..20].copy_from_slice(&sum.to_le_bytes());
        disk[here * sector..here * sector + 92].copy_from_slice(&h);
    }
    disk[2 * sector..2 * sector + table.len()].copy_from_slice(&table);
    // Protects the disk against old programs that do not know this kind of table.
    put_mbr(&mut disk, 0, 0xEE, 1, last);
    disk
}

fn put_mbr(disk: &mut [u8], i: usize, kind: u8, first: usize, count: usize) {
    let e = &mut disk[446 + i * 16..462 + i * 16];
    e.copy_from_slice(&[0, 0, 2, 0, kind, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0]);
    e[8..12].copy_from_slice(&(first as u32).to_le_bytes());
    e[12..].copy_from_slice(&(count as u32).to_le_bytes());
    disk[510..512].copy_from_slice(&[0x55, 0xAA]);
}

/// A disk with the partition table of ordinary PCs.
pub fn mbr(parts: &[(u8, &[u8])]) -> Vec<u8> {
    let mut disk = vec![0u8; 2048 * 512];
    for (i, (kind, data)) in parts.iter().enumerate() {
        let first = disk.len() / 512;
        disk.extend_from_slice(data);
        put_mbr(&mut disk, i, *kind, first, data.len() / 512);
    }
    disk
}

/// A disk from the time before Intel Macs. The table itself counts as its first partition.
pub fn apm(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut disk = vec![0u8; 64 * 512];
    disk[..4].copy_from_slice(&[b'E', b'R', 2, 0]);
    for i in 0..parts.len() + 1 {
        let (kind, first, count) = match i.checked_sub(1).map(|i| parts[i]) {
            None => ("Apple_partition_map", 1, 63),
            Some((kind, data)) => {
                let first = disk.len() / 512;
                disk.extend_from_slice(data);
                (kind, first, data.len() / 512)
            }
        };
        let e = &mut disk[(i + 1) * 512..(i + 2) * 512];
        e[..2].copy_from_slice(b"PM");
        e[4..8].copy_from_slice(&(parts.len() as u32 + 1).to_be_bytes());
        e[8..12].copy_from_slice(&(first as u32).to_be_bytes());
        e[12..16].copy_from_slice(&(count as u32).to_be_bytes());
        e[48..48 + kind.len()].copy_from_slice(kind.as_bytes());
    }
    disk
}

/// Does something with every number up to a limit, on all processors.
pub fn for_all(count: usize, f: impl Fn(usize) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                while let Some(n) = Some(next.fetch_add(1, Ordering::Relaxed)).filter(|&n| n < count) {
                    f(n);
                }
            });
        }
    });
}

/// Reproducible numbers that look random.
pub struct Rng(pub u64);

/// Where random numbers start. Other ones can be tried with the variable SEED.
pub fn seed(usual: u64) -> u64 {
    let other = std::env::var("SEED").ok().and_then(|s| s.parse::<u64>().ok());
    usual + other.unwrap_or(0) * 1_000_003
}

/// Numbers of random runs. HFS_SEEDS says how many there are, HFS_SEED is the first one or a single one that
/// has failed.
pub fn runs(usual: u64) -> std::ops::Range<u64> {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let first = number("HFS_SEED");
    let count = number("HFS_SEEDS").unwrap_or(if first.is_some() { 1 } else { usual });
    first.unwrap_or(0)..first.unwrap_or(0) + count
}

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() >> 20) as usize % n
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n + 8);
        while v.len() < n {
            v.extend(self.next().to_le_bytes());
        }
        v.truncate(n);
        v
    }
}

/// Looks for errors on a volume the way a user can do it. Whatever another checker accepts has to be fine here as well.
fn check_as_well(name: &str, fs: &any::FileSystem) -> Result<(), String> {
    let r = fs.begin_check(&[]).unwrap().run(&hfsplus::check::Progress::default()).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    if r.is_fine() { Ok(()) } else { Err(format!("{name}: the own check says: {}", r.describe())) }
}

/// Lets Apple's checker look at images, and the own one. `Err` holds its complaints. Without the checker, the
/// images pass, unless HFS_REQUIRE_FSCK is set.
pub fn fsck_all(images: &[(String, Vec<u8>)]) -> Result<(), String> {
    for (name, data) in images {
        any::FileSystem::open_volume(MemDevice::new(data.clone()), false).map_or(Ok(()), |fs| check_as_well(name, &fs))?;
    }
    judge("fsck.hfsplus", "-fn", |dir| {
        for (name, data) in images {
            std::fs::write(dir.join(name), data).unwrap();
        }
    })
}

/// The same for APFS with `apfsck` from the Linux tools for it. It only accepts containers with at
/// least 512 MB, but they do not have to be full. If they were `ejected`, that has to be visible.
pub fn apfsck_all(disks: &[(String, u64, blank::Contents)], ejected: bool) -> Result<(), String> {
    for (name, count, blocks) in disks {
        let disk = blank::Disk::new(*count, blocks.clone());
        let container = any::Container::open(disk.clone(), &hfsplus::partition::scan(&*disk).unwrap()[0]).unwrap();
        for (number, _) in container.volumes() {
            check_as_well(name, &work::volume_in(&container, number, false))?;
        }
    }
    // That program cannot open encrypted volumes, and does not want to have anything to do with them.
    let has_keys = |blocks: &blank::Contents| blocks[&0][1296..1304] != [0; 8];
    let disks: Vec<_> = disks.iter().filter(|d| !has_keys(&d.2)).collect();
    if disks.is_empty() {
        return Ok(());
    }
    disks.iter().for_each(|(name, count, _)| assert!(*count >= 131_072, "{name} is too small for apfsck"));
    judge("apfsck", if ejected { "-cuw" } else { "-uw" }, |dir| disks.iter().for_each(|d| save_sparse(dir, d)))
}

/// Large HFS+ volumes that are almost empty, see [`fsck_all`].
pub fn fsck_large(disks: &[(String, u64, blank::Contents)]) -> Result<(), String> {
    judge("fsck.hfsplus", "-fn", |dir| disks.iter().for_each(|d| save_sparse(dir, d)))
}

/// Checks the partition tables of whole disks with a program from Linux.
pub fn sgdisk_all(disks: &[(String, u64, blank::Contents)]) -> Result<(), String> {
    // It never fails, but it says so if there are no problems.
    judge("sgdisk", r#"-v "{}" | grep -q "No problems found" && true"#, |dir| disks.iter().for_each(|d| save_sparse(dir, d)))
}

/// Writes only what is on a disk.
fn save_sparse(dir: &std::path::Path, (name, count, blocks): &(String, u64, blank::Contents)) {
    use std::io::{Seek, SeekFrom, Write};
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    if cfg!(windows) {
        // Otherwise hundreds of megabytes with zeros would be written.
        Command::new("fsutil").args(["sparse", "setflag"]).arg(&path).output().unwrap();
    }
    f.set_len(count * blank::SIZE as u64).unwrap();
    let mut list: Vec<_> = blocks.iter().collect();
    list.sort_by_key(|b| b.0);
    for (no, b) in list {
        f.seek(SeekFrom::Start(no * blank::SIZE as u64)).unwrap();
        f.write_all(&b[..]).unwrap();
    }
}

/// Lets a program look at all files that `fill` puts into a folder.
fn judge(program: &str, options: &str, fill: impl FnOnce(&std::path::Path)) -> Result<(), String> {
    static RUN: AtomicU32 = AtomicU32::new(0);
    let id = format!("hfs-test-{}-{}", std::process::id(), RUN.fetch_add(1, Ordering::Relaxed));
    let dir = std::env::temp_dir().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    fill(&dir);
    if let Some(keep) = std::env::var_os("KEEP_IMAGES") {
        // For a closer look with other tools.
        for f in std::fs::read_dir(&dir).unwrap() {
            let f = f.unwrap();
            std::fs::copy(f.path(), PathBuf::from(&keep).join(f.file_name())).unwrap();
        }
    }
    let script = r#"command -v PROGRAM >/dev/null || { echo MISSING; exit 0; }
ls | xargs -P 8 -I{} sh -c 'PROGRAM OPTIONS "{}" >/tmp/$$.log 2>&1 || { echo "== {}: result $?"; cat /tmp/$$.log; }; rm -f /tmp/$$.log'
echo CHECKED"#;
    let script = &script.replace("PROGRAM", program).replace("OPTIONS", options);
    let run = if cfg!(windows) {
        let d = dir.to_string_lossy().replace('\\', "/");
        let d = format!("/mnt/{}{}", d[..1].to_lowercase(), &d[2..]);
        Command::new("wsl.exe").env("WSL_UTF8", "1").args(["--cd", &d, "-e", "sh", "-c", script]).output()
    } else {
        Command::new("sh").current_dir(&dir).args(["-c", script]).output()
    };
    let text = run.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    std::fs::remove_dir_all(&dir).unwrap();
    if !text.contains("CHECKED") {
        assert!(std::env::var_os("HFS_REQUIRE_FSCK").is_none(), "{program} is not available: {text}");
        eprintln!("{program} is not installed, so nothing but this program has checked the images");
        return Ok(());
    }
    if text.trim() == "CHECKED" { Ok(()) } else { Err(text) }
}

#[track_caller]
pub fn fsck(name: &str, data: Vec<u8>) {
    if let Err(e) = fsck_all(&[(name.to_string(), data)]) {
        panic!("{e}");
    }
}
