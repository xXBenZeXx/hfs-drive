//! Builds APFS containers for tests, with everything a Mac might put on them.
//!
//! They were compared with what 7-Zip finds in them, because it knows the format independently of
//! this program. It cannot read copies, though, and in sealed volumes it wants correct hashes.

use super::crypt::{self, Encryption};
use super::packed;
use hfsplus::apfs::blocks::checksum;
use hfsplus::unicode;
use std::collections::{BTreeMap, HashMap};

pub const BLOCK: usize = 4096;
/// Places for the superblocks of the latest states. Each has a list in front of it.
const AREA: u64 = 8;
/// The first volume has this number, the others follow.
const FIRST_VOLUME: u64 = 1026;

// Properties of volumes.
pub const CASE_INSENSITIVE: u64 = 0x1;
pub const HASHED: u64 = 0x8;
pub const SEALED: u64 = 0x20;
/// What a volume can be for.
pub const SYSTEM: u16 = 0x1;
pub const PREBOOT: u16 = 0x10;
pub const DATA: u16 = 0x40;
pub const BACKUP: u16 = 0x180;

// Marks of files, as in <sys/stat.h> on a Mac.
pub const LOCKED: u32 = 0x2;
pub const COMPRESSED: u32 = 0x20;
pub const HIDDEN: u32 = 0x8000;
pub const DATALESS: u32 = 0x4000_0000;

const ROOT: u64 = 2;
const FOLDER: u16 = 0o040_755;
const FILE: u16 = 0o100_644;
const LINK: u16 = 0o120_755;

const PHYSICAL: u32 = 0x4000_0000;
const EPHEMERAL: u32 = 0x8000_0000;

fn p16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn p32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn p64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Corrects the checksum of a block after something in it was changed.
pub fn seal(block: &mut [u8]) {
    let sum = checksum(block);
    p64(block, 0, sum);
}

pub enum Part {
    Data(Vec<u8>),
    /// Never written, in bytes.
    Hole(u64),
}

/// A file, a folder or a link.
pub struct Item {
    id: u64,
    parent: u64,
    /// Number of the contents. Copies share them with the original.
    stream: u64,
    mode: u16,
    pub parts: Vec<Part>,
    pub marks: u32,
    /// Marks of the Finder.
    pub finder: u16,
    /// The type of a file, and the program it belongs to.
    pub kind: [u8; 8],
    /// Created, modified, changed and accessed, in nanoseconds since 1970.
    pub dates: [u64; 4],
    /// Newer versions of macOS note the real size of a compressed file here.
    pub unpacked: Option<u64>,
    /// Additional data. Large ones have their own blocks.
    pub attributes: Vec<(&'static str, Vec<u8>, bool)>,
}

/// Records of a tree in their order: number, kind, position or hash, name.
type Records = BTreeMap<(u64, u8, u64, Vec<u8>), (Vec<u8>, Vec<u8>)>;
/// Properties and place of every version of an object.
type Map = BTreeMap<(u64, u64), (u32, u64)>;

/// The state of a volume that stays when it changes.
pub struct Snapshot {
    pub name: String,
    /// In nanoseconds since 1970.
    pub time: u64,
    /// 1 if the contents are gone, 2 while it is being deleted.
    pub flags: u32,
    xid: u64,
    superblock: u64,
}

pub struct Volume {
    pub name: String,
    pub role: u16,
    pub features: u64,
    pub encryption: Option<Encryption>,
    /// Limit for the size, in blocks.
    pub quota: u64,
    /// Added to the number of every file.
    pub numbers: u64,
    /// As long as there are any, old versions of all objects stay in the map.
    pub snapshots: Vec<Snapshot>,
    items: Vec<Item>,
    /// Folder, name, and number of the item.
    names: Vec<(u64, String, u64)>,
    paths: HashMap<String, u64>,
    map: Map,
}

impl Volume {
    pub fn new(name: &str) -> Volume {
        let mut v = Volume {
            name: name.into(),
            role: 0,
            features: CASE_INSENSITIVE,
            encryption: None,
            quota: 0,
            numbers: 0,
            snapshots: Vec::new(),
            items: Vec::new(),
            names: vec![(1, "root".into(), ROOT), (1, "private-dir".into(), ROOT + 1)],
            paths: HashMap::from([(String::new(), ROOT)]),
            map: Map::new(),
        };
        v.item(ROOT, 1, FOLDER);
        v.item(ROOT + 1, 1, FOLDER);
        v
    }

    fn item(&mut self, id: u64, parent: u64, mode: u16) -> &mut Item {
        self.items.push(Item {
            id,
            parent,
            stream: id,
            mode,
            parts: Vec::new(),
            marks: 0,
            finder: 0,
            kind: [0; 8],
            // 2 January 2024 and the three days after it.
            dates: [0, 1, 2, 3].map(|d| (1_704_200_000 + d * 86_400) * 1_000_000_000 + 500),
            unpacked: None,
            attributes: Vec::new(),
        });
        self.items.last_mut().unwrap()
    }

    fn add(&mut self, path: &str, mode: u16) -> &mut Item {
        let (folder, name) = path.rsplit_once('/').unwrap();
        let (parent, id) = (self.paths[folder], self.items.iter().map(|i| i.id).max().unwrap().max(15) + 1);
        self.names.push((parent, name.into(), id));
        self.paths.insert(path.into(), id);
        self.item(id, parent, mode)
    }

    pub fn folder(&mut self, path: &str) -> &mut Item {
        self.add(path, FOLDER)
    }

    pub fn file(&mut self, path: &str, data: &[u8]) -> &mut Item {
        let f = self.add(path, FILE);
        f.parts = vec![Part::Data(data.to_vec())];
        f
    }

    pub fn link(&mut self, path: &str, target: &str) -> &mut Item {
        let l = self.add(path, LINK);
        l.attributes.push(("com.apple.fs.symlink", [target.as_bytes(), &[0]].concat(), false));
        l
    }

    /// A file compressed with zlib, method 3 or 4.
    pub fn compressed(&mut self, path: &str, method: u32, data: &[u8]) -> &mut Item {
        let (description, fork) = packed(method, data, |d| miniz_oxide::deflate::compress_to_vec_zlib(d, 6));
        let f = self.add(path, FILE);
        f.marks = COMPRESSED;
        f.attributes.push(("com.apple.decmpfs", description, false));
        if !fork.is_empty() {
            f.attributes.push(("com.apple.ResourceFork", fork, true));
        }
        f
    }

    /// A copy that shares its contents with the original.
    pub fn copy(&mut self, path: &str, original: &str) -> &mut Item {
        let stream = self.paths[original];
        let c = self.add(path, FILE);
        c.stream = stream;
        c
    }

    /// Another name for the same file.
    pub fn second_name(&mut self, path: &str, original: &str) {
        let (folder, name) = path.rsplit_once('/').unwrap();
        self.names.push((self.paths[folder], name.into(), self.paths[original]));
    }

    /// Something that already exists.
    pub fn item_at(&mut self, path: &str) -> &mut Item {
        let id = self.paths[path];
        self.items.iter_mut().find(|i| i.id == id).unwrap()
    }

    /// Gives a file or folder another name in the same folder.
    pub fn rename(&mut self, path: &str, name: &str) {
        let (folder, _) = path.rsplit_once('/').unwrap();
        let (parent, id, new) = (self.paths[folder], self.paths[path], format!("{folder}/{name}"));
        self.names.iter_mut().find(|n| n.0 == parent && n.2 == id).unwrap().1 = name.into();
        let below = format!("{path}/");
        let paths = std::mem::take(&mut self.paths).into_iter();
        self.paths = paths.map(|(p, id)| match p.strip_prefix(&below) {
            Some(rest) => (format!("{new}/{rest}"), id),
            None if p == path => (new.clone(), id),
            None => (p, id),
        }).collect();
    }

    pub fn remove(&mut self, path: &str) {
        let id = self.paths.remove(path).unwrap();
        self.names.retain(|n| n.2 != id);
        self.items.retain(|i| i.id != id);
    }

    /// The number in front of a name, which decides about the order of names in a folder.
    fn hash(&self, name: &str) -> u32 {
        let units = unicode::decompose(&name.encode_utf16().collect::<Vec<u16>>());
        let units = if self.features & CASE_INSENSITIVE != 0 { unicode::fold(&units) } else { units };
        let mut crc = !0u32;
        for byte in char::decode_utf16(units).flat_map(|c| (c.unwrap() as u32).to_le_bytes()) {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { crc >> 1 ^ 0x82F6_3B78 } else { crc >> 1 };
            }
        }
        (crc & 0x3F_FFFF) << 10
    }
}

struct Tree {
    /// Kind of the records.
    kind: u32,
    properties: u32,
    /// Size of keys and values if all are the same.
    fixed: Option<(usize, usize)>,
}

const FILES: Tree = Tree { kind: 0xE, properties: 0x40, fixed: None };
const SEALED_FILES: Tree = Tree { kind: 0xE, properties: 0x40 | 0x80 | 0x100, fixed: None };
const PLACES: Tree = Tree { kind: 0x1F, properties: 0x10, fixed: Some((16, 16)) };
const OBJECTS: Tree = Tree { kind: 0xB, properties: 0x10 | 0x2, fixed: Some((16, 16)) };
const SNAPSHOTS: Tree = Tree { kind: 0x10, properties: 0x40 | 0x10 | 0x2, fixed: None };
const MAP_SNAPSHOTS: Tree = Tree { kind: 0x13, properties: 0x10, fixed: Some((8, 16)) };

pub struct Container {
    pub disk: Vec<u8>,
    pub volumes: Vec<Volume>,
    /// First unused block.
    pub next: u64,
    pub xid: u64,
    next_oid: u64,
    /// For the volume that is being written, if it is encrypted.
    key: Option<[u8; 32]>,
}

impl Container {
    pub fn new(blocks: usize) -> Container {
        // Everything unused is full of old data, so that it gets noticed if it is read.
        let disk = vec![0xEE; blocks * BLOCK];
        Container { disk, volumes: Vec::new(), next: 1 + 2 * AREA, xid: 0, next_oid: 2000, key: None }
    }

    /// A container with these volumes.
    pub fn with(blocks: usize, volumes: Vec<Volume>) -> Container {
        let mut c = Container::new(blocks);
        c.volumes = volumes;
        c.commit();
        c
    }

    pub fn block(&mut self, no: u64) -> &mut [u8] {
        &mut self.disk[no as usize * BLOCK..][..BLOCK]
    }

    fn oid(&mut self) -> u64 {
        self.next_oid += 1;
        self.next_oid
    }

    /// Stores contents and returns their first block. The block behind them stays unused.
    fn store(&mut self, data: &[u8]) -> u64 {
        let first = self.next;
        self.next += data.len().div_ceil(BLOCK) as u64 + 1;
        let blocks = &mut self.disk[first as usize * BLOCK..(self.next as usize - 1) * BLOCK];
        blocks.fill(0);
        blocks[..data.len()].copy_from_slice(data);
        first
    }

    /// Writes an object. Without a number of its own, it is known by its place.
    fn object(&mut self, no: u64, oid: Option<u64>, kind: (u32, u32), mut b: Vec<u8>) -> u64 {
        p64(&mut b, 8, oid.unwrap_or(no));
        p64(&mut b, 16, self.xid);
        p32(&mut b, 24, kind.0);
        p32(&mut b, 28, kind.1);
        seal(&mut b);
        self.block(no).copy_from_slice(&b);
        no
    }

    /// Encrypts blocks as if they were at another place. Returns that place.
    fn encrypt(&mut self, key: &[u8; 32], first: u64, count: u64, place: u64) -> u64 {
        let blocks = &mut self.disk[first as usize * BLOCK..][..count as usize * BLOCK];
        crypt::encrypt(key, place * (BLOCK / 512) as u64, 512, blocks);
        place
    }

    fn new_block(&mut self) -> u64 {
        self.next += 1;
        self.next - 1
    }

    fn node(tree: &Tree, level: u16, records: &[(Vec<u8>, Vec<u8>)], root: Option<(u64, u64)>) -> Vec<u8> {
        let mut b = vec![0u8; BLOCK];
        let entry = if tree.fixed.is_some() { 4 } else { 8 };
        let table = records.len() * entry;
        let end = if root.is_some() { BLOCK - 40 } else { BLOCK };
        let (mut key_at, mut value_at) = (0, 0);
        for (i, (k, v)) in records.iter().enumerate() {
            value_at += v.len();
            b[56 + table + key_at..][..k.len()].copy_from_slice(k);
            b[end - value_at..][..v.len()].copy_from_slice(v);
            let e = 56 + i * entry;
            if entry == 4 {
                p16(&mut b, e, key_at as u16);
                p16(&mut b, e + 2, value_at as u16);
            } else {
                let place = [key_at, k.len(), value_at, v.len()];
                place.iter().enumerate().for_each(|(n, v)| p16(&mut b, e + n * 2, *v as u16));
            }
            key_at += k.len();
        }
        let sealed = tree.properties & 0x100 != 0;
        let flags = u16::from(root.is_some()) | u16::from(level == 0) << 1 | u16::from(entry == 4) << 2;
        p16(&mut b, 32, flags | if sealed { 0x18 } else { 0 });
        p16(&mut b, 34, level);
        p32(&mut b, 36, records.len() as u32);
        p16(&mut b, 42, table as u16);
        // Free space between keys and values, and no gaps in either of them.
        p16(&mut b, 44, key_at as u16);
        p16(&mut b, 46, (end - 56 - table - key_at - value_at) as u16);
        p32(&mut b, 48, 0xFFFF);
        p32(&mut b, 52, 0xFFFF);
        if let Some((keys, nodes)) = root {
            let longest = |f: fn(&(Vec<u8>, Vec<u8>)) -> usize| records.iter().map(f).max().unwrap_or(0) as u32;
            let sizes = tree.fixed.unwrap_or_default();
            p32(&mut b, end, tree.properties);
            p32(&mut b, end + 4, BLOCK as u32);
            p32(&mut b, end + 8, sizes.0 as u32);
            p32(&mut b, end + 12, sizes.1 as u32);
            p32(&mut b, end + 16, longest(|r| r.0.len()));
            p32(&mut b, end + 20, longest(|r| r.1.len()));
            p64(&mut b, end + 24, keys);
            p64(&mut b, end + 32, nodes);
        }
        b
    }

    /// Writes a tree and returns the number of its root. With a map, all nodes get numbers of
    /// their own, and `root` is the one for the root.
    fn tree(&mut self, tree: &Tree, records: Vec<(Vec<u8>, Vec<u8>)>, mut map: Option<(&mut Map, u64)>) -> u64 {
        let sealed = tree.properties & 0x100 != 0;
        let keys = records.len() as u64;
        let (mut records, mut level, mut nodes) = (records, 0, 0);
        // Sealed volumes count the numbers of their nodes from the root.
        let base = map.as_ref().filter(|_| sealed).map_or(0, |m| m.1);
        let mut write = |me: &mut Container, level: u16, part: &[(Vec<u8>, Vec<u8>)], root: Option<(u64, u64)>| {
            let b = Container::node(tree, level, part, root);
            let no = me.new_block();
            let kind = if root.is_some() { 2 } else { 3 };
            let Some((map, root_oid)) = &mut map else {
                return me.object(no, None, (kind | PHYSICAL, tree.kind), b);
            };
            let oid = if root.is_some() { *root_oid } else { me.oid() };
            map.insert((oid, me.xid), (if sealed { 8 } else if me.key.is_some() { 4 } else { 0 }, no));
            if sealed {
                me.block(no).copy_from_slice(&b);
            } else {
                me.object(no, Some(oid), (kind, tree.kind), b);
            }
            if let Some(key) = me.key {
                me.encrypt(&key, no, 1, no);
            }
            oid
        };
        loop {
            let entry = if tree.fixed.is_some() { 4 } else { 8 };
            let weight = |r: &(Vec<u8>, Vec<u8>)| r.0.len() + r.1.len() + entry;
            if records.iter().map(weight).sum::<usize>() <= BLOCK - 56 - 40 {
                return write(self, level, &records, Some((keys, nodes + 1)));
            }
            let mut above = Vec::new();
            let mut from = 0;
            while from < records.len() {
                let mut room = BLOCK - 56;
                let fits = |r: &&(Vec<u8>, Vec<u8>)| {
                    let n = weight(r);
                    n <= room && { room -= n; true }
                };
                let n = records[from..].iter().take_while(fits).count();
                let oid = write(self, level, &records[from..from + n], None);
                let mut value = (oid - base).to_le_bytes().to_vec();
                if sealed {
                    // Here belongs the SHA-256 of the node. This program does not check it.
                    value.extend([0; 32]);
                }
                above.push((records[from].0.clone(), value));
                (from, nodes) = (from + n, nodes + 1);
            }
            (records, level) = (above, level + 1);
        }
    }

    fn object_map(&mut self, map: &Map, flags: u32, snapshots: &[Snapshot]) -> u64 {
        let record = |(&(oid, xid), &(flags, no)): (&(u64, u64), &(u32, u64))| {
            let value = [&flags.to_le_bytes()[..], &(BLOCK as u32).to_le_bytes(), &no.to_le_bytes()].concat();
            ([oid.to_le_bytes(), xid.to_le_bytes()].concat(), value)
        };
        let root = self.tree(&OBJECTS, map.iter().map(record).collect(), None);
        let mut b = vec![0u8; BLOCK];
        p32(&mut b, 32, flags);
        p32(&mut b, 40, 2 | PHYSICAL);
        p32(&mut b, 44, 2 | PHYSICAL);
        p64(&mut b, 48, root);
        if let Some(newest) = snapshots.last() {
            let times = snapshots.iter().map(|s| (s.xid.to_le_bytes().to_vec(), vec![0; 16])).collect();
            p32(&mut b, 36, snapshots.len() as u32);
            p64(&mut b, 56, self.tree(&MAP_SNAPSHOTS, times, None));
            p64(&mut b, 64, newest.xid);
        }
        let no = self.new_block();
        self.object(no, None, (0xB | PHYSICAL, 0), b)
    }

    /// Writes the list of snapshots, first by their time and then by their names.
    fn snapshots(&mut self, list: &[Snapshot]) -> u64 {
        let key = |id: u64, kind: u64| (id | kind << 60).to_le_bytes();
        let name = |s: &Snapshot| [&(s.name.len() as u16 + 1).to_le_bytes()[..], s.name.as_bytes(), &[0]].concat();
        let mut records: Vec<_> = list.iter().map(|s| {
            let numbers = [0, s.superblock, s.time, s.time, 0].map(u64::to_le_bytes).concat();
            let value = [&numbers[..], &(2 | PHYSICAL).to_le_bytes(), &s.flags.to_le_bytes(), &name(s)].concat();
            (key(s.xid, 1).to_vec(), value)
        }).collect();
        let mut names: Vec<_> = list.iter().map(|s| (s.name.clone(), [&key((1 << 60) - 1, 11)[..], &name(s)].concat(), s.xid)).collect();
        names.sort();
        records.extend(names.into_iter().map(|(_, key, xid)| (key, xid.to_le_bytes().to_vec())));
        self.tree(&SNAPSHOTS, records, None)
    }

    /// Stores the contents of a file or attribute, and notes where they are.
    fn contents(&mut self, id: u64, parts: &[Part], sealed: bool, files: &mut Records, places: &mut Records) -> (u64, u64) {
        let (mut at, mut used) = (0u64, 0u64);
        for p in parts {
            let (len, block) = match p {
                Part::Data(d) if d.is_empty() => continue,
                Part::Data(d) => (d.len() as u64, self.store(d)),
                Part::Hole(n) => (*n, 0),
            };
            let blocks = len.next_multiple_of(BLOCK as u64);
            used += if block == 0 { 0 } else { blocks };
            let value = [blocks.to_le_bytes(), block.to_le_bytes()].concat();
            if sealed {
                places.insert((id, 0, at, vec![]), ([id.to_le_bytes(), at.to_le_bytes()].concat(), value));
            } else {
                // Contents that were moved later stay encrypted for their old place.
                let place = match self.key {
                    Some(key) if block != 0 => self.encrypt(&key, block, blocks / BLOCK as u64, block + 1000),
                    _ => 0,
                };
                put(files, id, 8, at, &at.to_le_bytes(), [value, place.to_le_bytes().to_vec()].concat());
            }
            at += len;
        }
        (at, used)
    }

    /// Writes the current contents of a volume and returns the place of its superblock.
    fn volume(&mut self, v: &mut Volume, index: usize) -> u64 {
        let sealed = v.features & SEALED != 0;
        let uuid = volume_id(index);
        self.key = v.encryption.as_ref().map(|e| e.key(&uuid));
        let (mut files, mut places) = (Records::new(), Records::new());
        let mut streams: HashMap<u64, (u64, u64, u64)> = HashMap::new();
        let number = |id: u64| if id == 1 { 1 } else { id | v.numbers };
        // Behind the numbers of all files.
        let mut next_id = v.items.iter().map(|i| i.id).max().unwrap().max(15) + 1;
        for i in &v.items {
            let id = number(i.id);
            if i.mode == FILE && !streams.contains_key(&i.stream) {
                let (size, used) = self.contents(number(i.stream), &i.parts, sealed, &mut files, &mut places);
                let holes = i.parts.iter().map(|p| if let Part::Hole(n) = p { *n } else { 0 }).sum();
                streams.insert(i.stream, (size, used, holes));
                if size > 0 {
                    let users = v.items.iter().filter(|o| o.stream == i.stream).count() as u32;
                    put(&mut files, number(i.stream), 6, 0, &[], users.to_le_bytes().to_vec());
                }
            }
            for (name, data, large) in &i.attributes {
                let raw = [name.as_bytes(), &[0]].concat();
                let key = [&(raw.len() as u16).to_le_bytes()[..], &raw].concat();
                let data = if *large {
                    let stream = number(next_id);
                    next_id += 1;
                    let parts = [Part::Data(data.clone())];
                    let (size, used) = self.contents(stream, &parts, sealed, &mut files, &mut places);
                    [stream, size, used, 0, 0, 0].map(u64::to_le_bytes).concat()
                } else {
                    data.clone()
                };
                let head = [if *large { 1u16 } else { 2 }.to_le_bytes(), (data.len() as u16).to_le_bytes()].concat();
                put_named(&mut files, id, 4, 0, raw, &key, [head, data].concat());
            }
            let own = v.names.iter().filter(|n| n.2 == i.id).count();
            let inside = v.names.iter().filter(|n| n.0 == i.id).count();
            let name = &v.names.iter().find(|n| n.2 == i.id).unwrap().1;
            let mut fields = vec![(4u8, 2u8, [name.as_bytes(), &[0]].concat())];
            let (size, used, holes) = if i.mode == FILE { streams[&i.stream] } else { (0, 0, 0) };
            if i.finder != 0 || i.kind != [0; 8] {
                let mut info = vec![0u8; 32];
                info[..8].copy_from_slice(&i.kind);
                info[8..10].copy_from_slice(&i.finder.to_be_bytes());
                fields.push((7, 0, info));
            }
            if size > 0 {
                fields.push((8, 0x20, [size, used, 0, 0, 0].map(u64::to_le_bytes).concat()));
            }
            if holes > 0 {
                fields.push((13, 0x20, holes.to_le_bytes().to_vec()));
            }
            let mut b = vec![0u8; 96];
            p64(&mut b, 0, number(i.parent));
            p64(&mut b, 8, number(i.stream));
            i.dates.iter().enumerate().for_each(|(n, d)| p64(&mut b, 16 + n * 8, *d));
            let fork = i.attributes.iter().any(|a| a.0 == "com.apple.ResourceFork");
            let mut internal = if fork { 0x4000 } else { 0x8000 };
            internal |= if i.unpacked.is_some() { 0x40000 } else { 0 } | if holes > 0 { 0x200 } else { 0 };
            p64(&mut b, 48, internal);
            p32(&mut b, 56, if i.mode == FOLDER { inside } else { own } as u32);
            p32(&mut b, 68, i.marks);
            p16(&mut b, 80, i.mode);
            p64(&mut b, 84, i.unpacked.unwrap_or(0));
            p16(&mut b, 92, fields.len() as u16);
            p16(&mut b, 94, fields.iter().map(|f| f.2.len().next_multiple_of(8)).sum::<usize>() as u16);
            for (kind, flags, data) in &fields {
                b.extend([*kind, *flags]);
                b.extend((data.len() as u16).to_le_bytes());
            }
            for (_, _, mut data) in fields {
                data.resize(data.len().next_multiple_of(8), 0);
                b.extend(data);
            }
            put(&mut files, id, 3, 0, &[], b);
        }
        for (folder, name, id) in &v.names {
            let raw = [name.as_bytes(), &[0]].concat();
            let hash = v.hash(name);
            let hashed = v.features & (CASE_INSENSITIVE | HASHED) != 0;
            let head = if hashed { (hash | raw.len() as u32).to_le_bytes().to_vec() } else { (raw.len() as u16).to_le_bytes().to_vec() };
            let kind = match v.items.iter().find(|i| i.id == *id).unwrap().mode {
                FOLDER => 4u16,
                LINK => 10,
                _ => 8,
            };
            let value = [&number(*id).to_le_bytes()[..], &1_704_200_000_000_000_000u64.to_le_bytes(), &kind.to_le_bytes()];
            let key = [&head[..], &raw].concat();
            put_named(&mut files, number(*folder), 9, if hashed { hash.into() } else { 0 }, raw, &key, value.concat());
        }

        let mut map = if v.snapshots.is_empty() { Map::new() } else { std::mem::take(&mut v.map) };
        let root = FIRST_VOLUME + 100 + index as u64;
        let files: Vec<_> = files.into_values().collect();
        self.tree(if sealed { &SEALED_FILES } else { &FILES }, files, Some((&mut map, root)));
        let mut b = vec![0u8; BLOCK];
        if sealed {
            let places = self.tree(&PLACES, places.into_values().collect(), None);
            let (oid, no) = (self.oid(), self.new_block());
            let mut meta = vec![0u8; BLOCK];
            // Version, and SHA-256 at the end of this header.
            p32(&mut meta, 32, 2);
            p32(&mut meta, 40, 1);
            p32(&mut meta, 44, 128);
            self.object(no, Some(oid), (0x1E, 0), meta);
            map.insert((oid, self.xid), (0, no));
            p64(&mut b, 1024, oid);
            p64(&mut b, 1032, places);
            p32(&mut b, 1040, 2 | PHYSICAL);
        }
        let count = |mode| v.items.iter().skip(2).filter(|i| i.mode == mode).count() as u64;
        b[32..36].copy_from_slice(b"APSB");
        p32(&mut b, 36, index as u32);
        p64(&mut b, 40, 2);
        p64(&mut b, 56, v.features);
        p64(&mut b, 80, v.quota);
        p32(&mut b, 116, 2);
        p32(&mut b, 120, 2 | PHYSICAL);
        p32(&mut b, 124, 2 | PHYSICAL);
        p64(&mut b, 136, root);
        p64(&mut b, 176, number(next_id));
        [FILE, FOLDER, LINK].iter().enumerate().for_each(|(n, m)| p64(&mut b, 184 + n * 8, count(*m)));
        b[240..256].copy_from_slice(&uuid);
        // Not encrypted, or everything with one key.
        p64(&mut b, 264, if self.key.take().is_none() { 1 } else { 8 });
        p64(&mut b, 304, 1_704_100_000_000_000_000);
        b[704..704 + v.name.len()].copy_from_slice(v.name.as_bytes());
        p16(&mut b, 964, v.role);
        if let Some(i) = v.snapshots.iter().position(|s| s.superblock == 0) {
            // The snapshot gets a copy of the superblock without the map and the other snapshots.
            let no = self.new_block();
            self.object(no, None, (0xD | PHYSICAL, 0), b.clone());
            (v.snapshots[i].xid, v.snapshots[i].superblock) = (self.xid, no);
        }
        let place = self.object_map(&map, 0, &v.snapshots);
        p64(&mut b, 128, place);
        let place = self.snapshots(&v.snapshots);
        p64(&mut b, 152, place);
        p64(&mut b, 216, v.snapshots.len() as u64);
        v.map = map;
        let no = self.new_block();
        self.object(no, Some(FIRST_VOLUME + index as u64), (0xD, 0), b)
    }

    /// Writes a keybag, which is only hidden with the number of its owner.
    pub fn keybag(&mut self, id: &crypt::Id, kind: u32, entries: &[(crypt::Id, u16, Vec<u8>)]) -> u64 {
        let mut b = [vec![0; 32], crypt::keybag(entries)].concat();
        b.resize(BLOCK, 0);
        let no = self.new_block();
        self.object(no, None, (kind, 0), b);
        self.encrypt(&[*id, *id].concat().try_into().unwrap(), no, 1, no)
    }

    /// Writes everything as a new state, and makes a snapshot of a volume.
    pub fn snapshot(&mut self, volume: usize, name: &str, time: u64) {
        self.volumes[volume].snapshots.push(Snapshot { name: name.into(), time, flags: 0, xid: 0, superblock: 0 });
        self.commit();
    }

    /// Writes everything as a new state. The blocks of the earlier states do not change.
    pub fn commit(&mut self) {
        self.xid += 1;
        let mut volumes = std::mem::take(&mut self.volumes);
        let mut map = Map::new();
        for (i, v) in volumes.iter_mut().enumerate() {
            map.insert((FIRST_VOLUME + i as u64, self.xid), (0, self.volume(v, i)));
        }
        let map = self.object_map(&map, 1, &[]);
        let count = (self.disk.len() / BLOCK) as u64;
        let mut keys = Vec::new();
        for (i, e) in volumes.iter().enumerate().filter_map(|(i, v)| Some((i, v.encryption.as_ref()?))) {
            let id = volume_id(i);
            let (key, users) = e.records(&id);
            let place = self.keybag(&id, crypt::FOR_VOLUME, &users);
            keys.push((id, 3, [place, 1].map(u64::to_le_bytes).concat()));
            keys.push((id, 2, key));
        }
        let keys = if keys.is_empty() { 0 } else { self.keybag(&CONTAINER_ID, crypt::FOR_CONTAINER, &keys) };

        let nth = (self.xid - 1) % (AREA / 2) * 2;
        let (list, manager, manager_oid) = (1 + nth, 1 + AREA + nth, 1024);
        let mut b = vec![0u8; BLOCK];
        p32(&mut b, 32, BLOCK as u32);
        p32(&mut b, 36, BLOCK as u32 * 8);
        p64(&mut b, 48, count);
        p64(&mut b, 56, count.div_ceil(BLOCK as u64 * 8));
        p64(&mut b, 72, count - self.next);
        self.object(manager, Some(manager_oid), (0x5 | EPHEMERAL, 0), b);
        // Where the space manager of this state is.
        let mut b = vec![0u8; BLOCK];
        p32(&mut b, 32, 1);
        p32(&mut b, 36, 1);
        p32(&mut b, 40, 0x5 | EPHEMERAL);
        p32(&mut b, 48, BLOCK as u32);
        p64(&mut b, 64, manager_oid);
        p64(&mut b, 72, manager);
        self.object(list, None, (0xC | PHYSICAL, 0), b);

        let mut b = vec![0u8; BLOCK];
        b[32..36].copy_from_slice(b"NXSB");
        p32(&mut b, 36, BLOCK as u32);
        p64(&mut b, 40, count);
        p64(&mut b, 64, 2);
        b[72..88].copy_from_slice(&CONTAINER_ID);
        p64(&mut b, 88, self.next_oid + 1);
        p64(&mut b, 96, self.xid + 1);
        for (at, v) in [(104, AREA), (108, AREA), (128, (nth + 2) % AREA), (132, (nth + 2) % AREA), (136, nth), (140, 2), (144, nth), (148, 1)] {
            p32(&mut b, at, v as u32);
        }
        let keys = [(1264, 4), (1296, keys), (1304, 1)].into_iter().filter(|_| keys != 0);
        for (at, v) in [(112, 1), (120, 1 + AREA), (152, manager_oid), (160, map)].into_iter().chain(keys) {
            p64(&mut b, at, v);
        }
        // One for every 512 MB, but tests need more of them in less space.
        p32(&mut b, 180, count.div_ceil(1 << 17).max(volumes.len() as u64) as u32);
        (0..volumes.len()).for_each(|i| p64(&mut b, 184 + i * 8, FIRST_VOLUME + i as u64));
        self.object(list + 1, Some(1), (0x1 | EPHEMERAL, 0), b.clone());
        self.object(0, Some(1), (0x1 | EPHEMERAL, 0), b);
        self.volumes = volumes;
    }
}

const CONTAINER_ID: crypt::Id = [0xC0; 16];

pub fn volume_id(index: usize) -> crypt::Id {
    [0xA0 + index as u8; 16]
}

fn put(r: &mut Records, id: u64, kind: u8, order: u64, key: &[u8], value: Vec<u8>) {
    put_named(r, id, kind, order, Vec::new(), key, value);
}

fn put_named(r: &mut Records, id: u64, kind: u8, order: u64, name: Vec<u8>, key: &[u8], value: Vec<u8>) {
    let key = [&(id | u64::from(kind) << 60).to_le_bytes()[..], key].concat();
    assert!(r.insert((id, kind, order, name), (key, value)).is_none(), "record {id}/{kind} exists twice");
}

/// The dates of the backups in [`time_machine`]. The first one is from day 19873 since 1970.
pub const DATES: [&str; 3] = ["2024-05-30-120000", "2024-05-31-120000", "2024-06-01-120000"];
pub const DAY: u64 = 86_400_000_000_000;

/// A drive of Time Machine. For every backup, it changes the files in one folder, gives it the
/// date as its name, makes a snapshot, and then uses the same folder again for the next one.
pub fn time_machine(encryption: Option<Encryption>) -> Container {
    let mut c = Container::new(4000);
    let mut v = Volume::new("Backups von Mac");
    (v.role, v.features, v.encryption) = (BACKUP, HASHED, encryption);
    v.file("/backup_manifest.plist", b"<plist/>").marks = HIDDEN;
    v.folder("/neu");
    v.folder("/neu/Macintosh HD - Data");
    v.file("/neu/Macintosh HD - Data/immer.txt", b"immer");
    v.file("/neu/Macintosh HD - Data/Brief.txt", b"");
    v.link("/neu/Macintosh HD - Data/Verweis", "Brief.txt");
    c.volumes.push(v);
    let mut folder = "/neu".to_string();
    for (i, date) in DATES.into_iter().enumerate() {
        let v = &mut c.volumes[0];
        v.rename(&folder, &format!("{date}.backup"));
        let data = format!("/{date}.backup/Macintosh HD - Data");
        v.item_at(&format!("{data}/Brief.txt")).parts = vec![Part::Data(format!("Fassung {i}").repeat(2000).into_bytes())];
        v.file(&format!("{data}/nur {i}.txt"), date.as_bytes());
        c.snapshot(0, &format!("com.apple.TimeMachine.{date}.backup"), (19_873 + i as u64) * DAY);
        let v = &mut c.volumes[0];
        v.rename(&format!("/{date}.backup"), &format!("{date}.previous"));
        folder = format!("/{date}.previous");
        // The next backup starts without this file.
        v.remove(&format!("{folder}/Macintosh HD - Data/nur {i}.txt"));
    }
    c.commit();
    c
}
