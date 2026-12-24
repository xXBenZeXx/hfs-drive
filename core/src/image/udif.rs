//! Images with the ending .dmg. The disk is cut into pieces, and each of them can be compressed. The
//! lists of the pieces are at the end of the file.

use super::files::lock;
use super::unpack::{Method, unpack};
use crate::bytes::*;
use crate::device::{BlockDevice, SubDevice, check_range};
use crate::error::{Error, Result};
use crate::plist::Plist;
use crate::recent::Recent;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

const SECTOR: u64 = 512;
/// Everything else is found from this block at the very end.
const TRAILER: usize = 512;
/// Name of the lists, one for each partition.
const LISTS: &str = "blkx";
const ENTRIES: usize = 204;
const ENTRY: usize = 40;
/// A Mac makes pieces of 1 MB. One that is compressed has to fit into memory.
const LARGEST: u64 = 64 << 20;
/// Enough for the lists of an image with several TB.
const LONGEST_LIST: u64 = 256 << 20;
/// Bytes of unpacked pieces that stay in memory for sure. It can be twice as much.
const MEMORY: usize = 32 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Empty,
    Plain,
    Packed(Method),
}

struct Piece {
    /// Place on the disk.
    start: u64,
    len: u64,
    /// Place in the file.
    at: u64,
    stored: u64,
    kind: Kind,
}

/// An unpacked piece, as soon as somebody has unpacked it.
type Unpacked = Arc<Mutex<Option<Arc<Vec<u8>>>>>;

pub(super) struct Udif {
    file: Arc<dyn BlockDevice>,
    size: u64,
    /// Sorted by their places on the disk.
    pieces: Vec<Piece>,
    recent: Mutex<Recent<Unpacked, usize>>,
}

fn damaged(what: &str) -> Error {
    Error::Corrupt(format!("compressed image: {what}"))
}

/// What is in the file, with a description for a report about an error. Nothing if it is not an
/// image of this kind.
pub(super) fn open(file: &Arc<dyn BlockDevice>) -> Result<Option<(Arc<dyn BlockDevice>, String)>> {
    let mut t = [0u8; TRAILER];
    let Some(end) = file.size().checked_sub(TRAILER as u64) else { return Ok(None) };
    file.read_at(end, &mut t)?;
    if t[..4] != *b"koly" {
        return Ok(None);
    }
    let (data, data_len, segments, size) = (be64(&t, 24), be64(&t, 32), be32(&t, 60), be64(&t, 492));
    if segments > 1 {
        return Err(Error::Unsupported("an image that is split into several files".into()));
    }
    // There can be a list in the way of today, one in the way of Mac OS 9, or both of them.
    let part = |at: usize| -> Result<Vec<u8>> {
        let (at, len) = (be64(&t, at), be64(&t, at + 8));
        if at.checked_add(len).is_none_or(|e| e > end) || len > LONGEST_LIST {
            return Err(damaged("the lists are missing"));
        }
        let mut b = vec![0u8; len as usize];
        file.read_at(at, &mut b)?;
        Ok(b)
    };
    let (modern, old) = (part(216)?, part(40)?);
    let lists = match (modern.is_empty(), old.is_empty()) {
        (false, _) => modern_lists(&String::from_utf8_lossy(&modern)),
        (true, false) => old_lists(&old),
        // Nothing but the disk itself.
        (true, true) => {
            let disk = SubDevice::new(file.clone(), data, data_len);
            return Ok(Some((Arc::new(disk), format!("plain image, {data_len} bytes"))));
        }
    };
    let mut pieces = Vec::new();
    for list in lists.ok_or_else(|| damaged("the lists are unreadable"))? {
        read_list(&list, data, &mut pieces)?;
    }
    pieces.sort_by_key(|p| p.start);
    let last = pieces.last().map_or(0, |p| p.start + p.len);
    if pieces.windows(2).any(|p| p[0].start + p[0].len > p[1].start) {
        return Err(damaged("the pieces overlap"));
    }
    let size = size.checked_mul(SECTOR).filter(|s| *s >= last).unwrap_or(last);
    let mut kinds = BTreeMap::new();
    pieces.iter().for_each(|p| *kinds.entry(p.kind).or_insert(0) += 1);
    let about = format!("image with pieces {kinds:?}, {size} bytes");
    let recent = Mutex::new(Recent::new(MEMORY));
    Ok(Some((Arc::new(Udif { file: file.clone(), size, pieces, recent }), about)))
}

fn modern_lists(text: &str) -> Option<Vec<Vec<u8>>> {
    let list = Plist::parse(text)?;
    list.top().get("resource-fork")?.get(LISTS)?.items().map(|e| Some(e.get("Data")?.data()?.to_vec())).collect()
}

/// Reads the lists from a resource fork. It says where its data starts and where its directory is.
/// That one first has the types, and then the resources of each type.
fn old_lists(b: &[u8]) -> Option<Vec<Vec<u8>>> {
    let part = |at: usize, len: usize| b.get(at..at.checked_add(len)?);
    let short = |at: usize| part(at, 2).map(|b| usize::from(be16(b, 0)));
    let long = |at: usize| part(at, 4).map(|b| be32(b, 0) as usize);
    let (data, directory) = (long(0)?, long(4)?);
    let types = directory + short(directory + 24)?;
    // The numbers are one less than what they count.
    let wanted = (0..=short(types)?).map(|i| types + 2 + i * 8).find(|&at| part(at, 4) == Some(LISTS.as_bytes()))?;
    let first = types + short(wanted + 6)?;
    let resource = |i: usize| {
        let at = data + (long(first + i * 12 + 4)? & 0xFF_FFFF);
        part(at + 4, long(at)?).map(<[u8]>::to_vec)
    };
    (0..=short(wanted + 4)?).map(resource).collect()
}

/// Adds the pieces of one list. `data` is the place in the file from which they are counted.
fn read_list(b: &[u8], data: u64, pieces: &mut Vec<Piece>) -> Result<()> {
    if b.len() < ENTRIES || b[..4] != *b"mish" {
        return Err(damaged("a list is unreadable"));
    }
    let impossible = || damaged("a piece is at an impossible place");
    let (first, base) = (be64(b, 8), be64(b, 24).checked_add(data).ok_or_else(impossible)?);
    for e in b[ENTRIES..].chunks_exact(ENTRY).take(be32(b, 200) as usize) {
        let kind = match be32(e, 0) {
            0 | 2 => Kind::Empty,
            1 => Kind::Plain,
            0x8000_0004 => Kind::Packed(Method::Adc),
            0x8000_0005 => Kind::Packed(Method::Zlib),
            0x8000_0006 => Kind::Packed(Method::Bzip2),
            0x8000_0007 => Kind::Packed(Method::Lzfse),
            0x8000_0008 => Kind::Packed(Method::Xz),
            // A remark, and the end.
            0x7FFF_FFFE | 0xFFFF_FFFF => continue,
            other => return Err(Error::Unsupported(format!("an image with pieces of type {other:#x}"))),
        };
        let start = first.checked_add(be64(e, 8)).and_then(|s| s.checked_mul(SECTOR));
        let len = be64(e, 16).checked_mul(SECTOR);
        let (Some(start), Some(len), Some(at)) = (start, len, base.checked_add(be64(e, 24))) else {
            return Err(impossible());
        };
        let stored = be64(e, 32);
        let fits = match kind {
            Kind::Empty => true,
            Kind::Plain => stored == len,
            Kind::Packed(_) => len <= LARGEST && stored <= LARGEST,
        };
        if !fits || start.checked_add(len).is_none() || at.checked_add(stored).is_none() {
            return Err(impossible());
        }
        if len > 0 {
            pieces.push(Piece { start, len, at, stored, kind });
        }
    }
    Ok(())
}

impl Udif {
    /// A piece that is compressed. Several programs can need the same one at once, and then only one
    /// of them unpacks it.
    fn unpacked(&self, i: usize, method: Method) -> io::Result<Arc<Vec<u8>>> {
        let p = &self.pieces[i];
        let place = {
            let mut recent = lock(&self.recent);
            recent.get(i).unwrap_or_else(|| {
                let place = Unpacked::default();
                recent.put(i, place.clone(), p.len as usize);
                place
            })
        };
        let mut place = lock(&place);
        if let Some(data) = &*place {
            return Ok(data.clone());
        }
        let mut packed = vec![0u8; p.stored as usize];
        self.file.read_at(p.at, &mut packed)?;
        let data = unpack(method, &packed, p.len as usize).ok_or_else(|| io::Error::other(format!("piece {i} of the image is damaged ({method:?})")))?;
        Ok(place.insert(Arc::new(data)).clone())
    }
}

impl BlockDevice for Udif {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        // The last piece that starts here or before.
        let mut i = self.pieces.partition_point(|p| p.start <= offset).wrapping_sub(1);
        while !buf.is_empty() {
            let p = self.pieces.get(i).filter(|p| (p.start..p.start + p.len).contains(&offset));
            let p = p.ok_or_else(|| io::Error::other(format!("the image has nothing for place {offset}")))?;
            let at = offset - p.start;
            let (part, rest) = buf.split_at_mut((p.len - at).min(buf.len() as u64) as usize);
            match p.kind {
                Kind::Empty => part.fill(0),
                Kind::Plain => self.file.read_at(p.at + at, part)?,
                Kind::Packed(method) => part.copy_from_slice(&self.unpacked(i, method)?[at as usize..][..part.len()]),
            }
            offset += part.len() as u64;
            buf = rest;
            i += 1;
        }
        Ok(())
    }
}
