//! Puts HFS+ volumes into partitions with CoreStorage, the way Macs do it. The program itself
//! never writes this layer.

use super::crypt::{Encryption, Id, decrypt, encrypt};
use super::{Easy, Rng, image, mount};
use std::collections::BTreeMap;

const BLOCK: usize = 4096;
/// Size of the blocks in the log and of the label.
const LARGE: usize = 8192;
/// Blocks between two labels. Macs leave 4 MB.
const LABEL_BLOCKS: usize = 8;
/// A Mac fills the log in parts of so many blocks.
const PART: usize = 64;

pub const FAMILY_ID: Id = [0xFA; 16];
pub const VOLUME_ID: Id = [0x1D; 16];
const PARTITION_ID: Id = [0x9A; 16];
const GROUP_ID: Id = [0x66; 16];

// Numbers of the objects, as on a real drive with one volume.
pub const OWNERS: u64 = 7;
pub const PIECES: u64 = 8;
pub const FAMILY: u64 = 10;
pub const VOLUME: u64 = 11;
pub const BASE: u64 = 14;
pub const MORE: u64 = 15;

/// Kind of an object, by its number.
fn kind(object: u64) -> u16 {
    match object {
        2 => 0x105,
        OWNERS => 0x405,
        PIECES => 0x305,
        9 => 0x21,
        FAMILY => 0x19,
        VOLUME => 0x1A,
        12 => 0x205,
        13 => 0x605,
        BASE => 0x505,
        _ => 0x24,
    }
}

fn checksum(data: &[u8]) -> u32 {
    data.iter().fold(!0, |mut c, &b| {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { c >> 1 ^ 0x82F6_3B78 } else { c >> 1 };
        }
        c
    })
}

/// Corrects the checksum of a block or a header.
pub fn seal(b: &mut [u8]) {
    b[4..8].fill(0xFF);
    let sum = checksum(&b[8..]);
    b[..4].copy_from_slice(&sum.to_le_bytes());
}

/// Writes numbers of any size to their places.
macro_rules! put {
    ($b:expr, $($at:expr => $v:expr),* $(,)?) => { $( { let v = $v.to_le_bytes(); $b[$at..$at + v.len()].copy_from_slice(&v); } )* };
}

fn block(kind: u16, change: u64, object: u64, no: usize, data: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; LARGE];
    put!(b, 8 => 1u16, 10 => kind, 12 => 0x0205_3201u32, 16 => change, 24 => object, 32 => no as u64, 48 => LARGE as u32);
    b[64..64 + data.len()].copy_from_slice(data);
    seal(&mut b);
    b
}

pub fn numbers(list: &[u64]) -> Vec<u8> {
    list.iter().flat_map(|n| n.to_le_bytes()).collect()
}

/// A list with the number of its entries in front.
pub fn list(entries: &[Vec<u8>]) -> Vec<u8> {
    [numbers(&[entries.len() as u64]), entries.concat()].concat()
}

/// The log, not encrypted yet.
pub struct Log {
    /// Those that were never used are empty.
    pub blocks: Vec<Vec<u8>>,
    /// Place for the next block.
    next: usize,
    /// Number of the last change.
    pub change: u64,
    /// The blocks with the newest versions of the objects.
    pub map: BTreeMap<u64, u64>,
    /// The label for each place: the last change, and where it starts in the log.
    pub labels: [(u64, u64); 4],
}

impl Log {
    fn new(size: usize) -> Log {
        Log { blocks: vec![Vec::new(); size], next: 0, change: 1, map: BTreeMap::new(), labels: [(0, 0); 4] }
    }

    /// Adds new versions of some objects. From time to time, a Mac adds a map and a new label.
    /// Old blocks are overwritten when the log is full.
    pub fn change(&mut self, objects: &[(u64, Vec<u8>)], label: bool) {
        self.change += 1;
        let (parts, start) = ((self.blocks.len() / PART) as u64, self.next);
        let mut todo: Vec<(u16, u64, &[u8])> = objects.iter().map(|(o, data)| (kind(*o), *o, &data[..])).collect();
        if label {
            todo.extend([(0x16, 0, &[][..]), (0x17, 0, &[]), (0x11, 0, &[])]);
            self.labels[(self.change % 4) as usize] = (self.change, start as u64);
        }
        let (mut todo, mut nth) = (&todo[..], 1u64);
        // What does not fit into a part continues in the next one.
        while nth == 1 || !todo.is_empty() {
            let here = todo.len().min(PART - 1 - self.next % PART);
            let now;
            (now, todo) = todo.split_at(here);
            let ids: Vec<u64> = now.iter().map(|b| b.1).filter(|&o| o != 0).collect();
            let mut head = vec![0u8; 128];
            put!(head, 24 => if nth == 1 { parts - 1 } else { 0 }, 32 => nth, 40 => if label { 1u32 << 31 } else { 0 },
                44 => here as u32 + 1, 48 => u32::from(nth == 1), 52 => ids.len() as u32, 56 => ids.len() as u32, 88 => parts);
            head.extend(numbers(&ids));
            self.add(if nth == 1 { 0x13 } else { 0x14 }, 0, &head);
            for &(kind, object, data) in now {
                let map = if kind == 0x16 { self.map() } else { Vec::new() };
                self.add(kind, object, if kind == 0x16 { &map } else { data });
            }
            nth += 1;
        }
    }

    /// Where all objects are now.
    fn map(&self) -> Vec<u8> {
        let highest = self.map.keys().max().copied().unwrap_or(0);
        let mut map = (highest as u32 + 1).to_le_bytes().to_vec();
        for i in 0..=highest {
            map.extend(self.map.get(&i).map_or(u64::MAX, |no| no | 1 << 63).to_le_bytes());
            map.extend(1u32.to_le_bytes());
        }
        map
    }

    /// Erases an object, like a Mac does it with keys that are no longer valid.
    pub fn wipe(&mut self, object: u64) {
        let b = &mut self.blocks[self.map[&object] as usize];
        b[..8].copy_from_slice(b"LVFwiped");
        b[64..].fill(0);
    }

    fn add(&mut self, kind: u16, object: u64, data: &[u8]) {
        let no = self.next;
        if object != 0 {
            self.map.insert(object, no as u64);
        }
        self.blocks[no] = block(kind, self.change, object, no, data);
        self.next = (no + 1) % self.blocks.len();
    }

    /// A block in the way it is on the partition.
    fn encrypted(&self, no: usize) -> Vec<u8> {
        let mut b = self.blocks[no].clone();
        let key: [u8; 32] = [log_key(), PARTITION_ID].concat().try_into().unwrap();
        encrypt(&key, no as u64, LARGE, &mut b);
        b
    }
}

pub fn log_key() -> Id {
    Rng(31).bytes(16).try_into().unwrap()
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for part in data.chunks(3) {
        let n = part.iter().fold(0u32, |n, &b| n << 8 | u32::from(b)) << (8 * (3 - part.len()));
        for i in 0..4 {
            out.push(if i <= part.len() { LETTERS[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn uuid(id: &Id) -> String {
    let hex: String = id.iter().map(|b| format!("{b:02X}")).collect();
    [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-")
}

/// The plan for a partition with one volume.
pub struct Plan<'a> {
    pub name: &'a str,
    /// An HFS+ volume.
    pub contents: &'a [u8],
    pub encryption: Option<Encryption>,
    /// What the keys say about encrypting and decrypting.
    pub status: &'a str,
    /// Which key is in use. Encrypting and decrypting adds another one each time, so with an even
    /// number, the contents are not encrypted.
    pub in_use: usize,
    /// When the keys were changed.
    pub updated: usize,
    /// Parts of the volume in the order they have on the partition: first block and number of
    /// blocks. Without any, everything is in one piece.
    pub pieces: Vec<(usize, usize)>,
    /// The pieces are counted from the first one instead of from the start of the partition.
    pub with_base: bool,
    /// Every user has a picture of this size.
    pub picture: usize,
    /// The keys are only in a file on another partition, see [`Partition::key_file`].
    pub keys_in_file: bool,
    /// Size of the log in blocks.
    pub log: usize,
}

impl Plan<'_> {
    pub fn new(contents: &[u8], encryption: Option<Encryption>) -> Plan<'_> {
        let in_use = usize::from(encryption.is_some());
        let status = if encryption.is_some() { "Complete" } else { "NoConversion" };
        Plan {
            name: "Alt & <sicher>", contents, encryption, status, in_use, updated: 1_586_311_759, pieces: Vec::new(),
            with_base: false, picture: 0, keys_in_file: false, log: PART,
        }
    }

    fn key(&self) -> Option<[u8; 32]> {
        self.encryption.as_ref().filter(|_| self.in_use % 2 == 1).map(|e| e.key_for(&FAMILY_ID))
    }

    /// Everything about the keys. The kernel writes numbers in its own way, and it only refers to
    /// values that it has already written.
    fn context(&self, kernel: bool) -> String {
        let number = |n: usize| if kernel { format!("<integer size=\"32\">{n:#x}</integer>") } else { format!("<integer>{n}</integer>") };
        let (mut users, mut keys) = (String::new(), String::new());
        let picture = base64(&Rng(5).bytes(self.picture));
        for (i, (user, hint)) in self.encryption.iter().flat_map(|e| e.users()).enumerate() {
            let hint = hint.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let (hint, name) = match kernel {
                true => (format!("<string ID=\"9{i}\">{hint}</string>"), format!("<reference IDREF=\"9{i}\"/>")),
                false => (format!("<string>{hint}</string>"), "<string></string>".into()),
            };
            users += &format!(
                "<dict><key>EFILoginGraphics</key><data>{picture}</data><key>PassphraseHint</key>{hint}\
                <key>PassphraseWrappedKEKStruct</key><data>{}</data><key>UserFullName</key>{name}<key>WrapVersion</key>{}</dict>",
                base64(&user), number(1)
            );
        }
        for i in 0..=self.in_use {
            let closed = self.encryption.as_ref().filter(|_| i % 2 == 1).map(|e| e.volume_key(&FAMILY_ID));
            keys += &format!(
                "<dict><key>BlockAlgorithm</key><string>{}</string><key>KEKWrappedVolumeKeyStruct</key><data>{}</data>\
                <key>VolumeKeyIndex</key>{}</dict>",
                if closed.is_some() { "AES-XTS" } else { "None" }, base64(&closed.unwrap_or_default()), number(i)
            );
        }
        format!(
            "<key>ConversionInfo</key><dict><key>ConversionStatus</key><string>{}</string><key>TargetContext</key>{}</dict>\
            <key>CryptoUsers</key><array>{users}</array><key>LastUpdateTime</key>{}<key>WrappedVolumeKeys</key><array>{keys}</array>",
            self.status, number(self.in_use), number(self.updated)
        )
    }

    fn family(&self) -> String {
        let context = if self.keys_in_file {
            "<key>com.apple.corestorage.lvf.encryption.type</key><string>AES-XTS</string>".into()
        } else {
            format!("<key>com.apple.corestorage.lvf.encryption.context</key><dict ID=\"1\">{}</dict>", self.context(true))
        };
        format!(
            "<dict ID=\"0\">{context}<key>DefaultEncryptionContext</key><integer size=\"32\" ID=\"8\">{:#x}</integer>\
            <key>com.apple.corestorage.lvf.uuid</key><string ID=\"9\">{}</string></dict>",
            self.in_use, uuid(&FAMILY_ID)
        )
    }

    fn volume(&self) -> String {
        let name = self.name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        format!(
            "<dict ID=\"0\"><key>com.apple.corestorage.lv.groupUUID</key><string ID=\"1\">{}</string><key>com.apple.corestorage.lv.familyUUID</key>\
            <string ID=\"2\">{}</string><key>com.apple.corestorage.lv.sequence</key><integer size=\"32\" ID=\"3\">0x2</integer>\
            <key>com.apple.corestorage.lv.contenthint</key><string ID=\"4\">Apple_HFS</string><key>com.apple.corestorage.lv.name</key>\
            <string ID=\"5\">{name}</string><key>com.apple.corestorage.lv.uuid</key><string ID=\"6\">{}</string>\
            <key>com.apple.corestorage.lv.size</key><integer size=\"64\" ID=\"7\">{:#x}</integer></dict>",
            uuid(&GROUP_ID), uuid(&FAMILY_ID), uuid(&VOLUME_ID), self.contents.len()
        )
    }

    pub fn build(&self) -> Partition {
        assert!(self.contents.len().is_multiple_of(BLOCK) && self.log.is_multiple_of(PART));
        let blocks = self.contents.len() / BLOCK;
        let mut pieces = self.pieces.clone();
        if pieces.is_empty() {
            pieces.push((0, blocks));
        }
        assert_eq!(pieces.iter().map(|p| p.1).sum::<usize>(), blocks);
        let log_at = [1 + 2 * LABEL_BLOCKS, 1 + 2 * LABEL_BLOCKS + self.log * LARGE / BLOCK];
        let mut at = log_at[1] + self.log * LARGE / BLOCK;
        let data_at = at;
        let mut places = Vec::new();
        for (first, len) in pieces {
            places.push((first, at, len));
            // The space between them belongs to nobody.
            at += len + 3;
        }
        let labels_at = [1, 1 + LABEL_BLOCKS, at, at + LABEL_BLOCKS];
        let total = at + 2 * LABEL_BLOCKS + 1;

        let mark = (self.in_use as u64) << 22;
        let base = if self.with_base { data_at } else { 0 };
        let mut sorted = places.clone();
        sorted.sort();
        let entry = |&(first, from, len): &(usize, usize, usize)| numbers(&[0, first as u64, len as u64 | mark << 32, 0, (from - base) as u64]);
        let owner = |from: usize, len: usize, owner: i64, copy: u64, first: usize| {
            numbers(&[from as u64, len as u64, owner as u64, copy, 0, first as u64])
        };
        let mut owners = vec![owner(0, 1, -4, 0, 0)];
        owners.extend(labels_at.iter().zip(0..).map(|(&at, i)| owner(at, LABEL_BLOCKS, -5, i, 0)));
        owners.extend(log_at.iter().zip(0..).map(|(&at, i)| owner(at, self.log * LARGE / BLOCK, -3, i, 0)));
        owners.extend(places.iter().map(|&(first, from, len)| owner(from, len, FAMILY as i64, 0, first)));
        owners.push(owner(total - 1, 1, -4, 1, 0));

        let mut log = Log::new(self.log);
        log.change(&[(2, list(&[])), (OWNERS, list(&owners[..5]))], true);
        for _ in 0..3 {
            log.change(&[], true);
        }
        let mut objects = vec![(2, list(&[numbers(&[FAMILY, 0])])), (OWNERS, list(&owners)), (PIECES, list(&sorted.iter().map(entry).collect::<Vec<_>>()))];
        objects.push((9, numbers(&[1])));
        objects.extend(family_objects(&self.family()));
        objects.push((VOLUME, volume_object(&self.volume(), self.with_base)));
        objects.extend([(12, vec![1]), (13, vec![])]);
        if self.with_base {
            objects.push((BASE, list(&[numbers(&[(at - data_at) as u64, data_at as u64])])));
        }
        log.change(&objects, true);
        // Opening a volume leads to a small change without a new label.
        log.change(&[(VOLUME, volume_object(&self.volume().replace(">0x2<", ">0x3<"), self.with_base))], false);
        let key_file = self.keys_in_file.then(|| self.key_file());
        Partition { log, key: self.key(), contents: self.contents.to_vec(), places, labels_at, log_at, total, key_file }
    }

    /// The file with the keys, for the helper partition of a startup disk.
    fn key_file(&self) -> Vec<u8> {
        let head = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
            <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n";
        let mut data = format!("{head}<plist version=\"1.0\">\n<dict>\n{}</dict>\n</plist>\n", self.context(false)).into_bytes();
        let (key, len) = ([log_key(), [0; 16]].concat().try_into().unwrap(), data.len());
        encrypt(&key, 0, len, &mut data);
        data
    }
}

/// The helper partition of a startup disk. A Mac uses the folders P, R and S in turn.
pub fn boot(key_file: &[u8], folder: &str) -> Vec<u8> {
    let (dev, fs) = mount(image("tiny"), true);
    let mut path = format!("\\com.apple.boot.{folder}");
    fs.mkdir(&path);
    for name in ["System", "Library", "Caches", "com.apple.corestorage"] {
        path += &format!("\\{name}");
        fs.mkdir(&path);
    }
    fs.put(&format!("{path}\\EncryptedRoot.plist.wipekey"), key_file);
    fs.unmount().unwrap();
    dev.snapshot()
}

/// The objects for the list with the keys. If it is long, it is compressed and has several parts.
pub fn family_objects(text: &str) -> Vec<(u64, Vec<u8>)> {
    let mut head = vec![0u8; 944 - 64];
    let mut data = format!("{text}\0").into_bytes();
    let full = data.len();
    if data.len() > 7000 {
        data = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
    }
    let first = data.len().min(7000);
    let rest: Vec<&[u8]> = data[first..].chunks(8000).collect();
    put!(head, 0 => 1u64, 8 => 1u64, 16 => 13u64, 24 => 12u64, 32 => if rest.is_empty() { 0 } else { MORE },
        40 => data.len() as u32, 44 => full as u32, 48 => 944u32, 52 => first as u32, 60 => 32u16);
    let mut objects = vec![(FAMILY, [&head, &data[..first]].concat())];
    for (i, part) in rest.iter().enumerate() {
        let next = if i + 1 < rest.len() { MORE + i as u64 + 1 } else { 0 };
        objects.push((MORE + i as u64, [&numbers(&[next, part.len() as u64]), *part].concat()));
    }
    objects
}

pub fn volume_object(text: &str, with_base: bool) -> Vec<u8> {
    let text = format!("{text}\0");
    let mut head = numbers(&[FAMILY, PIECES, 0, 0, 9, if with_base { BASE } else { 0 }, 0]);
    head.resize(184 - 64, 0);
    put!(head, 56 => text.len() as u32, 60 => text.len() as u32, 64 => 184u32, 68 => text.len() as u32);
    [&head, text.as_bytes()].concat()
}

/// A partition with CoreStorage. The log can be changed before it is written down.
pub struct Partition {
    pub log: Log,
    pub key: Option<[u8; 32]>,
    contents: Vec<u8>,
    /// First block in the volume, first block on the partition, and number of blocks.
    pub places: Vec<(usize, usize, usize)>,
    pub labels_at: [usize; 4],
    pub log_at: [usize; 2],
    /// Number of blocks.
    pub total: usize,
    pub key_file: Option<Vec<u8>>,
}

impl Partition {
    pub fn bytes(&self) -> Vec<u8> {
        // Nobody clears a drive before it is encrypted.
        let mut out = Rng(8).bytes(self.total * BLOCK);
        out[self.labels_at[0] * BLOCK..self.places[0].1 * BLOCK].fill(0);
        let mut h = vec![0u8; 512];
        put!(h, 8 => 1u16, 10 => 0x10u16, 12 => 0x0205_3201u32, 16 => 1u64, 48 => 512u32, 64 => (self.total * BLOCK) as u64,
            90 => 1u32, 94 => 4u16, 96 => BLOCK as u32, 100 => (LABEL_BLOCKS * BLOCK) as u32, 168 => 16u32, 172 => 2u32);
        h[88..90].copy_from_slice(b"CS");
        h[104..136].copy_from_slice(&numbers(&self.labels_at.map(|b| b as u64)));
        h[176..192].copy_from_slice(&log_key());
        h[304..320].copy_from_slice(&PARTITION_ID);
        h[320..336].copy_from_slice(&GROUP_ID);
        seal(&mut h);
        let end = out.len();
        out[..512].copy_from_slice(&h);
        out[end - 512..].copy_from_slice(&h);
        for (at, (change, start)) in self.labels_at.into_iter().zip(self.log.labels) {
            let place = &mut out[at * BLOCK..][..2 * LARGE];
            place.fill(0);
            if change > 0 {
                place.copy_from_slice(&self.label(change, start));
            }
        }
        for no in (0..self.log.blocks.len()).filter(|&no| !self.log.blocks[no].is_empty()) {
            self.write_log(&mut out, no);
        }
        let mut contents = self.contents.clone();
        if let Some(key) = &self.key {
            encrypt(key, 0, 512, &mut contents);
        }
        for &(first, from, len) in &self.places {
            out[from * BLOCK..][..len * BLOCK].copy_from_slice(&contents[first * BLOCK..][..len * BLOCK]);
        }
        out
    }

    /// Writes a block of the log to both of its places.
    pub fn write_log(&self, partition: &mut [u8], no: usize) {
        let data = self.log.encrypted(no);
        for at in self.log_at {
            partition[at * BLOCK + no * LARGE..][..LARGE].copy_from_slice(&data);
        }
    }

    fn label(&self, change: u64, start: u64) -> Vec<u8> {
        let text = format!(
            "<dict><key>com.apple.corestorage.label.sequence</key><integer size=\"32\">0x1</integer><key>com.apple.corestorage.lvg.uuid</key>\
            <string>{}</string><key>com.apple.corestorage.lvg.name</key><string>Gruppe</string>\
            <key>com.apple.corestorage.lvg.physicalVolumes</key><array><string>{}</string></array></dict>\0",
            uuid(&GROUP_ID), uuid(&PARTITION_ID)
        );
        let mut data = vec![0u8; 216];
        put!(data, 0 => (LABEL_BLOCKS * BLOCK) as u32, 4 => 3u32, 156 => LARGE as u32, 160 => LARGE as u32 + 48,
            164 => text.len() as u32, 168 => text.len() as u32, 176 => self.total as u64, 184 => 10u64, 192 => change, 208 => start);
        let size = self.log.blocks.len() * LARGE / BLOCK;
        let mut group = numbers(&[0, size as u64, 0, 2, self.log_at[0] as u64, self.log_at[1] as u64]);
        group.extend(text.bytes());
        group.resize(LARGE, 0);
        [block(0x11, change, 0, 0, &data), group].concat()
    }

    /// The contents of the volume on a partition that was made here and may have been changed since.
    pub fn open(&self, partition: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; self.contents.len()];
        for &(first, from, len) in &self.places {
            out[first * BLOCK..][..len * BLOCK].copy_from_slice(&partition[from * BLOCK..][..len * BLOCK]);
        }
        if let Some(key) = &self.key {
            decrypt(key, 0, 512, &mut out);
        }
        out
    }

    /// Whether everything except the contents of the volume is still the same.
    pub fn is_untouched(&self, partition: &[u8]) -> bool {
        let (mut now, mut before) = (partition.to_vec(), self.bytes());
        for &(_, from, len) in &self.places {
            now[from * BLOCK..][..len * BLOCK].fill(0);
            before[from * BLOCK..][..len * BLOCK].fill(0);
        }
        now == before
    }
}
