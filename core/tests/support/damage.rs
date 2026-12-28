//! Volumes with a damaged list of files, and disks that cannot read some of their places.

use super::blank::{SIZE, Wanted, blank, volume};
use super::work::volume_in;
use super::{Easy, image, mount};
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::BlockDevice;
use hfsplus::partition::scan;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// What Windows says about a place that cannot be read, and about a write that has failed.
const ERROR_CRC: i32 = 23;
const ERROR_WRITE_FAULT: i32 = 29;

/// A disk that tries for a while before it gives up on some places, as they do when they are failing.
pub struct Failing {
    data: RwLock<Vec<u8>>,
    bad: RwLock<Vec<Range<u64>>>,
    /// Milliseconds.
    pause: AtomicU64,
    failed_reads: AtomicU64,
    pub refuses_writes: AtomicBool,
}

impl Failing {
    pub fn new(data: Vec<u8>, bad: Vec<Range<u64>>, pause: u64) -> Arc<Failing> {
        let (data, bad, pause) = (RwLock::new(data), RwLock::new(bad), pause.into());
        Arc::new(Failing { data, bad, pause, failed_reads: 0.into(), refuses_writes: false.into() })
    }
    /// From now on, other places are bad.
    pub fn fail_at(&self, bad: Vec<Range<u64>>, pause: u64) {
        *self.bad.write().unwrap() = bad;
        self.pause.store(pause, Ordering::Relaxed);
        self.failed_reads.store(0, Ordering::Relaxed);
    }
    /// Somebody else has changed something on it.
    pub fn replace(&self, data: Vec<u8>) {
        *self.data.write().unwrap() = data;
    }
    pub fn failed_reads(&self) -> u64 {
        self.failed_reads.load(Ordering::Relaxed)
    }
    pub fn snapshot(&self) -> Vec<u8> {
        self.data.read().unwrap().clone()
    }
}

impl BlockDevice for Failing {
    fn size(&self) -> u64 {
        self.data.read().unwrap().len() as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset + buf.len() as u64;
        if self.bad.read().unwrap().iter().any(|b| offset < b.end && b.start < end) {
            self.failed_reads.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(self.pause.load(Ordering::Relaxed)));
            // Nobody may use what a failed attempt leaves behind.
            buf.fill(0xEE);
            return Err(io::Error::from_raw_os_error(ERROR_CRC));
        }
        buf.copy_from_slice(&self.data.read().unwrap()[offset as usize..end as usize]);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.refuses_writes.load(Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(ERROR_WRITE_FAULT));
        }
        self.data.write().unwrap()[offset as usize..][..buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

/// A volume with a file and a large folder, and where on the disk its list of files describes some of the photos in there.
pub struct Photos {
    pub data: Vec<u8>,
    pub leaves: Vec<Range<u64>>,
    /// The part that describes the top folder. Only for HFS+.
    pub top: Range<u64>,
}

/// How many photos there are.
pub const PHOTOS: usize = 1500;

fn fill(put: impl Fn(&str, &[u8]), new_folder: impl Fn(&str)) {
    put("\\Anfang.txt", b"A");
    new_folder("\\Fotos");
    (0..PHOTOS).for_each(|i| put(&format!("\\Fotos\\Bild {i:04}.jpg"), b"Bild"));
}

impl Photos {
    /// `name` is one of the empty HFS+ volumes.
    pub fn on_hfs(name: &str) -> Photos {
        let (dev, fs) = mount(image(name), true);
        fill(|p, d| fs.put(p, d), |p| fs.mkdir(p));
        fs.unmount().unwrap();
        let data = dev.snapshot();
        let number = |at: usize| data[at..at + 4].iter().fold(0, |n, b| n << 8 | usize::from(*b));
        // The first piece of the list of files. The journal can have older versions of it.
        let (block, first, count) = (number(1024 + 40), number(1024 + 272 + 16), number(1024 + 272 + 20));
        let list = first * block..(first + count) * block;
        // The node with the description of a file, whose name is in front of it.
        let node = |name: &str| {
            let name: Vec<u8> = name.encode_utf16().chain([2]).flat_map(u16::to_be_bytes).collect();
            let at = list.start + data[list.clone()].windows(name.len()).position(|x| x == name).unwrap();
            ((at - list.start) / 4096 * 4096 + list.start) as u64
        };
        let leaves = [400, 415, 430, 445].map(|i| node(&format!("Bild {i:04}.jpg"))).map(|at| at..at + 4096).to_vec();
        let top = node("Anfang.txt");
        Photos { data, leaves, top: top..top + 4096 }
    }

    /// A container with these volumes. Only one of them has the photos.
    pub fn on_apfs(volumes: &[Wanted], number: usize) -> Photos {
        const BLOCKS: usize = 12_000;
        let mut data = vec![0; BLOCKS * SIZE];
        for (no, b) in blank(BLOCKS as u64, volumes).contents() {
            data[no as usize * SIZE..][..SIZE].copy_from_slice(&b[..]);
        }
        let dev = super::MemDevice::new(data);
        let fs = volume_in(&Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), number, true);
        fill(|p, d| fs.put(p, d), |p| fs.mkdir(p));
        fs.unmount().unwrap();
        let data = dev.snapshot();
        let number = |b: &[u8], at: usize, len: usize| b[at..at + len].iter().rev().fold(0u64, |n, b| n << 8 | u64::from(*b));
        // Leaves of the list of files, with their number and the one of the change that wrote them.
        let is_leaf = |b: &[u8]| [2, 3].contains(&number(b, 24, 2)) && number(b, 28, 4) == 0xE && number(b, 34, 2) == 0;
        let all: Vec<(usize, &[u8])> = data.chunks(SIZE).enumerate().filter(|(_, b)| is_leaf(b)).collect();
        let newest = |oid: u64| all.iter().filter(|(_, b)| number(b, 8, 8) == oid).map(|(_, b)| number(b, 16, 8)).max().unwrap();
        let has = |b: &[u8], text: &str| b.windows(text.len()).any(|x| x == text.as_bytes());
        // The description of a file has its name as well. Entries of folders are somewhere else.
        let is_wanted = |b: &[u8]| has(b, "Bild 04") && !["Fotos", "Anfang", "private-dir"].iter().any(|t| has(b, t));
        let leaves = all.iter().filter(|(_, b)| is_wanted(b) && number(b, 16, 8) == newest(number(b, 8, 8)));
        let leaves: Vec<Range<u64>> = leaves.map(|(i, _)| (i * SIZE) as u64..((i + 1) * SIZE) as u64).collect();
        assert!(leaves.len() > 3);
        Photos { data, leaves, top: 0..0 }
    }

    pub fn on_one_apfs_volume() -> Photos {
        Photos::on_apfs(&[volume("Test Mac")], 0)
    }

    /// The same with zeros in one of the leaves.
    pub fn with_damage(&self) -> Vec<u8> {
        let mut data = self.data.clone();
        let leaf = &self.leaves[self.leaves.len() / 2];
        data[leaf.start as usize..leaf.end as usize].fill(0);
        data
    }
}

/// Opens an HFS+ volume or the first one in an APFS container.
pub fn open(dev: Arc<dyn BlockDevice>, write: bool) -> FileSystem {
    let mut mark = [0; 512];
    dev.read_at(0, &mut mark).unwrap();
    if &mark[32..36] == b"NXSB" {
        volume_in(&Container::open(dev.clone(), &scan(&*dev).unwrap()[0]).unwrap(), 0, write)
    } else {
        FileSystem::open_volume(dev, write).unwrap()
    }
}
