//! Files that macOS compressed behind the scenes, mostly programs and system files.
//!
//! Such a file looks empty. An attribute describes the compression and holds the contents if
//! they are small. Larger contents sit in the resource fork in chunks of 64 KB.

use crate::bytes::*;
use crate::error::{Error, Result};
use crate::format::{ForkKind, Record};
use crate::volume::Volume;
use std::io::Read;
use std::sync::{Arc, Mutex};

pub const ATTRIBUTE: &str = "com.apple.decmpfs";
const HEADER: usize = 16;
const CHUNK: u64 = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Plain,
    Zlib,
    Lzvn,
    Lzfse,
}

/// The resource fork of a file, however the file system keeps it.
pub trait Fork: Send + Sync {
    fn size(&self) -> u64;
    fn read(&self, at: u64, buf: &mut [u8]) -> Result<()>;
}

impl Fork for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        let from = usize::try_from(at).ok().and_then(|at| self.get(at..)).and_then(|b| b.get(..buf.len()));
        buf.copy_from_slice(from.ok_or_else(|| damaged("contents end too early"))?);
        Ok(())
    }
}

enum Source {
    Inline(Vec<u8>),
    /// The resource fork with position and length of every chunk.
    Chunks(Box<dyn Fork>, Vec<(u64, u32)>),
}

/// The readable contents of a compressed file.
pub struct Compressed {
    pub size: u64,
    codec: Codec,
    source: Source,
    /// Most programs read in small steps, so the chunk in use is kept.
    last: Mutex<Option<(u64, Arc<Vec<u8>>)>>,
}

fn damaged(what: &str) -> Error {
    Error::Corrupt(format!("compressed file: {what}"))
}

fn describe(vol: &mut Volume, rec: &Record) -> Result<Vec<u8>> {
    vol.attribute(rec.id(), ATTRIBUTE)?.ok_or_else(|| damaged("description is missing"))
}

/// Size of the contents, according to the description.
pub fn unpacked_size(description: &[u8]) -> Result<u64> {
    if description.len() < HEADER || &description[..4] != b"fpmc" {
        return Err(damaged("description is unreadable"));
    }
    Ok(le64(description, 8))
}

/// Size of the contents, without preparing to read them.
pub fn size(vol: &mut Volume, rec: &Record) -> Result<u64> {
    unpacked_size(&describe(vol, rec)?)
}

impl Compressed {
    pub fn open(vol: &mut Volume, rec: &Record) -> Result<Self> {
        let description = describe(vol, rec)?;
        Compressed::new(&description, || Ok(Box::new(vol.reader(rec, ForkKind::Resource)?)))
    }

    /// `fork` is only called if the contents are in the resource fork.
    pub fn new(a: &[u8], fork: impl FnOnce() -> Result<Box<dyn Fork>>) -> Result<Self> {
        let size = unpacked_size(a)?;
        let method = le32(a, 4);
        let codec = match method {
            1 | 9 | 10 => Codec::Plain,
            3 | 4 => Codec::Zlib,
            7 | 8 => Codec::Lzvn,
            11 | 12 => Codec::Lzfse,
            m => return Err(Error::Unsupported(format!("files compressed with method {m}"))),
        };
        let source = if matches!(method, 4 | 8 | 10 | 12) {
            let fork = fork()?;
            let chunks = if method == 4 { zlib_table(&*fork)? } else { offset_table(&*fork, size)? };
            if (chunks.len() as u64) < size.div_ceil(CHUNK) {
                return Err(damaged("chunks are missing"));
            }
            Source::Chunks(fork, chunks)
        } else {
            if size > 1 << 24 {
                return Err(damaged("impossible size"));
            }
            Source::Inline(a[HEADER..].to_vec())
        };
        Ok(Compressed { size, codec, source, last: Mutex::new(None) })
    }

    fn chunk(&self, no: u64) -> Result<Arc<Vec<u8>>> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((n, data)) = &*last
            && *n == no
        {
            return Ok(data.clone());
        }
        let data = Arc::new(match &self.source {
            Source::Inline(data) => unpack(self.codec, data, self.size as usize)?,
            Source::Chunks(fork, chunks) => {
                let (at, len) = *chunks.get(no as usize).ok_or_else(|| damaged("chunk is missing"))?;
                let mut packed = vec![0u8; len as usize];
                fork.read(at, &mut packed)?;
                unpack(self.codec, &packed, (self.size - no * CHUNK).min(CHUNK) as usize)?
            }
        });
        *last = Some((no, data.clone()));
        Ok(data)
    }

    /// Reads from the unpacked contents. The range must lie inside the file.
    pub fn read(&self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let (no, at) = match self.source {
                Source::Inline(_) => (0, off as usize),
                Source::Chunks(..) => (off / CHUNK, (off % CHUNK) as usize),
            };
            let data = self.chunk(no)?;
            let part = data.get(at..).filter(|p| !p.is_empty()).ok_or_else(|| damaged("contents end too early"))?;
            let n = part.len().min(buf.len());
            buf[..n].copy_from_slice(&part[..n]);
            buf = &mut buf[n..];
            off += n as u64;
        }
        Ok(())
    }
}

/// Checks a chunk list against the size of the resource fork.
fn checked(fork: &dyn Fork, at: u64, len: u64) -> Result<(u64, u32)> {
    // A chunk is never larger than its contents plus a marker, but leave some room.
    if len > 2 * CHUNK || at.checked_add(len).is_none_or(|end| end > fork.size()) {
        return Err(damaged("chunk list is wrong"));
    }
    Ok((at, len as u32))
}

/// zlib files keep their chunks inside a classic resource, with a list of (position, length).
fn zlib_table(fork: &dyn Fork) -> Result<Vec<(u64, u32)>> {
    let mut b = [0u8; 4];
    fork.read(0, &mut b)?;
    let base = u64::from(be32(&b, 0)) + 4;
    fork.read(base, &mut b)?;
    let count = u64::from(le32(&b, 0));
    if base + 4 + count * 8 > fork.size() {
        return Err(damaged("chunk list is too long"));
    }
    let mut table = vec![0u8; count as usize * 8];
    fork.read(base + 4, &mut table)?;
    table.chunks_exact(8).map(|e| checked(fork, base + u64::from(le32(e, 0)), u64::from(le32(e, 4)))).collect()
}

/// The other methods start with the positions of all chunks and of the end.
fn offset_table(fork: &dyn Fork, size: u64) -> Result<Vec<(u64, u32)>> {
    let count = size.div_ceil(CHUNK);
    if (count + 1).saturating_mul(4) > fork.size() {
        return Err(damaged("chunk list is too long"));
    }
    let mut table = vec![0u8; (count as usize + 1) * 4];
    fork.read(0, &mut table)?;
    let at = |i: usize| u64::from(le32(&table, i * 4));
    (0..count as usize)
        .map(|i| checked(fork, at(i), at(i + 1).checked_sub(at(i)).ok_or_else(|| damaged("chunk list is wrong"))?))
        .collect()
}

fn unpack(codec: Codec, packed: &[u8], size: usize) -> Result<Vec<u8>> {
    // Data that would not shrink is stored as it is behind a marker byte.
    if packed.len() == size + 1 {
        return Ok(packed[1..].to_vec());
    }
    let out = match codec {
        Codec::Plain => packed.get(..size).ok_or_else(|| damaged("contents end too early"))?.to_vec(),
        Codec::Zlib => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(packed, size)
            .map_err(|_| damaged("contents cannot be unpacked"))?,
        Codec::Lzfse => lzfse(packed, size)?,
        Codec::Lzvn => {
            // Raw LZVN data becomes a valid LZFSE stream with a header and an end mark.
            let mut s = b"bvxn".to_vec();
            s.extend((size as u32).to_le_bytes());
            s.extend((packed.len() as u32).to_le_bytes());
            s.extend_from_slice(packed);
            s.extend(b"bvx$");
            lzfse(&s, size)?
        }
    };
    if out.len() != size {
        return Err(damaged("contents have the wrong length"));
    }
    Ok(out)
}

pub(crate) fn lzfse(packed: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(size + 1);
    // Damaged data could unpack to gigabytes, so stop right behind the expected end.
    let mut decoder = lzfse_rust::LzfseRingDecoder::default();
    decoder
        .reader_bytes(packed)
        .take(size as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| damaged("contents cannot be unpacked"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i / 7 % 251) as u8).collect()
    }

    #[test]
    fn every_method_unpacks() {
        let data = sample(5000);
        let zlib = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
        assert_eq!(unpack(Codec::Zlib, &zlib, data.len()).unwrap(), data);

        let mut stream = Vec::new();
        lzfse_rust::encode_bytes(&data, &mut stream).unwrap();
        assert_eq!(unpack(Codec::Lzfse, &stream, data.len()).unwrap(), data);

        // Small inputs are encoded with LZVN. Its payload follows a 12 byte header.
        let small = sample(1000);
        let mut stream = Vec::new();
        lzfse_rust::encode_bytes(&small, &mut stream).unwrap();
        assert_eq!(&stream[..4], b"bvxn");
        let payload = le32(&stream, 8) as usize;
        assert_eq!(unpack(Codec::Lzvn, &stream[12..12 + payload], small.len()).unwrap(), small);

        let mut marked = vec![0xFF];
        marked.extend(&data);
        for codec in [Codec::Plain, Codec::Zlib, Codec::Lzvn, Codec::Lzfse] {
            assert_eq!(unpack(codec, &marked, data.len()).unwrap(), data);
        }
    }

    #[test]
    fn garbage_is_refused() {
        for codec in [Codec::Plain, Codec::Zlib, Codec::Lzvn, Codec::Lzfse] {
            assert!(unpack(codec, &[0x55; 40], 5000).is_err());
            assert!(unpack(codec, &[], 5000).is_err());
        }
        // Contents that unpack to more than promised.
        let zlib = miniz_oxide::deflate::compress_to_vec_zlib(&sample(5000), 6);
        assert!(unpack(Codec::Zlib, &zlib, 100).is_err());
    }
}
