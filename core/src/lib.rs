//! Reading and writing Mac OS Extended (HFS+) and APFS volumes. Both can also be read if they are
//! encrypted or in a disk image. Volumes with HFS, the format before them, can be read.
//!
//! This crate knows nothing about Windows. It works on anything that implements
//! [`device::BlockDevice`], so all of it can be tested with disk images.
//!
//! Layers, bottom to top:
//! * [`device`]: raw access to a disk or a file
//! * [`image`]: shows disk images as if they were disks
//! * [`partition`]: finds Mac partitions on a disk
//! * [`crypt`]: keys and encryption
//! * [`corestorage`]: shows encrypted partitions as if they were ordinary ones
//! * [`cache`], [`journal`]: metadata pages in memory, written back as one safe step
//! * [`btree`]: the sorted index files HFS+ uses for everything
//! * [`volume`]: folders, files, free space
//! * [`rescue`]: takes over if the list of files is damaged
//! * [`check`]: looks for errors on a whole volume
//! * [`create`]: erases a disk and sets it up for a Mac
//! * [`fs`]: paths, open files and Windows names on top of a volume
//! * [`apple_double`]: the second part that some files on a Mac have, in the form of a file
//! * [`apfs`]: the same for APFS, with layers of its own
//! * [`old_hfs`]: the format from before 1998
//! * [`any`]: one face for all formats
//! * [`describe`]: facts about a disk for a report about an error
#![forbid(unsafe_code)]

pub mod any;
pub mod apfs;
pub mod apple_double;
pub mod btree;
pub mod bytes;
pub mod cache;
pub mod check;
pub mod corestorage;
#[cfg(test)]
mod crafted;
pub mod create;
pub mod crypt;
pub mod decmpfs;
pub mod describe;
pub mod device;
pub mod error;
pub mod format;
pub mod fs;
pub mod image;
pub mod journal;
mod modify;
pub mod names;
pub mod old_hfs;
pub mod partition;
mod pieces;
mod plist;
mod recent;
pub mod rescue;
mod space;
pub mod unicode;
pub mod volume;

pub use error::{Error, Result};

/// The helpers for tests refer to this crate by its name.
#[cfg(test)]
extern crate self as hfsplus;
