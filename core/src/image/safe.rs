//! Encrypted images. A header says how the contents are encrypted. It also holds the key for them,
//! which is encrypted itself, usually with a password.

use crate::bytes::*;
use crate::crypt::{MOST_ROUNDS, spellings};
use crate::device::{BlockDevice, check_range};
use crate::error::{Error, Result};
use aes::cipher::{Array, BlockCipherDecrypt, KeyInit};
use aes::{Aes128Dec, Aes192Dec, Aes256Dec};
use des::TdesEde3;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use std::io;
use std::sync::Arc;
use zeroize::Zeroizing;

// Numbers of the methods.
const AES: u32 = 0x8000_0001;
const TRIPLE_DES: u32 = 17;
const PBKDF2: u32 = 103;
const HMAC_SHA1: u32 = 91;
/// Every block depends on the one before.
const CBC: [u32; 3] = [4, 5, 6];

const HEADER: usize = 76;
/// Mark at the end of the variant that was used before Mac OS X 10.5.
const OLD_MARK: &[u8; 8] = b"cdsaencr";
/// A Mac leaves room for less than 200 keys.
const MOST_KEYS: usize = 200;
/// Trying a password takes its time for each of them. A Mac only sets up one.
const MOST_PASSWORDS: usize = 8;
/// Each unit has a mark of its own, which is made from its number and this many bytes.
const MARK_KEY: usize = 20;

/// The header of an encrypted image.
pub(super) struct Safe {
    /// The contents are encrypted in units of this size, each of them on its own.
    pub unit: usize,
    key_len: usize,
    /// Place of the contents in the file.
    pub start: u64,
    pub len: u64,
    locks: Vec<Lock>,
    /// Keys that are encrypted with something other than a password.
    others: usize,
}

/// The key for the contents, encrypted with a password.
struct Lock {
    salt: Vec<u8>,
    rounds: u32,
    method: u32,
    key_len: usize,
    start: [u8; 8],
    closed: Vec<u8>,
}

fn unknown(what: &str, number: u32) -> Error {
    Error::Unsupported(format!("encrypted image: {what} {number:#x}"))
}

impl Safe {
    /// Returns nothing if the image is not encrypted.
    pub fn read(file: &dyn BlockDevice) -> Result<Option<Safe>> {
        let size = file.size();
        let mut h = [0u8; HEADER];
        if size < HEADER as u64 {
            return Ok(None);
        }
        file.read_at(size - 8, &mut h[..8])?;
        if h[..8] == *OLD_MARK {
            return Err(Error::Unsupported("an image that was encrypted before Mac OS X 10.5".into()));
        }
        file.read_at(0, &mut h)?;
        if h[..8] != *b"encrcdsa" {
            return Ok(None);
        }
        let (key_bits, unit, keys) = (be32(&h, 24), be32(&h, 52) as usize, be32(&h, 72) as usize);
        for (what, number, known) in [
            ("version", be32(&h, 8), &[2][..]),
            ("size of the mark", be32(&h, 12), &[16]),
            ("mode", be32(&h, 16), &CBC),
            ("method", be32(&h, 20), &[AES]),
            ("key of bits", key_bits, &[128, 256]),
            ("method for marks", be32(&h, 28), &[HMAC_SHA1]),
            ("key for marks of bits", be32(&h, 32), &[MARK_KEY as u32 * 8]),
        ] {
            if !known.contains(&number) {
                return Err(unknown(what, number));
            }
        }
        if !unit.is_power_of_two() || !(512..=1 << 20).contains(&unit) || keys > MOST_KEYS {
            return Err(Error::corrupt("encrypted image: impossible header"));
        }
        let mut safe = Safe { unit, key_len: key_bits as usize / 8, start: be64(&h, 64), len: be64(&h, 56), locks: Vec::new(), others: 0 };
        let mut list = vec![0u8; keys * 20];
        file.read_at(HEADER as u64, &mut list)?;
        for e in list.chunks_exact(20) {
            const PASSWORD: u32 = 1;
            if be32(e, 0) == PASSWORD && safe.locks.len() < MOST_PASSWORDS {
                safe.locks.push(Lock::read(file, be64(e, 4))?);
            } else {
                safe.others += 1;
            }
        }
        if safe.locks.is_empty() {
            return Err(Error::Unsupported("an encrypted image that has no password".into()));
        }
        Ok(Some(safe))
    }

    /// Finds the key for the contents with a password.
    pub fn unlock(&self, password: &str) -> Result<UnitKey> {
        let all = spellings(password);
        all.iter().find_map(|p| self.locks.iter().find_map(|l| l.open(p, self))).ok_or(Error::WrongPassword)
    }

    /// For a report about an error.
    pub fn describe(&self) -> String {
        let locks = self.locks.iter().map(|l| format!("password with method {:#x} after {} rounds", l.method, l.rounds));
        let locks: Vec<String> = locks.chain((self.others > 0).then(|| format!("{} other keys", self.others))).collect();
        format!("encrypted with AES-{} in units of {}, {}", self.key_len * 8, self.unit, locks.join(", "))
    }
}

impl Lock {
    fn read(file: &dyn BlockDevice, at: u64) -> Result<Lock> {
        let mut b = [0u8; 616];
        file.read_at(at, &mut b)?;
        let (rounds, salt, start, bits) = (be64(&b, 4), be32(&b, 12) as usize, be32(&b, 48), be32(&b, 84));
        let (method, len) = (be32(&b, 88), be32(&b, 100) as usize);
        for (what, number, known) in [
            ("way to use the password", be32(&b, 0), &[PBKDF2][..]),
            ("method for the key", method, &[AES, TRIPLE_DES]),
            ("mode for the key", be32(&b, 96), &CBC),
            ("password key of bits", bits, &[192]),
        ] {
            if !known.contains(&number) {
                return Err(unknown(what, number));
            }
        }
        let rounds = u32::try_from(rounds).ok().filter(|r| (1..=MOST_ROUNDS).contains(r));
        let (Some(rounds), true) = (rounds, salt <= 32 && start == 8 && (16..=512).contains(&len) && len.is_multiple_of(16)) else {
            return Err(Error::corrupt("encrypted image: impossible key"));
        };
        let start = b[52..60].try_into().unwrap();
        Ok(Lock { salt: b[16..16 + salt].into(), rounds, method, key_len: bits as usize / 8, start, closed: b[104..104 + len].into() })
    }

    fn open(&self, password: &str, safe: &Safe) -> Option<UnitKey> {
        let mut with = Zeroizing::new(vec![0u8; self.key_len]);
        pbkdf2::pbkdf2_hmac::<Sha1>(password.as_bytes(), &self.salt, self.rounds, &mut with);
        let mut keys = Zeroizing::new(self.closed.clone());
        if self.method == AES {
            // The missing half of the start is zero.
            let start = [self.start, [0; 8]].concat();
            decrypt(&Aes192Dec::new_from_slice(&with).ok()?, &start, &mut keys, &mut Vec::new());
        } else {
            decrypt(&TdesEde3::new_from_slice(&with).ok()?, &self.start, &mut keys, &mut Vec::new());
        }
        // The end is filled up with bytes that say how many of them there are.
        let extra = usize::from(*keys.last()?);
        let end = keys.len().checked_sub(extra).filter(|&end| extra > 0 && keys[end..].iter().all(|&b| usize::from(b) == extra))?;
        let (contents, marks) = keys[..end].split_at_checked(safe.key_len)?;
        let (marks, name) = marks.split_at_checked(MARK_KEY)?;
        if !name.is_empty() && name != b"CKIE\0" {
            return None;
        }
        UnitKey::new(contents, marks, safe.unit)
    }
}

/// Decrypts blocks that depend on the one before. `start` takes the place of the one before the
/// first. `before` only is memory that can be used again.
fn decrypt<C: BlockCipherDecrypt>(cipher: &C, start: &[u8], data: &mut [u8], before: &mut Vec<u8>) {
    before.clear();
    before.extend_from_slice(start);
    before.extend_from_slice(&data[..data.len() - start.len()]);
    cipher.decrypt_blocks(Array::slice_as_chunks_mut(data).0);
    data.iter_mut().zip(before).for_each(|(d, b)| *d ^= *b);
}

enum Aes {
    Short(Aes128Dec),
    Long(Aes256Dec),
}

/// The key for the contents of an image.
pub(super) struct UnitKey {
    unit: usize,
    contents: Aes,
    marks: Hmac<Sha1>,
}

impl UnitKey {
    fn new(contents: &[u8], marks: &[u8], unit: usize) -> Option<UnitKey> {
        let contents = match contents.len() {
            16 => Aes::Short(Aes128Dec::new_from_slice(contents).ok()?),
            _ => Aes::Long(Aes256Dec::new_from_slice(contents).ok()?),
        };
        Some(UnitKey { unit, contents, marks: Hmac::new_from_slice(marks).ok()? })
    }

    /// Reads any part of the contents. `read` gets the place of whole units and the space for them.
    pub fn read(&self, at: u64, buf: &mut [u8], read: impl Fn(u64, &mut [u8]) -> io::Result<()>) -> io::Result<()> {
        let skip = (at % self.unit as u64) as usize;
        let whole = (skip + buf.len()).next_multiple_of(self.unit);
        let first = at - skip as u64;
        if whole == buf.len() {
            read(first, buf)?;
            self.decrypt(first / self.unit as u64, buf);
        } else {
            let mut data = vec![0u8; whole];
            read(first, &mut data)?;
            self.decrypt(first / self.unit as u64, &mut data);
            buf.copy_from_slice(&data[skip..][..buf.len()]);
        }
        Ok(())
    }

    /// `first` is the number of the first unit.
    fn decrypt(&self, first: u64, data: &mut [u8]) {
        let mut before = Vec::with_capacity(self.unit);
        for (number, unit) in (first..).zip(data.chunks_exact_mut(self.unit)) {
            // Nothing was ever written there. Encrypted data never looks like that.
            if unit.iter().all(|&b| b == 0) {
                continue;
            }
            let mark = self.marks.clone().chain_update((number as u32).to_be_bytes()).finalize().into_bytes();
            match &self.contents {
                Aes::Short(c) => decrypt(c, &mark[..16], unit, &mut before),
                Aes::Long(c) => decrypt(c, &mark[..16], unit, &mut before),
            }
        }
    }
}

/// The contents of an encrypted file.
pub(super) struct Opened {
    pub file: Arc<dyn BlockDevice>,
    pub key: UnitKey,
    pub start: u64,
    pub len: u64,
}

impl BlockDevice for Opened {
    fn size(&self) -> u64 {
        self.len
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.len)?;
        self.key.read(offset, buf, |at, data| self.file.read_at(self.start.saturating_add(at), data))
    }
}
