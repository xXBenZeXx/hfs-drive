//! Reading APFS, the format of Macs since 2017.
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
//! * [`files`]: paths, open files and Windows names

pub mod blocks;
pub mod container;
pub mod files;
pub mod keybag;
pub mod tree;
pub mod volume;
