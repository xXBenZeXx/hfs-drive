//! One face for both formats, so that a drive does not have to care which one it shows.

use crate::apfs::container::Container as ApfsContainer;
use crate::apfs::files as apfs;
use crate::corestorage::CoreStorage;
use crate::crypt::Key;
use crate::device::{BlockDevice, SubDevice};
use crate::error::{Error, Result};
use crate::fs::{self, Basics, Entry, Info, VolumeInfo};
use crate::partition::{self, Content, Partition};
use crate::volume::{ReadOnly, Volume};
use std::sync::Arc;

/// A partition that can hold several volumes, and encrypted ones.
pub enum Container {
    Apfs(ApfsContainer, Arc<dyn BlockDevice>),
    CoreStorage(CoreStorage),
}

impl Container {
    /// Whether a partition is one. Otherwise it is a single volume.
    pub fn is_in(part: &Partition) -> bool {
        matches!(part.content, Content::Apfs | Content::CoreStorage)
    }

    pub fn open(disk: Arc<dyn BlockDevice>, part: &Partition) -> Result<Container> {
        let inside = |p: &Partition| -> Arc<dyn BlockDevice> { Arc::new(SubDevice::new(disk.clone(), p.offset, p.len)) };
        if part.content != Content::CoreStorage {
            return Ok(Container::Apfs(ApfsContainer::open(inside(part))?, inside(part)));
        }
        let boot = partition::scan(&*disk)?.iter().filter(|p| p.content == Content::Boot).map(inside).collect();
        Ok(Container::CoreStorage(CoreStorage::open(inside(part), boot)?))
    }

    /// The volumes that are meant for the user, with their numbers. Those that are too damaged
    /// have no name.
    pub fn volumes(&self) -> Vec<(usize, Option<String>)> {
        match self {
            Container::Apfs(c, _) => {
                let all = c.volumes().into_iter().map(|(n, v)| (n, v.ok()));
                all.filter(|(_, v)| !v.as_ref().is_some_and(|v| v.is_internal())).map(|(n, v)| (n, v.map(|v| v.label()))).collect()
            }
            Container::CoreStorage(c) => (0..c.count()).map(|n| (n, c.name(n).ok())).collect(),
        }
    }

    /// Finds the key of an encrypted volume with a password or a recovery key.
    pub fn unlock(&self, number: usize, password: &str) -> Result<Key> {
        match self {
            Container::Apfs(c, _) => c.unlock(number, password),
            Container::CoreStorage(c) => c.unlock(number, password),
        }
    }

    /// What the owner of a volume has written down to remember the password. Often empty.
    pub fn password_hint(&self, number: usize) -> String {
        match self {
            Container::Apfs(c, _) => c.password_hint(number),
            Container::CoreStorage(c) => c.password_hint(number),
        }
    }

    /// Opens a volume. Without the key, this leads to [`Error::Encrypted`] if it needs one.
    pub fn open_volume(&self, number: usize, key: Option<&Key>, write: bool) -> Result<FileSystem> {
        match self {
            Container::Apfs(_, dev) => FileSystem::open_apfs(dev.clone(), number, key),
            Container::CoreStorage(c) => {
                let (contents, refused) = c.contents(number, key)?;
                let mut volume = Volume::open(contents, write && refused.is_none())?;
                if write && refused.is_some() {
                    volume.read_only = refused;
                }
                Ok(FileSystem::Hfs(fs::FileSystem::new(volume)))
            }
        }
    }
}

pub enum FileSystem {
    Hfs(fs::FileSystem),
    /// The device is needed to see whether somebody else has changed it.
    Apfs(apfs::FileSystem, Arc<dyn BlockDevice>),
}

/// An open file or folder. Only valid for the file system it comes from.
pub enum Handle {
    Hfs(fs::Handle),
    Apfs(apfs::Handle),
}

/// Calls the same function of the file system a handle belongs to.
macro_rules! call {
    ($fs:expr, $h:expr, $function:ident $(, $arg:expr)*) => {
        match ($fs, $h) {
            (FileSystem::Hfs(fs), Handle::Hfs(h)) => fs.$function(h $(, $arg)*),
            (FileSystem::Apfs(fs, _), Handle::Apfs(h)) => fs.$function(h $(, $arg)*),
            _ => unreachable!("handle of another volume"),
        }
    };
}

impl Handle {
    /// Path as it is written on the drive.
    pub fn path(&self) -> &[u16] {
        match self {
            Handle::Hfs(h) => &h.path,
            Handle::Apfs(h) => &h.path,
        }
    }
    /// The same contents can be open and change under a different name.
    pub fn is_linked(&self) -> bool {
        match self {
            Handle::Hfs(h) => h.linked,
            Handle::Apfs(_) => false,
        }
    }
    fn hfs(&self) -> Result<&fs::Handle> {
        match self {
            Handle::Hfs(h) => Ok(h),
            Handle::Apfs(_) => Err(Error::ReadOnly),
        }
    }
}

impl FileSystem {
    /// Opens a partition that is an HFS+ volume.
    pub fn open_volume(dev: Arc<dyn BlockDevice>, write: bool) -> Result<FileSystem> {
        Ok(FileSystem::Hfs(fs::FileSystem::new(Volume::open(dev, write)?)))
    }

    /// Opens an APFS volume, with the key if it is encrypted, see [`Container::unlock`].
    pub fn open_apfs(dev: Arc<dyn BlockDevice>, number: usize, key: Option<&Key>) -> Result<FileSystem> {
        Ok(FileSystem::Apfs(apfs::FileSystem::open_volume(dev.clone(), number, key)?, dev))
    }

    /// Everything that writes ends here for APFS.
    fn hfs(&self) -> Result<&fs::FileSystem> {
        match self {
            FileSystem::Hfs(fs) => Ok(fs),
            FileSystem::Apfs(..) => Err(Error::ReadOnly),
        }
    }

    // ---- about the volume ----

    /// Name of the format, as Windows shows it.
    pub fn format(&self) -> &'static str {
        match self {
            FileSystem::Hfs(_) => "HFS+",
            FileSystem::Apfs(..) => "APFS",
        }
    }

    pub fn volume_info(&self) -> Result<VolumeInfo> {
        match self {
            FileSystem::Hfs(fs) => fs.volume_info(),
            FileSystem::Apfs(fs, _) => Ok(fs.volume_info()),
        }
    }

    pub fn is_case_sensitive(&self) -> bool {
        match self {
            FileSystem::Hfs(fs) => fs.is_case_sensitive(),
            FileSystem::Apfs(fs, _) => fs.is_case_sensitive(),
        }
    }

    /// Why nothing can be written, if that is the case.
    pub fn read_only(&self) -> Option<ReadOnly> {
        match self {
            FileSystem::Hfs(fs) => fs.read_only(),
            FileSystem::Apfs(..) => Some(ReadOnly::Apfs),
        }
    }

    pub fn block_size(&self) -> u32 {
        match self {
            FileSystem::Hfs(fs) => fs.block_size(),
            FileSystem::Apfs(fs, _) => fs.block_size(),
        }
    }

    /// Date of formatting, as in [`Info`].
    pub fn created(&self) -> u64 {
        match self {
            FileSystem::Hfs(fs) => fs.created(),
            FileSystem::Apfs(fs, _) => fs.created(),
        }
    }

    /// Something that could not be read when the volume was opened, but does not prevent using it.
    pub fn warning(&self) -> Option<&str> {
        match self {
            FileSystem::Hfs(_) => None,
            FileSystem::Apfs(fs, _) => fs.warning(),
        }
    }

    /// The short number Windows shows for a volume.
    pub fn serial(&self) -> u32 {
        match self {
            FileSystem::Hfs(fs) => fs.serial(),
            FileSystem::Apfs(fs, _) => fs.id() as u32,
        }
    }

    /// Tells this volume from all others.
    pub fn id(&self) -> String {
        match self {
            FileSystem::Hfs(fs) => match fs.mac_id() {
                0 => format!("{:08x}", fs.serial()),
                n => format!("{n:016x}"),
            },
            FileSystem::Apfs(fs, _) => format!("{:032x}", fs.id()),
        }
    }

    // ---- reading ----

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        match self {
            FileSystem::Hfs(fs) => fs.lookup(path),
            FileSystem::Apfs(fs, _) => fs.lookup(path),
        }
    }

    pub fn open(&self, path: &[u16]) -> Result<(Handle, Info)> {
        match self {
            FileSystem::Hfs(fs) => fs.open(path).map(|(h, info)| (Handle::Hfs(h), info)),
            FileSystem::Apfs(fs, _) => fs.open(path).map(|(h, info)| (Handle::Apfs(h), info)),
        }
    }

    /// Must be called once for every handle.
    pub fn close(&self, h: Handle) -> Result<()> {
        match (self, h) {
            (FileSystem::Hfs(fs), Handle::Hfs(h)) => fs.close(h),
            _ => Ok(()),
        }
    }

    pub fn info(&self, h: &Handle) -> Info {
        call!(self, h, info)
    }

    pub fn list(&self, h: &Handle) -> Result<Vec<Entry>> {
        call!(self, h, list)
    }

    /// One entry of an open folder, with its name in the proper spelling.
    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        call!(self, h, entry, name)
    }

    /// Info about the folder above, for the entry "..".
    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        call!(self, h, parent_info)
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        call!(self, h, read, off, buf)
    }

    // ---- writing ----

    pub fn set_label(&self, label: &[u16]) -> Result<()> {
        self.hfs()?.set_label(label)
    }

    pub fn create(&self, path: &[u16], folder: bool, basics: &Basics) -> Result<(Handle, Info)> {
        self.hfs()?.create(path, folder, basics).map(|(h, info)| (Handle::Hfs(h), info))
    }

    pub fn overwrite(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        self.hfs()?.overwrite(h.hfs()?, basics)
    }

    pub fn write(&self, h: &Handle, off: Option<u64>, data: &[u8], constrained: bool) -> Result<(usize, Info)> {
        self.hfs()?.write(h.hfs()?, off, data, constrained)
    }

    pub fn set_size(&self, h: &Handle, size: u64) -> Result<Info> {
        self.hfs()?.set_size(h.hfs()?, size)
    }

    pub fn set_allocation(&self, h: &Handle, size: u64) -> Result<Info> {
        self.hfs()?.set_allocation(h.hfs()?, size)
    }

    pub fn set_basics(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        self.hfs()?.set_basics(h.hfs()?, basics)
    }

    pub fn can_delete(&self, path: &[u16]) -> Result<()> {
        self.hfs()?.can_delete(path)
    }

    pub fn delete(&self, path: &[u16]) -> Result<()> {
        self.hfs()?.delete(path)
    }

    pub fn rename(&self, from: &[u16], to: &[u16], replace: bool) -> Result<()> {
        self.hfs()?.rename(from, to, replace)
    }

    // ---- while the drive is in use ----

    pub fn flush(&self, h: Option<&Handle>) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.flush(h.map(Handle::hfs).transpose()?),
            FileSystem::Apfs(..) => Ok(()),
        }
    }

    /// Has to be called about once per second.
    pub fn tick(&self) -> Result<()> {
        self.hfs().map_or(Ok(()), |fs| fs.tick())
    }

    /// Something was changed that is not safely on the disk yet.
    pub fn is_unfinished(&self) -> bool {
        self.hfs().is_ok_and(|fs| fs.is_unfinished())
    }

    pub fn unmount(&self) -> Result<()> {
        self.hfs().map_or(Ok(()), |fs| fs.unmount())
    }

    /// Brings everything to disk before the computer sleeps.
    pub fn fall_asleep(&self) -> Result<()> {
        self.hfs().map_or(Ok(()), |fs| fs.fall_asleep())
    }

    /// Whether the disk is still the same after the computer slept.
    pub fn wake_up(&self) -> Result<bool> {
        match self {
            FileSystem::Hfs(fs) => fs.wake_up(),
            FileSystem::Apfs(fs, dev) => fs.is_unchanged(dev.clone()),
        }
    }

    /// Whether the disk still holds this volume. Somebody may have formatted it.
    pub fn is_still_there(&self) -> Result<bool> {
        match self {
            FileSystem::Hfs(fs) => fs.is_still_there(),
            FileSystem::Apfs(fs, dev) => fs.is_unchanged(dev.clone()),
        }
    }

    /// Whether somebody else has written to the volume since it was opened for reading.
    pub fn has_changed(&self) -> Result<bool> {
        match self {
            FileSystem::Hfs(fs) => fs.has_changed(),
            FileSystem::Apfs(fs, dev) => fs.is_unchanged(dev.clone()).map(|same| !same),
        }
    }

    /// Writes nothing more, whatever happens.
    pub fn give_up(&self) {
        if let Ok(fs) = self.hfs() {
            fs.give_up();
        }
    }
}
