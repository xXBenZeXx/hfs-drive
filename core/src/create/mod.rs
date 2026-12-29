//! Sets up a whole disk for a Mac, the way Disk Utility does it: a partition table, the small partition that Macs keep for
//! starting a computer, and one or several empty volumes. Everything that was on the disk before is lost.
//!
//! What gets written is decided first, without touching the disk. The partition table comes last, so if somebody pulls out the
//! disk in the middle of it, the disk is empty and not half finished.
//!
//! * [`gpt`]: the partition table
//! * [`fat`]: the small partition
//! * [`hfs`]: an empty HFS+ volume
//! * [`apfs`]: an empty APFS container with one volume
//! * [`exfat`]: an empty volume for Windows and Macs

mod apfs;
mod exfat;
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

/// The formats a part of a disk can get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Mac OS Extended with a journal. Every Mac since 2002 can use it.
    HfsPlus,
    /// For macOS 10.13 and later.
    Apfs,
    /// For Windows and Macs. Neither of them needs another program for it.
    ExFat,
}

/// One part of a disk, with a volume of its own.
#[derive(Clone, Debug)]
pub struct WantedPart {
    pub kind: Kind,
    /// Name of the volume, as somebody types it on Windows.
    pub label: Vec<u16>,
    /// In bytes. The last part gets everything that is left, whatever this says.
    pub size: u64,
}

/// What the user has chosen.
#[derive(Clone, Debug)]
pub struct Wanted {
    /// From the start of the disk to its end.
    pub parts: Vec<WantedPart>,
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

const MB: u64 = 1 << 20;
/// Nothing sensible fits on a smaller disk.
const SMALLEST: u64 = 64 * MB;
/// The same for one of its parts. The partition table needs some space, too.
pub const SMALLEST_PART: u64 = 62 * MB;
/// Windows needs a drive letter for each of them, and there are not more from D to Z.
pub const MOST_PARTS: usize = 23;
/// A Mac only makes the small partition on disks that are large enough.
const SMALLEST_WITH_HELPER: u64 = 2 << 30;
/// Behind a volume with HFS+, a Mac leaves room for a helper of its own, for example to encrypt the volume later.
const ROOM_FOR_HELPER: u64 = 128 * MB;
/// Leftovers at the start and at the end of a disk could be taken for something that is still there.
const START: u64 = 4 * MB;
const END: u64 = MB;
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
    /// Where the volumes are.
    volumes: Vec<Range<u64>>,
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
        Kind::ExFat => exfat::label(label).map(|_| ()),
    }
}

/// Where a Mac begins with the first partition: behind the table, at the next place that can be divided by 4096.
fn first_place(size: u64, sector: u64) -> u64 {
    gpt::usable(size, sector).start.next_multiple_of(4096)
}

/// The room for every part, in bytes. Of the last one, only the format matters, because it gets everything that is left. Nothing
/// if that is not enough for all of them.
pub fn places(size: u64, sector: u32, parts: &[(Kind, u64)]) -> Option<Vec<Range<u64>>> {
    if !is_possible(size, sector) || parts.is_empty() || parts.len() > MOST_PARTS {
        return None;
    }
    let unit = u64::from(sector);
    let end = gpt::usable(size, unit).end;
    let has_helper = size >= SMALLEST_WITH_HELPER;
    let mut next = first_place(size, unit) + if has_helper { fat::size(unit) } else { 0 };
    let mut out: Vec<Range<u64>> = Vec::new();
    for (i, &(kind, wanted)) in parts.iter().enumerate() {
        // The first one is where a Mac would have it, and all others where memory chips like it.
        let start = if i == 0 && kind != Kind::ExFat { next } else { next.next_multiple_of(MB) };
        let gap = if has_helper && kind == Kind::HfsPlus { ROOM_FOR_HELPER } else { 0 };
        let most = end.checked_sub(start + gap)?;
        let len = match () {
            _ if i + 1 < parts.len() => wanted / MB * MB,
            _ if kind == Kind::ExFat => most / MB * MB,
            _ => most,
        };
        if !(SMALLEST_PART..=most).contains(&len) {
            return None;
        }
        out.push(start..start + len);
        next = start + len + gap;
    }
    Some(out)
}

/// Decides what a disk is going to look like.
pub fn plan(size: u64, sector: u32, wanted: &Wanted) -> Result<Plan> {
    if !is_possible(size, sector) {
        return Err(Error::Unsupported(format!("a disk with {size} bytes in sectors of {sector}")));
    }
    let sizes: Vec<(Kind, u64)> = wanted.parts.iter().map(|p| (p.kind, p.size)).collect();
    let places = places(size, sector, &sizes).ok_or(Error::NoSpace)?;
    let unit = u64::from(sector);
    let (mut partitions, mut contents, mut volumes) = (Vec::new(), Part::default(), Vec::new());
    if size >= SMALLEST_WITH_HELPER {
        let place = first_place(size, unit)..first_place(size, unit) + fat::size(unit);
        contents = fat::empty(fat::size(unit), unit, place.start).moved(place.start);
        partitions.push(gpt::Partition { kind: gpt::EFI, place, name: "EFI System Partition".encode_utf16().collect() });
    }
    for (p, place) in wanted.parts.iter().zip(places) {
        let (start, room) = (place.start, place.end - place.start);
        let (kind, name, (len, part)) = match p.kind {
            Kind::HfsPlus => (gpt::HFS, p.label.clone(), hfs::empty(room, &names::for_new_item(&p.label)?, wanted.time_zone)),
            Kind::Apfs => (gpt::APFS, Vec::new(), apfs::empty(room, &apfs::label(&p.label)?)),
            Kind::ExFat => (gpt::DATA, p.label.clone(), (room, exfat::empty(room, unit, start, &exfat::label(&p.label)?))),
        };
        let part = part.moved(start);
        contents.blocks.extend(part.blocks);
        contents.zeros.extend(part.zeros);
        volumes.push(start..start + len);
        partitions.push(gpt::Partition { kind, place: start..start + len, name });
    }
    Ok(Plan { size, contents, table: gpt::table(size, unit, &partitions), volumes })
}

impl Plan {
    /// Where the new volumes are going to be, in bytes.
    pub fn volumes(&self) -> &[Range<u64>] {
        &self.volumes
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
