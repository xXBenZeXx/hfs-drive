//! Puts disks into images, in all the ways a Mac knows.

use super::Rng;
use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use des::TdesEde3;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use std::io::Write;
use std::path::Path;

// ---- floppy disks (DiskCopy 4.2) ----

/// Copies a floppy disk like Apple's program from before .dmg. The Lisa has 12 more bytes for each sector, others have none.
pub fn diskcopy(disk: &[u8], tags: &[u8]) -> Vec<u8> {
    let sum = |b: &[u8]| b.chunks(2).fold(0u32, |sum, w| (sum.wrapping_add(u32::from(w[0]) << 8 | u32::from(w[1]))).rotate_right(1));
    let mut out = vec![0; 64];
    out[..9].copy_from_slice(b"\x08Diskette");
    // The first tag is not part of the checksum, because an earlier version of the program had forgotten it.
    for n in [disk.len() as u32, tags.len() as u32, sum(disk), sum(tags.get(12..).unwrap_or_default())] {
        out.extend(n.to_be_bytes());
    }
    // Both sides, for a Mac.
    out.extend([1, 0x22, 1, 0]);
    [&out, disk, tags].concat()
}

// ---- compressed images (.dmg) ----

/// How a piece of the disk is stored.
#[derive(Clone, Copy, Debug)]
pub enum Pack {
    Plain,
    Adc,
    Zlib,
    Bzip2,
    Lzfse,
    Xz,
}

pub const ALL: [Pack; 6] = [Pack::Plain, Pack::Adc, Pack::Zlib, Pack::Bzip2, Pack::Lzfse, Pack::Xz];

impl Pack {
    fn number(self) -> u32 {
        match self {
            Pack::Plain => 1,
            Pack::Adc => 0x8000_0004,
            Pack::Zlib => 0x8000_0005,
            Pack::Bzip2 => 0x8000_0006,
            Pack::Lzfse => 0x8000_0007,
            Pack::Xz => 0x8000_0008,
        }
    }
    fn pack(self, data: &[u8]) -> Vec<u8> {
        match self {
            Pack::Plain => data.to_vec(),
            Pack::Adc => adc(data),
            Pack::Zlib => miniz_oxide::deflate::compress_to_vec_zlib(data, 6),
            Pack::Bzip2 => {
                let mut w = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
                w.write_all(data).unwrap();
                w.finish().unwrap()
            }
            Pack::Lzfse => {
                let mut out = Vec::new();
                lzfse_rust::encode_bytes(data, &mut out).unwrap();
                out
            }
            Pack::Xz => {
                let mut w = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
                w.write_all(data).unwrap();
                w.finish().unwrap()
            }
        }
    }
}

/// Uses all three forms: bytes as they are, and short and long repetitions of earlier ones.
fn adc(data: &[u8]) -> Vec<u8> {
    let (mut out, mut plain, mut at) = (Vec::new(), Vec::new(), 0);
    let flush = |plain: &mut Vec<u8>, out: &mut Vec<u8>| {
        for part in plain.chunks(128) {
            out.push(0x7F + part.len() as u8);
            out.extend(part);
        }
        plain.clear();
    };
    while at < data.len() {
        let same = |back: usize| data[at..].iter().zip(&data[at - back..]).take(67).take_while(|(a, b)| a == b).count();
        let best = [1, 2, 4, 512, 1024, 4096, 40_000].into_iter().filter(|&back| back <= at).max_by_key(|&back| same(back));
        match best.map(|back| (back, same(back))) {
            Some((back, len @ 3..=18)) if back <= 1024 => {
                flush(&mut plain, &mut out);
                out.extend([(len as u8 - 3) << 2 | ((back - 1) >> 8) as u8, (back - 1) as u8]);
                at += len;
            }
            Some((back, len @ 4..)) => {
                flush(&mut plain, &mut out);
                out.extend([0x40 | (len as u8 - 4), ((back - 1) >> 8) as u8, (back - 1) as u8]);
                at += len;
            }
            _ => {
                plain.push(data[at]);
                at += 1;
            }
        }
    }
    flush(&mut plain, &mut out);
    out
}

/// Where the lists of the pieces are written down.
#[derive(Clone, Copy, PartialEq)]
pub enum Lists {
    Modern,
    /// In a resource fork, like before Mac OS X.
    Old,
}

/// Makes a compressed image. The kinds of pieces take turns. Pieces that hold only zeros are left out.
pub fn udif(disk: &[u8], piece: usize, packs: &[Pack], lists: Lists) -> Vec<u8> {
    let (mut data, mut tables) = (Vec::new(), Vec::new());
    let mut packs = packs.iter().cycle();
    // One list for each partition. The second one counts from its own place, like the program that
    // cuts images into several files does it.
    let middle = (disk.len() / 2).next_multiple_of(512);
    for (first, part) in [(0, &disk[..middle]), (middle, &disk[middle..])] {
        let (base, mut entries, mut count) = (data.len(), Vec::new(), 0u32);
        let mut entry = |kind: u32, at: usize, len: usize, place: usize, stored: usize| {
            entries.extend(kind.to_be_bytes());
            entries.extend([0; 4]);
            for n in [at / 512, len / 512, place, stored] {
                entries.extend((n as u64).to_be_bytes());
            }
            count += 1;
        };
        for (i, bytes) in part.chunks(piece).enumerate() {
            if bytes.iter().all(|&b| b == 0) {
                entry([0, 2][i % 2], i * piece, bytes.len(), data.len() - base, 0);
                continue;
            }
            let pack = packs.next().unwrap();
            let packed = pack.pack(bytes);
            entry(pack.number(), i * piece, bytes.len(), data.len() - base, packed.len());
            data.extend(packed);
            if i == 0 {
                entry(0x7FFF_FFFE, 0, 0, 0, 0);
            }
        }
        entry(0xFFFF_FFFF, part.len(), 0, data.len() - base, 0);
        let mut table = b"mish\0\0\0\x01".to_vec();
        for n in [first / 512, part.len() / 512, base] {
            table.extend((n as u64).to_be_bytes());
        }
        table.resize(200, 0);
        table.extend(count.to_be_bytes());
        table.extend(entries);
        tables.push(table);
    }
    let mut trailer = b"koly\0\0\0\x04\0\0\x02\0\0\0\0\x01".to_vec();
    let mut place = |at: usize, start: usize, len: usize| {
        trailer.resize(512, 0);
        trailer[at..at + 8].copy_from_slice(&(start as u64).to_be_bytes());
        trailer[at + 8..at + 16].copy_from_slice(&(len as u64).to_be_bytes());
    };
    place(24, 0, data.len());
    let list = if lists == Lists::Modern { modern(&tables) } else { old(&tables) };
    place(if lists == Lists::Modern { 216 } else { 40 }, data.len(), list.len());
    trailer[492..500].copy_from_slice(&(disk.len() as u64 / 512).to_be_bytes());
    [data, list, trailer].concat()
}

/// A plain image with nothing but the trailer around it.
pub fn stub(disk: &[u8]) -> Vec<u8> {
    let mut trailer = b"koly\0\0\0\x04\0\0\x02\0\0\0\0\x01".to_vec();
    trailer.resize(512, 0);
    trailer[32..40].copy_from_slice(&(disk.len() as u64).to_be_bytes());
    [disk, &trailer].concat()
}

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for (i, part) in data.chunks(3).enumerate() {
        if i % 13 == 0 {
            out.push_str("\n\t\t\t\t");
        }
        let bits = part.iter().fold(0, |b, &v| b << 8 | u32::from(v)) << (24 - part.len() * 8);
        (0..4).for_each(|k| out.push(if k <= part.len() { LETTERS[(bits >> (18 - k * 6)) as usize & 63] as char } else { '=' }));
    }
    out
}

fn modern(tables: &[Vec<u8>]) -> Vec<u8> {
    let entry = |t: &Vec<u8>| {
        format!(
            "\t\t\t<dict>\n\t\t\t\t<key>Attributes</key>\n\t\t\t\t<string>0x0050</string>\n\t\t\t\t<key>Data</key>\n\t\t\t\t<data>{}\n\t\t\t\t</data>\n\t\t\t\t\
             <key>ID</key>\n\t\t\t\t<string>-1</string>\n\t\t\t\t<key>Name</key>\n\t\t\t\t<string>disk image (Apple_HFS : 1)</string>\n\t\t\t</dict>\n",
            base64(t)
        )
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\t<key>resource-fork</key>\n\t<dict>\n\t\t<key>blkx</key>\n\t\t<array>\n{}\t\t</array>\n\
         \t\t<key>plst</key>\n\t\t<array/>\n\t</dict>\n</dict>\n</plist>\n",
        tables.iter().map(entry).collect::<String>()
    )
    .into_bytes()
}

fn old(tables: &[Vec<u8>]) -> Vec<u8> {
    let long = |n: usize| (n as u32).to_be_bytes();
    let short = |n: usize| (n as u16).to_be_bytes();
    // Another type comes first, so that the right one has to be found.
    let resources: Vec<&[u8]> = [&b"other"[..]].into_iter().chain(tables.iter().map(|t| &t[..])).collect();
    let (mut data, mut places) = (Vec::new(), Vec::new());
    for r in &resources {
        places.push(data.len());
        data.extend(long(r.len()));
        data.extend(*r);
    }
    let mut directory = vec![0u8; 24];
    directory.extend([short(28), short(0)].concat());
    directory.extend([&short(1)[..], b"plst", &short(0), &short(18), b"blkx", &short(tables.len() - 1), &short(18 + 12)].concat());
    for (i, p) in places.iter().enumerate() {
        directory.extend([&short(i)[..], &[0xFF, 0xFF], &long(*p | 0x50 << 24), &[0; 4]].concat());
    }
    let mut out = [long(256), long(256 + data.len()), long(data.len()), long(directory.len())].concat();
    out.resize(256, 0);
    [out, data, directory].concat()
}

// ---- only what was written so far ----

fn is_empty(band: &[u8]) -> bool {
    band.iter().all(|&b| b == 0)
}

/// One file (.sparseimage). Its bands are in any order.
pub fn sparse_image(disk: &[u8], band: usize) -> Vec<u8> {
    let mut bands: Vec<(usize, &[u8])> = disk.chunks(band).enumerate().filter(|(_, b)| !is_empty(b)).collect();
    let mut rng = Rng(5);
    (1..bands.len()).rev().for_each(|i| bands.swap(i, rng.below(i + 1)));
    let (first, others) = bands.split_at(bands.len().min(1008));
    let mut out = Vec::new();
    for (page, bands) in std::iter::once(first).chain(others.chunks(1010)).enumerate() {
        let mut p = b"sprs\0\0\0\x03".to_vec();
        let last = page == others.len().div_ceil(1010);
        let next = if last { 0 } else { (out.len() + 4096 + bands.len() * band) as u64 };
        if page == 0 {
            let sectors = disk.len() as u64 / 512;
            p.extend([(band / 512) as u32, 1, sectors as u32].map(u32::to_be_bytes).concat());
            p.extend([next, sectors].map(u64::to_be_bytes).concat());
            p.resize(64, 0);
        } else {
            p[4..8].copy_from_slice(&(page as u32 - 1).to_be_bytes());
            p.extend([0; 4]);
            p.extend(next.to_be_bytes());
            p.resize(56, 0);
        }
        p.extend(bands.iter().flat_map(|(number, _)| (*number as u32 + 1).to_be_bytes()));
        p.resize(4096, 0);
        out.extend(p);
        for (_, data) in bands {
            out.extend(*data);
            // The last band of the disk can be shorter than the others.
            out.resize(out.len() + band - data.len(), 0);
        }
    }
    out
}

pub fn info(size: usize, band: usize, version: u32) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\t<key>CFBundleInfoDictionaryVersion</key>\n\t<string>6.0</string>\n\t<key>band-size</key>\n\t<integer>{band}</integer>\n\
         \t<key>bundle-backingstore-version</key>\n\t<integer>{version}</integer>\n\t<key>diskimage-bundle-type</key>\n\
         \t<string>com.apple.diskimage.sparsebundle</string>\n\t<key>size</key>\n\t<integer>{size}</integer>\n</dict>\n</plist>\n"
    )
}

/// A folder (.sparsebundle, .backupbundle), the way newer Macs make it.
pub fn bundle(folder: &Path, disk: &[u8], band: usize, lock: Option<&Lock>) {
    for sub in ["bands", "mapped"] {
        std::fs::create_dir_all(folder.join(sub)).unwrap();
    }
    let put = |name: &str, data: &[u8]| std::fs::write(folder.join(name), data).unwrap();
    for name in ["Info.plist", "Info.bckup"] {
        put(name, info(disk.len(), band, 2).as_bytes());
    }
    put("lock", b"");
    put("token", &lock.map_or(Vec::new(), |l| l.header(0)));
    for (i, data) in disk.chunks(band).enumerate().filter(|(_, b)| !is_empty(b)) {
        // Files end where the last bytes were written.
        let end = data.iter().rposition(|&b| b != 0).unwrap() + 1;
        let mut data = data[..end.next_multiple_of(512).min(data.len())].to_vec();
        if let Some(l) = lock {
            l.close(&mut data);
        }
        put(&format!("bands/{i:x}"), &data);
        // One bit for every block in use.
        put(&format!("mapped/{i:x}"), &vec![0xFF; band / 4096 / 8 + 1]);
    }
}

// ---- encryption ----

/// How an image is encrypted.
pub struct Lock {
    pub passwords: Vec<&'static str>,
    /// Bytes of the key for the contents, 16 or 32.
    pub key_len: usize,
    /// The way in which Macs before macOS 11 encrypted the key.
    pub old: bool,
    pub rounds: u32,
}

const UNIT: usize = 512;
const START: usize = 122_368;

impl Lock {
    pub fn with(password: &'static str) -> Lock {
        Lock { passwords: vec![password], key_len: 16, old: false, rounds: 100 }
    }

    fn keys(&self) -> (Vec<u8>, Vec<u8>) {
        let mut rng = Rng(4711);
        (rng.bytes(self.key_len), rng.bytes(20))
    }

    /// Everything in front of the contents. `len` is their size.
    pub fn header(&self, len: usize) -> Vec<u8> {
        let mut h = b"encrcdsa".to_vec();
        h.extend([2, 16, 5, 0x8000_0001, self.key_len as u32 * 8, 91, 160].map(u32::to_be_bytes).concat());
        h.extend(Rng(1).bytes(16));
        h.extend((UNIT as u32).to_be_bytes());
        h.extend([len as u64, START as u64].map(u64::to_be_bytes).concat());
        let count = self.passwords.len() + 1;
        h.extend((count as u32).to_be_bytes());
        // The first key belongs to a certificate.
        let place = |i: usize| (76 + count * 20 + i * 616) as u64;
        for i in 0..count {
            h.extend(if i == 0 { 2u32 } else { 1 }.to_be_bytes());
            h.extend([place(i), 616].map(u64::to_be_bytes).concat());
        }
        h.extend(Rng(2).bytes(616));
        self.passwords.iter().enumerate().for_each(|(i, p)| h.extend(self.entry(p, i as u64)));
        h.resize(START, 0);
        h
    }

    fn entry(&self, password: &str, i: u64) -> Vec<u8> {
        let (salt, start) = (Rng(10 + i).bytes(20), Rng(20 + i).bytes(8));
        let mut with = [0u8; 24];
        pbkdf2::pbkdf2_hmac::<Sha1>(password.as_bytes(), &salt, self.rounds, &mut with);
        let (contents, marks) = self.keys();
        let mut keys = [&contents[..], &marks, b"CKIE\0"].concat();
        let (method, block) = if self.old { (17, 8) } else { (0x8000_0001u32, 16) };
        let extra = block - keys.len() % block;
        keys.resize(keys.len() + extra, extra as u8);
        if self.old {
            chain(&TdesEde3::new_from_slice(&with).unwrap(), &start, &mut keys);
        } else {
            chain(&Aes192::new_from_slice(&with).unwrap(), &[&start[..], &[0; 8]].concat(), &mut keys);
        }
        let mut b = [&103u32.to_be_bytes()[..], &u64::from(self.rounds).to_be_bytes(), &20u32.to_be_bytes(), &salt].concat();
        b.resize(48, 0);
        b.extend([&8u32.to_be_bytes()[..], &start].concat());
        b.resize(84, 0);
        b.extend([192, method, 7, 6, keys.len() as u32].map(u32::to_be_bytes).concat());
        b.extend(keys);
        b.resize(616, 0);
        b
    }

    /// Encrypts contents that start at the first unit.
    pub fn close(&self, data: &mut [u8]) {
        let (contents, marks) = self.keys();
        let marks = Hmac::<Sha1>::new_from_slice(&marks).unwrap();
        for (i, unit) in data.chunks_exact_mut(UNIT).enumerate() {
            let mark = marks.clone().chain_update((i as u32).to_be_bytes()).finalize().into_bytes();
            match self.key_len {
                16 => chain(&Aes128::new_from_slice(&contents).unwrap(), &mark[..16], unit),
                _ => chain(&Aes256::new_from_slice(&contents).unwrap(), &mark[..16], unit),
            }
        }
    }

    /// A whole file.
    pub fn file(&self, contents: &[u8]) -> Vec<u8> {
        let mut data = contents.to_vec();
        data.resize(data.len().next_multiple_of(UNIT), 0);
        self.close(&mut data);
        [self.header(contents.len()), data].concat()
    }
}

/// Encrypts blocks so that each of them depends on the one before.
fn chain<C: BlockCipherEncrypt>(cipher: &C, start: &[u8], data: &mut [u8]) {
    let mut before = start.to_vec();
    for part in data.chunks_exact_mut(start.len()) {
        part.iter_mut().zip(&before).for_each(|(p, b)| *p ^= b);
        let mut block = Array::try_from(&*part).unwrap();
        cipher.encrypt_block(&mut block);
        part.copy_from_slice(&block);
        before.copy_from_slice(part);
    }
}
