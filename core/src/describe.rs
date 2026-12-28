//! Describes what is on a disk, for a report about an error.
//!
//! Such a report goes to somebody else. So nothing in it may be private: no names, no numbers
//! that belong to one certain volume, no hints for passwords and nothing from inside of files.

use crate::apfs;
use crate::bytes::*;
use crate::corestorage::CoreStorage;
use crate::crypt::Key;
use crate::device::{BlockDevice, SubDevice};
use crate::error::{Error, Result};
use crate::format::{SIG_HFS_PLUS, SIG_HFSX, VOLUME_HEADER_OFFSET};
use crate::old_hfs;
use crate::partition::{Content, Partition, Scheme};
use crate::volume::{JournalState, Volume};
use std::sync::Arc;

/// What the caller knows about a volume.
#[derive(Default)]
pub struct Known {
    /// It is in use, so what is on the disk changes all the time.
    pub is_open: bool,
    pub key: Option<Key>,
}

/// Which partition tables there seem to be: the start and the end of the first sector, and the start
/// of the second one. Leftovers of an old table can lead to the wrong partitions.
pub fn tables(disk: &dyn BlockDevice) -> String {
    let (mut a, mut b) = ([0u8; 512], [0u8; 8]);
    let read = disk.read_at(0, &mut a).and_then(|()| disk.read_at(disk.sector_size().into(), &mut b));
    if let Err(e) = read {
        return e.to_string();
    }
    let types: Vec<String> = a[446..510].chunks_exact(16).map(|e| format!("{:02X}", e[4])).collect();
    format!("{:02X}{:02X}, types {}, mark {:02X}{:02X}, then \"{}\"", a[0], a[1], types.join(" "), a[510], a[511], b.escape_ascii())
}

/// What the partition table says.
pub fn entry(p: &Partition) -> String {
    let kind = match p.scheme {
        Scheme::None => String::new(),
        // Only the type of the partition. Behind it, there is a number of its own.
        Scheme::Gpt => {
            let (m, rest) = (&p.mark, |r: std::ops::Range<usize>| p.mark[r].iter().map(|b| format!("{b:02X}")).collect::<String>());
            format!(" {:08X}-{:04X}-{:04X}-{}-{}", le32(m, 0), le16(m, 4), le16(m, 6), rest(8..10), rest(10..16))
        }
        Scheme::Apm => format!(" {}", String::from_utf8_lossy(&p.mark)),
        Scheme::Mbr => format!(" {:02X}", p.mark.last().copied().unwrap_or(0)),
    };
    format!("partition {}: {:?}{kind}, {:?}, {} bytes at {}", p.index, p.scheme, p.content, p.len, p.offset)
}

/// Facts about the volumes in a partition, line by line.
pub fn volumes(disk: &Arc<dyn BlockDevice>, p: &Partition, known: &dyn Fn(Option<usize>) -> Known) -> Vec<String> {
    let inside = |p: &Partition| -> Arc<dyn BlockDevice> { Arc::new(SubDevice::new(disk.clone(), p.offset, p.len)) };
    match p.content {
        Content::HfsPlus | Content::HfsPlusWrapped => hfs(&inside(p), known(None).is_open),
        Content::HfsStandard => old_hfs(&inside(p)),
        Content::Apfs => apfs::container::Container::describe(inside(p), known),
        Content::CoreStorage => {
            let parts = crate::partition::scan(&**disk).unwrap_or_default();
            let boot = parts.iter().filter(|p| p.content == Content::Boot).map(inside).collect();
            CoreStorage::describe(inside(p), boot, known)
        }
        _ => Vec::new(),
    }
}

/// How an attempt went.
pub(crate) fn outcome<T>(r: &Result<T>) -> String {
    match r {
        Ok(_) => "opens".into(),
        Err(Error::Encrypted) => "needs a password".into(),
        Err(e) => format!("does not open: {e}"),
    }
}

/// A volume in the format before HFS+.
fn old_hfs(dev: &Arc<dyn BlockDevice>) -> Vec<String> {
    let mut b = [0u8; 512];
    if let Err(e) = dev.read_at(VOLUME_HEADER_OFFSET, &mut b) {
        return vec![format!("header: {e}")];
    }
    let volume = old_hfs::FileSystem::open(dev.clone());
    vec![
        format!(
            "header: attributes {:#x}, {} blocks of {} from sector {}, {} free, {} files, {} folders, indexes of {} and {} bytes",
            be16(&b, 10), be16(&b, 18), be32(&b, 20), be16(&b, 28), be16(&b, 34), be32(&b, 84), be32(&b, 88), be32(&b, 130), be32(&b, 146)
        ),
        outcome(&volume) + if volume.is_ok_and(|v| v.is_damaged()) { ", with errors" } else { "" },
    ]
}

/// An HFS+ volume.
pub(crate) fn hfs(dev: &Arc<dyn BlockDevice>, is_open: bool) -> Vec<String> {
    let mut out = Vec::new();
    for (name, at) in [("header", Some(VOLUME_HEADER_OFFSET)), ("copy", dev.size().checked_sub(1024))] {
        let mut b = [0u8; 512];
        let line = match dev.read_at(at.unwrap_or(0), &mut b) {
            Err(e) => e.to_string(),
            Ok(()) if ![SIG_HFS_PLUS, SIG_HFSX].contains(&be16(&b, 0)) => format!("signature {:04X}", be16(&b, 0)),
            Ok(()) => format!(
                "signature {:04X}, version {}, attributes {:#x}, last used by {}, {} blocks of {}, {} free, {} files, {} folders",
                be16(&b, 0), be16(&b, 2), be32(&b, 4), b[8..12].escape_ascii(), be32(&b, 44), be32(&b, 40), be32(&b, 48),
                be32(&b, 32), be32(&b, 36)
            ),
        };
        out.push(format!("{name}: {line}"));
    }
    if is_open {
        return out;
    }
    let volume = Volume::open(dev.clone(), false);
    out.push(outcome(&volume));
    if let Ok(v) = volume {
        let journal = match &v.journal {
            JournalState::None => "none".into(),
            JournalState::Ready(j) => format!("fine, {}", if j.is_empty() { "empty" } else { "with changes" }),
            JournalState::Unusable => "cannot be used".into(),
            JournalState::Elsewhere => "on another drive".into(),
            JournalState::Stale { size, init, .. } => format!("not in use, {size} bytes, new: {init}"),
        };
        out.push(format!(
            "journal: {journal}; upper and lower case are different: {}; backups of Time Machine: {}; copies of the header at {:?}",
            v.is_case_sensitive(), v.backup_folder.is_some(), v.backups
        ));
    }
    out
}
