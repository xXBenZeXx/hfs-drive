//! APFS, the format of Macs since 2017.
//!
//! A partition holds a container, and the volumes in it share its space. Nothing is ever
//! changed in place: every change goes to unused blocks and ends with a new superblock. The
//! previous state stays complete until then, so there is nothing to repair before reading.
//!
//! Follows Apple's "Apple File System Reference". Layers, bottom to top:
//! * [`blocks`]: metadata in memory, checked against its checksums
//! * [`keybag`]: the keys of encrypted volumes
//! * [`tree`]: the sorted records APFS uses for everything
//! * [`container`]: finds the newest state and the volumes
//! * [`volume`]: folders, files and their contents
//! * [`rescue`]: takes over if the list of files on a volume is damaged
//! * [`files`]: paths, open files and Windows names
//! * [`check`]: looks for errors on a whole volume
//!
//! And for writing, which is only possible if there is nothing unknown on the drive:
//! * [`characters`]: which characters new names may have
//! * [`space`]: which blocks are free
//! * [`edit`]: changes trees
//! * [`writer`]: collects changes and makes them valid in one step
//! * [`modify`]: files, folders and their contents
//! * [`shared`]: what the volumes of a container have in common while they can change
//! * [`write`]: the same as [`files`], for everything that changes something

pub mod blocks;
mod characters;
pub(crate) mod check;
pub mod container;
mod edit;
pub mod files;
pub mod keybag;
mod modify;
mod rescue;
mod names;
mod ranges;
pub mod shared;
mod space;
pub mod tree;
pub mod volume;
mod write;
mod writer;

/// Whether every Mac that knows APFS accepts a name.
pub(crate) fn is_allowed_everywhere(name: &str) -> bool {
    characters::Characters::Unicode9.allow(name)
}
