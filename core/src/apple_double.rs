//! The resource fork of a file, in the form of another file.
//!
//! On a Mac, a file can have a second part besides its contents, the resource fork. Old Macs kept a lot in it, for
//! example all of a font and most of a program. Windows has no place for it, and neither have its drives. On such a drive,
//! macOS puts it into a file of its own, together with what the Finder knows about the original. For "Font", that file is
//! called "._Font". The format is AppleDouble, see RFC 1740. macOS only takes it apart again if it looks like this:
//! the notes of the Finder, then the resource fork, and nothing else.

use crate::bytes::*;
use crate::decmpfs::Fork;
use crate::error::{Error, Result};

/// The notes of the Finder: the type of a file, the program it belongs to, and some marks.
pub type FinderInfo = [u8; 32];

/// Everything in front of the resource fork.
const HEAD: usize = 82;
const NOTES_AT: usize = 50;

// Kinds of parts.
const RESOURCE_FORK: u32 = 2;
const FINDER_INFO: u32 = 9;

pub struct AppleDouble {
    head: [u8; HEAD],
    fork: Box<dyn Fork>,
}

impl AppleDouble {
    pub fn new(finder: &FinderInfo, fork: Box<dyn Fork>) -> Result<AppleDouble> {
        let size = AppleDouble::size_with(fork.size()).ok_or_else(|| Error::corrupt("impossible size of a resource fork"))?;
        let mut head = [0; HEAD];
        put_be32(&mut head, 0, 0x0005_1607);
        put_be32(&mut head, 4, 0x0002_0000);
        head[8..24].copy_from_slice(b"Mac OS X        ");
        // The number of parts, and where they are.
        put_be16(&mut head, 24, 2);
        let parts = [[FINDER_INFO, NOTES_AT as u32, 32], [RESOURCE_FORK, HEAD as u32, (size - HEAD as u64) as u32]];
        for (i, v) in parts.concat().into_iter().enumerate() {
            put_be32(&mut head, 26 + 4 * i, v);
        }
        head[NOTES_AT..].copy_from_slice(finder);
        // Numbers that only mean something on the volume the file is on. macOS keeps them to itself as well.
        for private in [16..24, 28..32] {
            head[NOTES_AT..][private].fill(0);
        }
        Ok(AppleDouble { head, fork })
    }

    /// The size of such a file for a resource fork of this size. Nothing if there cannot be such a large one.
    pub fn size_with(fork: u64) -> Option<u64> {
        u32::try_from(fork).ok().map(|n| u64::from(n) + HEAD as u64)
    }

    pub fn size(&self) -> u64 {
        self.fork.size() + HEAD as u64
    }

    /// Whether a file starts like one from here. Those from a Mac usually have more in front of the resource fork.
    pub fn is_from_here(start: &[u8]) -> bool {
        // The last number in front of the notes is the size of the resource fork.
        const SAME: usize = NOTES_AT - 4;
        AppleDouble::new(&[0; 32], Box::new(Vec::new())).is_ok_and(|d| start.get(..SAME) == Some(&d.head[..SAME]))
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, off: u64, buf: &mut [u8]) -> Result<usize> {
        let n = self.size().saturating_sub(off).min(buf.len() as u64) as usize;
        let in_head = (HEAD as u64).saturating_sub(off).min(n as u64) as usize;
        let (head, rest) = buf[..n].split_at_mut(in_head);
        if !head.is_empty() {
            head.copy_from_slice(&self.head[off as usize..][..in_head]);
        }
        if !rest.is_empty() {
            self.fork.read(off + in_head as u64 - HEAD as u64, rest)?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn double(fork: &[u8]) -> AppleDouble {
        let mut finder = [0; 32];
        finder[..10].copy_from_slice(b"FFILDMOV\x41\x00");
        finder[16..].copy_from_slice(b"idiidateFLrecnt!");
        AppleDouble::new(&finder, Box::new(fork.to_vec())).unwrap()
    }

    /// Every byte as macOS writes it, except for the notes that only newer versions add.
    #[test]
    fn it_looks_like_one_from_a_mac() {
        let d = double(b"Schrift");
        let mut all = vec![0; 200];
        let n = d.read(0, &mut all).unwrap();
        let wanted = [
            &[0x00, 0x05, 0x16, 0x07, 0x00, 0x02, 0x00, 0x00][..],
            b"Mac OS X        ",
            &[0, 2],
            &[0, 0, 0, 9, 0, 0, 0, 50, 0, 0, 0, 32],
            &[0, 0, 0, 2, 0, 0, 0, 82, 0, 0, 0, 7],
            b"FFILDMOV\x41\x00\0\0\0\0\0\0",
            b"\0\0\0\0\0\0\0\0FLre\0\0\0\0",
            b"Schrift",
        ];
        assert_eq!((&all[..n], n as u64), (&wanted.concat()[..], d.size()));
        // Those from newer versions of macOS have more space for the notes.
        let mut other = all.clone();
        other[37] = 0xB0;
        assert_eq!([&all[..], &all[..46], &all[..45], &other, &[]].map(AppleDouble::is_from_here), [true, true, false, false, false]);
    }

    #[test]
    fn any_part_of_it_can_be_read() {
        let fork: Vec<u8> = (0..500u32).map(|i| (i * 7) as u8).collect();
        let d = double(&fork);
        let mut all = vec![0; 582];
        assert_eq!((d.read(0, &mut all).unwrap(), &all[82..]), (582, &fork[..]));
        for off in [0, 1, 49, 81, 82, 83, 200, 581, 582, 583, 5000] {
            for len in [0, 1, 33, 82, 83, 400, 1000] {
                let mut buf = vec![0xEE; len];
                let n = d.read(off as u64, &mut buf).unwrap();
                assert_eq!(n, len.min(all.len().saturating_sub(off)), "{off} {len}");
                assert!(buf[..n] == all[off.min(582)..][..n] && buf[n..].iter().all(|b| *b == 0xEE), "{off} {len}");
            }
        }
        assert_eq!(d.read(u64::MAX, &mut [0; 5]).unwrap(), 0);
    }

    /// The format has 32 bits for the size, and real ones never have more than 24.
    #[test]
    fn sizes_that_cannot_be() {
        struct Huge(u64);
        impl Fork for Huge {
            fn size(&self) -> u64 {
                self.0
            }
            fn read(&self, _: u64, _: &mut [u8]) -> Result<()> {
                Ok(())
            }
        }
        assert_eq!(AppleDouble::new(&[0; 32], Box::new(Huge(u32::MAX.into()))).unwrap().size(), (1 << 32) + 81);
        for size in [1 << 32, 1 << 62, u64::MAX] {
            assert!(matches!(AppleDouble::new(&[0; 32], Box::new(Huge(size))), Err(Error::Corrupt(_))), "{size}");
            assert_eq!(AppleDouble::size_with(size), None);
        }
    }
}
