//! Files that are read over and over again, often over a network that can fail for a moment.

use crate::device::{BlockDevice, check_range, read_some};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// So long a part stays open after it was used. In the meantime, a Mac may want to replace it.
const KEPT: Duration = Duration::from_secs(3);
const MOST_OPEN: usize = 16;
/// Windows and Unix have the same number for this. If the whole folder is gone, Windows has
/// another one.
const NO_SUCH_FILE: i32 = 2;

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads up to the end of the file and returns the number of bytes.
fn read_up_to(file: &File, at: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match read_some(file, at + done as u64, &mut buf[done..])? {
            0 => break,
            n => done += n,
        }
    }
    Ok(done)
}

/// An image in one file.
pub(super) struct Single {
    path: PathBuf,
    size: u64,
    file: Mutex<Arc<File>>,
}

impl Single {
    pub fn open(path: &Path) -> io::Result<Single> {
        let file = Self::protected(path)?;
        let size = file.metadata()?.len();
        Ok(Single { path: path.into(), size, file: Mutex::new(Arc::new(file)) })
    }

    /// Nobody can change the file as long as it is open here.
    fn protected(path: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            const FILE_SHARE_READ: u32 = 1;
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, FILE_SHARE_READ);
        }
        options.open(path)
    }

    fn read(&self, file: &File, at: u64, buf: &mut [u8]) -> io::Result<()> {
        if read_up_to(file, at, buf)? == buf.len() { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    }
}

impl BlockDevice for Single {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        let file = lock(&self.file).clone();
        self.read(&file, offset, buf).or_else(|_| {
            // After a lost connection, the file has to be opened again.
            let again = Arc::new(Self::protected(&self.path)?);
            if again.metadata()?.len() != self.size {
                return Err(io::Error::other("the image is not the same any more"));
            }
            *lock(&self.file) = again.clone();
            self.read(&again, offset, buf)
        })
    }
}

/// The parts of an image that consists of many files. Others may change them at any time.
pub(super) struct Parts {
    folder: PathBuf,
    open: Mutex<Vec<(u64, Instant, Arc<File>)>>,
}

impl Parts {
    pub fn new(folder: PathBuf) -> Parts {
        Parts { folder, open: Mutex::default() }
    }

    /// Reads up to the end of a part and returns the number of bytes. A part to which nothing was
    /// written does not exist.
    pub fn read(&self, number: u64, at: u64, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(file) = self.recent(number) {
            // After a lost connection, the file has to be opened again.
            if let Ok(n) = read_up_to(&file, at, buf) {
                return Ok(n);
            }
            lock(&self.open).retain(|o| o.0 != number);
        }
        let file = match File::open(self.folder.join(format!("{number:x}"))) {
            Err(e) if e.raw_os_error() == Some(NO_SUCH_FILE) => return Ok(0),
            other => Arc::new(other?),
        };
        let n = read_up_to(&file, at, buf)?;
        let mut open = lock(&self.open);
        if open.len() >= MOST_OPEN {
            open.remove(0);
        }
        open.push((number, Instant::now(), file));
        Ok(n)
    }

    /// The most recent one is always at the end.
    fn recent(&self, number: u64) -> Option<Arc<File>> {
        let mut open = lock(&self.open);
        let i = open.iter().position(|o| o.0 == number)?;
        let (_, _, file) = open.remove(i);
        open.push((number, Instant::now(), file.clone()));
        Some(file)
    }

    /// Closes what is not in use any more.
    pub fn rest(&self) {
        lock(&self.open).retain(|o| o.1.elapsed() < KEPT);
    }

    /// Number of parts and their size, for a report about an error.
    pub fn count(&self) -> io::Result<(usize, u64)> {
        let (mut count, mut bytes) = (0, 0);
        for entry in std::fs::read_dir(&self.folder)? {
            count += 1;
            bytes += entry?.metadata()?.len();
        }
        Ok((count, bytes))
    }
}
