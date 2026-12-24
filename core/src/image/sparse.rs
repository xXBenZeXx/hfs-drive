//! Images that only hold what was written so far. They are divided into bands of the same size, and
//! bands to which nothing was written are missing.

use super::files::Parts;
use super::safe::{Safe, UnitKey};
use crate::bytes::*;
use crate::device::{BlockDevice, FileDevice, check_range};
use crate::error::{Error, Result};
use crate::plist::Plist;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

/// Calls `read` for every band that is needed, with its number, the place in it and the space.
fn in_bands(size: u64, band: u64, mut offset: u64, mut buf: &mut [u8], read: impl Fn(u64, u64, &mut [u8]) -> io::Result<()>) -> io::Result<()> {
    check_range(offset, buf.len(), size)?;
    while !buf.is_empty() {
        let at = offset % band;
        let (piece, rest) = buf.split_at_mut((band - at).min(buf.len() as u64) as usize);
        read(offset / band, at, piece)?;
        offset += piece.len() as u64;
        buf = rest;
    }
    Ok(())
}

// ---- one file (.sparseimage) ----

const PAGE: usize = 4096;
pub(super) const MARK: &[u8; 4] = b"sprs";

/// All bands are in one file, in the order in which they were written first.
pub(super) struct OneFile {
    file: Arc<dyn BlockDevice>,
    size: u64,
    band: u64,
    /// Places of the bands in the file.
    places: HashMap<u64, u64>,
}

impl OneFile {
    pub fn open(file: Arc<dyn BlockDevice>) -> Result<OneFile> {
        let damaged = || Error::corrupt("sparse image: wrong list of bands");
        let mut page = [0u8; PAGE];
        file.read_at(0, &mut page)?;
        let (version, band) = (be32(&page, 4), u64::from(be32(&page, 8)) * 512);
        if version != 3 {
            return Err(Error::Unsupported(format!("sparse image of version {version}")));
        }
        let size = be64(&page, 28).checked_mul(512).ok_or_else(damaged)?;
        if band == 0 {
            return Err(damaged());
        }
        let mut places = HashMap::new();
        // Every page with a list is followed by its bands. The first page has more to say than the
        // others.
        let (mut start, mut list, mut next) = (0, 64, be64(&page, 20));
        loop {
            let mut end = start + PAGE as u64;
            for (place, e) in (end..).step_by(band as usize).zip(page[list..].chunks_exact(4)) {
                if let Some(number) = be32(e, 0).checked_sub(1) {
                    places.insert(u64::from(number), place);
                    end = place + band;
                }
            }
            if next == 0 {
                return Ok(OneFile { file, size, band, places });
            }
            if next < end {
                return Err(damaged());
            }
            file.read_at(next, &mut page)?;
            if page[..4] != *MARK {
                return Err(damaged());
            }
            (start, list, next) = (next, 56, be64(&page, 12));
        }
    }

    /// For a report about an error.
    pub fn describe(&self) -> String {
        format!("sparse image with {} bands of {}, {} bytes", self.places.len(), self.band, self.size)
    }
}

impl BlockDevice for OneFile {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        in_bands(self.size, self.band, offset, buf, |number, at, piece| match self.places.get(&number) {
            Some(place) => self.file.read_at(place + at, piece),
            None => {
                piece.fill(0);
                Ok(())
            }
        })
    }
}

// ---- a folder (.sparsebundle, .backupbundle) ----

const INFO: &str = "Info.plist";
/// A second copy of the same file.
const INFO_AGAIN: &str = "Info.bckup";
const LONGEST_INFO: u64 = 1 << 20;
const BANDS: &str = "bands";
/// Newer Macs also note which blocks of a band are in use (version 2). The others hold zeros, so
/// nothing depends on it.
const NEWEST_VERSION: u64 = 2;

/// Whether a folder is an image.
pub fn is_image(folder: &Path) -> bool {
    folder.join(BANDS).is_dir() && [INFO, INFO_AGAIN].iter().any(|n| folder.join(n).is_file())
}

/// Each band is a file of its own.
pub(super) struct Folder {
    parts: Parts,
    size: u64,
    band: u64,
    version: u64,
    pub safe: Option<Safe>,
}

impl Folder {
    pub fn open(folder: &Path) -> Result<Folder> {
        let mut problem = None;
        // A Mac that uses the image writes the first of them again and again.
        let read = |name: &str| {
            let mut b = Vec::new();
            File::open(folder.join(name))?.take(LONGEST_INFO).read_to_end(&mut b).map(|_| b)
        };
        let info = [INFO, INFO_AGAIN].iter().find_map(|name| match read(name) {
            Ok(b) => Self::info(&String::from_utf8_lossy(&b)),
            Err(e) => {
                problem.get_or_insert(e);
                None
            }
        });
        let Some((size, band, version)) = info else {
            return Err(problem.map_or_else(|| Error::corrupt("sparse bundle: its description is unreadable"), Error::Io));
        };
        if version > NEWEST_VERSION {
            return Err(Error::Unsupported(format!("sparse bundle of version {version}")));
        }
        let bands = folder.join(BANDS);
        // Without them, the whole disk would look empty.
        std::fs::read_dir(&bands)?;
        let safe = match FileDevice::open(&folder.join("token"), false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            token => Safe::read(&token?)?,
        };
        if safe.as_ref().is_some_and(|s| !band.is_multiple_of(s.unit as u64)) {
            return Err(Error::corrupt("sparse bundle: impossible size of the bands"));
        }
        Ok(Folder { parts: Parts::new(bands), size, band, version, safe })
    }

    /// Size of the disk, size of a band and the version.
    fn info(text: &str) -> Option<(u64, u64, u64)> {
        let list = Plist::parse(text)?;
        let number = |key| list.top().get(key)?.number();
        let kind = list.top().get("diskimage-bundle-type")?.text()?;
        let (size, band) = (number("size")?, number("band-size")?);
        (kind == "com.apple.diskimage.sparsebundle" && band > 0).then_some((size, band, number("bundle-backingstore-version").unwrap_or(1)))
    }

    /// Closes what is not in use any more.
    pub fn rest(&self) {
        self.parts.rest();
    }

    /// For a report about an error.
    pub fn describe(&self) -> String {
        let parts = self.parts.count().map_or_else(|e| e.to_string(), |(n, bytes)| format!("{n} files with {bytes} bytes"));
        format!("sparse bundle of version {}, {} bytes in bands of {}, {parts}", self.version, self.size, self.band)
    }
}

/// The disk in a folder.
pub(super) struct Bands {
    pub folder: Arc<Folder>,
    pub key: Option<UnitKey>,
}

impl BlockDevice for Bands {
    fn size(&self) -> u64 {
        self.folder.size
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let f = &*self.folder;
        in_bands(f.size, f.band, offset, buf, |number, at, piece| {
            let read = |at: u64, piece: &mut [u8]| {
                // What is behind the end of the file was never written.
                let n = f.parts.read(number, at, piece)?;
                piece[n..].fill(0);
                Ok(())
            };
            match &self.key {
                // Every band is encrypted on its own.
                Some(key) => key.read(at, piece, read),
                None => read(at, piece),
            }
        })
    }
}
