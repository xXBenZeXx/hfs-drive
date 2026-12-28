//! Sets up a whole disk for a Mac, the way Disk Utility does it: a partition table, the small partition that Macs keep for
//! starting a computer, and one empty volume. Everything that was on the disk before is lost.
//!
//! What gets written is decided first, without touching the disk. The partition table comes last, so if somebody pulls out the
//! disk in the middle of it, the disk is empty and not half finished.
//!
//! * [`gpt`]: the partition table
//! * [`fat`]: the small partition
//! * [`hfs`]: an empty HFS+ volume
//! * [`apfs`]: an empty APFS container with one volume

mod apfs;
mod fat;
mod gpt;
mod hfs;

use crate::check::Progress;
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::names;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::ops::Range;

/// The formats a disk can get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Mac OS Extended with a journal. Every Mac since 2002 can use it.
    HfsPlus,
    /// For macOS 10.13 and later.
    Apfs,
}

/// What the user has chosen.
#[derive(Clone, Debug)]
pub struct Wanted {
    pub kind: Kind,
    /// Name of the volume, as somebody types it on Windows.
    pub label: Vec<u16>,
    /// Seconds between this place and Greenwich. HFS+ notes the date of formatting in local time.
    pub time_zone: i32,
}

/// Why a disk was not set up.
#[derive(Debug)]
pub enum Ended {
    /// Nobody wants it any more. The disk is empty.
    Stopped,
    /// The disk does not keep what is written to it. Sticks that claim to be larger than they are do that.
    Forgetful,
    Failed(Error),
}

impl From<io::Error> for Ended {
    fn from(e: io::Error) -> Ended {
        Ended::Failed(e.into())
    }
}

/// Nothing sensible fits on a smaller disk.
const SMALLEST: u64 = 64 << 20;
/// A Mac only makes the small partition on disks that are large enough.
const SMALLEST_WITH_HELPER: u64 = 2 << 30;
/// Leftovers at the start and at the end of a disk could be taken for something that is still there.
const START: u64 = 4 << 20;
const END: u64 = 1 << 20;
/// So much is written at once.
const PIECE: usize = 1 << 20;

/// Contents of a part of the disk. Everything else in this part stays as it is, and nobody ever looks at it.
#[derive(Default)]
struct Part {
    /// Places in bytes with what belongs there.
    blocks: Vec<(u64, Vec<u8>)>,
    /// Has to be empty, because something is going to be added there later.
    zeros: Vec<Range<u64>>,
}

impl Part {
    /// The same at another place.
    fn moved(self, by: u64) -> Part {
        let blocks = self.blocks.into_iter().map(|(at, b)| (at + by, b)).collect();
        Part { blocks, zeros: self.zeros.into_iter().map(|r| r.start + by..r.end + by).collect() }
    }
}

/// Everything that has to be written to a disk.
pub struct Plan {
    /// Size of the disk.
    size: u64,
    contents: Part,
    table: gpt::Table,
    /// Where the volume is.
    volume: Range<u64>,
}

/// Whether a disk with this size and these sectors can be set up at all.
pub fn is_possible(size: u64, sector: u32) -> bool {
    [512, 4096].contains(&sector) && size >= SMALLEST
}

/// Checks the name of a volume before anything happens.
pub fn check_label(kind: Kind, label: &[u16]) -> Result<()> {
    match kind {
        Kind::HfsPlus => names::for_new_item(label).map(|_| ()),
        Kind::Apfs => apfs::label(label).map(|_| ()),
    }
}

/// Decides what a disk is going to look like.
pub fn plan(size: u64, sector: u32, wanted: &Wanted) -> Result<Plan> {
    if !is_possible(size, sector) {
        return Err(Error::Unsupported(format!("a disk with {size} bytes in sectors of {sector}")));
    }
    let unit = u64::from(sector);
    let usable = gpt::usable(size, unit);
    let has_helper = size >= SMALLEST_WITH_HELPER;
    // Where a Mac begins: behind the table, at the next place that can be divided by 4096.
    let first = usable.start.next_multiple_of(4096);
    let mut partitions = Vec::new();
    let mut contents = Part::default();
    let mut start = first;
    if has_helper {
        let end = first + fat::size(unit);
        partitions.push(gpt::Partition { kind: gpt::EFI, place: first..end, name: "EFI System Partition".encode_utf16().collect() });
        contents = fat::empty(fat::size(unit), unit, first).moved(first);
        start = end;
    }
    let (kind, gap, name) = match wanted.kind {
        // Behind such a volume, a Mac leaves room for a helper of its own, for example to encrypt the volume later.
        Kind::HfsPlus => (gpt::HFS, if has_helper { 128 << 20 } else { 0 }, wanted.label.clone()),
        Kind::Apfs => (gpt::APFS, 0, Vec::new()),
    };
    let most = usable.end - gap - start;
    let (len, volume) = match wanted.kind {
        Kind::HfsPlus => hfs::empty(most, &names::for_new_item(&wanted.label)?, wanted.time_zone),
        Kind::Apfs => apfs::empty(most, &apfs::label(&wanted.label)?),
    };
    let volume_part = volume.moved(start);
    contents.blocks.extend(volume_part.blocks);
    contents.zeros.extend(volume_part.zeros);
    partitions.push(gpt::Partition { kind, place: start..start + len, name });
    Ok(Plan { size, contents, table: gpt::table(size, unit, &partitions), volume: start..start + len })
}

impl Plan {
    /// Where the new volume is going to be, in bytes.
    pub fn volume(&self) -> Range<u64> {
        self.volume.clone()
    }

    /// Writes everything. From the first moment on, nothing of what was on the disk can be found any more.
    pub fn write(&self, dev: &dyn BlockDevice, progress: &Progress) -> std::result::Result<(), Ended> {
        if dev.size() != self.size {
            return Err(Ended::Failed(Error::corrupt("this is another disk")));
        }
        let ends = [0..START.min(self.size), self.size.saturating_sub(END)..self.size];
        let zeros = || ends.iter().chain(&self.contents.zeros);
        let written: u64 = self.contents.blocks.iter().map(|b| b.1.len() as u64).sum();
        // Everything but the zeros is read again.
        progress.begin(zeros().map(|r| r.end - r.start).sum::<u64>() + 2 * written);
        let (_, slept) = dev.time_asleep();
        let go_on = || {
            if progress.is_stopped() {
                return Err(Ended::Stopped);
            }
            // While the computer sleeps, somebody can put another card into the reader.
            if dev.time_asleep().0 > slept { Err(io::Error::other("the computer has slept").into()) } else { Ok(()) }
        };
        let nothing = vec![0u8; PIECE];
        for (i, r) in zeros().enumerate() {
            let mut at = r.start;
            while at < r.end {
                // Before the first change, stopping leaves everything as it was. After that, the old table has to go completely.
                if at == 0 || i >= ends.len() {
                    go_on()?;
                }
                let n = (r.end - at).min(PIECE as u64);
                dev.write_at(at, &nothing[..n as usize])?;
                progress.add(n);
                at += n;
            }
            if i + 1 == ends.len() {
                dev.flush()?;
                has_its_size(dev)?;
            }
        }
        for (at, b) in &self.contents.blocks {
            for (i, piece) in b.chunks(PIECE).enumerate() {
                go_on()?;
                dev.write_at(at + (i * PIECE) as u64, piece)?;
                progress.add(piece.len() as u64);
            }
        }
        dev.flush()?;
        for (at, b) in &self.contents.blocks {
            for (i, piece) in b.chunks(PIECE).enumerate() {
                go_on()?;
                is_kept(dev, at + (i * PIECE) as u64, piece)?;
                progress.add(piece.len() as u64);
            }
        }
        go_on()?;
        // First the copy at the end. With the first sector, the disk becomes what it is going to be.
        for (at, b) in &self.table.0 {
            dev.write_at(*at, b)?;
            dev.flush()?;
        }
        self.table.0.iter().try_for_each(|(at, b)| is_kept(dev, *at, b))
    }
}

/// Leaves marks all over the disk and looks whether they are all still there. If a stick has less memory than it says, some of
/// them end up at the same place, or nowhere. Nobody else would notice that until files are lost.
fn has_its_size(dev: &dyn BlockDevice) -> std::result::Result<(), Ended> {
    const MARK: usize = 4096;
    const PARTS: u64 = 16;
    let last = dev.size() / MARK as u64 - 1;
    // Most of these sticks begin again at zero after a power of two.
    let doubled = (0..64).map(|n| (START / MARK as u64) << n).take_while(|&no| no < last);
    let mut places: Vec<u64> = doubled.chain((1..=PARTS).map(|n| last / PARTS * n)).collect();
    places.sort_unstable();
    places.dedup();
    let id = new_id();
    let mark = |no: u64| [&id[..], &no.to_le_bytes(), &[0x5A; MARK - 24]].concat();
    places.iter().try_for_each(|&no| dev.write_at(no * MARK as u64, &mark(no)))?;
    dev.flush()?;
    places.iter().try_for_each(|&no| is_kept(dev, no * MARK as u64, &mark(no)))?;
    Ok(places.iter().try_for_each(|&no| dev.write_at(no * MARK as u64, &[0; MARK]))?)
}

/// Reads something again that was just written.
fn is_kept(dev: &dyn BlockDevice, at: u64, expected: &[u8]) -> std::result::Result<(), Ended> {
    let mut b = vec![0; expected.len()];
    dev.read_at(at, &mut b)?;
    if b == expected { Ok(()) } else { Err(Ended::Forgetful) }
}

/// Bytes that nobody else gets. The operating system provides the randomness in there.
fn random<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    for part in out.chunks_mut(8) {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(part.len() as u64);
        part.copy_from_slice(&h.finish().to_le_bytes()[..part.len()]);
    }
    out
}

/// A number that identifies something all over the world, and that nobody can guess.
pub fn new_id() -> [u8; 16] {
    let mut id: [u8; 16] = random();
    (id[6], id[8]) = (id[6] & 0x0F | 0x40, id[8] & 0x3F | 0x80);
    id
}
