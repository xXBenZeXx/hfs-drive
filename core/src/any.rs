//! One face for all formats, so that a drive does not have to care which one it shows.

use crate::apfs::container::Container as ApfsContainer;
use crate::apfs::files as apfs;
use crate::apfs::shared::Shared;
use crate::apple_double::AppleDouble;
use crate::check::{Check, Kind};
use crate::corestorage::CoreStorage;
use crate::crypt::Key;
use crate::device::{BlockDevice, SameDisk, SubDevice};
use crate::error::{Error, Result};
use crate::fs::{self, Basics, Entry, Info, Listing, VolumeInfo};
use crate::old_hfs;
use crate::partition::{self, Content, Partition};
use crate::rescue::Searching;
use crate::volume::{ReadOnly, Volume};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A partition that can hold several volumes, and encrypted ones.
pub enum Container {
    /// The last part is what all volumes share that were opened for writing. There must never be two
    /// of them, so everybody who opens a volume has to use the same container.
    Apfs(ApfsContainer, Arc<SameDisk>, Mutex<Option<Arc<Shared>>>),
    CoreStorage(CoreStorage),
}

impl Container {
    /// Whether a partition is one. Otherwise it is a single volume.
    pub fn is_in(part: &Partition) -> bool {
        matches!(part.content, Content::Apfs | Content::CoreStorage)
    }

    pub fn open(disk: Arc<dyn BlockDevice>, part: &Partition) -> Result<Container> {
        Container::open_beside(disk, part, None)
    }

    /// Opens a partition that is already open. Otherwise, what is written through one of them would look
    /// like the work of somebody else to the other one.
    pub fn open_beside(disk: Arc<dyn BlockDevice>, part: &Partition, other: Option<&Container>) -> Result<Container> {
        let inside = |p: &Partition| -> Arc<dyn BlockDevice> { Arc::new(SubDevice::new(disk.clone(), p.offset, p.len)) };
        if part.content != Content::CoreStorage {
            let dev = match other {
                Some(Container::Apfs(_, d, _)) if !d.is_outdated() => Arc::new(d.again(inside(part))),
                _ => ApfsContainer::watch(inside(part))?,
            };
            return Ok(Container::Apfs(ApfsContainer::open(dev.clone())?, dev, Mutex::default()));
        }
        let boot = partition::scan(&*disk)?.iter().filter(|p| p.content == Content::Boot).map(inside).collect();
        Ok(Container::CoreStorage(CoreStorage::open(inside(part), boot)?))
    }

    /// Volumes were opened for writing, and all others that want to write have to use the same container.
    /// If something has failed, only a new one helps.
    pub fn is_writing(&self) -> bool {
        match self {
            Container::Apfs(_, _, shared) => {
                shared.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| !s.has_failed())
            }
            Container::CoreStorage(_) => false,
        }
    }

    /// What all volumes share that are open for writing.
    fn writing(&self) -> Option<Arc<Shared>> {
        let Container::Apfs(_, _, shared) = self else { return None };
        shared.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|s| !s.has_failed())
    }

    /// The volumes that are meant for the user, with their numbers. Those that are too damaged
    /// have no name.
    pub fn volumes(&self) -> Vec<(usize, Option<String>)> {
        match self {
            Container::Apfs(c, ..) => {
                let all = c.volumes().into_iter().map(|(n, v)| (n, v.ok()));
                all.filter(|(_, v)| !v.as_ref().is_some_and(|v| v.is_internal())).map(|(n, v)| (n, v.map(|v| v.label()))).collect()
            }
            Container::CoreStorage(c) => (0..c.count()).map(|n| (n, c.name(n).ok())).collect(),
        }
    }

    /// Finds the key of an encrypted volume with a password or a recovery key.
    pub fn unlock(&self, number: usize, password: &str) -> Result<Key> {
        match self {
            Container::Apfs(c, ..) => c.unlock(number, password),
            Container::CoreStorage(c) => c.unlock(number, password),
        }
    }

    /// What the owner of a volume has written down to remember the password. Often empty.
    pub fn password_hint(&self, number: usize) -> String {
        match self {
            Container::Apfs(c, ..) => c.password_hint(number),
            Container::CoreStorage(c) => c.password_hint(number),
        }
    }

    /// Opens a volume. Without the key, this leads to [`Error::Encrypted`] if it needs one.
    pub fn open_volume(&self, number: usize, key: Option<&Key>, write: bool) -> Result<FileSystem> {
        self.open_volume_with(number, key, write, &Searching::default())
    }

    /// The same for somebody who wants to know whether it takes longer, because a list of files is damaged.
    pub fn open_volume_with(&self, number: usize, key: Option<&Key>, write: bool, searching: &Searching) -> Result<FileSystem> {
        match self {
            Container::Apfs(_, dev, _) if !write => FileSystem::only_for_reading(dev.clone(), number, key, searching),
            Container::Apfs(_, dev, shared) => {
                let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
                // Maybe the key was not known yet the last time, and that can make a difference.
                shared.take_if(|s| s.is_unused());
                let s = match &*shared {
                    Some(s) => s.clone(),
                    None => match Shared::open(dev.clone(), key.map(|k| (number, k))) {
                        Ok(s) => shared.insert(s).clone(),
                        // Something in it is unknown or damaged. Reading may still work.
                        Err(e) => {
                            let fs = apfs::FileSystem::open_volume(dev.clone(), number, key, searching)?;
                            return Ok(FileSystem::Apfs(fs.with_warning(e.to_string()), Some(ReadOnly::ApfsSpecial)));
                        }
                    },
                };
                match apfs::FileSystem::open_shared(&s, number, key) {
                    // What is left of it can still be read.
                    Err(Error::Corrupt(_) | Error::Io(_)) => {
                        FileSystem::only_for_reading(dev.clone(), number, key, searching)
                    }
                    Err(e) => Err(e),
                    Ok(fs) => {
                        let refused = fs.refused().is_some().then_some(ReadOnly::ApfsSpecial);
                        Ok(FileSystem::Apfs(fs, refused))
                    }
                }
            }
            Container::CoreStorage(c) => {
                let (contents, refused) = c.contents(number, key)?;
                let mut volume = Volume::open_with(contents, write && refused.is_none(), searching)?;
                if write && refused.is_some() && volume.read_only == Some(ReadOnly::Requested) {
                    volume.read_only = refused;
                }
                Ok(FileSystem::Hfs(fs::FileSystem::new(volume)))
            }
        }
    }
}

pub enum FileSystem {
    Hfs(fs::FileSystem),
    /// The last part says why nothing can be written.
    Apfs(apfs::FileSystem, Option<ReadOnly>),
    /// Only for reading.
    Old(old_hfs::FileSystem),
}

/// An open file or folder. Only valid for the file system it comes from.
pub enum Handle {
    Hfs(fs::Handle),
    Apfs(apfs::Handle),
    Old(old_hfs::Handle),
}

/// Calls the same function of the file system a handle belongs to.
macro_rules! call {
    ($fs:expr, $h:expr, $function:ident $(, $arg:expr)*) => {
        match ($fs, $h) {
            (FileSystem::Hfs(fs), Handle::Hfs(h)) => fs.$function(h $(, $arg)*),
            (FileSystem::Apfs(fs, ..), Handle::Apfs(h)) => fs.$function(h $(, $arg)*),
            (FileSystem::Old(fs), Handle::Old(h)) => fs.$function(h $(, $arg)*),
            _ => unreachable!("handle of another volume"),
        }
    };
}

/// The same for everything that changes something.
macro_rules! change {
    ($fs:expr, $h:expr, $function:ident $(, $arg:expr)*) => {
        match ($fs, $h) {
            (FileSystem::Hfs(fs), Handle::Hfs(h)) => fs.$function(h $(, $arg)*),
            (FileSystem::Apfs(fs, ..), Handle::Apfs(h)) => fs.$function(h $(, $arg)*),
            _ => Err(Error::ReadOnly),
        }
    };
}

impl Handle {
    /// Path as it is written on the drive.
    pub fn path(&self) -> &[u16] {
        match self {
            Handle::Hfs(h) => &h.path,
            Handle::Apfs(h) => &h.path,
            Handle::Old(h) => &h.path,
        }
    }
    /// The same contents can be open and change under a different name.
    pub fn is_linked(&self) -> bool {
        match self {
            Handle::Hfs(h) => h.linked,
            Handle::Apfs(h) => h.linked,
            Handle::Old(_) => false,
        }
    }
}

impl FileSystem {
    /// Opens a partition that is an HFS+ volume, or one with the format before it.
    pub fn open_volume(dev: Arc<dyn BlockDevice>, write: bool) -> Result<FileSystem> {
        FileSystem::open_volume_with(dev, write, &Searching::default())
    }

    /// The same for somebody who wants to know whether it takes longer, because the list of files is damaged.
    pub fn open_volume_with(dev: Arc<dyn BlockDevice>, write: bool, searching: &Searching) -> Result<FileSystem> {
        if old_hfs::is_in(&*dev)? {
            return Ok(FileSystem::Old(old_hfs::FileSystem::open(dev)?));
        }
        Ok(FileSystem::Hfs(fs::FileSystem::new(Volume::open_with(dev, write, searching)?)))
    }

    /// Opens an APFS volume, with the key if it is encrypted, see [`Container::unlock`].
    pub fn open_apfs(dev: Arc<dyn BlockDevice>, number: usize, key: Option<&Key>) -> Result<FileSystem> {
        FileSystem::only_for_reading(ApfsContainer::watch(dev)?, number, key, &Searching::default())
    }

    fn only_for_reading(dev: Arc<SameDisk>, number: usize, key: Option<&Key>, searching: &Searching) -> Result<FileSystem> {
        let fs = apfs::FileSystem::open_volume(dev, number, key, searching)?;
        let why = if fs.could_change() { ReadOnly::Apfs } else { ReadOnly::ApfsSpecial };
        Ok(FileSystem::Apfs(fs, Some(why)))
    }

    /// Only the oldest format notes dates in the time of the place where the Mac was. `utc` turns them into what
    /// they mean, both in the steps of [`Info`].
    pub fn convert_local_dates(&mut self, utc: impl Fn(u64) -> u64) {
        if let FileSystem::Old(fs) = self {
            fs.convert_dates(utc);
        }
    }

    // ---- about the volume ----

    /// Name of the format, as Windows shows it.
    pub fn format(&self) -> &'static str {
        match self {
            FileSystem::Hfs(_) => "HFS+",
            FileSystem::Apfs(..) => "APFS",
            FileSystem::Old(_) => "HFS",
        }
    }

    pub fn volume_info(&self) -> Result<VolumeInfo> {
        match self {
            FileSystem::Hfs(fs) => fs.volume_info(),
            FileSystem::Apfs(fs, ..) => Ok(fs.volume_info()),
            FileSystem::Old(fs) => Ok(fs.volume_info()),
        }
    }

    pub fn is_case_sensitive(&self) -> bool {
        match self {
            FileSystem::Hfs(fs) => fs.is_case_sensitive(),
            FileSystem::Apfs(fs, ..) => fs.is_case_sensitive(),
            FileSystem::Old(_) => false,
        }
    }

    /// Why nothing can be written, if that is the case.
    pub fn read_only(&self) -> Option<ReadOnly> {
        match self {
            FileSystem::Hfs(fs) => fs.read_only(),
            FileSystem::Apfs(fs, why) => fs.read_only(*why),
            FileSystem::Old(fs) => Some(fs.read_only()),
        }
    }

    /// Whether anything can still be written. If the list of files turned out to be damaged, that is only what belongs to
    /// files that were open before, although the volume already counts as read-only.
    pub fn is_open_for_writing(&self) -> bool {
        match self {
            FileSystem::Hfs(fs) => fs.is_open_for_writing(),
            FileSystem::Apfs(fs, why) => why.is_none() && fs.is_open_for_writing(),
            FileSystem::Old(_) => false,
        }
    }

    pub fn block_size(&self) -> u32 {
        match self {
            FileSystem::Hfs(fs) => fs.block_size(),
            FileSystem::Apfs(fs, ..) => fs.block_size(),
            FileSystem::Old(fs) => fs.block_size(),
        }
    }

    /// Date of formatting, as in [`Info`].
    pub fn created(&self) -> u64 {
        match self {
            FileSystem::Hfs(fs) => fs.created(),
            FileSystem::Apfs(fs, ..) => fs.created(),
            FileSystem::Old(fs) => fs.created(),
        }
    }

    /// Something that could not be read when the volume was opened, but does not prevent using it.
    pub fn warning(&self) -> Option<&str> {
        match self {
            FileSystem::Hfs(_) | FileSystem::Old(_) => None,
            FileSystem::Apfs(fs, ..) => fs.warning().or(fs.refused()),
        }
    }

    /// The short number Windows shows for a volume.
    pub fn serial(&self) -> u32 {
        match self {
            FileSystem::Hfs(fs) => fs.serial(),
            FileSystem::Apfs(fs, ..) => fs.id() as u32,
            FileSystem::Old(fs) => fs.serial(),
        }
    }

    /// Tells this volume from all others.
    pub fn id(&self) -> String {
        match self {
            FileSystem::Hfs(fs) => match fs.mac_id() {
                0 => format!("{:08x}", fs.serial()),
                n => format!("{n:016x}"),
            },
            FileSystem::Apfs(fs, ..) => format!("{:032x}", fs.id()),
            FileSystem::Old(fs) => format!("{:08x}", fs.serial()),
        }
    }

    /// How long the list of files is already being searched, because it is damaged. Nothing if it is not.
    pub fn searching(&self) -> Option<Duration> {
        self.search()?.time()
    }

    /// What was left of the list of files if it is damaged. This is meant for the log and has no names in it.
    pub fn describe_damage(&self) -> Option<String> {
        match self {
            FileSystem::Hfs(fs) => fs.describe_damage(),
            FileSystem::Apfs(fs, ..) => fs.describe_damage(),
            FileSystem::Old(_) => None,
        }
    }

    /// Nobody needs a result any more.
    pub fn stop_searching(&self) {
        self.search().into_iter().for_each(Searching::stop);
    }

    fn search(&self) -> Option<&Searching> {
        match self {
            FileSystem::Hfs(fs) => Some(fs.searching()),
            FileSystem::Apfs(fs, ..) => Some(fs.searching()),
            FileSystem::Old(_) => None,
        }
    }

    // ---- looking for errors ----

    /// Prepares a check of the whole volume. Everybody can go on meanwhile, and the check does not need this file system any more.
    /// `others` are all containers that are open for the same partition, because somebody can write through one of them.
    pub fn begin_check(&self, others: &[Arc<Container>]) -> Result<Check> {
        Ok(Check(match self {
            FileSystem::Hfs(fs) => Kind::Hfs(fs.begin_check()),
            FileSystem::Apfs(fs, ..) => Kind::Apfs(Box::new(fs.begin_check(others.iter().find_map(|c| c.writing()))?)),
            FileSystem::Old(fs) => Kind::Old(fs.begin_check()),
        }))
    }

    /// A check has found damage. From now on, nothing new is written.
    pub fn stop_because_of_damage(&self) {
        match self {
            FileSystem::Hfs(fs) => fs.stop_because_of_damage(),
            FileSystem::Apfs(fs, ..) => fs.stop_because_of_damage(),
            FileSystem::Old(_) => {}
        }
    }

    // ---- reading ----

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        match self {
            FileSystem::Hfs(fs) => fs.lookup(path),
            FileSystem::Apfs(fs, ..) => fs.lookup(path),
            FileSystem::Old(fs) => fs.lookup(path),
        }
    }

    pub fn open(&self, path: &[u16]) -> Result<(Handle, Info)> {
        match self {
            FileSystem::Hfs(fs) => fs.open(path).map(|(h, info)| (Handle::Hfs(h), info)),
            FileSystem::Apfs(fs, ..) => fs.open(path).map(|(h, info)| (Handle::Apfs(h), info)),
            FileSystem::Old(fs) => fs.open_item(path).map(|(h, info)| (Handle::Old(h), info)),
        }
    }

    /// Must be called once for every handle.
    pub fn close(&self, h: Handle) -> Result<()> {
        match (self, h) {
            (FileSystem::Hfs(fs), Handle::Hfs(h)) => fs.close(h),
            (FileSystem::Apfs(fs, ..), Handle::Apfs(h)) => fs.close(h),
            (FileSystem::Old(_), Handle::Old(_)) => Ok(()),
            _ => unreachable!("handle of another volume"),
        }
    }

    pub fn info(&self, h: &Handle) -> Info {
        call!(self, h, info)
    }

    pub fn list(&self, h: &Handle) -> Result<Listing> {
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

    /// Whether the list of files says which of them have a resource fork. Otherwise, more has to be read from the disk for that.
    pub fn lists_resource_forks(&self) -> bool {
        !matches!(self, FileSystem::Apfs(..))
    }

    /// Names of the files in a folder that have a resource fork, and the size of the file it becomes, see [`AppleDouble`].
    /// No size means that something is wrong with the file. Then only an attempt can tell whether there is one.
    pub fn resource_forks(&self, h: &Handle) -> Result<Vec<(Vec<u16>, Option<u64>)>> {
        call!(self, h, resource_forks)
    }

    /// The resource fork of a file, if it has one.
    pub fn resource_fork(&self, h: &Handle) -> Result<Option<AppleDouble>> {
        call!(self, h, resource_fork)
    }

    // ---- writing ----

    pub fn set_label(&self, label: &[u16]) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.set_label(label),
            FileSystem::Apfs(fs, ..) => fs.set_label(label),
            FileSystem::Old(_) => Err(Error::ReadOnly),
        }
    }

    pub fn create(&self, path: &[u16], folder: bool, basics: &Basics) -> Result<(Handle, Info)> {
        match self {
            FileSystem::Hfs(fs) => fs.create(path, folder, basics).map(|(h, info)| (Handle::Hfs(h), info)),
            FileSystem::Apfs(fs, ..) => fs.create(path, folder, basics).map(|(h, info)| (Handle::Apfs(h), info)),
            FileSystem::Old(_) => Err(Error::ReadOnly),
        }
    }

    pub fn overwrite(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        change!(self, h, overwrite, basics)
    }

    pub fn write(&self, h: &Handle, off: Option<u64>, data: &[u8], constrained: bool) -> Result<(usize, Info)> {
        change!(self, h, write, off, data, constrained)
    }

    pub fn set_size(&self, h: &Handle, size: u64) -> Result<Info> {
        change!(self, h, set_size, size)
    }

    pub fn set_allocation(&self, h: &Handle, size: u64) -> Result<Info> {
        change!(self, h, set_allocation, size)
    }

    pub fn set_basics(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        change!(self, h, set_basics, basics)
    }

    pub fn can_delete(&self, path: &[u16]) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.can_delete(path),
            FileSystem::Apfs(fs, ..) => fs.can_delete(path),
            FileSystem::Old(_) => Err(Error::ReadOnly),
        }
    }

    pub fn delete(&self, path: &[u16]) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.delete(path),
            FileSystem::Apfs(fs, ..) => fs.delete(path),
            FileSystem::Old(_) => Err(Error::ReadOnly),
        }
    }

    pub fn rename(&self, from: &[u16], to: &[u16], replace: bool) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.rename(from, to, replace),
            FileSystem::Apfs(fs, ..) => fs.rename(from, to, replace),
            FileSystem::Old(_) => Err(Error::ReadOnly),
        }
    }

    // ---- while the drive is in use ----

    pub fn flush(&self, h: Option<&Handle>) -> Result<()> {
        match (self, h) {
            (FileSystem::Old(_), _) => Ok(()),
            (_, Some(h)) => change!(self, h, flush_file),
            (FileSystem::Hfs(fs), None) => fs.flush(None),
            (FileSystem::Apfs(fs, ..), None) => fs.flush(None),
        }
    }

    /// Has to be called about once per second.
    pub fn tick(&self) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.tick(),
            FileSystem::Apfs(fs, ..) => fs.tick(),
            FileSystem::Old(_) => Ok(()),
        }
    }

    /// Something was changed that is not safely on the disk yet.
    pub fn is_unfinished(&self) -> bool {
        match self {
            FileSystem::Hfs(fs) => fs.is_unfinished(),
            FileSystem::Apfs(fs, ..) => fs.is_unfinished(),
            FileSystem::Old(_) => false,
        }
    }

    pub fn unmount(&self) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.unmount(),
            FileSystem::Apfs(fs, ..) => fs.unmount(),
            FileSystem::Old(_) => Ok(()),
        }
    }

    /// Brings everything to disk before the computer sleeps.
    pub fn fall_asleep(&self) -> Result<()> {
        match self {
            FileSystem::Hfs(fs) => fs.fall_asleep(),
            FileSystem::Apfs(fs, ..) => fs.fall_asleep(),
            FileSystem::Old(_) => Ok(()),
        }
    }

    /// Whether the disk is still the same after the computer slept.
    pub fn wake_up(&self) -> Result<bool> {
        match self {
            FileSystem::Hfs(fs) => fs.wake_up(),
            FileSystem::Apfs(fs, ..) => fs.wake_up(),
            FileSystem::Old(fs) => fs.wake_up(),
        }
    }

    /// Somebody else has used the disk while the computer slept, and [`Self::wake_up`] was not called yet.
    pub fn is_outdated(&self) -> bool {
        match self {
            FileSystem::Hfs(fs) => fs.is_outdated(),
            FileSystem::Apfs(fs, ..) => fs.is_outdated(),
            FileSystem::Old(fs) => fs.is_outdated(),
        }
    }

    /// Whether the disk still holds this volume. Somebody may have formatted it.
    pub fn is_still_there(&self) -> Result<bool> {
        match self {
            FileSystem::Hfs(fs) => fs.is_still_there(),
            FileSystem::Apfs(fs, ..) => fs.is_still_there(),
            FileSystem::Old(fs) => fs.is_still_there(),
        }
    }

    /// A number that is another one as soon as anybody writes to the volume.
    pub fn stamp(&self) -> Result<u64> {
        match self {
            FileSystem::Hfs(fs) => fs.stamp(),
            FileSystem::Apfs(fs, ..) => fs.stamp(),
            FileSystem::Old(fs) => fs.stamp(),
        }
    }

    /// Whether somebody else has written to the volume since it was opened for reading.
    pub fn has_changed(&self) -> Result<bool> {
        match self {
            FileSystem::Hfs(fs) => fs.has_changed(),
            FileSystem::Apfs(fs, ..) => fs.has_changed(),
            FileSystem::Old(fs) => fs.has_changed(),
        }
    }

    /// Writes nothing more, whatever happens.
    pub fn give_up(&self) {
        self.stop_searching();
        match self {
            FileSystem::Hfs(fs) => fs.give_up(),
            FileSystem::Apfs(fs, ..) => fs.give_up(),
            FileSystem::Old(_) => {}
        }
    }
}
