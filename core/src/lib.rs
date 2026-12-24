//! Reading and writing Mac OS Extended (HFS+) volumes, and reading APFS volumes. Both can be
//! encrypted, and both can be on a disk or in a disk image.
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
//! * [`fs`]: paths, open files and Windows names on top of a volume
//! * [`apfs`]: the same for APFS, with layers of its own
//! * [`any`]: one face for both formats
//! * [`describe`]: facts about a disk for a report about an error
#![forbid(unsafe_code)]

pub mod any;
pub mod apfs;
pub mod btree;
pub mod bytes;
pub mod cache;
pub mod corestorage;
#[cfg(test)]
mod crafted;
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
pub mod partition;
mod plist;
mod recent;
mod space;
pub mod unicode;
pub mod volume;

pub use error::{Error, Result};

/// The helpers for tests refer to this crate by its name.
#[cfg(test)]
extern crate self as hfsplus;
