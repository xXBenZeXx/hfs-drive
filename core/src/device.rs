//! Raw access to a disk, a partition or an image file.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::Duration;

/// Something that can be read and written in place, like a disk.
/// Offsets and lengths may be arbitrary, the implementation takes care of sectors.
pub trait BlockDevice: Send + Sync {
    fn size(&self) -> u64;
    /// Smallest unit the hardware writes in one go.
    fn sector_size(&self) -> u32;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Fails if it can only be read.
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    /// Returns once everything written so far has really reached the medium.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    /// How long the computer has slept since it was started, at least and at most. In that time, somebody
    /// may have used the disk on another computer.
    fn time_asleep(&self) -> (Duration, Duration) {
        (Duration::ZERO, Duration::ZERO)
    }
}

pub(crate) fn check_range(offset: u64, len: usize, size: u64) -> io::Result<()> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("access beyond the end of the device (offset {offset}, length {len}, size {size})"),
        )),
    }
}

#[cfg(windows)]
pub(crate) fn read_some(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}
#[cfg(windows)]
fn write_some(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}
#[cfg(unix)]
pub(crate) fn read_some(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}
#[cfg(unix)]
fn write_some(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

/// A disk image in an ordinary file.
pub struct FileDevice {
    file: File,
    size: u64,
    writable: bool,
}

impl FileDevice {
    pub fn open(path: &Path, writable: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        let size = file.metadata()?.len();
        Ok(FileDevice { file, size, writable })
    }
}

impl BlockDevice for FileDevice {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        while !buf.is_empty() {
            let n = read_some(&self.file, offset, buf)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
    fn write_at(&self, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        check_range(offset, buf.len(), self.size)?;
        while !buf.is_empty() {
            let n = write_some(&self.file, offset, buf)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            offset += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        if self.writable { self.file.sync_data() } else { Ok(()) }
    }
}

/// A part of another device, for example one partition of a disk.
pub struct SubDevice {
    inner: Arc<dyn BlockDevice>,
    offset: u64,
    len: u64,
}

impl SubDevice {
    pub fn new(inner: Arc<dyn BlockDevice>, offset: u64, len: u64) -> Self {
        let len = len.min(inner.size().saturating_sub(offset));
        SubDevice { inner, offset, len }
    }
}

impl BlockDevice for SubDevice {
    fn size(&self) -> u64 {
        self.len
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.len)?;
        self.inner.read_at(self.offset + offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.len)?;
        self.inner.write_at(self.offset + offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.inner.flush()
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.inner.time_asleep()
    }
}

/// Places are compared in parts of this size. None of them is ever written halfway.
const SECTOR: usize = 512;
/// How much of them is read at once.
const PIECE: u64 = 64 * 1024;

/// A place on a disk, and what is there.
struct Mark {
    at: u64,
    now: Vec<u8>,
    /// The same, except while it is being written. Until that is done, it can be the one or the other.
    before: Vec<u8>,
}

/// What is known about a disk.
struct Known {
    /// These places look different whenever somebody else has written to the file system.
    marks: Mutex<Vec<Mark>>,
    /// The time asleep, in nanoseconds, when they were compared.
    compared: AtomicU64,
    /// Somebody else has used the disk. There is no way back.
    changed: AtomicBool,
    /// How many read an older state of the disk, and how many write.
    claims: Mutex<[usize; 2]>,
}

/// Says that somebody writes, or reads an older state, for as long as it exists. See [`SameDisk::claim`].
pub struct Claim {
    known: Arc<Known>,
    writes: bool,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.known.claims.lock().unwrap_or_else(|e| e.into_inner())[usize::from(self.writes)] -= 1;
    }
}

/// The disk below a file system. While the computer sleeps, somebody may use the disk on a Mac, and nothing
/// tells this program about it. What it knows is wrong then, and the next write would destroy something.
/// So nobody gets to the disk after a sleep before it is certain that it is still the same.
pub struct SameDisk {
    inner: Arc<dyn BlockDevice>,
    known: Arc<Known>,
    /// Nothing may be written any more.
    closed: AtomicBool,
    /// Everybody who wants to know how the disk was before something is written, see [`Still`].
    stills: Mutex<Vec<Weak<Kept>>>,
    has_stills: AtomicBool,
}

fn nanoseconds(d: Duration) -> u64 {
    d.as_nanos() as u64
}

impl SameDisk {
    /// `places` are positions and lengths. If one of them cannot be read, the disk counts as a different one
    /// after every sleep.
    pub fn new(inner: Arc<dyn BlockDevice>, places: &[(u64, u64)]) -> SameDisk {
        let compared = AtomicU64::new(nanoseconds(inner.time_asleep().1));
        let read = |at: u64, end: u64| {
            let mut now = vec![0; PIECE.min(end - at) as usize];
            inner.read_at(at, &mut now).map(|()| Mark { at, before: now.clone(), now })
        };
        let all = places.iter().flat_map(|&(at, len)| (at..at + len).step_by(PIECE as usize).map(move |i| (i, at + len)));
        let marks = all.map(|(at, end)| read(at, end)).collect::<io::Result<Vec<Mark>>>().unwrap_or_default();
        let known = Known { marks: Mutex::new(marks), compared, changed: AtomicBool::new(false), claims: Mutex::default() };
        SameDisk::with(inner, Arc::new(known))
    }

    /// The same disk, opened once more. Each of them knows what the other one has written.
    pub fn again(&self, inner: Arc<dyn BlockDevice>) -> SameDisk {
        SameDisk::with(inner, self.known.clone())
    }

    fn with(inner: Arc<dyn BlockDevice>, known: Arc<Known>) -> SameDisk {
        SameDisk { inner, known, closed: AtomicBool::new(false), stills: Mutex::default(), has_stills: AtomicBool::new(false) }
    }

    /// As soon as somebody writes, the space of older states is used again. So nobody can write while somebody
    /// else still reads such a state, and nobody can begin to read one while somebody writes. Then this
    /// returns nothing.
    pub fn claim(&self, writes: bool) -> Option<Claim> {
        let mut claims = self.known.claims.lock().unwrap_or_else(|e| e.into_inner());
        if claims[usize::from(!writes)] > 0 {
            return None;
        }
        claims[usize::from(writes)] += 1;
        Some(Claim { known: self.known.clone(), writes })
    }

    /// The disk without any of this, for looking at what somebody else has done with it.
    pub fn below(&self) -> &Arc<dyn BlockDevice> {
        &self.inner
    }

    /// Compares the disk with what is known about it. An error means that it does not answer.
    pub fn is_same(&self) -> io::Result<bool> {
        self.compare(&self.marks())
    }

    /// Somebody has noticed that it is not. From then on, nobody gets to the disk any more.
    pub fn is_outdated(&self) -> bool {
        self.known.changed.load(Ordering::Relaxed)
    }

    /// Whatever happens, nothing more is written.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    fn marks(&self) -> MutexGuard<'_, Vec<Mark>> {
        self.known.marks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn compare(&self, marks: &[Mark]) -> io::Result<bool> {
        // If the computer falls asleep while this runs, the next one has to compare again.
        let asleep = nanoseconds(self.inner.time_asleep().1);
        let mut same = !self.is_outdated() && !marks.is_empty();
        let mut found = vec![0; PIECE as usize];
        for m in marks {
            if !same {
                break;
            }
            let found = &mut found[..m.now.len()];
            self.inner.read_at(m.at, found)?;
            let known = m.now.chunks(SECTOR).zip(m.before.chunks(SECTOR));
            same = found.chunks(SECTOR).zip(known).all(|(f, (now, before))| f == now || f == before);
        }
        if same {
            self.known.compared.store(asleep, Ordering::Relaxed);
        } else {
            self.known.changed.store(true, Ordering::Relaxed);
        }
        Ok(same)
    }

    fn has_slept(&self) -> bool {
        nanoseconds(self.inner.time_asleep().0) > self.known.compared.load(Ordering::Relaxed)
    }

    /// Fails if somebody else has used the disk.
    fn check(&self) -> io::Result<()> {
        if self.has_slept() {
            let marks = self.marks();
            // Others may have waited for the same thing.
            if self.has_slept() {
                self.compare(&marks)?;
            }
        }
        if self.is_outdated() {
            return Err(io::Error::other("the drive was used on another computer in the meantime"));
        }
        Ok(())
    }

    /// The disk as it is now, whatever is written to it later.
    pub fn still(self: &Arc<Self>) -> Still {
        let kept = Arc::new(Kept::default());
        self.stills.lock().unwrap_or_else(PoisonError::into_inner).push(Arc::downgrade(&kept));
        self.has_stills.store(true, Ordering::SeqCst);
        Still { disk: self.clone(), kept }
    }

    /// Everybody who has a [`Still`] gets to keep what is about to be overwritten.
    fn keep(&self, offset: u64, len: usize) {
        if !self.has_stills.load(Ordering::SeqCst) {
            return;
        }
        let mut stills = self.stills.lock().unwrap_or_else(PoisonError::into_inner);
        stills.retain(|s| s.upgrade().is_some_and(|kept| { kept.keep(&*self.inner, offset, len); true }));
        self.has_stills.store(!stills.is_empty(), Ordering::SeqCst);
    }

    /// Writes contents of files. They only ever go to places that are free or already belong to the file, so nobody
    /// who looks at the lists of a [`Still`] needs what was there before.
    pub fn write_contents(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(io::Error::other("nothing is written to this drive any more"));
        }
        self.check()?;
        self.note(offset, buf, false);
        self.inner.write_at(offset, buf)?;
        self.note(offset, buf, true);
        // The computer may have slept in the middle of it.
        self.check()
    }

    /// Takes over what is written to one of the places.
    fn note(&self, offset: u64, data: &[u8], is_done: bool) {
        let end = offset + data.len() as u64;
        for m in self.marks().iter_mut() {
            let (from, to) = (offset.max(m.at), end.min(m.at + m.now.len() as u64));
            if from < to {
                let place = (from - m.at) as usize..(to - m.at) as usize;
                let known = if is_done { &mut m.before } else { &mut m.now };
                known[place].copy_from_slice(&data[(from - offset) as usize..(to - offset) as usize]);
            }
        }
    }
}

impl BlockDevice for SameDisk {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check()?;
        self.inner.read_at(offset, buf)?;
        self.check()
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.keep(offset, buf.len());
        self.write_contents(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.check()?;
        self.inner.flush()?;
        self.check()
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.inner.time_asleep()
    }
}

/// Parts of a disk are kept in this size, and so many of them at most.
const KEPT: u64 = 4096;
const MOST_KEPT: usize = if cfg!(test) { 40 } else { 65_536 };

/// What was on a disk before somebody has written something else to these places.
#[derive(Default)]
struct Kept {
    parts: RwLock<HashMap<u64, Box<[u8]>>>,
    /// Something could not be kept, or it was too much.
    is_lost: AtomicBool,
}

impl Kept {
    fn keep(&self, disk: &dyn BlockDevice, offset: u64, len: usize) {
        let mut parts = self.parts.write().unwrap_or_else(PoisonError::into_inner);
        for no in offset / KEPT..(offset + len as u64).div_ceil(KEPT) {
            if self.is_lost.load(Ordering::Relaxed) {
                return;
            }
            if parts.contains_key(&no) {
                continue;
            }
            let mut old = vec![0; KEPT.min(disk.size().saturating_sub(no * KEPT)) as usize];
            if parts.len() < MOST_KEPT && disk.read_at(no * KEPT, &mut old).is_ok() {
                parts.insert(no, old.into());
            } else {
                // Writing is more important than whoever is reading here.
                self.is_lost.store(true, Ordering::Relaxed);
                parts.clear();
            }
        }
    }
}

/// How a disk was at one moment, for somebody who reads for minutes while others go on writing. Everything that is not
/// the contents of a file is kept before it is overwritten.
pub struct Still {
    disk: Arc<SameDisk>,
    kept: Arc<Kept>,
}

impl Still {
    /// So much was written that nobody knows any more how the disk was.
    pub fn is_lost(&self) -> bool {
        self.kept.is_lost.load(Ordering::Relaxed)
    }
}

impl BlockDevice for Still {
    fn size(&self) -> u64 {
        self.disk.size()
    }
    fn sector_size(&self) -> u32 {
        self.disk.sector_size()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        // Whoever wants to write something waits until this is done. After that, the old contents are in here.
        let parts = self.kept.parts.read().unwrap_or_else(PoisonError::into_inner);
        self.disk.read_at(offset, buf)?;
        if self.is_lost() {
            return Err(io::Error::other("too much was written to the drive meanwhile"));
        }
        let end = offset + buf.len() as u64;
        for no in offset / KEPT..end.div_ceil(KEPT) {
            if let Some(old) = parts.get(&no) {
                let (from, to) = (offset.max(no * KEPT), end.min(no * KEPT + old.len() as u64));
                buf[(from - offset) as usize..(to - offset) as usize]
                    .copy_from_slice(&old[(from - no * KEPT) as usize..(to - no * KEPT) as usize]);
            }
        }
        Ok(())
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.disk.time_asleep()
    }
}

/// What a real disk driver offers: only whole sectors, from memory on a sector boundary.
pub trait SectorIo: Send + Sync {
    fn size(&self) -> u64;
    fn sector_size(&self) -> u32;
    fn read_sectors(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_sectors(&self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
    /// See [`BlockDevice::time_asleep`].
    fn time_asleep(&self) -> (Duration, Duration);
}

/// Largest single transfer passed to a disk driver.
const MAX_TRANSFER: usize = 1024 * 1024;
/// Memory alignment that satisfies every disk controller Windows supports.
const MEM_ALIGN: usize = 4096;

/// Makes a [`SectorIo`] usable with arbitrary offsets and buffers.
pub struct AlignedDevice<T> {
    io: T,
    /// Partial sectors are read, changed and written back. Two of those at once on the
    /// same sector would lose one change.
    partial: Mutex<()>,
}

struct AlignedBuf {
    mem: Vec<u8>,
    start: usize,
    len: usize,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let mem = vec![0u8; len + MEM_ALIGN];
        let start = mem.as_ptr().align_offset(MEM_ALIGN);
        AlignedBuf { mem, start, len }
    }
    fn get(&mut self) -> &mut [u8] {
        &mut self.mem[self.start..self.start + self.len]
    }
}

impl<T: SectorIo> AlignedDevice<T> {
    pub fn new(io: T) -> Self {
        AlignedDevice { io, partial: Mutex::new(()) }
    }
    pub fn inner(&self) -> &T {
        &self.io
    }
}

impl<T: SectorIo> BlockDevice for AlignedDevice<T> {
    fn size(&self) -> u64 {
        self.io.size()
    }
    fn sector_size(&self) -> u32 {
        self.io.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size())?;
        let sector = u64::from(self.sector_size());
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let rest = buf.len() - done;
            let direct = pos.is_multiple_of(sector)
                && rest as u64 >= sector
                && (buf[done..].as_ptr() as usize).is_multiple_of(MEM_ALIGN);
            if direct {
                let n = (rest - rest % sector as usize).min(MAX_TRANSFER);
                self.io.read_sectors(pos, &mut buf[done..done + n])?;
                done += n;
            } else {
                let start = pos - pos % sector;
                let end = (offset + buf.len() as u64).next_multiple_of(sector);
                let n = (end - start).min(MAX_TRANSFER as u64) as usize;
                let mut tmp = AlignedBuf::new(n);
                self.io.read_sectors(start, tmp.get())?;
                let skip = (pos - start) as usize;
                let take = (n - skip).min(rest);
                buf[done..done + take].copy_from_slice(&tmp.get()[skip..skip + take]);
                done += take;
            }
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size())?;
        let sector = u64::from(self.sector_size());
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let rest = buf.len() - done;
            let start = pos - pos % sector;
            let end = (offset + buf.len() as u64).next_multiple_of(sector);
            let n = (end - start).min(MAX_TRANSFER as u64) as usize;
            let skip = (pos - start) as usize;
            let take = (n - skip).min(rest);
            let mut tmp = AlignedBuf::new(n);
            let whole = skip == 0 && take == n;
            let _guard = if whole { None } else { Some(self.partial.lock().unwrap_or_else(|e| e.into_inner())) };
            if !whole {
                // Keep the bytes around the change: only the first and last sector matter.
                let s = sector as usize;
                self.io.read_sectors(start, &mut tmp.get()[..s])?;
                if n > s {
                    self.io.read_sectors(start + (n - s) as u64, &mut tmp.get()[n - s..])?;
                }
            }
            tmp.get()[skip..skip + take].copy_from_slice(&buf[done..done + take]);
            self.io.write_sectors(start, tmp.get())?;
            done += take;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.io.flush()
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        self.io.time_asleep()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk of a computer that sleeps when a test wants it to.
    struct Stick {
        data: Mutex<Vec<u8>>,
        slept: AtomicU64,
        is_gone: AtomicBool,
        /// Falls asleep in the middle of the next write, before or after the data arrive.
        sleeps_in: Mutex<Option<bool>>,
        writes: AtomicU64,
    }

    impl Stick {
        fn new() -> Arc<Stick> {
            Arc::new(Stick {
                data: Mutex::new((0..200_000).map(|i| (i % 251) as u8).collect()),
                slept: AtomicU64::new(0),
                is_gone: AtomicBool::new(false),
                sleeps_in: Mutex::new(None),
                writes: AtomicU64::new(0),
            })
        }
        fn sleep(&self) {
            self.slept.fetch_add(5, Ordering::Relaxed);
        }
        fn change(&self, at: usize) {
            self.data.lock().unwrap()[at] ^= 1;
        }
    }

    impl BlockDevice for Stick {
        fn size(&self) -> u64 {
            200_000
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            if self.is_gone.load(Ordering::Relaxed) {
                return Err(io::Error::other("no answer"));
            }
            check_range(offset, buf.len(), self.size())?;
            buf.copy_from_slice(&self.data.lock().unwrap()[offset as usize..][..buf.len()]);
            Ok(())
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            let sleeps = self.sleeps_in.lock().unwrap().take();
            if sleeps == Some(true) {
                self.sleep();
                return Err(io::Error::other("lost"));
            }
            self.data.lock().unwrap()[offset as usize..][..buf.len()].copy_from_slice(buf);
            if sleeps.is_some() {
                self.sleep();
            }
            Ok(())
        }
        fn time_asleep(&self) -> (Duration, Duration) {
            let t = Duration::from_secs(self.slept.load(Ordering::Relaxed));
            (t, t + Duration::from_millis(10))
        }
    }

    const PLACES: [(u64, u64); 2] = [(1024, 512), (4096, 150_000)];

    #[test]
    fn nothing_happens_to_a_disk_that_was_used_elsewhere() {
        for (at, matters) in [(1024, true), (1535, true), (1536, false), (4096, true), (154_095, true), (154_096, false)] {
            let stick = Stick::new();
            let disk = SameDisk::new(stick.clone(), &PLACES);
            disk.write_at(1000, &[1; 100]).unwrap();
            disk.write_at(4000, &[2; 100_000]).unwrap();
            // What came from here is no surprise.
            stick.sleep();
            disk.write_at(1500, &[3; 10]).unwrap();
            assert!(disk.is_same().unwrap());
            let writes = stick.writes.load(Ordering::Relaxed);
            // As long as the computer is awake, nobody else can have the disk.
            stick.change(at);
            disk.read_at(0, &mut [0; 10]).unwrap();
            stick.sleep();
            assert!(!disk.is_outdated());
            if !matters {
                disk.write_at(0, &[4; 10]).unwrap();
                continue;
            }
            assert!(disk.write_at(0, &[4; 10]).is_err() && disk.read_at(0, &mut [0; 10]).is_err() && disk.flush().is_err());
            assert!(!disk.is_same().unwrap() && disk.is_outdated());
            // Even if it looks the same again.
            stick.change(at);
            assert!(!disk.is_same().unwrap() && disk.write_at(0, &[4; 10]).is_err());
            assert_eq!(stick.writes.load(Ordering::Relaxed), writes);
            disk.below().read_at(0, &mut [0; 10]).unwrap();
        }
    }

    #[test]
    fn a_disk_can_need_a_while_after_a_sleep() {
        let stick = Stick::new();
        let disk = SameDisk::new(stick.clone(), &PLACES);
        stick.sleep();
        stick.is_gone.store(true, Ordering::Relaxed);
        assert!(disk.write_at(0, &[1]).is_err() && disk.is_same().is_err());
        assert_eq!(stick.writes.load(Ordering::Relaxed), 0);
        stick.is_gone.store(false, Ordering::Relaxed);
        disk.write_at(0, &[1]).unwrap();
        disk.close();
        assert!(disk.write_at(0, &[1]).is_err());
        disk.read_at(0, &mut [0; 10]).unwrap();
        // Without anything to compare, nothing is certain.
        assert!(!SameDisk::new(stick.clone(), &[]).is_same().unwrap());
        assert!(!SameDisk::new(stick.clone(), &[(1024, 512), (199_000, 2000)]).is_same().unwrap());
        stick.is_gone.store(true, Ordering::Relaxed);
        let blind = SameDisk::new(stick.clone(), &PLACES);
        stick.is_gone.store(false, Ordering::Relaxed);
        assert!(!blind.is_same().unwrap());
    }

    #[test]
    fn a_disk_that_is_open_twice() {
        let stick = Stick::new();
        let one = SameDisk::new(stick.clone(), &PLACES);
        let two = one.again(stick.clone());
        one.write_at(5000, &[1; 3000]).unwrap();
        two.write_at(1024, &[2; 512]).unwrap();
        stick.sleep();
        assert!(one.is_same().unwrap() && two.is_same().unwrap());
        one.close();
        two.write_at(6000, &[3; 3000]).unwrap();
        stick.sleep();
        one.read_at(0, &mut [0; 10]).unwrap();
        stick.change(6000);
        stick.sleep();
        assert!(two.read_at(0, &mut [0; 10]).is_err() && one.is_outdated() && !one.is_same().unwrap());
    }

    #[test]
    fn a_disk_as_it_was() {
        let stick = Stick::new();
        let disk = Arc::new(SameDisk::new(stick.clone(), &PLACES));
        let old = stick.data.lock().unwrap().clone();
        disk.write_at(100, &[1; 10]).unwrap();
        let still = disk.still();
        let before = stick.data.lock().unwrap().clone();
        assert_ne!(old, before);
        // In the middle of parts, over several of them, twice at the same place, and at the end of the disk.
        for (at, len) in [(100, 10), (4090, 10_000), (5000, 20), (199_990, 10), (150_000, 1)] {
            disk.write_at(at, &vec![7; len]).unwrap();
        }
        let read = |d: &dyn BlockDevice, at: usize, len: usize| {
            let mut b = vec![0; len];
            d.read_at(at as u64, &mut b).unwrap();
            b
        };
        for (at, len) in [(0, 200_000), (101, 3), (4080, 30), (14_000, 200), (199_985, 15), (60_000, 5000)] {
            assert!(read(&still, at, len) == before[at..at + len], "{at} {len}");
        }
        assert!(read(&*disk, 0, 200_000) == *stick.data.lock().unwrap() && read(&*disk, 5000, 20) == [7; 20]);
        // Contents of files do not matter to it.
        disk.write_contents(80_000, &[8; 100]).unwrap();
        assert_eq!(read(&still, 80_000, 100), [8; 100]);
        // A second one begins later.
        let second = disk.still();
        disk.write_at(5000, &[9; 20]).unwrap();
        assert!(read(&still, 5000, 20) == before[5000..5020] && read(&second, 5000, 20) == [7; 20]);
        // It can only be read, and it goes on without it.
        assert!(still.write_at(0, &[1]).is_err() && !still.is_lost());
        drop((still, second));
        disk.write_at(5000, &[1; 20]).unwrap();
        assert!(!disk.has_stills.load(Ordering::SeqCst));
    }

    #[test]
    fn writing_is_more_important() {
        let stick = Stick::new();
        let disk = Arc::new(SameDisk::new(stick.clone(), &[(1024, 512)]));
        let still = disk.still();
        stick.is_gone.store(true, Ordering::Relaxed);
        // The old contents cannot be read any more, but that is no reason not to write the new ones.
        disk.write_at(8192, &[5; 4096]).unwrap();
        stick.is_gone.store(false, Ordering::Relaxed);
        assert!(stick.data.lock().unwrap()[8192..12_288] == [5; 4096]);
        assert!(still.is_lost() && still.read_at(0, &mut [0; 10]).is_err());
        disk.write_at(8192, &[6; 4096]).unwrap();
        // It must not need more and more memory either.
        let still = disk.still();
        for no in 0..MOST_KEPT as u64 {
            disk.write_at(no * KEPT, &[7; 10]).unwrap();
        }
        assert!(!still.is_lost());
        disk.write_at(MOST_KEPT as u64 * KEPT, &[7; 10]).unwrap();
        assert!(still.is_lost() && still.kept.parts.read().unwrap().is_empty());
    }

    #[test]
    fn falling_asleep_in_the_middle_of_a_write() {
        for arrives in [true, false] {
            let stick = Stick::new();
            let disk = SameDisk::new(stick.clone(), &PLACES);
            *stick.sleeps_in.lock().unwrap() = Some(!arrives);
            assert_eq!(disk.write_at(5000, &[9; 3000]).is_ok(), arrives);
            // The place is the old one or the new one, and both come from here.
            assert!(disk.is_same().unwrap());
            stick.sleep();
            disk.write_at(5000, &[8; 3000]).unwrap();
            stick.sleep();
            assert!(disk.is_same().unwrap());
        }
        // If it was used elsewhere in exactly this moment, at least nobody is told that all is well.
        let stick = Stick::new();
        let disk = SameDisk::new(stick.clone(), &PLACES);
        *stick.sleeps_in.lock().unwrap() = Some(false);
        stick.change(1024);
        assert!(disk.write_at(100_000, &[9; 3000]).is_err());
    }
}
