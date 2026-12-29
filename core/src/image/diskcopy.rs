//! Copies of floppy disks, as Apple's program DiskCopy 4.2 made them long before .dmg. A small header is in front of the
//! disk. Behind it, there can be 12 more bytes for each sector, which only the Lisa needs.

use crate::bytes::*;
use crate::device::{BlockDevice, SubDevice};
use crate::error::{Error, Result};
use std::sync::Arc;

const HEADER: u64 = 84;
/// Letters in the name of the disk. A byte in front of them says how many there are.
const LONGEST_NAME: u8 = 63;
const MARK: u16 = 0x0100;
const SECTOR: u64 = 512;
/// All floppy disks are much smaller. With this limit, no other disk looks like such an image by accident.
const LARGEST: u64 = 16 << 20;

/// The disk in the file, with a description for a report about an error. Nothing if it is not an image of this kind.
pub(super) fn open(file: &Arc<dyn BlockDevice>) -> Result<Option<(Arc<dyn BlockDevice>, String)>> {
    let mut h = [0u8; HEADER as usize];
    if file.size() < HEADER {
        return Ok(None);
    }
    file.read_at(0, &mut h)?;
    let size = u64::from(be32(&h, 64));
    if h[0] > LONGEST_NAME || be16(&h, 82) != MARK || size == 0 || size % SECTOR != 0 || size > LARGEST {
        return Ok(None);
    }
    if file.size() < HEADER + size {
        return Err(Error::corrupt("image of a floppy disk: its end is missing"));
    }
    let disk = SubDevice::new(file.clone(), HEADER, size);
    let mut all = vec![0u8; size as usize];
    disk.read_at(0, &mut all)?;
    // Emulators change the disk and leave the checksum as it was. So a wrong one is no reason to refuse the image.
    let state = if checksum(&all) == be32(&h, 72) { "right" } else { "wrong" };
    Ok(Some((Arc::new(disk), format!("DiskCopy 4.2, {size} bytes, {state} checksum"))))
}

fn checksum(data: &[u8]) -> u32 {
    data.as_chunks().0.iter().fold(0, |sum: u32, word| sum.wrapping_add(u16::from_be_bytes(*word).into()).rotate_right(1))
}
