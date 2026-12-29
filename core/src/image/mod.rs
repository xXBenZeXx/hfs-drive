//! Disk images: a whole disk inside of a file, or inside of a folder with many files, as a Mac
//! makes them for its backups on a NAS. They are only read and never changed.
//!
//! * [`safe`]: the encryption that all of them can have
//! * [`udif`]: files with the ending .dmg, mostly compressed
//! * [`diskcopy`]: copies of floppy disks from the time before that
//! * [`sparse`]: only what was written so far, in a file (.sparseimage) or in a folder
//!   (.sparsebundle, .backupbundle)
//! * [`files`]: reading files that can be far away
//!
//! Some images are nothing but the contents of the disk, without anything around them.

mod diskcopy;
mod files;
mod safe;
mod sparse;
mod udif;
mod unpack;

pub use sparse::is_image;

use crate::device::BlockDevice;
use crate::error::{Error, Result};
use safe::{Opened, Safe};
use sparse::{Bands, Folder, OneFile};
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// A disk image. An encrypted one needs its password before it can be read.
pub struct Image {
    outside: Outside,
    inside: OnceLock<Inside>,
}

enum Outside {
    File(Arc<dyn BlockDevice>, Option<Safe>),
    Folder(Arc<Folder>),
}

struct Inside {
    disk: Arc<dyn BlockDevice>,
    /// The form of the image, for a report about an error.
    form: String,
}

impl Inside {
    /// Finds the disk in a file.
    fn of(file: Arc<dyn BlockDevice>) -> Result<Inside> {
        let mut mark = [0u8; 4];
        if file.size() >= 4 {
            file.read_at(0, &mut mark)?;
        }
        if mark == *sparse::MARK {
            let image = OneFile::open(file)?;
            let form = image.describe();
            return Ok(Inside { disk: Arc::new(image), form });
        }
        if mark == *b"shdw" {
            return Err(Error::Unsupported("an image in the format ASIF".into()));
        }
        let packed = match udif::open(&file)? {
            None => diskcopy::open(&file)?,
            some => some,
        };
        let (disk, form) = packed.unwrap_or_else(|| {
            let form = format!("nothing but the disk, {} bytes", file.size());
            (file, form)
        });
        Ok(Inside { disk, form })
    }
}

impl Image {
    /// Opens a file or a folder.
    pub fn open(path: &Path) -> Result<Image> {
        if !path.is_dir() {
            return Image::new(Arc::new(files::Single::open(path)?));
        }
        let image = Image { outside: Outside::Folder(Arc::new(Folder::open(path)?)), inside: OnceLock::new() };
        image.open_without_password()
    }

    /// Opens an image that is one file.
    pub fn new(file: Arc<dyn BlockDevice>) -> Result<Image> {
        let safe = Safe::read(&*file)?;
        if safe.as_ref().is_some_and(|s| s.start.checked_add(s.len).is_none_or(|end| end > file.size())) {
            return Err(Error::corrupt("encrypted image: its end is missing"));
        }
        Image { outside: Outside::File(file, safe), inside: OnceLock::new() }.open_without_password()
    }

    fn open_without_password(self) -> Result<Image> {
        let inside = match &self.outside {
            Outside::File(file, None) => Inside::of(file.clone())?,
            Outside::Folder(folder) if folder.safe.is_none() => {
                Inside { disk: Arc::new(Bands { folder: folder.clone(), key: None }), form: String::new() }
            }
            _ => return Ok(self),
        };
        let _ = self.inside.set(inside);
        Ok(self)
    }

    /// The disk in the image. Before [`Self::unlock`], this leads to [`Error::Encrypted`] if the image
    /// has a password.
    pub fn disk(&self) -> Result<Arc<dyn BlockDevice>> {
        self.inside.get().map(|i| i.disk.clone()).ok_or(Error::Encrypted)
    }

    /// Opens an encrypted image.
    pub fn unlock(&self, password: &str) -> Result<()> {
        let inside = match &self.outside {
            Outside::File(file, Some(safe)) => {
                let key = safe.unlock(password)?;
                Inside::of(Arc::new(Opened { file: file.clone(), key, start: safe.start, len: safe.len }))?
            }
            Outside::Folder(folder) => {
                let Some(safe) = &folder.safe else { return Ok(()) };
                let key = Some(safe.unlock(password)?);
                Inside { disk: Arc::new(Bands { folder: folder.clone(), key }), form: String::new() }
            }
            Outside::File(_, None) => return Ok(()),
        };
        let _ = self.inside.set(inside);
        Ok(())
    }

    /// Whether a Mac can change the image while it is open here.
    pub fn can_change(&self) -> bool {
        matches!(self.outside, Outside::Folder(_))
    }

    /// Closes files that are not in use any more. Has to be called about once per second.
    pub fn rest(&self) {
        if let Outside::Folder(folder) = &self.outside {
            folder.rest();
        }
    }

    /// Facts for a report about an error. Nothing private.
    pub fn describe(&self) -> Vec<String> {
        let (first, safe) = match &self.outside {
            Outside::File(file, safe) => (format!("file with {} bytes", file.size()), safe),
            Outside::Folder(folder) => (folder.describe(), &folder.safe),
        };
        let form = self.inside.get().map(|i| i.form.clone()).filter(|f| !f.is_empty());
        [Some(first), safe.as_ref().map(Safe::describe), form].into_iter().flatten().collect()
    }
}
