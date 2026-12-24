//! Raw access to a disk, a partition or an image file.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;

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
}

/// What a real disk driver offers: only whole sectors, from memory on a sector boundary.
pub trait SectorIo: Send + Sync {
    fn size(&self) -> u64;
    fn sector_size(&self) -> u32;
    fn read_sectors(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_sectors(&self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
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
    partial: std::sync::Mutex<()>,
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
        AlignedDevice { io, partial: std::sync::Mutex::new(()) }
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
}
