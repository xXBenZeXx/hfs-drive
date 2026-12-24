//! Encryption that both formats have in common: from the password to the key, and from the key to
//! the contents.

use crate::bytes::be64;
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128Dec, Aes128Enc, Aes256Dec, Block};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

/// Contents of files are encrypted in units of this size, each of them on its own.
pub(crate) const UNIT: usize = 512;
/// Much more than a Mac chooses. A crafted drive must not keep the computer busy for hours.
pub(crate) const MOST_ROUNDS: u32 = 1 << 24;
/// So many pieces of 16 bytes are encrypted at once.
const AT_ONCE: usize = 32;

/// Number of a volume or of something else on a drive.
pub(crate) type Id = [u8; 16];

/// Opens one volume. It is wiped from memory when it is no longer needed.
#[derive(Clone)]
pub struct Key {
    volume: Id,
    bytes: Zeroizing<[u8; 32]>,
}

impl Key {
    /// `opened` has 32 bytes, or 16 if the drive was encrypted before there was APFS. Then the
    /// second half is made from the first one and `id`.
    pub(crate) fn new(volume: &Id, opened: &[u8], id: &[u8]) -> Key {
        let mut bytes = Zeroizing::new([0u8; 32]);
        bytes[..opened.len()].copy_from_slice(opened);
        if opened.len() == 16 {
            let half = Zeroizing::new(<[u8; 32]>::from(Sha256::new().chain_update(opened).chain_update(id).finalize()));
            bytes[16..].copy_from_slice(&half[..16]);
        }
        Key { volume: *volume, bytes }
    }

    /// Whether it was made for the volume with this number.
    pub(crate) fn is_for(&self, volume: &Id) -> bool {
        self.volume == *volume
    }
}

/// Encrypts and decrypts with AES-XTS.
pub(crate) struct Cipher {
    unit: usize,
    opening: Aes128Dec,
    closing: Aes128Enc,
    places: Aes128Enc,
}

impl Cipher {
    /// `unit` is the number of bytes that are encrypted on their own, at least 16.
    pub fn new(key: &Key, unit: usize) -> Cipher {
        Cipher::with(key.bytes[..16].try_into().unwrap(), key.bytes[16..].try_into().unwrap(), unit)
    }

    /// One half of the key is for the contents, the other one for their places.
    pub fn with(contents: &[u8; 16], places: &[u8; 16], unit: usize) -> Cipher {
        let contents = Array::from(*contents);
        Cipher {
            unit,
            opening: Aes128Dec::new(&contents),
            closing: Aes128Enc::new(&contents),
            places: Aes128Enc::new(&Array::from(*places)),
        }
    }

    /// Decrypts whole units. The result depends on where they belong, `first` is the number of
    /// the first one.
    pub fn decrypt(&self, first: u64, data: &mut [u8]) {
        self.run(first, data, true);
    }

    /// The opposite of [`Self::decrypt`].
    pub fn encrypt(&self, first: u64, data: &mut [u8]) {
        self.run(first, data, false);
    }

    fn run(&self, first: u64, data: &mut [u8], open: bool) {
        debug_assert!(data.len().is_multiple_of(self.unit) && self.unit >= 16);
        // If the end of a unit is shorter than 16 bytes, it is treated together with those before.
        let end = if self.unit.is_multiple_of(16) { 0 } else { self.unit % 16 + 16 };
        // Multiplied by x in the field that XTS uses.
        let next = |mask: u128| (mask << 1) ^ ((mask >> 127) * 0x87);
        let mut blocks = [Block::default(); AT_ONCE];
        let mut masks = [0u128; AT_ONCE];
        for (i, unit) in data.chunks_exact_mut(self.unit).enumerate() {
            let no = first.wrapping_add(i as u64);
            let mut start = Array::from(u128::from(no).to_le_bytes());
            self.places.encrypt_block(&mut start);
            let mut mask = u128::from_le_bytes(start.into());
            let (whole, end) = unit.split_at_mut(self.unit - end);
            for part in whole.chunks_mut(AT_ONCE * 16) {
                for ((block, m), piece) in blocks.iter_mut().zip(&mut masks).zip(part.chunks_exact(16)) {
                    *m = mask;
                    *block = Array::from((u128::from_le_bytes(piece.try_into().unwrap()) ^ mask).to_le_bytes());
                    mask = next(mask);
                }
                self.work(&mut blocks[..part.len() / 16], open);
                for ((block, m), piece) in blocks.iter().zip(&masks).zip(part.chunks_exact_mut(16)) {
                    piece.copy_from_slice(&(u128::from_le_bytes((*block).into()) ^ m).to_le_bytes());
                }
            }
            if !end.is_empty() {
                // The short piece borrows what it needs from the one before it.
                let (full, short) = end.split_at_mut(16);
                let steps = if open { [next(mask), mask] } else { [mask, next(mask)] };
                for (i, m) in steps.into_iter().enumerate() {
                    if i == 1 {
                        full[..short.len()].swap_with_slice(short);
                    }
                    let block = u128::from_le_bytes((&*full).try_into().unwrap()) ^ m;
                    let mut block = [Array::from(block.to_le_bytes())];
                    self.work(&mut block, open);
                    full.copy_from_slice(&(u128::from_le_bytes(block[0].into()) ^ m).to_le_bytes());
                }
            }
        }
    }

    fn work(&self, blocks: &mut [Block], open: bool) {
        if open { self.opening.decrypt_blocks(blocks) } else { self.closing.encrypt_blocks(blocks) }
    }
}

/// Opens a wrapped key, see RFC 3394. `None` if it was closed with a different one.
pub(crate) fn unwrap(with: &[u8], wrapped: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    fn run<C: BlockCipherDecrypt + KeyInit>(with: &[u8], wrapped: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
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
    if with.len() == 16 { run::<Aes128Dec>(with, wrapped) } else { run::<Aes256Dec>(with, wrapped) }
}

/// Makes a key of `len` bytes from a password. `None` if that would take far too long.
pub(crate) fn from_password(password: &str, salt: &[u8], rounds: u32, len: usize) -> Option<Zeroizing<Vec<u8>>> {
    if !(1..=MOST_ROUNDS).contains(&rounds) {
        return None;
    }
    let mut key = Zeroizing::new(vec![0u8; len]);
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut key);
    Some(key)
}

/// A password in all ways in which a Mac may have stored it: an accent can be written in two ways,
/// and recovery keys have their own spelling.
pub(crate) fn spellings(password: &str) -> Vec<Zeroizing<String>> {
    let mut all = vec![Zeroizing::new(password.to_string())];
    for other in [password.nfc().collect(), password.nfd().collect(), as_recovery_key(password)].map(Zeroizing::new) {
        if !all.contains(&other) {
            all.push(other);
        }
    }
    all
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let digits: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        (0..digits.len() / 2).map(|i| u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    /// Vector 4 of the standard IEEE 1619.
    #[test]
    fn contents_are_encrypted_as_in_the_standard() {
        let closed = hex("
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
        let open: Vec<u8> = (0..512).map(|i| i as u8).collect();
        let half = |text| <[u8; 16]>::try_from(hex(text)).unwrap();
        let (contents, places) = (half("27182818284590452353602874713526"), half("31415926535897932384626433832795"));
        let cipher = Cipher::with(&contents, &places, 512);
        let mut data = closed.clone();
        cipher.decrypt(0, &mut data);
        assert_eq!(data, open);
        cipher.encrypt(0, &mut data);
        assert_eq!(data, closed);
        // The beginning of a larger unit is the same, and it can be opened again as well.
        let cipher = Cipher::with(&contents, &places, 1072);
        let mut data = [open.clone(), open.clone(), vec![7; 48]].concat();
        cipher.encrypt(0, &mut data);
        assert_eq!(data[..512], closed);
        assert_ne!(data[512..1024], closed);
        cipher.decrypt(0, &mut data);
        assert_eq!(data, [open.clone(), open, vec![7; 48]].concat());
    }

    /// Vector 15 of the same standard.
    #[test]
    fn units_of_any_length() {
        let half = |text| <[u8; 16]>::try_from(hex(text)).unwrap();
        let (contents, places) = (half("fffefdfcfbfaf9f8f7f6f5f4f3f2f1f0"), half("bfbebdbcbbbab9b8b7b6b5b4b3b2b1b0"));
        let open: Vec<u8> = (0..17).collect();
        let mut data = open.clone();
        let cipher = Cipher::with(&contents, &places, 17);
        cipher.encrypt(0x12_3456_789a, &mut data);
        assert_eq!(data, hex("6c1625db4671522d3d7599601de7ca09ed"));
        cipher.decrypt(0x12_3456_789a, &mut data);
        assert_eq!(data, open);
        for len in [16, 31, 33, 511, 513, 1000, 2047] {
            let open: Vec<u8> = (0..len * 2).map(|i| (i * 7) as u8).collect();
            let mut data = open.clone();
            let cipher = Cipher::with(&contents, &places, len);
            cipher.encrypt(5, &mut data);
            assert_ne!(data, open);
            cipher.decrypt(5, &mut data);
            assert_eq!(data, open, "{len}");
        }
    }

    /// Examples 4.1 and 4.6 of RFC 3394.
    #[test]
    fn wrapped_keys_are_opened_as_in_the_standard() {
        let with: Vec<u8> = (0..32).collect();
        let short = hex("1FA68B0A8112B447 AEF34BD8FB5A7B82 9D3E862371D2CFE5");
        let long = hex("28C9F404C4B810F4 CBCCB35CFB87F826 3F5786E2D80ED326 CBC7F0E71A99F43B FB988B9B7A02DD21");
        let key = hex("00112233445566778899AABBCCDDEEFF 000102030405060708090A0B0C0D0E0F");
        assert_eq!(unwrap(&with[..16], &short).unwrap()[..], key[..16]);
        assert_eq!(unwrap(&with, &long).unwrap()[..], key);
        assert!(unwrap(&key, &long).is_none());
        assert!(unwrap(&with, &short).is_none(), "a key of the wrong size");
    }

    #[test]
    fn passwords_in_every_spelling() {
        let all = |p| spellings(p).iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(all("geheim"), ["geheim"]);
        assert_eq!(all("\u{fc}"), ["\u{fc}", "u\u{308}"]);
        assert_eq!(all("abcd efgh ijkl mnop qrst uvw2").last().unwrap(), "ABCD-EFGH-IJKL-MNOP-QRST-UVW2");
        assert_eq!(all("ABCD-EFGH-IJKL-MNOP-QRST-UVW2"), ["ABCD-EFGH-IJKL-MNOP-QRST-UVW2"]);
        assert!(from_password("x", &[0; 16], u32::MAX, 16).is_none());
    }
}
