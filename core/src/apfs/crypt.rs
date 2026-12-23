//! Encrypted volumes: from the password to the key, and from the key to the contents.
//!
//! A key made from the password opens a second key, and that one opens the key of the volume. So a
//! password can be changed without writing everything again, and several users can have their own.
//! These keys are kept in "keybags", one for the container and one for every volume. A keybag is
//! only hidden with the number of its owner, so that it is worthless once that number is erased.
//!
//! Apple's description does not say how a key in a keybag is written down. Volumes made by Macs
//! show it: as DER, with the wrapped key and with what is needed to make a key from the password.

use super::blocks::{Blocks, checksum};
use crate::bytes::*;
use crate::error::{Error, Result};
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128Dec, Aes128Enc, Aes256Dec};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

/// Every unit of this size is encrypted on its own.
pub(super) const UNIT: usize = 512;
/// Much more than a Mac chooses. A crafted drive must not keep the computer busy for hours.
const MOST_ROUNDS: u32 = 1 << 24;
const MOST_RECORDS: usize = 64;
/// A keybag normally has one block.
const LARGEST_KEYBAG: u64 = 64;

// Types of keybags.
const FOR_CONTAINER: u32 = u32::from_be_bytes(*b"keys");
const FOR_VOLUME: u32 = u32::from_be_bytes(*b"recs");

// What an entry in a keybag is.
const VOLUME_KEY: u16 = 2;
/// In the container: where the keybag of a volume is. There: the key for one of its users.
const UNLOCK_RECORDS: u16 = 3;
const HINT: u16 = 4;

/// Property of a wrapped key: it has 128 instead of 256 bits. So do the keys of volumes that
/// were encrypted before they became APFS.
const SHORT: u8 = 2;

/// Number of a volume or container.
pub(super) type Id = [u8; 16];

/// Opens one volume. It is wiped from memory when it is no longer needed.
#[derive(Clone)]
pub struct Key {
    volume: Id,
    bytes: Zeroizing<[u8; 32]>,
}

impl Key {
    /// Whether it was made for the volume with this number.
    pub(super) fn is_for(&self, volume: &Id) -> bool {
        self.volume == *volume
    }
}

/// Decrypts contents with AES-XTS.
pub(super) struct Cipher {
    contents: Aes128Dec,
    places: Aes128Enc,
}

impl Cipher {
    pub fn new(key: &Key) -> Cipher {
        Cipher::with(key.bytes[..16].try_into().unwrap(), key.bytes[16..].try_into().unwrap())
    }

    fn with(contents: &[u8; 16], places: &[u8; 16]) -> Cipher {
        Cipher { contents: Aes128Dec::new(&Array::from(*contents)), places: Aes128Enc::new(&Array::from(*places)) }
    }

    /// Decrypts whole units. The result depends on where they belong, `first` is the number of
    /// the first one.
    pub fn decrypt(&self, first: u64, data: &mut [u8]) {
        debug_assert!(data.len().is_multiple_of(UNIT));
        let mut blocks = [Array::from([0u8; 16]); UNIT / 16];
        let mut masks = [0u128; UNIT / 16];
        for (i, unit) in data.chunks_exact_mut(UNIT).enumerate() {
            let no = first.wrapping_add(i as u64);
            let mut start = Array::from(u128::from(no).to_le_bytes());
            self.places.encrypt_block(&mut start);
            let mut mask = u128::from_le_bytes(start.into());
            for ((block, m), part) in blocks.iter_mut().zip(&mut masks).zip(unit.chunks_exact(16)) {
                *m = mask;
                *block = Array::from((u128::from_le_bytes(part.try_into().unwrap()) ^ mask).to_le_bytes());
                // Multiplied by x in the field that XTS uses.
                mask = (mask << 1) ^ ((mask >> 127) * 0x87);
            }
            self.contents.decrypt_blocks(&mut blocks);
            for ((block, m), part) in blocks.iter().zip(&masks).zip(unit.chunks_exact_mut(16)) {
                part.copy_from_slice(&(u128::from_le_bytes((*block).into()) ^ m).to_le_bytes());
            }
        }
    }
}

/// Opens a wrapped key, see RFC 3394. `None` if it was closed with a different one.
fn unwrap<C: BlockCipherDecrypt + KeyInit>(with: &[u8], wrapped: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    let cipher = C::new_from_slice(with).ok()?;
    let mut key = Zeroizing::new(wrapped[8..].to_vec());
    let (mut check, n) = (be64(wrapped, 0), key.len() / 8);
    for step in (0..6 * n).rev() {
        let at = step % n * 8;
        let mut block = aes::cipher::Block::<C>::default();
        block[..8].copy_from_slice(&(check ^ (step as u64 + 1)).to_be_bytes());
        block[8..].copy_from_slice(&key[at..at + 8]);
        cipher.decrypt_block(&mut block);
        check = be64(&block, 0);
        key[at..at + 8].copy_from_slice(&block[8..]);
    }
    (check == 0xA6A6_A6A6_A6A6_A6A6).then_some(key)
}

/// Splits the first element from a list in DER. Returns its type, its contents and the rest.
fn element(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&[kind, len], rest) = data.split_first_chunk()?;
    let (len, rest) = match len {
        0..=0x7F => (usize::from(len), rest),
        // The length follows, in one or two bytes.
        0x81 => (usize::from(*rest.first()?), &rest[1..]),
        0x82 => (usize::from(be16(rest.get(..2)?, 0)), &rest[2..]),
        _ => return None,
    };
    let (contents, rest) = rest.split_at_checked(len)?;
    Some((kind, contents, rest))
}

fn find(mut list: &[u8], wanted: u8) -> Option<&[u8]> {
    while let Some((kind, contents, rest)) = element(list) {
        if kind == wanted {
            return Some(contents);
        }
        list = rest;
    }
    None
}

/// A key that is closed with another one.
struct Wrapped<'a> {
    id: &'a [u8],
    short: bool,
    key: &'a [u8],
    /// Only there if the other one is made from a password.
    rounds: Option<u32>,
    salt: Option<&'a [u8]>,
}

impl Wrapped<'_> {
    fn parse(data: &[u8]) -> Option<Wrapped<'_>> {
        // There is also a check sum with a key. It is not needed, wrapped keys check themselves.
        let details = find(find(data, 0x30)?, 0xA3)?;
        let short = find(details, 0x82)?.first()? & SHORT != 0;
        // Shorter keys are filled up with zeros.
        let key = find(details, 0x83)?.get(..if short { 24 } else { 40 })?;
        let number = |b: &[u8]| (b.len() <= 5).then(|| b.iter().fold(0u64, |n, &b| n << 8 | u64::from(b)));
        let rounds = find(details, 0x84).and_then(number).and_then(|n| u32::try_from(n).ok());
        Some(Wrapped { id: find(details, 0x81)?, short, key, rounds, salt: find(details, 0x85) })
    }

    fn open(&self, with: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        if self.short { unwrap::<Aes128Dec>(with, self.key) } else { unwrap::<Aes256Dec>(with, self.key) }
    }

    fn open_with_password(&self, password: &str) -> Option<Zeroizing<Vec<u8>>> {
        let rounds = self.rounds.filter(|n| (1..=MOST_ROUNDS).contains(n))?;
        let mut key = Zeroizing::new([0u8; 32]);
        let key = &mut key[..if self.short { 16 } else { 32 }];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), self.salt?, rounds, key);
        self.open(key)
    }
}

struct Entry {
    id: Id,
    kind: u16,
    data: Vec<u8>,
}

/// Everything with keys for the volumes of a container.
pub(super) struct Keybag {
    blocks: Arc<Blocks>,
    entries: Vec<Entry>,
}

impl Keybag {
    /// `place` is the first block of the keybag and their number, `id` the number of the container.
    pub fn open(blocks: &Arc<Blocks>, place: (u64, u64), id: &Id) -> Result<Keybag> {
        Ok(Keybag { blocks: blocks.clone(), entries: entries(blocks, place, id, FOR_CONTAINER)? })
    }

    fn find(&self, volume: &Id, kind: u16) -> Result<&[u8]> {
        let entry = self.entries.iter().find(|e| e.id == *volume && e.kind == kind);
        // On devices with a security chip, the keys are in there.
        entry.map(|e| &e.data[..]).ok_or_else(|| Error::Unsupported("the drive does not contain its keys".into()))
    }

    fn of_volume(&self, volume: &Id) -> Result<Vec<Entry>> {
        let place = self.find(volume, UNLOCK_RECORDS)?;
        if place.len() < 16 {
            return Err(Error::corrupt("the keys of the volume cannot be found"));
        }
        entries(&self.blocks, (le64(place, 0), le64(place, 8)), volume, FOR_VOLUME)
    }

    /// Finds the key of a volume. A recovery key works like a password.
    pub fn unlock(&self, volume: &Id, password: &str) -> Result<Key> {
        let closed = Wrapped::parse(self.find(volume, VOLUME_KEY)?)
            .ok_or_else(|| Error::Unsupported("unknown kind of volume key".into()))?;
        let records = self.of_volume(volume)?;
        // An accent can be written in two ways, and a Mac may have used the other one.
        let mut spellings = vec![Zeroizing::new(password.to_string())];
        for other in [password.nfc().collect(), password.nfd().collect(), as_recovery_key(password)].map(Zeroizing::new) {
            if !spellings.contains(&other) {
                spellings.push(other);
            }
        }
        let records = || records.iter().filter(|e| e.kind == UNLOCK_RECORDS).take(MOST_RECORDS);
        for (spelling, record) in spellings.iter().flat_map(|s| records().map(move |r| (s, r))) {
            let Some(user_key) = Wrapped::parse(&record.data).and_then(|r| r.open_with_password(spelling)) else { continue };
            let opened = closed.open(&user_key).filter(|k| k.len() == if closed.short { 16 } else { 32 });
            let opened = opened.ok_or_else(|| Error::Unsupported("the volume key belongs to a certain Mac".into()))?;
            let mut bytes = Zeroizing::new([0u8; 32]);
            bytes[..opened.len()].copy_from_slice(&opened);
            if closed.short {
                // The second half is made from the first one.
                let half = Zeroizing::new(<[u8; 32]>::from(Sha256::new().chain_update(&*opened).chain_update(closed.id).finalize()));
                bytes[16..].copy_from_slice(&half[..16]);
            }
            return Ok(Key { volume: *volume, bytes });
        }
        Err(Error::WrongPassword)
    }

    /// What the owner has written down to remember the password. Empty if there is nothing.
    pub fn hint(&self, volume: &Id) -> String {
        let entries = self.of_volume(volume).unwrap_or_default();
        let hint = entries.iter().find(|e| e.kind == HINT).map(|e| String::from_utf8_lossy(&e.data));
        hint.unwrap_or_default().trim_end_matches('\0').to_string()
    }
}

/// Recovery keys have six groups of four letters. They are copied from paper, so the dashes may be
/// missing, and the letters may be small ones. Anything else stays as it is.
fn as_recovery_key(text: &str) -> String {
    let letters = Zeroizing::new(text.replace([' ', '-'], "").to_ascii_uppercase());
    if letters.len() != 24 || !letters.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return text.into();
    }
    let groups: Vec<&str> = (0..6).map(|i| &letters[i * 4..][..4]).collect();
    groups.join("-")
}

/// Reads a keybag.
fn entries(blocks: &Blocks, (start, count): (u64, u64), id: &Id, kind: u32) -> Result<Vec<Entry>> {
    if start == 0 || !(1..=LARGEST_KEYBAG).contains(&count) {
        return Err(Error::Unsupported("the drive does not contain its keys".into()));
    }
    let mut raw = Vec::new();
    for no in start..start.saturating_add(count) {
        raw.extend_from_slice(&blocks.raw(no)?);
    }
    let size = blocks.size() as usize;
    Cipher::with(id, id).decrypt(start * (size / UNIT) as u64, &mut raw);
    let intact = [size, raw.len()].iter().any(|&n| le64(&raw, 0) == checksum(&raw[..n]));
    if !intact || le32(&raw, 24) != kind {
        return Err(Error::corrupt("the keys are damaged"));
    }
    if le16(&raw, 32) != 2 {
        return Err(Error::Unsupported("unknown kind of keybag".into()));
    }
    let (mut rest, mut out) = (&raw[48..], Vec::new());
    for _ in 0..le16(&raw, 34) {
        let entry = rest.get(..24).and_then(|e| Some((e, rest.get(24..24 + usize::from(le16(e, 18)))?)));
        let Some((e, data)) = entry else { return Err(Error::corrupt("the keys are damaged")) };
        out.push(Entry { id: e[..16].try_into().unwrap(), kind: le16(e, 16), data: data.to_vec() });
        rest = rest.get((24 + data.len()).next_multiple_of(16)..).unwrap_or_default();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        (0..digits.len() / 2).map(|i| u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    /// Vector 4 of the standard IEEE 1619.
    #[test]
    fn contents_are_decrypted_as_in_the_standard() {
        let mut data = hex("
            27a7479befa1d476489f308cd4cfa6e2a96e4bbe3208ff25287dd3819616e89cc78cf7f5e543445f8333d8fa7f560000
            05279fa5d8b5e4ad40e736ddb4d35412328063fd2aab53e5ea1e0a9f332500a5df9487d07a5c92cc512c8866c7e860ce
            93fdf166a24912b422976146ae20ce846bb7dc9ba94a767aaef20c0d61ad02655ea92dc4c4e41a8952c651d33174be51
            a10c421110e6d81588ede82103a252d8a750e8768defffed9122810aaeb99f9172af82b604dc4b8e51bcb08235a6f434
            1332e4ca60482a4ba1a03b3e65008fc5da76b70bf1690db4eae29c5f1badd03c5ccf2a55d705ddcd86d449511ceb7ec3
            0bf12b1fa35b913f9f747a8afd1b130e94bff94effd01a91735ca1726acd0b197c4e5b03393697e126826fb6bbde8ecc
            1e08298516e2c9ed03ff3c1b7860f6de76d4cecd94c8119855ef5297ca67e9f3e7ff72b1e99785ca0a7e7720c5b36dc6
            d72cac9574c8cbbc2f801e23e56fd344b07f22154beba0f08ce8891e643ed995c94d9a69c9f1b5f499027a78572aeebd
            74d20cc39881c213ee770b1010e4bea718846977ae119f7a023ab58cca0ad752afe656bb3c17256a9f6e9bf19fdd5a38
            fc82bbe872c5539edb609ef4f79c203ebb140f2e583cb2ad15b4aa5b655016a8449277dbd477ef2c8d6c017db738b18d
            eb4a427d1923ce3ff262735779a418f20a282df920147beabe421ee5319d0568");
        let half = |text| <[u8; 16]>::try_from(hex(text)).unwrap();
        let cipher = Cipher::with(&half("27182818284590452353602874713526"), &half("31415926535897932384626433832795"));
        cipher.decrypt(0, &mut data);
        assert!(data.iter().enumerate().all(|(i, &b)| b == i as u8));
    }

    /// Examples 4.1 and 4.6 of RFC 3394.
    #[test]
    fn wrapped_keys_are_opened_as_in_the_standard() {
        let with: Vec<u8> = (0..32).collect();
        let short = hex("1FA68B0A8112B447 AEF34BD8FB5A7B82 9D3E862371D2CFE5");
        let long = hex("28C9F404C4B810F4 CBCCB35CFB87F826 3F5786E2D80ED326 CBC7F0E71A99F43B FB988B9B7A02DD21");
        let key = hex("00112233445566778899AABBCCDDEEFF 000102030405060708090A0B0C0D0E0F");
        assert_eq!(unwrap::<Aes128Dec>(&with[..16], &short).unwrap()[..], key[..16]);
        assert_eq!(unwrap::<Aes256Dec>(&with, &long).unwrap()[..], key);
        assert!(unwrap::<Aes256Dec>(&key, &long).is_none());
        assert!(unwrap::<Aes128Dec>(&with, &short).is_none(), "a key of the wrong size");
    }

    #[test]
    fn elements_of_every_length() {
        for (head, len) in [(&[0x80, 5][..], 5), (&[0x80, 0x81, 200], 200), (&[0x80, 0x82, 1, 44], 300)] {
            let data = [head, &vec![7; len], &[1, 2]].concat();
            assert_eq!(element(&data), Some((0x80, &vec![7; len][..], &[1, 2][..])));
            assert_eq!(element(&data[..data.len() - 3]), None);
        }
        assert_eq!(element(&[]), None);
        assert_eq!(element(&[0x80, 0x84, 1, 1, 1, 1]), None);
    }
}
