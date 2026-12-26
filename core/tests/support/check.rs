//! Checks an APFS container from the first to the last block: every block has to be used exactly
//! once or be free, and all counters, trees and records have to fit together.
//!
//! It shares no code with the program except for the checksum. The rules come from Apple's
//! description of the format, and all of them were confirmed with containers made by Macs.
//!
//! It also looks into encrypted volumes if one of the usual passwords opens them.

use super::blank::{Contents, PASSWORD, SIZE};
use super::crypt;
use hfsplus::apfs::blocks::checksum;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use unicode_normalization::UnicodeNormalization;

fn g16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}
fn g32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn g64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

type Records = Vec<(Vec<u8>, Vec<u8>)>;
type Key = [u8; 32];
const ID: u64 = (1 << 60) - 1;
/// Part of the type of an encrypted object.
const CLOSED: u32 = 0x1000_0000;
/// Changes when a Mac begins to encrypt or decrypt a volume. Objects and their map have to agree.
const GENERATION: u32 = 0x10;

/// Those of the tests, and of real Macs in containers that everybody can download.
pub const PASSWORDS: [&str; 3] = [PASSWORD, "password", "apfs-TEST"];

struct Check<'a> {
    disk: &'a Contents,
    count: u64,
    /// What every block is used for.
    used: HashMap<u64, &'static str>,
    errors: Vec<String>,
    /// macOS sometimes leaves things in a way that HFS Drive never does.
    from_mac: bool,
    unfinished: u64,
    /// The keys of encrypted volumes by the numbers of those volumes.
    keys: HashMap<crypt::Id, Key>,
    /// Nodes of encrypted volumes after they were decrypted.
    open: HashMap<u64, Vec<u8>>,
    /// The files of every volume, and the key to their contents.
    trees: Vec<(Records, Option<Key>)>,
}

macro_rules! expect {
    ($c:expr, $ok:expr, $($text:tt)*) => {
        if !$ok {
            $c.errors.push(format!($($text)*));
        }
    };
}

/// What was found, for tests that want to know more.
#[derive(Debug, Default)]
pub struct Report {
    pub xid: u64,
    pub free: u64,
    pub waiting: u64,
    pub nodes: u64,
    pub levels: u16,
    /// How many blocks there are from the start of the checkpoint to the end of the ring.
    pub before_end: u64,
    /// The blocks of volumes that are encrypted.
    pub encrypted: Vec<u64>,
    /// Files that a Mac could not finish to make longer or shorter.
    pub unfinished: u64,
}

impl Check<'_> {
    fn raw(&self, no: u64) -> Vec<u8> {
        self.disk.get(&no).map_or_else(|| vec![0; SIZE], |b| b.to_vec())
    }

    fn block(&self, no: u64) -> Vec<u8> {
        self.open.get(&no).cloned().unwrap_or_else(|| self.raw(no))
    }

    fn decrypted(&self, no: u64, encrypted_at: u64, key: &Key) -> Vec<u8> {
        let mut b = self.raw(no);
        crypt::decrypt(key, encrypted_at * SIZE as u64 / 512, 512, &mut b);
        b
    }

    /// Reads a keybag, which is only hidden with the number of its owner.
    fn keybag(&mut self, (place, count): (u64, u64), id: &crypt::Id, kind: u32) -> Vec<(crypt::Id, u16, Vec<u8>)> {
        expect!(self, count == 1, "keys: {count} blocks");
        self.mark(place, "keys");
        let b = self.decrypted(place, place, &[*id, *id].concat().try_into().unwrap());
        let ok = g64(&b, 0) == checksum(&b) && g32(&b, 24) == kind;
        expect!(self, ok, "keys: block {place} is damaged");
        if ok { crypt::entries(&b) } else { Vec::new() }
    }

    /// Finds the keys of all volumes that one of the usual passwords opens.
    fn unlock(&mut self, head: &[u8]) {
        static KNOWN: Mutex<Vec<(Vec<u8>, Key)>> = Mutex::new(Vec::new());
        let place = (g64(head, 1296), g64(head, 1304));
        if place.0 == 0 {
            return;
        }
        let all = self.keybag(place, &head[72..88].try_into().unwrap(), crypt::FOR_CONTAINER);
        for (id, _, volume_key) in all.iter().filter(|e| e.1 == 2) {
            let place = all.iter().find(|e| e.0 == *id && e.1 == 3).map(|e| (g64(&e.2, 0), g64(&e.2, 8)));
            let Some(place) = place else { continue };
            let own = self.keybag(place, id, crypt::FOR_VOLUME);
            let users: Vec<&[u8]> = own.iter().filter(|e| e.1 == 3).map(|e| &e.2[..]).collect();
            // On a real Mac, this takes a while by design.
            let known = KNOWN.lock().unwrap().iter().find(|k| k.0 == *volume_key).map(|k| k.1);
            let find = || PASSWORDS.iter().find_map(|p| crypt::unlock(volume_key, &users, p));
            if let Some(key) = known.or_else(find) {
                if known.is_none() {
                    KNOWN.lock().unwrap().push((volume_key.clone(), key));
                }
                self.keys.insert(*id, key);
            }
        }
    }

    fn mark(&mut self, no: u64, what: &'static str) {
        expect!(self, no < self.count, "{what}: block {no} does not exist");
        if let Some(before) = self.used.insert(no, what) {
            self.errors.push(format!("block {no} is used for {before} and for {what}"));
        }
    }

    /// An object with a correct checksum. `limit` is the number of the latest change there can be.
    fn object(&mut self, no: u64, oid: u64, kind: u32, sub: u32, limit: u64, what: &'static str) -> Vec<u8> {
        self.large_object(no, 1, oid, kind, sub, limit, what)
    }

    #[allow(clippy::too_many_arguments)]
    fn large_object(&mut self, no: u64, count: u64, oid: u64, kind: u32, sub: u32, limit: u64, what: &'static str) -> Vec<u8> {
        let b = (no..no + count).map(|n| self.block(n)).collect::<Vec<_>>().concat();
        expect!(self, g64(&b, 0) == checksum(&b), "{what}: wrong checksum in block {no}");
        expect!(self, g64(&b, 8) == oid, "{what}: block {no} has number {} instead of {oid}", g64(&b, 8));
        expect!(self, g64(&b, 16) <= limit && g64(&b, 16) > 0, "{what}: change {} is after {limit}", g64(&b, 16));
        expect!(self, g32(&b, 24) == kind && g32(&b, 28) == sub, "{what}: type {:#x} {:#x} in block {no}", g32(&b, 24), g32(&b, 28));
        b
    }

    fn node(&mut self, b: &[u8], sizes: (usize, usize), what: &str) -> Records {
        let (flags, level, n) = (g16(b, 32), g16(b, 34), g32(b, 36) as usize);
        let end = SIZE - if flags & 1 != 0 { 40 } else { 0 };
        let (table, keys) = (g16(b, 42) as usize, 56 + g16(b, 42) as usize);
        expect!(self, g16(b, 40) == 0, "{what}: the table does not come first");
        expect!(self, (flags & 2 != 0) == (level == 0), "{what}: wrong mark for a leaf");
        let mut out = Records::new();
        let (mut key_end, mut value_start, mut bytes) = (0, 0, 0);
        for i in 0..n {
            let (k, kl, v, vl) = if flags & 4 != 0 {
                let v = g16(b, 58 + 4 * i) as usize;
                (g16(b, 56 + 4 * i) as usize, sizes.0, v, if v == 0xFFFF { 0 } else if level > 0 { 8 } else { sizes.1 })
            } else {
                let e = 56 + 8 * i;
                (g16(b, e) as usize, g16(b, e + 2) as usize, g16(b, e + 4) as usize, g16(b, e + 6) as usize)
            };
            let value = if v == 0xFFFF { vec![] } else { b[end - v..end - v + vl].to_vec() };
            out.push((b[keys + k..keys + k + kl].to_vec(), value));
            key_end = key_end.max(k + kl);
            value_start = value_start.max(if v == 0xFFFF { 0 } else { v });
            bytes += kl + vl;
        }
        let entry = if flags & 4 != 0 { 4 } else { 8 };
        if flags & 4 != 0 {
            let record = sizes.0 + if level > 0 { 8 } else { sizes.1 } + 4;
            let usual = ((end - 56) / record).next_multiple_of(8) * 4;
            // Records without a value leave room for more of them.
            expect!(self, table == usual || self.from_mac && table > usual && table % 32 == 0, "{what}: table with {table} bytes");
        } else {
            expect!(self, table % 64 == 0, "{what}: table with {table} bytes");
        }
        expect!(self, table >= n * entry, "{what}: the table is too small");
        let (free_at, free) = (g16(b, 44) as usize, g16(b, 46) as usize);
        expect!(self, free_at >= key_end && keys + free_at + free <= end - value_start, "{what}: free space overlaps");
        // Whatever is not in use has to be in one of the lists.
        let holes = g16(b, 50) as usize + g16(b, 54) as usize;
        expect!(self, 56 + table + bytes + free + holes == end, "{what}: {bytes} bytes, {free} free, {holes} in holes");
        out
    }

    /// All records of a tree. `find` leads from the number of a node to its block.
    #[allow(clippy::too_many_arguments)]
    fn tree(
        &mut self,
        root: u64,
        storage: u32,
        sub: u32,
        properties: u32,
        limit: u64,
        find: &dyn Fn(u64) -> Option<u64>,
        what: &'static str,
    ) -> (Records, Vec<u64>, u16) {
        let Some(no) = find(root) else {
            self.errors.push(format!("{what}: the root {root} is missing"));
            return Default::default();
        };
        let b = self.object(no, root, storage | 2, sub, limit, what);
        let info = &b[SIZE - 40..];
        let sizes = (g32(info, 8) as usize, g32(info, 12) as usize);
        expect!(self, g32(info, 0) & !4 == properties & !4 && g32(info, 4) as usize == SIZE, "{what}: properties {:#x}", g32(info, 0));
        expect!(self, (g16(&b, 32) & 4 != 0) == (sizes.0 != 0), "{what}: records with a fixed size are not marked");
        let (mut out, mut numbers, level) = (Records::new(), vec![root], g16(&b, 34));
        self.walk(&b, sizes, (storage, sub), limit, find, what, &mut out, &mut numbers);
        let longest = |f: fn(&(Vec<u8>, Vec<u8>)) -> usize| out.iter().map(f).max().unwrap_or(0) as u32;
        expect!(self, g32(info, 16) >= longest(|r| r.0.len()), "{what}: a key is longer than the longest one");
        expect!(self, g32(info, 20) >= longest(|r| r.1.len()), "{what}: a value is longer than the longest one");
        expect!(self, g64(info, 24) == out.len() as u64, "{what}: {} records, {} counted", out.len(), g64(info, 24));
        expect!(self, g64(info, 32) == numbers.len() as u64, "{what}: {} nodes, {} counted", numbers.len(), g64(info, 32));
        (out, numbers, level)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        &mut self,
        b: &[u8],
        sizes: (usize, usize),
        kind: (u32, u32),
        limit: u64,
        find: &dyn Fn(u64) -> Option<u64>,
        what: &'static str,
        out: &mut Records,
        numbers: &mut Vec<u64>,
    ) {
        let (level, is_root) = (g16(b, 34), g16(b, 32) & 1 != 0);
        let records = self.node(b, sizes, what);
        expect!(self, is_root || !records.is_empty(), "{what}: empty node");
        // A Mac leaves it like that sometimes.
        expect!(self, level == 0 || records.len() > 1 || !is_root || self.from_mac, "{what}: a root with a single node below it");
        if level == 0 {
            out.extend(records);
            return;
        }
        for (key, value) in records {
            let child = g64(&value, 0);
            let Some(no) = find(child) else {
                self.errors.push(format!("{what}: node {child} is missing"));
                continue;
            };
            numbers.push(child);
            let c = self.object(no, child, kind.0 | 3, kind.1, limit, what);
            if g16(&c, 34).checked_add(1) != Some(level) || g16(&c, 32) & 1 != 0 {
                // It could lead back to where we came from.
                self.errors.push(format!("{what}: node {child} is on the wrong level"));
                continue;
            }
            let before = out.len();
            self.walk(&c, sizes, kind, limit, find, what, out, numbers);
            let first = out.get(before).map(|r| r.0.clone());
            expect!(self, first.as_ref() == Some(&key), "{what}: node {child} begins with another key than the one above it says");
        }
    }

    /// Reads a map of objects and returns their places. If they are encrypted and the key is known, they can be
    /// read from then on.
    fn map(&mut self, no: u64, limit: u64, flags: u32, closed: Option<Option<Key>>, what: &'static str) -> (BTreeMap<u64, u64>, u64) {
        self.mark(no, what);
        let b = self.object(no, no, 0x4000_000B, 0, limit, what);
        let generation = if self.from_mac { g32(&b, 32) & GENERATION } else { 0 };
        expect!(self, g32(&b, 32) == flags | generation && g32(&b, 36) == 0, "{what}: properties {:#x}, {} snapshots", g32(&b, 32), g32(&b, 36));
        let marks = generation | if closed.is_some() { 4 } else { 0 };
        let (records, nodes, _) = self.tree(g64(&b, 48), 0x4000_0000, 11, 0x12, limit, &Some, what);
        nodes.iter().for_each(|&n| self.mark(n, what));
        let mut out = BTreeMap::new();
        let mut before = 0;
        for (k, v) in records {
            let (oid, xid) = (g64(&k, 0), g64(&k, 8));
            expect!(self, oid > before && xid <= limit, "{what}: object {oid} of change {xid} after {before}");
            expect!(self, g32(&v, 0) == marks && g32(&v, 4) as usize == SIZE, "{what}: properties {:#x} of object {oid}", g32(&v, 0));
            let place = g64(&v, 8);
            if let Some(Some(key)) = &closed {
                let b = self.decrypted(place, place, key);
                self.open.insert(place, b);
            }
            let b = self.block(place);
            expect!(self, closed == Some(None) || g64(&b, 16) == xid, "{what}: object {oid} has change {} instead of {xid}", g64(&b, 16));
            out.insert(oid, place);
            before = oid;
        }
        (out, nodes.len() as u64)
    }

    /// Returns the blocks that wait in a queue.
    fn queue(&mut self, raw: &[u8], xid: u64, objects: &HashMap<u64, u64>, what: &'static str) -> Vec<(u64, u64)> {
        let find = |oid: u64| objects.get(&oid).copied();
        let (records, nodes, _) = self.tree(g64(raw, 8), 0x8000_0000, 9, 0xE, xid, &find, what);
        expect!(self, nodes.len() <= g16(raw, 24).max(1) as usize, "{what}: {} nodes, {} allowed", nodes.len(), g16(raw, 24));
        let (mut out, mut before) = (Vec::new(), (0, 0));
        for (k, v) in &records {
            let (x, start, n) = (g64(k, 0), g64(k, 8), if v.is_empty() { 1 } else { g64(v, 0) });
            expect!(self, (x, start) > before && x <= xid && n > 0, "{what}: impossible entry {x} {start} {n}");
            before = (x, start);
            out.push((start, n));
        }
        let total: u64 = out.iter().map(|e| e.1).sum();
        expect!(self, total == g64(raw, 0), "{what}: {total} blocks, {} counted", g64(raw, 0));
        let oldest = records.first().map_or(0, |r| g64(&r.0, 0));
        expect!(self, oldest == g64(raw, 16), "{what}: the oldest change is {oldest}, not {}", g64(raw, 16));
        out
    }

    /// Returns the bits of all chunks in which something is in use.
    fn space(&mut self, s: Vec<u8>, xid: u64, objects: &HashMap<u64, u64>) -> (HashMap<u64, Vec<u8>>, u64, u64) {
        let (count, chunks, lists) = (g64(&s, 48), g64(&s, 56), g32(&s, 64) as u64);
        expect!(self, count == self.count && chunks == count.div_ceil(32768) && lists == chunks.div_ceil(126), "space manager: sizes");
        let groups = g32(&s, 68) as u64;
        let (ring, pool, pool_count) = (g64(&s, 168), g64(&s, 176), g64(&s, 152));
        expect!(self, pool_count == 3 * (chunks + lists + groups), "space manager: size of the pool");
        let (maps, slots) = (g32(&s, 160) as usize, g32(&s, 164) as usize);
        (0..slots as u64).for_each(|i| self.mark(ring + i, "ring"));
        (0..pool_count).for_each(|i| self.mark(pool + i, "pool"));

        let mut in_pool = HashSet::new();
        let (mut bits, mut free) = (HashMap::new(), 0);
        let first: Vec<u64> = (0..if groups > 0 { groups } else { lists }).map(|i| g64(&s, g32(&s, 80) as usize + 8 * i as usize)).collect();
        let mut places = first.clone();
        if groups > 0 {
            places.clear();
            for (i, &place) in first.iter().enumerate() {
                expect!(self, in_pool.insert(place), "group {i}: its block of the pool is used twice");
                let b = self.object(place, place, 0x4000_0006, 0, xid, "list of lists");
                expect!(self, g32(&b, 32) as usize == i, "list of lists {i}");
                places.extend((0..g32(&b, 36) as usize).map(|j| g64(&b, 40 + 8 * j)));
            }
            expect!(self, places.len() as u64 == lists, "{} lists, {lists} counted", places.len());
        }
        for (i, place) in (0..lists).zip(places) {
            expect!(self, in_pool.insert(place), "list {i}: its block of the pool is used twice");
            let b = self.object(place, place, 0x4000_0007, 0, xid, "list of chunks");
            let n = (chunks - i * 126).min(126);
            expect!(self, g32(&b, 32) as u64 == i && g32(&b, 36) as u64 == n, "list of chunks {i}");
            for j in 0..n {
                let (c, e) = (i * 126 + j, &b[40 + 32 * j as usize..]);
                let len = (count - c * 32768).min(32768);
                expect!(self, g64(e, 8) == c * 32768 && g32(e, 16) as u64 == len, "chunk {c} is described wrongly");
                expect!(self, g64(e, 0) <= xid, "chunk {c}: change {}", g64(e, 0));
                let place = g64(e, 24);
                if place == 0 {
                    expect!(self, g32(e, 20) as u64 == len, "chunk {c}: no bits although something is in use");
                    free += len;
                    continue;
                }
                let map = self.block(place);
                expect!(self, in_pool.insert(place), "chunk {c}: block {place} of the pool is used twice");
                let set: u64 = map.iter().map(|b| b.count_ones() as u64).sum();
                expect!(self, len - set == g32(e, 20) as u64, "chunk {c}: {} free, {} counted", len - set, g32(e, 20));
                let after = (len..32768).any(|i| map[i as usize / 8] >> (i % 8) & 1 != 0);
                expect!(self, !after, "chunk {c}: bits behind the end");
                free += len - set;
                bits.insert(c, map);
            }
        }
        expect!(self, free == g64(&s, 72), "space manager: {free} free, {} counted", g64(&s, 72));

        // The ring: what is in use, and a list of everything else.
        let (current, next) = (g32(&s, 328) as usize, g32(&s, 332) as usize);
        let now: Vec<u16> = (0..maps).map(|i| g16(&s, current + 2 * i)).collect();
        let mut seen: Vec<u16> = Vec::new();
        let mut at = g16(&s, 320);
        while (at as usize) < slots && seen.len() <= slots {
            seen.push(at);
            at = g16(&s, next + 2 * at as usize);
        }
        expect!(self, at == 0xFFFF && seen.last() == Some(&g16(&s, 322)), "ring: the list ends with {seen:?}");
        expect!(self, seen.len() + maps == slots && !now.iter().any(|n| seen.contains(n)), "ring: {seen:?} without {now:?}");
        expect!(self, now.iter().all(|&n| g16(&s, next + 2 * n as usize) == 0xFFFF), "ring: a place in use is in the list");

        let waiting = self.queue(&s[200..240], xid, objects, "queue of the pool");
        for (start, n) in waiting {
            for b in start..start + n {
                expect!(self, in_pool.insert(b), "pool: block {b} waits although it is in use");
            }
        }
        let maps: Vec<Vec<u8>> = now.iter().map(|&n| self.block(ring + n as u64)).collect();
        for i in 0..pool_count {
            let map = &maps[(i / 32768) as usize];
            let set = map[(i % 32768) as usize / 8] >> (i % 8) & 1 != 0;
            expect!(self, set == in_pool.contains(&(pool + i)), "pool: block {i} is marked wrongly ({set})");
        }
        let mut total = 0;
        for (start, n) in self.queue(&s[240..280], xid, objects, "queue") {
            (start..start + n).for_each(|b| self.mark(b, "the queue"));
            total += n;
        }
        (bits, free, total)
    }

    fn container(&mut self) -> Report {
        let mut head = self.block(0);
        expect!(self, &head[32..36] == b"NXSB", "block zero is not a superblock");
        let (area, base) = (g32(&head, 104) as u64, g64(&head, 112));
        for i in 0..area {
            let b = self.block(base + i);
            if &b[32..36] == b"NXSB" && g32(&b, 24) == 0x8000_0001 && g64(&b, 0) == checksum(&b) && g64(&b, 16) >= g64(&head, 16) {
                head = b;
            }
        }
        let xid = g64(&head, 16);
        expect!(self, g64(&head, 96) == xid + 1 && g64(&head, 40) == self.count, "superblock: next change or size");
        self.mark(0, "the superblock");
        let (data_base, data) = (g64(&head, 120), g32(&head, 108) as u64);
        (0..area).for_each(|i| self.mark(base + i, "the list of checkpoints"));
        (0..data).for_each(|i| self.mark(data_base + i, "checkpoints"));

        let (index, len) = (g32(&head, 136) as u64, g32(&head, 140) as u64);
        expect!(self, g32(&head, 128) as u64 == (index + len) % area, "superblock: next place in the list");
        let (data_index, data_len) = (g32(&head, 144) as u64, g32(&head, 148) as u64);
        expect!(self, g32(&head, 132) as u64 == (data_index + data_len) % data, "superblock: next place for a checkpoint");
        let (mut objects, mut used, mut manager) = (HashMap::new(), 0, Vec::new());
        for i in 0..len - 1 {
            let no = base + (index + i) % area;
            let b = self.object(no, no, 0x4000_000C, 0, xid, "checkpoint");
            expect!(self, g64(&b, 16) == xid && (g32(&b, 32) == 1) == (i + 2 == len), "checkpoint: change or end");
            for e in b[40..].chunks_exact(40).take(g32(&b, 36) as usize) {
                let (place, count) = (g64(e, 32), g32(e, 8) as u64 / SIZE as u64);
                expect!(self, place == data_base + (data_index + used) % data, "checkpoint: order of objects");
                expect!(self, place + count <= data_base + data, "checkpoint: object {} is torn apart", g64(e, 24));
                let o = self.large_object(place, count, g64(e, 24), g32(e, 0), g32(e, 4), xid, "object of the checkpoint");
                expect!(self, g64(&o, 16) == xid && (count == 1 || g64(e, 24) == g64(&head, 152)), "checkpoint: object {}", g64(e, 24));
                expect!(self, objects.insert(g64(e, 24), place).is_none(), "checkpoint: object {} twice", g64(e, 24));
                used += count;
                if g64(e, 24) == g64(&head, 152) {
                    manager = o;
                }
            }
        }
        expect!(self, used == data_len, "checkpoint: {used} blocks, {data_len} counted");
        let next_oid = g64(&head, 88);
        expect!(self, objects.keys().all(|&o| o < next_oid), "superblock: next number of an object");

        let (bits, free, waiting) = self.space(manager, xid, &objects);
        self.unlock(&head);
        let (volumes, _) = self.map(g64(&head, 160), xid, 1, None, "map of the container");
        let mut report = Report { xid, free, waiting, before_end: data - data_index, ..Report::default() };
        let ids: Vec<u64> = (0..100).map(|i| g64(&head, 184 + 8 * i)).filter(|&o| o != 0).collect();
        expect!(self, volumes.keys().copied().collect::<Vec<_>>() == ids, "superblock: volumes {ids:?}");
        for (&oid, &no) in &volumes {
            self.volume(oid, no, xid, next_oid, &mut report);
        }
        let is_set = |no: u64| bits.get(&(no / 32768)).is_some_and(|b| b[(no % 32768) as usize / 8] >> (no % 8) & 1 != 0);
        let mut wrong: Vec<String> = Vec::new();
        for (no, what) in self.used.iter().filter(|(no, _)| !is_set(**no)) {
            wrong.push(format!("block {no} is free, but used for {what}"));
        }
        let mut chunks: Vec<u64> = bits.keys().copied().collect();
        chunks.sort();
        for no in chunks.into_iter().flat_map(|c| c * 32768..((c + 1) * 32768).min(self.count)) {
            if is_set(no) && !self.used.contains_key(&no) {
                wrong.push(format!("block {no} is in use, but nobody needs it"));
            }
        }
        self.errors.extend(wrong);
        report.unfinished = self.unfinished;
        report
    }

    fn volume(&mut self, oid: u64, no: u64, xid: u64, next_oid: u64, report: &mut Report) {
        self.mark(no, "a volume");
        let v = self.object(no, oid, 13, 0, xid, "volume");
        let is_closed = g64(&v, 264) & 1 == 0;
        expect!(self, g64(&v, 264) == if is_closed { 8 } else { 1 } && g64(&v, 976) == 0, "volume: encryption {:#x}", g64(&v, 264));
        let key = self.keys.get(&v[240..256]).copied().filter(|_| is_closed);
        let (map, map_nodes) = self.map(g64(&v, 128), xid, 0, is_closed.then_some(key), "map of a volume");
        if is_closed && key.is_none() {
            // Without the key, the files cannot be read here. Then it is enough to know the blocks.
            expect!(self, self.from_mac, "volume: nobody knows the password");
            let (extents, used_nodes, _) = self.tree(g64(&v, 144), 0x4000_0000, 15, 0x52, xid, &Some, "used blocks");
            let (_, snapshot_nodes, _) = self.tree(g64(&v, 152), 0x4000_0000, 16, 0x52, xid, &Some, "snapshots");
            map.values().chain(&used_nodes).chain(&snapshot_nodes).for_each(|&n| self.mark(n, "an encrypted volume"));
            for (k, x) in &extents {
                let first = g64(k, 0) & 0x0FFF_FFFF_FFFF_FFFF;
                (first..first + (g64(x, 0) & 0x0FFF_FFFF_FFFF_FFFF)).for_each(|n| self.mark(n, "an encrypted file"));
            }
            report.encrypted.extend(self.used.iter().filter(|(_, what)| what.starts_with("an encrypted")).map(|(no, _)| no));
            return;
        }
        let find = |oid: u64| map.get(&oid).copied();
        let (records, nodes, level) = self.tree(g64(&v, 136), if is_closed { CLOSED } else { 0 }, 14, 0x42, xid, &find, "files");
        (report.nodes, report.levels) = (report.nodes + nodes.len() as u64, report.levels.max(level + 1));
        let known: HashSet<u64> = nodes.iter().copied().collect();
        expect!(self, known.len() == nodes.len() && map.keys().all(|o| known.contains(o)), "files: nodes that nobody needs");
        expect!(self, map.keys().all(|&o| o < next_oid), "files: next number of an object");
        map.values().for_each(|&no| self.mark(no, "files"));
        let mut blocks = nodes.len() as u64 + map_nodes + 1;
        let (extents, used_nodes, _) = self.tree(g64(&v, 144), 0x4000_0000, 15, 0x52, xid, &Some, "used blocks");
        let (snapshots, snapshot_nodes, _) = self.tree(g64(&v, 152), 0x4000_0000, 16, 0x52, xid, &Some, "snapshots");
        expect!(self, snapshots.is_empty(), "there are snapshots");
        used_nodes.iter().chain(&snapshot_nodes).for_each(|&n| self.mark(n, "a tree of a volume"));
        blocks += (used_nodes.len() + snapshot_nodes.len()) as u64;

        // Which blocks belong to contents, and how many need them.
        let mut users = HashMap::new();
        let mut before = 0;
        for (k, x) in &extents {
            let (start, len, kind) = (g64(k, 0) & ID, g64(x, 0) & ID, g64(x, 0) >> 60);
            expect!(self, g64(k, 0) >> 60 == 2 && kind == 1 && len > 0 && start >= before, "used blocks: entry {start} {len}");
            before = start + len;
            (start..start + len).for_each(|b| self.mark(b, "contents"));
            (start..start + len).for_each(|b| _ = users.insert(b, (g32(x, 16), 0u32)));
            blocks += len;
        }
        expect!(self, g64(&v, 88) == blocks, "volume: {blocks} blocks, {} counted", g64(&v, 88));
        self.files(&v, &records, &mut users);
        for (block, (counted, found)) in users {
            expect!(self, counted == found, "block {block}: {found} users, {counted} counted");
        }
        self.trees.push((records, key));
    }

    /// Whether contents say with which key they are encrypted, and in the right way.
    fn key_of_contents(&mut self, id: u64, closed: bool, key: u64) {
        expect!(self, key == if closed { 4 } else { 0 }, "contents of {id}: key {key}");
    }

    fn files(&mut self, v: &[u8], records: &Records, users: &mut HashMap<u64, (u32, u32)>) {
        let ignore_case = g64(v, 56) & 1 != 0;
        let closed = g64(v, 264) & 1 == 0;
        // A Mac has encrypted or decrypted it when there was already something on it.
        let has_changed = g64(v, 56) & 4 != 0;
        let mut has_key = false;
        let mut order = None;
        let mut inodes: BTreeMap<u64, &[u8]> = BTreeMap::new();
        let mut names: BTreeMap<u64, Vec<(u64, String, u16, Option<u64>)>> = BTreeMap::new();
        let mut same: HashSet<(u64, String)> = HashSet::new();
        let mut children: HashMap<u64, u32> = HashMap::new();
        let mut parts: BTreeMap<u64, Vec<(u64, u64, u64)>> = BTreeMap::new();
        let mut streams: BTreeMap<u64, (u32, u32)> = BTreeMap::new();
        let mut attributes: Vec<(u64, String, u64, u64, u64)> = Vec::new();
        let mut links: BTreeMap<(u64, u64), (u64, String)> = BTreeMap::new();
        let mut owners: BTreeMap<u64, u64> = BTreeMap::new();
        for (k, x) in records {
            let (id, kind) = (g64(k, 0) & ID, g64(k, 0) >> 60);
            expect!(self, id < g64(v, 176), "record {id} has a number that was not given away yet");
            let position = match kind {
                9 => (id, kind, g32(k, 8) as u64 >> 10, k[12..].to_vec()),
                4 => (id, kind, 0, k[10..].to_vec()),
                5 | 8 => (id, kind, g64(k, 8), Vec::new()),
                _ => (id, kind, 0, Vec::new()),
            };
            expect!(self, order.as_ref().is_none_or(|o| *o < position), "records in the wrong order: {order:?} {position:?}");
            order = Some(position);
            match kind {
                3 => _ = inodes.insert(id, x),
                4 => {
                    let name = String::from_utf8_lossy(&k[10..k.len() - 1]).into_owned();
                    expect!(self, g16(k, 8) as usize == k.len() - 10, "attribute {name}: length");
                    if g16(x, 0) & 1 != 0 {
                        self.key_of_contents(g64(x, 4), closed, g64(x, 28));
                        attributes.push((id, name, g64(x, 4), g64(x, 12), g64(x, 20)));
                    }
                }
                5 => {
                    let name = String::from_utf8(x[10..x.len() - 1].to_vec()).unwrap();
                    expect!(self, g16(x, 8) as usize == x.len() - 10, "hard link {name}: length");
                    links.insert((id, g64(k, 8)), (g64(x, 0), name));
                }
                6 => _ = streams.insert(id, (g32(x, 0), 0)),
                7 => {
                    expect!(self, closed && id == 4 && g32(x, 0) == 1, "key {id} with {} users", g32(x, 0));
                    has_key = true;
                }
                8 => {
                    let (at, len, block) = (g64(k, 8), g64(x, 0) & ((1 << 56) - 1), g64(x, 8));
                    let (marks, encrypted_at) = (x[7], g64(x, 16));
                    let ok = match (closed, block) {
                        (false, _) => marks == 0 && encrypted_at == 0,
                        (true, 0) => marks <= 1 && encrypted_at == 0,
                        // macOS can move contents without encrypting them again.
                        (true, _) => marks == 1 && (encrypted_at == block || self.from_mac),
                    };
                    expect!(self, ok, "contents of {id}: part {at} in block {block} has mark {marks}, encrypted for {encrypted_at}");
                    let list = parts.entry(id).or_default();
                    let end = list.last().map_or(0, |p| p.0 + p.1);
                    expect!(self, at == end && len > 0 && len % SIZE as u64 == 0, "contents of {id}: part {at} {len} after {end}");
                    list.push((at, len, block));
                    for b in (block..block + len / SIZE as u64).filter(|_| block != 0) {
                        match users.get_mut(&b) {
                            Some(u) => u.1 += 1,
                            None => self.errors.push(format!("contents of {id}: nobody has noted block {b}")),
                        }
                    }
                }
                9 => {
                    let name = std::str::from_utf8(&k[12..k.len() - 1]).unwrap().to_string();
                    expect!(self, g32(k, 8) == number(&name, ignore_case), "name {name}: number {:#x}", g32(k, 8));
                    expect!(self, same.insert((id, folded(&name, ignore_case))), "name {name} exists twice in {id}");
                    let link = (x.len() > 18).then(|| g64(x, 26));
                    names.entry(g64(x, 0)).or_default().push((id, name, g16(x, 16), link));
                    *children.entry(id).or_default() += 1;
                }
                12 => _ = owners.insert(id, g64(x, 0)),
                _ => self.errors.push(format!("record of unknown kind {kind}")),
            }
        }

        let mut counters = [0u64; 4];
        for (&id, d) in &inodes {
            let (mode, count, stream) = (g16(d, 80), g32(d, 56), g64(d, 8));
            let mut fields = BTreeMap::new();
            let (n, mut at) = (g16(d, 92) as usize, 96 + 4 * g16(d, 92) as usize);
            for i in 0..n {
                let e = &d[96 + 4 * i..];
                let len = g16(e, 2) as usize;
                expect!(self, self.from_mac || fields.last_key_value().is_none_or(|(&k, _)| k < e[0]), "file {id}: order of the fields");
                expect!(self, !fields.contains_key(&e[0]), "file {id}: the same field twice");
                expect!(self, d[at + len..at + len.next_multiple_of(8)].iter().all(|&b| b == 0), "file {id}: field not filled up");
                fields.insert(e[0], &d[at..at + len]);
                at += len.next_multiple_of(8);
            }
            expect!(self, at == d.len() && at == 96 + 4 * n + g16(d, 94) as usize, "file {id}: size of the fields");
            let own = names.get(&id).cloned().unwrap_or_default();
            let name = fields.get(&4).map(|f| String::from_utf8(f[..f.len() - 1].to_vec()).unwrap()).unwrap_or_default();
            expect!(self, own.iter().any(|n| (n.0, &n.1) == (g64(d, 0), &name)), "file {id}: its name {name} is not in {}", g64(d, 0));
            expect!(self, own.iter().all(|n| n.2 & 15 == mode >> 12), "file {id}: kind of its entry");
            if mode >> 12 == 4 {
                expect!(self, count == children.get(&id).copied().unwrap_or(0), "folder {id}: {count} items");
                expect!(self, own.len() == 1, "folder {id} has several names");
            } else {
                expect!(self, count as usize == own.len(), "file {id}: {count} names, {} found", own.len());
                expect!(self, !children.contains_key(&id), "file {id} has something in it");
            }
            let own_links: Vec<_> = links.range((id, 0)..=(id, u64::MAX)).collect();
            if own.len() > 1 || !own_links.is_empty() {
                expect!(self, own_links.len() == own.len(), "file {id}: {} hard links", own_links.len());
                for (n, (key, (folder, name))) in own_links.iter().enumerate() {
                    expect!(self, own.contains(&(*folder, name.clone(), 8, Some(key.1))), "file {id}: link {name} without a name");
                    expect!(self, owners.remove(&key.1) == Some(id), "file {id}: owner of link {name}");
                    let is_first = (*folder, name) == (g64(d, 0), &fields.get(&4).map(|f| String::from_utf8_lossy(&f[..f.len() - 1]).into_owned()).unwrap());
                    expect!(self, (n == 0) == is_first, "file {id}: the first link is not its name");
                }
            }
            if id > 3 {
                counters[match mode >> 12 { 8 => 0, 4 => 1, 10 => 2, _ => 3 }] += 1;
            }
            expect!(self, mode >> 12 == 8 || !fields.contains_key(&8), "file {id}: contents without being an ordinary file");
            let protection = g32(d, 60);
            let ok = match protection {
                // A Mac leaves it out for the very first file, and for everything that came from HFS+.
                0 => !closed || mode >> 12 != 8 || has_changed || self.from_mac,
                3 => (closed || has_changed) && mode >> 12 != 4,
                4 => ![4, 8].contains(&(mode >> 12)),
                _ => false,
            };
            expect!(self, ok, "file {id}: protection {protection}");
            if let Some(f) = fields.get(&8) {
                self.key_of_contents(id, closed, g64(f, 16));
                match streams.get_mut(&stream) {
                    Some(s) => {
                        s.1 += 1;
                        expect!(self, s.0 == 1 || g64(d, 48) & 0x410 == 0x410, "file {id}: shares its contents, but has no mark for it");
                    }
                    None => self.errors.push(format!("file {id}: its stream {stream} is missing")),
                }
                let list = parts.get(&stream).cloned().unwrap_or_default();
                let holes: u64 = list.iter().filter(|p| p.2 == 0).map(|p| p.1).sum();
                // Somebody has pulled the drive out of a Mac while the size changed.
                let unfinished = fields.contains_key(&5) || g64(d, 48) & 0x80 != 0;
                self.unfinished += u64::from(unfinished);
                expect!(self, fields.get(&5).is_none_or(|p| g64(p, 0) <= g64(f, 0)), "file {id}: previous size");
                self.stream(id, g64(f, 0), g64(f, 8), &list, unfinished);
                let sparse = fields.get(&13).map_or(0, |f| g64(f, 0));
                expect!(self, holes == sparse && (g64(d, 48) & 0x200 != 0) == fields.contains_key(&13), "file {id}: {holes} bytes of holes");
            } else {
                expect!(self, !streams.contains_key(&stream), "file {id}: stream without a size");
            }
        }
        expect!(self, has_key == closed, "volume: the record for the key is missing");
        for (id, name, stream, size, allocated) in &attributes {
            expect!(self, inodes.contains_key(id), "attribute {name} without a file");
            let list = parts.get(stream).cloned().unwrap_or_default();
            self.stream(*stream, *size, *allocated, &list, false);
        }
        for (id, (users, found)) in &streams {
            expect!(self, users == found, "stream {id}: {found} users, {users} counted");
        }
        let large: HashSet<u64> = attributes.iter().map(|a| a.2).collect();
        expect!(self, parts.keys().all(|s| streams.contains_key(s) || large.contains(s)), "contents without a file");
        expect!(self, owners.is_empty() && links.keys().all(|k| inodes.contains_key(&k.0)), "hard links without a file: {owners:?}");
        expect!(self, names.keys().all(|id| inodes.contains_key(id)), "names without a file");
        expect!(self, children.keys().all(|id| *id == 1 || inodes.contains_key(id)), "names without a folder");
        for (i, what) in ["files", "folders", "links", "others"].iter().enumerate() {
            expect!(self, g64(v, 184 + 8 * i) == counters[i], "volume: {} {what}, {} counted", counters[i], g64(v, 184 + 8 * i));
        }
    }

    fn stream(&mut self, id: u64, size: u64, allocated: u64, parts: &[(u64, u64, u64)], unfinished: bool) {
        let have: u64 = parts.iter().map(|p| p.1).sum();
        expect!(self, have == allocated, "contents of {id}: {have} bytes of blocks, {allocated} counted");
        let needed = size.next_multiple_of(SIZE as u64);
        expect!(self, allocated == needed || (self.from_mac || unfinished) && allocated > needed, "contents of {id}: {size} bytes in {allocated}");
    }
}

fn folded(name: &str, ignore_case: bool) -> String {
    let split = name.nfd();
    if !ignore_case {
        return split.collect();
    }
    let fold = |c: char| -> String {
        match c {
            'ı' => "ı".into(),
            'ẞ' => "ss".into(),
            '\u{13A0}'..='\u{13FD}' | '\u{AB70}'..='\u{ABBF}' => c.to_uppercase().collect(),
            _ => c.to_uppercase().flat_map(char::to_lowercase).collect(),
        }
    };
    split.map(fold).collect::<String>().nfd().collect()
}

/// What stands in front of a name in a folder.
pub fn number(name: &str, ignore_case: bool) -> u32 {
    let mut crc = !0u32;
    for byte in folded(name, ignore_case).chars().flat_map(|c| (c as u32).to_le_bytes()) {
        crc ^= u32::from(byte);
        (0..8).for_each(|_| crc = if crc & 1 != 0 { crc >> 1 ^ 0x82F6_3B78 } else { crc >> 1 });
    }
    crc << 10 | (name.len() as u32 + 1)
}

/// Checks everything. The error has the first problems.
pub fn check(count: u64, disk: &Contents) -> Result<Report, String> {
    look(count, disk, false)
}

/// The same for a container that macOS has changed as well.
pub fn check_from_mac(count: u64, disk: &Contents) -> Result<Report, String> {
    look(count, disk, true)
}

fn begin(count: u64, disk: &Contents, from_mac: bool) -> Check<'_> {
    let (used, errors, keys, open, trees) = Default::default();
    Check { disk, count, used, errors, from_mac, unfinished: 0, keys, open, trees }
}

/// All files and folders of every volume, read without any help of the program. `None` stands for a folder.
/// This does not tell whether the container is in order.
pub fn everything(count: u64, disk: &Contents) -> Vec<BTreeMap<String, Option<Vec<u8>>>> {
    let mut c = begin(count, disk, true);
    c.container();
    let c = &c;
    c.trees.iter().map(|(records, key)| {
        let (mut names, mut sizes, mut parts) = (Vec::new(), HashMap::new(), HashMap::<u64, Vec<_>>::new());
        for (k, x) in records {
            let (id, kind) = (g64(k, 0) & ID, g64(k, 0) >> 60);
            match kind {
                3 => {
                    let mut at = 96 + 4 * g16(x, 92) as usize;
                    for e in x[96..at].chunks_exact(4) {
                        if e[0] == 8 {
                            sizes.insert(id, (g64(x, 8), g64(x, at) as usize));
                        }
                        at += (g16(e, 2) as usize).next_multiple_of(8);
                    }
                }
                8 => parts.entry(id).or_default().push((g64(x, 0) & ((1 << 56) - 1), g64(x, 8), g64(x, 16))),
                9 => names.push((id, String::from_utf8(k[12..k.len() - 1].to_vec()).unwrap(), g64(x, 0), g16(x, 16) & 15 == 4)),
                _ => {}
            }
        }
        let contents = |id: u64| {
            let Some(&(stream, size)) = sizes.get(&id) else { return Vec::new() };
            let mut out = Vec::new();
            for (len, block, encrypted_at) in parts.get(&stream).into_iter().flatten() {
                for i in 0..len / SIZE as u64 {
                    out.extend(match key {
                        _ if *block == 0 => vec![0; SIZE],
                        Some(key) => c.decrypted(block + i, encrypted_at + i, key),
                        None => c.raw(block + i),
                    });
                }
            }
            out.truncate(size);
            out
        };
        let (mut out, mut folders) = (BTreeMap::new(), vec![(2, String::new())]);
        while let Some((folder, path)) = folders.pop() {
            for (_, name, id, is_folder) in names.iter().filter(|n| n.0 == folder) {
                let path = format!("{path}\\{name}");
                out.insert(path.clone(), (!is_folder).then(|| contents(*id)));
                if *is_folder {
                    folders.push((*id, path));
                }
            }
        }
        out
    }).collect()
}

fn look(count: u64, disk: &Contents, from_mac: bool) -> Result<Report, String> {
    let mut c = begin(count, disk, from_mac);
    let report = c.container();
    if c.errors.is_empty() {
        return Ok(report);
    }
    let shown = if std::env::var_os("ALL_PROBLEMS").is_some() { usize::MAX } else { 12 };
    Err(format!("{} problems:\n{}", c.errors.len(), c.errors[..c.errors.len().min(shown)].join("\n")))
}

/// Everything that can be said about a container from a Mac, and all problems.
pub fn report(count: u64, disk: &Contents) -> (Report, Vec<String>) {
    let mut c = begin(count, disk, true);
    (c.container(), c.errors)
}
