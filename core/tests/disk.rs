//! Partition tables, and disks that only accept whole sectors.

mod support;

use hfsplus::describe;
use hfsplus::device::{AlignedDevice, BlockDevice, SectorIo, SubDevice};
use hfsplus::fs::FileSystem;
use hfsplus::partition::{Content, Partition, Scheme, scan};
use hfsplus::volume::Volume;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::*;

fn contents(disk: &Arc<MemDevice>) -> Vec<(u32, Content)> {
    scan(&**disk).unwrap().iter().map(|p| (p.index, p.content)).collect()
}

/// Opens a partition, changes something, and lets Apple's checker look at the partition.
fn use_partition(disk: &Arc<MemDevice>, p: &Partition) {
    let before = disk.snapshot();
    let part = Arc::new(SubDevice::new(disk.clone(), p.offset, p.len));
    let fs = FileSystem::new(Volume::open(part, true).unwrap());
    assert_eq!(fs.read_only(), None);
    fs.put("\\new.txt", b"written");
    assert_eq!(fs.get("\\new.txt"), b"written");
    fs.unmount().unwrap();
    let after = disk.snapshot();
    let (a, b) = (p.offset as usize, (p.offset + p.len) as usize);
    assert!(before[..a] == after[..a] && before[b..] == after[b..], "something outside the partition was changed");
    fsck("partition", after[a..b].to_vec());
}

#[test]
fn all_kinds_of_partition_tables() {
    let (plain, journaled, wrapped) = (image("tiny"), image("tinyx"), image("wrapped"));
    let mut apfs = vec![0u8; 65536];
    apfs[32..36].copy_from_slice(b"NXSB");
    let mut old = vec![0u8; 65536];
    old[1024..1026].copy_from_slice(b"BD");
    let other = vec![0u8; 65536];

    for sector in [512, 4096] {
        let disk = MemDevice::new(gpt(
            sector,
            &[
                (EFI, &other),
                (HFS, &plain),
                (APPLE_BOOT, &plain),
                (APFS, &apfs),
                (CORE_STORAGE, &other),
                // Formatted with a program that did not care about the type.
                (WINDOWS_DATA, &journaled),
                (HFS, &old),
            ],
        ));
        let expected = [
            (1, Content::Other),
            (2, Content::HfsPlus),
            (3, Content::Boot),
            (4, Content::Apfs),
            (5, Content::CoreStorage),
            (6, Content::HfsPlus),
            (7, Content::HfsStandard),
        ];
        assert_eq!(contents(&disk), expected, "sectors of {sector} bytes");
        let p = &scan(&*disk).unwrap()[1];
        assert_eq!((p.scheme, p.len), (Scheme::Gpt, plain.len() as u64));
        use_partition(&disk, p);
    }

    let disk = MemDevice::new(mbr(&[(0x0B, &other), (0xAF, &plain), (0xAF, &journaled)]));
    assert_eq!(contents(&disk), [(1, Content::Other), (2, Content::HfsPlus), (3, Content::HfsPlus)]);
    use_partition(&disk, &scan(&*disk).unwrap()[1]);

    let disk = MemDevice::new(apm(&[("Apple_Driver43", &other), ("Apple_HFS", &wrapped), ("Apple_HFS", &plain)]));
    assert_eq!(contents(&disk), [(2, Content::Other), (3, Content::HfsPlusWrapped), (4, Content::HfsPlus)]);
    use_partition(&disk, &scan(&*disk).unwrap()[2]);

    let disk = MemDevice::new(plain.clone());
    assert_eq!(contents(&disk), [(0, Content::HfsPlus)]);
    use_partition(&disk, &scan(&*disk).unwrap()[0]);

    for nothing in [vec![0; 100_000], vec![0xFF; 100_000], vec![], vec![0; 600]] {
        assert_eq!(contents(&MemDevice::new(nothing)), []);
    }
}

/// Not every program erases the partition table that was there before.
#[test]
fn leftovers_of_another_partition_table() {
    let (plain, other) = (image("tiny"), vec![0u8; 65536]);
    let now = mbr(&[(0xAF, &plain), (0x07, &other)]);
    let expected = [(1, Content::HfsPlus), (2, Content::Other)];
    let empty_list = {
        let mut disk = gpt(512, &[(HFS, &other)]);
        disk[1024..34 * 512].fill(0);
        disk
    };
    for (what, old) in [
        ("an empty GPT", empty_list),
        ("a GPT", gpt(512, &[(HFS, &other), (APFS, &other), (HFS, &other)])),
        ("an APM", apm(&[("Apple_HFS", &other), ("Apple_HFS", &other)])),
    ] {
        let mut disk = now.clone();
        disk[512..60 * 512].copy_from_slice(&old[512..60 * 512]);
        let disk = MemDevice::new(disk);
        assert_eq!(contents(&disk), expected, "{what} was there before");
        use_partition(&disk, &scan(&*disk).unwrap()[0]);
    }

    // Next to a GPT, the first sector has an entry that protects it. For Windows on a Mac, there
    // are others as well. The GPT counts, even if somebody has erased that sector.
    let mut disk = gpt(512, &[(EFI, &other), (HFS, &plain)]);
    let is_gpt = |disk: &[u8]| scan(&*MemDevice::new(disk.to_vec())).unwrap().iter().map(|p| (p.scheme, p.content)).collect::<Vec<_>>();
    let expected = [(Scheme::Gpt, Content::Other), (Scheme::Gpt, Content::HfsPlus)];
    assert_eq!(is_gpt(&disk), expected);
    disk[462..478].copy_from_slice(&[0x80, 0, 2, 0, 0xAF, 255, 255, 255, 40, 0, 0, 0, 0, 1, 0, 0]);
    assert_eq!(is_gpt(&disk), expected);
    disk[..512].fill(0);
    assert_eq!(is_gpt(&disk), expected);
    // Here is the program that starts a computer, and it ends with the same mark as a table.
    disk[..510].copy_from_slice(&Rng(4).bytes(510));
    disk[510..512].copy_from_slice(&[0x55, 0xAA]);
    assert_eq!(is_gpt(&disk), expected);

    // Some disks for old and new computers have both. The one for Macs says so at the start.
    let mut disk = apm(&[("Apple_HFS", &plain)]);
    disk[446..462].copy_from_slice(&[0, 0, 2, 0, 0x0C, 255, 255, 255, 64, 0, 0, 0, 0, 1, 0, 0]);
    disk[510..512].copy_from_slice(&[0x55, 0xAA]);
    assert_eq!(contents(&MemDevice::new(disk)), [(2, Content::HfsPlus)]);
}

#[test]
fn nonsense_in_partition_tables_does_no_harm() {
    let plain = image("tiny");
    let part: &[u8] = &plain[..65536];
    let disks = [
        gpt(512, &[(HFS, part), (APFS, part), (HFS, part)]),
        mbr(&[(0xAF, part), (0xAF, part)]),
        apm(&[("Apple_HFS", part), ("Apple_HFS", part)]),
    ];
    let mut rng = Rng(5);
    assert_eq!(describe::tables(&*MemDevice::new(disks[1].clone())), "0000, types AF AF 00 00, mark 55AA, then \"\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\"");
    assert!(!describe::tables(&*MemDevice::new(Vec::new())).is_empty());
    for good in disks {
        for _ in 0..3000 {
            let mut bad = good.clone();
            for _ in 0..1 + rng.below(4) {
                let at = rng.below(4096);
                bad[at] = [0, 0xFF, rng.next() as u8][rng.below(3)];
            }
            let size = bad.len() as u64;
            for p in scan(&*MemDevice::new(bad)).unwrap() {
                assert!(p.offset < size);
            }
        }
    }
}

/// Refuses everything a real disk driver would refuse.
struct Strict {
    data: Mutex<Vec<u8>>,
    sector: usize,
}

impl Strict {
    fn check(&self, offset: u64, len: usize, memory: usize) -> usize {
        assert!((offset as usize).is_multiple_of(self.sector) && len.is_multiple_of(self.sector) && len > 0);
        assert!(memory.is_multiple_of(512));
        offset as usize
    }
}

impl SectorIo for Strict {
    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }
    fn sector_size(&self) -> u32 {
        self.sector as u32
    }
    fn read_sectors(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let at = self.check(offset, buf.len(), buf.as_ptr() as usize);
        buf.copy_from_slice(&self.data.lock().unwrap()[at..at + buf.len()]);
        Ok(())
    }
    fn write_sectors(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let at = self.check(offset, buf.len(), buf.as_ptr() as usize);
        self.data.lock().unwrap()[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        (Duration::ZERO, Duration::ZERO)
    }
}

#[test]
fn any_part_of_a_disk_can_be_read_and_written() {
    const SIZE: usize = 6 << 20;
    for sector in [512, 4096] {
        let mut rng = Rng(sector as u64);
        let mut expected = rng.bytes(SIZE);
        let disk = AlignedDevice::new(Strict { data: Mutex::new(expected.clone()), sector });
        for i in 0..1500 {
            let longest = [10, 600, 9000, 70_000, 3 << 20][i % 5];
            let len = rng.below(longest);
            let at = rng.below(SIZE - len);
            // Sometimes right on a sector.
            let at = if rng.below(3) == 0 { at - at % sector } else { at };
            if rng.below(2) == 0 {
                let new = rng.bytes(len);
                disk.write_at(at as u64, &new).unwrap();
                expected[at..at + len].copy_from_slice(&new);
            } else {
                let mut buf = vec![0; len];
                disk.read_at(at as u64, &mut buf).unwrap();
                assert!(buf == expected[at..at + len], "{at} {len}");
            }
        }
        assert!(*disk.inner().data.lock().unwrap() == expected);
        assert!(disk.write_at(SIZE as u64 - 5, &[0; 6]).is_err());

        // Neighbours in the same sector, written at the same time.
        std::thread::scope(|s| {
            for t in 0..8usize {
                let disk = &disk;
                s.spawn(move || {
                    for i in 0..400 {
                        disk.write_at((i * 800 + t * 100) as u64, &[t as u8 + 1; 100]).unwrap();
                    }
                });
            }
        });
        let data = disk.inner().data.lock().unwrap();
        assert!((0..400 * 800).all(|i| data[i] as usize == i / 100 % 8 + 1));
    }
}

/// The whole file system on a disk with large sectors, as in many modern hard disks.
#[test]
fn a_volume_on_a_disk_with_large_sectors() {
    let part = image("journaled");
    let disk = gpt(4096, &[(EFI, &[0; 65536]), (HFS, &part)]);
    let disk = Arc::new(AlignedDevice::new(Strict { data: Mutex::new(disk), sector: 4096 }));
    let p = scan(&*disk).unwrap()[1].clone();
    let open = || {
        let part = Arc::new(SubDevice::new(disk.clone(), p.offset, p.len));
        FileSystem::new(Volume::open(part, true).unwrap())
    };
    let fs = open();
    assert_eq!(fs.read_only(), None);
    let mut rng = Rng(9);
    let files: Vec<Vec<u8>> = (0..60).map(|i| rng.bytes(i * 3777)).collect();
    fs.mkdir("\\d");
    for (i, data) in files.iter().enumerate() {
        fs.put(&format!("\\d\\{i}"), data);
    }
    (0..60).step_by(3).for_each(|i| fs.rm(&format!("\\d\\{i}")));
    fs.unmount().unwrap();
    let fs = open();
    for (i, data) in files.iter().enumerate().filter(|(i, _)| i % 3 != 0) {
        assert!(fs.get(&format!("\\d\\{i}")) == *data);
    }
    fs.unmount().unwrap();
    let data = disk.inner().data.lock().unwrap().clone();
    fsck("large-sectors", data[p.offset as usize..(p.offset + p.len) as usize].to_vec());
}
