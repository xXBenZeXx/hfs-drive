//! Encrypts volumes for tests and writes down their keys. This is independent of the program, so
//! that both have to understand the format in the same way.

use super::Rng;
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

pub type Id = [u8; 16];

pub const FOR_CONTAINER: u32 = u32::from_be_bytes(*b"keys");
pub const FOR_VOLUME: u32 = u32::from_be_bytes(*b"recs");

/// Encrypts whole units with AES-XTS. `first` is the number of the first one. If the length of a
/// unit is not a multiple of 16, the last two pieces are encrypted in a special way.
pub fn encrypt(key: &[u8; 32], first: u64, unit: usize, data: &mut [u8]) {
    let contents = Aes128::new_from_slice(&key[..16]).unwrap();
    let rest = unit % 16;
    if rest != 0 {
        // First without the short piece. Then it takes the place of the start of the last block.
        assert_eq!((data.len(), first), (unit, 0), "only for whole files");
        let (whole, short) = data.split_at_mut(unit - rest);
        encrypt(key, first, whole.len(), whole);
        let last = whole.len() - 16;
        whole[last..][..rest].swap_with_slice(short);
        // The place of this block is one further, so all others are only there to be counted.
        let mut again = vec![0u8; whole.len() + 16];
        again[whole.len()..].copy_from_slice(&whole[last..]);
        encrypt(key, first, again.len(), &mut again);
        whole[last..].copy_from_slice(&again[last + 16..]);
        return;
    }
    xts(key, first, unit, data, |b| contents.encrypt_block(b));
}

/// The opposite of [`encrypt`].
pub fn decrypt(key: &[u8; 32], first: u64, unit: usize, data: &mut [u8]) {
    let contents = Aes128::new_from_slice(&key[..16]).unwrap();
    xts(key, first, unit, data, |b| contents.decrypt_block(b));
}

fn xts(key: &[u8; 32], first: u64, unit: usize, data: &mut [u8], work: impl Fn(&mut aes::Block)) {
    let places = Aes128::new_from_slice(&key[16..]).unwrap();
    for (no, unit) in (first..).zip(data.chunks_exact_mut(unit)) {
        let mut mask = Array::from(u128::from(no).to_le_bytes());
        places.encrypt_block(&mut mask);
        let mut mask = u128::from_le_bytes(mask.into());
        for part in unit.chunks_exact_mut(16) {
            let mut block = Array::from((u128::from_le_bytes((&*part).try_into().unwrap()) ^ mask).to_le_bytes());
            work(&mut block);
            part.copy_from_slice(&(u128::from_le_bytes(block.into()) ^ mask).to_le_bytes());
            mask = (mask << 1) ^ ((mask >> 127) * 0x87);
        }
    }
}

/// Closes a key with another one, see RFC 3394.
pub fn wrap(with: &[u8], key: &[u8]) -> Vec<u8> {
    let encrypt = |b: &mut [u8; 16]| {
        let mut block = Array::from(*b);
        match with.len() {
            16 => Aes128::new_from_slice(with).unwrap().encrypt_block(&mut block),
            _ => Aes256::new_from_slice(with).unwrap().encrypt_block(&mut block),
        }
        *b = block.into();
    };
    let (mut check, mut out) = ([0xA6; 8], key.to_vec());
    for step in 0..6 * key.len() / 8 {
        let part = &mut out[step * 8 % key.len()..][..8];
        let mut b: [u8; 16] = [&check[..], part].concat().try_into().unwrap();
        encrypt(&mut b);
        check = (u64::from_be_bytes(b[..8].try_into().unwrap()) ^ (step as u64 + 1)).to_be_bytes();
        part.copy_from_slice(&b[8..]);
    }
    [&check[..], &out].concat()
}

/// The opposite of [`wrap`]. Nothing if it was closed with another key.
pub fn unwrap(with: &[u8], wrapped: &[u8]) -> Option<Vec<u8>> {
    let decrypt = |b: [u8; 16]| -> [u8; 16] {
        let mut block = Array::from(b);
        match with.len() {
            16 => Aes128::new_from_slice(with).unwrap().decrypt_block(&mut block),
            _ => Aes256::new_from_slice(with).unwrap().decrypt_block(&mut block),
        }
        block.into()
    };
    let (mut check, mut out) = (u64::from_be_bytes(wrapped[..8].try_into().unwrap()), wrapped[8..].to_vec());
    for step in (0..6 * out.len() / 8).rev() {
        let at = step * 8 % out.len();
        let b = decrypt([&(check ^ (step as u64 + 1)).to_be_bytes()[..], &out[at..at + 8]].concat().try_into().unwrap());
        check = u64::from_be_bytes(b[..8].try_into().unwrap());
        out[at..at + 8].copy_from_slice(&b[8..]);
    }
    (check == 0xA6A6_A6A6_A6A6_A6A6).then_some(out)
}

/// The elements of a list in DER.
fn elements(mut list: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while list.len() > 1 && list[0] != 0 {
        let (mut len, mut at) = (list[1] as usize, 2);
        if len & 0x80 != 0 {
            at += len & 0x7F;
            len = list[2..at].iter().fold(0, |n, &b| n << 8 | b as usize);
        }
        out.push((list[0], &list[at..at + len]));
        list = &list[at + len..];
    }
    out
}

/// A wrapped key as it is written down, with its properties, and the number of rounds and the salt for the
/// password.
struct Written<'a> {
    id: &'a [u8],
    key: &'a [u8],
    password: Option<(u32, &'a [u8])>,
}

fn written(record: &[u8]) -> Written<'_> {
    fn find(list: &[u8], kind: u8) -> Option<&[u8]> {
        elements(list).into_iter().find(|e| e.0 == kind).map(|e| e.1)
    }
    let details = find(find(record, 0x30).unwrap(), 0xA3).unwrap();
    let get = |kind| find(details, kind);
    let short = get(0x82).unwrap()[0] & 2 != 0;
    let rounds = get(0x84).map(|r| r.iter().fold(0, |n, &b| n << 8 | u32::from(b)));
    Written { id: get(0x81).unwrap(), key: &get(0x83).unwrap()[..if short { 24 } else { 40 }], password: rounds.zip(get(0x85)) }
}

/// Finds the key of a volume from what is written down about it and its users.
pub fn unlock(volume_key: &[u8], users: &[&[u8]], password: &str) -> Option<[u8; 32]> {
    let volume_key = written(volume_key);
    let user_key = users.iter().find_map(|u| {
        let u = written(u);
        let (rounds, salt) = u.password?;
        let mut key = vec![0; u.key.len() - 8];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut key);
        unwrap(&key, u.key)
    })?;
    let mut key = unwrap(&user_key, volume_key.key)?;
    if key.len() == 16 {
        key.extend(&Sha256::new().chain_update(&key).chain_update(volume_key.id).finalize()[..16]);
    }
    Some(key.try_into().unwrap())
}

/// Everything in a keybag that was read from a disk: whose it is, what it is, and the data.
pub fn entries(keybag: &[u8]) -> Vec<(Id, u16, Vec<u8>)> {
    let n16 = |at: usize| u16::from_le_bytes(keybag[at..at + 2].try_into().unwrap()) as usize;
    let (mut out, mut at) = (Vec::new(), 48);
    for _ in 0..n16(34) {
        let len = n16(at + 18);
        out.push((keybag[at..at + 16].try_into().unwrap(), n16(at + 16) as u16, keybag[at + 24..at + 24 + len].to_vec()));
        at = (at + 24 + len).next_multiple_of(16);
    }
    out
}

/// An element in DER.
pub fn der(kind: u8, contents: &[u8]) -> Vec<u8> {
    let len = contents.len() as u8;
    [&if len < 0x80 { vec![kind, len] } else { vec![kind, 0x81, len] }[..], contents].concat()
}

/// A wrapped key the way a Mac writes it down: that of a volume, or with the number of rounds and the salt for
/// a password the one of a user.
fn record(id: &Id, wrapped: &[u8], password: Option<(u32, &[u8])>) -> Vec<u8> {
    let short = wrapped.len() == 24;
    let mut key = wrapped.to_vec();
    key.resize(40, 0);
    let mut details = [
        der(0x80, &[0]),
        der(0x81, id),
        der(0x82, &[if short { 2 } else { 0 }, 0, 0, 0, if password.is_some() { 2 } else { 1 }, 0, 0, 0]),
        der(0x83, &key),
    ]
    .concat();
    if let Some((rounds, salt)) = password {
        // As short as possible, but the first bit would make it a negative number.
        let rounds = rounds.to_be_bytes();
        let start = (0..3).find(|&i| rounds[i] != 0 || rounds[i + 1] & 0x80 != 0).unwrap_or(3);
        details.extend(der(0x84, &rounds[start..]));
        details.extend(der(0x85, salt));
    }
    // This program does not look at the check sum, but a Mac does.
    let (details, salt) = (der(0xA3, &details), [0x5A; 8]);
    let key = Sha256::new().chain_update([1, 0x16, 0x20, 0x17, 0x15, 5]).chain_update(salt).finalize();
    let sum = Hmac::<Sha256>::new_from_slice(&key).unwrap().chain_update(&details).finalize().into_bytes();
    der(0x30, &[der(0x80, &[0]), der(0x81, &sum), der(0x82, &salt), details].concat())
}

pub struct Encryption {
    /// Each of them opens the volume. Recovery keys are nothing special.
    pub passwords: Vec<String>,
    pub hint: String,
    /// With keys of 128 bits, like volumes that were encrypted before they became APFS.
    pub short: bool,
    /// Macs use about 100,000.
    pub rounds: u32,
}

impl Encryption {
    pub fn with(passwords: &[&str]) -> Encryption {
        let passwords = passwords.iter().map(|p| p.to_string()).collect();
        Encryption { passwords, hint: String::new(), short: false, rounds: 1000 }
    }

    fn len(&self) -> usize {
        if self.short { 16 } else { 32 }
    }

    /// Key for everything in the volume.
    pub fn key(&self, volume: &Id) -> [u8; 32] {
        let mut key = Rng(u64::from(volume[0]) + 1).bytes(32);
        if self.short {
            let half = Sha256::new().chain_update(&key[..16]).chain_update(volume).finalize();
            key[16..].copy_from_slice(&half[..16]);
        }
        key.try_into().unwrap()
    }

    /// The key of a volume that was encrypted before there was APFS.
    pub fn key_for(&self, family: &Id) -> [u8; 32] {
        let old = Encryption { passwords: Vec::new(), hint: String::new(), short: true, rounds: 0 };
        old.key(family)
    }

    fn old_user_key() -> Vec<u8> {
        Rng(99).bytes(16)
    }

    /// For every password: the key it opens, as CoreStorage writes it down, and the hint.
    pub fn users(&self) -> Vec<(Vec<u8>, &str)> {
        let user = |(i, p): (usize, &String)| {
            let (salt, mut key) = ([i as u8 + 0x30; 16], [0u8; 16]);
            pbkdf2::pbkdf2_hmac::<Sha256>(p.as_bytes(), &salt, self.rounds, &mut key);
            let mut data = [&[3, 0, 0, 0, 16, 0, 0, 0][..], &salt, &[16, 0, 0, 0, 24, 0, 0, 0], &wrap(&key, &Self::old_user_key())].concat();
            data.resize(284, 0);
            data[168..172].copy_from_slice(&self.rounds.to_le_bytes());
            (data, &self.hint[..])
        };
        self.passwords.iter().enumerate().map(user).collect()
    }

    /// The key of a volume, closed with the one of the users, as CoreStorage writes it down.
    pub fn volume_key(&self, family: &Id) -> Vec<u8> {
        let mut data = [&[2, 0, 0, 0, 24, 0, 0, 0][..], &wrap(&Self::old_user_key(), &self.key_for(family)[..16])].concat();
        data.resize(256, 0);
        data
    }

    /// Entry for the keybag of the container, and all entries for the one of the volume.
    pub fn records(&self, volume: &Id) -> (Vec<u8>, Vec<(Id, u16, Vec<u8>)>) {
        let user_key = Rng(u64::from(volume[0]) + 2).bytes(self.len());
        let mut entries = Vec::new();
        for (i, p) in self.passwords.iter().enumerate() {
            // The one who has the password of the drive has the same number as the volume.
            let user = if i == 0 { *volume } else { [i as u8 + 1; 16] };
            let (salt, mut key) = ([i as u8 + 0x30; 16], [0u8; 32]);
            let key = &mut key[..self.len()];
            pbkdf2::pbkdf2_hmac::<Sha256>(p.as_bytes(), &salt, self.rounds, key);
            entries.push((user, 3, record(volume, &wrap(key, &user_key), Some((self.rounds, &salt)))));
        }
        if !self.hint.is_empty() {
            entries.push((*volume, 4, self.hint.as_bytes().to_vec()));
        }
        (record(volume, &wrap(&user_key, &self.key(volume)[..self.len()]), None), entries)
    }
}

/// The part of a keybag behind the header that all objects have.
pub fn keybag(entries: &[(Id, u16, Vec<u8>)]) -> Vec<u8> {
    let mut list = Vec::new();
    for (id, kind, data) in entries {
        list.extend([&id[..], &kind.to_le_bytes(), &(data.len() as u16).to_le_bytes(), &[0; 4], data].concat());
        list.resize(list.len().next_multiple_of(16), 0);
    }
    let len = list.len() as u32 + 16;
    let head = [&2u16.to_le_bytes()[..], &(entries.len() as u16).to_le_bytes(), &len.to_le_bytes(), &[0; 8]];
    [&head.concat()[..], &list].concat()
}
