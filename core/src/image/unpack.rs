//! The ways in which pieces of an image can be compressed.

use crate::decmpfs;
use std::io::Read;

/// For the method with the best compression, in KB. A Mac asks for 8 MB.
const MOST_MEMORY: u32 = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Method {
    Adc,
    Zlib,
    Bzip2,
    Lzfse,
    Xz,
}

/// Unpacks a piece. The result has exactly `size` bytes, otherwise the piece is damaged.
pub(super) fn unpack(method: Method, packed: &[u8], size: usize) -> Option<Vec<u8>> {
    // Damaged pieces could unpack to gigabytes, so all methods stop right behind the expected end.
    let read = |from: &mut dyn Read| {
        let mut out = Vec::with_capacity(size + 1);
        from.take(size as u64 + 1).read_to_end(&mut out).ok().map(|_| out)
    };
    let out = match method {
        Method::Adc => adc(packed, size)?,
        Method::Zlib => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(packed, size).ok()?,
        Method::Bzip2 => read(&mut bzip2::bufread::BzDecoder::new(packed))?,
        Method::Lzfse => decmpfs::lzfse(packed, size).ok()?,
        Method::Xz => read(&mut lzma_rust2::XzReader::new_mem_limit(packed, false, MOST_MEMORY))?,
    };
    (out.len() == size).then_some(out)
}

/// Apple Data Compression, from the time before zlib was used. Bytes are either there, or they
/// are repeated from a place further up.
fn adc(packed: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(size);
    let mut rest = packed;
    while out.len() < size {
        let (&b, more) = rest.split_first()?;
        let low = usize::from(b & 0x3F);
        let (len, back) = match b {
            0x80.. => {
                let (bytes, more) = more.split_at_checked(usize::from(b & 0x7F) + 1)?;
                out.extend_from_slice(bytes);
                rest = more;
                continue;
            }
            0x40.. => (low + 4, usize::from(*more.first()?) << 8 | usize::from(*more.get(1)?)),
            _ => ((low >> 2) + 3, (low & 3) << 8 | usize::from(*more.first()?)),
        };
        rest = &more[if b >= 0x40 { 2 } else { 1 }..];
        // The bytes can also come from this repetition itself.
        let from = out.len().checked_sub(back + 1)?;
        for i in from..from + len {
            out.push(out[i]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_are_repeated() {
        // Three bytes as they are, then four times the last one, then all of it once more.
        let packed = [0x82, 1, 2, 3, 0x40, 0, 0, 0b10000, 6, 0x81, 8, 9];
        let open = [1, 2, 3, 3, 3, 3, 3, 1, 2, 3, 3, 3, 3, 3, 8, 9];
        assert_eq!(adc(&packed, 16).unwrap(), open);
        assert_eq!(unpack(Method::Adc, &packed, 15), None, "longer than expected");
        assert_eq!(adc(&packed, 17), None);
        assert_eq!(adc(&[0x40, 0, 0], 4), None, "nothing to repeat yet");
        assert_eq!(adc(&[0x40, 0], 4), None);
        assert_eq!(adc(&[0x80, 7, 0x00], 4), None);
    }

    #[test]
    fn garbage_is_refused() {
        for method in [Method::Adc, Method::Zlib, Method::Bzip2, Method::Lzfse, Method::Xz] {
            for packed in [&[][..], &[0x55; 40], &[0; 4000], b"BZh9", b"\xFD7zXZ\0", b"bvx-\xFF\xFF\xFF\xFF"] {
                assert_eq!(unpack(method, packed, 5000), None, "{method:?}");
            }
        }
    }
}
