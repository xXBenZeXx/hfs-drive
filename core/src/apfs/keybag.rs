//! Where the keys of encrypted volumes are.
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
use crate::crypt::{Cipher, Id, Key, UNIT, from_password, spellings, unwrap};
use crate::error::{Error, Result};
use std::sync::Arc;
use zeroize::Zeroizing;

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
        unwrap(with, self.key)
    }

    fn open_with_password(&self, password: &str) -> Option<Zeroizing<Vec<u8>>> {
        self.open(&from_password(password, self.salt?, self.rounds?, if self.short { 16 } else { 32 })?)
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

    /// Where the keybags of the volumes are: the first block of each, and their number.
    pub fn places(&self) -> Vec<(u64, u64)> {
        let all = self.entries.iter().filter(|e| e.kind == UNLOCK_RECORDS && e.data.len() >= 16);
        all.map(|e| (le64(&e.data, 0), le64(&e.data, 8))).collect()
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
        let records = || records.iter().filter(|e| e.kind == UNLOCK_RECORDS).take(MOST_RECORDS);
        for (spelling, record) in spellings(password).iter().flat_map(|s| records().map(move |r| (s, r))) {
            let Some(user_key) = Wrapped::parse(&record.data).and_then(|r| r.open_with_password(spelling)) else { continue };
            let opened = closed.open(&user_key).filter(|k| k.len() == if closed.short { 16 } else { 32 });
            let opened = opened.ok_or_else(|| Error::Unsupported("the volume key belongs to a certain Mac".into()))?;
            return Ok(Key::new(volume, &opened, closed.id));
        }
        Err(Error::WrongPassword)
    }

    /// Which kinds of entries there are for a volume: here, and in its own keybag.
    pub fn kinds(&self, volume: &Id) -> String {
        let here: Vec<u16> = self.entries.iter().filter(|e| e.id == *volume).map(|e| e.kind).collect();
        let own = self.of_volume(volume).map(|l| l.iter().map(|e| e.kind).collect::<Vec<_>>());
        format!("{here:?}, {}", own.map_or_else(|e| e.to_string(), |l| format!("{l:?}")))
    }

    /// What the owner has written down to remember the password. Empty if there is nothing.
    pub fn hint(&self, volume: &Id) -> String {
        let entries = self.of_volume(volume).unwrap_or_default();
        let hint = entries.iter().find(|e| e.kind == HINT).map(|e| String::from_utf8_lossy(&e.data));
        hint.unwrap_or_default().trim_end_matches('\0').to_string()
    }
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
    Cipher::with(id, id, UNIT).decrypt(start * (size / UNIT) as u64, &mut raw);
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
