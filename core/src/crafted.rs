//! Tests with things only a Mac creates: links, compressed files, Time Machine folders.
//! They are put together by hand here, and Apple's checker confirms that they are valid.

#[path = "../tests/support/mod.rs"]
mod support;

use crate::btree::{AttrKey, ForkMap};
use crate::bytes::*;
use crate::format::*;
use crate::fs::{Basics, FileSystem};
use crate::volume::{Item, Volume};
use crate::{Error, Result, decmpfs};
use support::*;

struct Builder {
    vol: Volume,
    dev: std::sync::Arc<MemDevice>,
}

impl Builder {
    fn new(name: &str) -> Self {
        let dev = MemDevice::new(image(name));
        Builder { vol: Volume::open(dev.clone(), true).unwrap(), dev }
    }
    fn folder(&mut self, parent: u32, name: &str) -> u32 {
        self.vol.create(parent, &w(name), true).unwrap().rec.id()
    }
    fn fork(&mut self, id: u32, kind: ForkKind, data: &[u8]) {
        let mut map = ForkMap::default();
        let blocks = data.len().div_ceil(self.vol.block_size() as usize) as u32;
        self.vol.resize(id, kind, &mut map, blocks).unwrap();
        for (i, chunk) in data.chunks(self.vol.block_size() as usize).enumerate() {
            use crate::device::BlockDevice;
            let at = u64::from(map.find(i as u32).unwrap().0) * u64::from(self.vol.block_size());
            self.dev.write_at(at, chunk).unwrap();
            self.vol.cache.written_directly(at, chunk);
        }
        map.size = data.len() as u64;
        self.vol.edit(id, |r| r.set_fork(kind, &map.to_fork_data())).unwrap();
    }
    fn file(&mut self, parent: u32, name: &str, data: &[u8]) -> u32 {
        let id = self.vol.create(parent, &w(name), false).unwrap().rec.id();
        self.fork(id, ForkKind::Data, data);
        id
    }
    fn attribute(&mut self, id: u32, name: &str, value: &[u8]) {
        let mut rec = vec![0u8; 16];
        put_be32(&mut rec, 0, 0x10);
        put_be32(&mut rec, 12, value.len() as u32);
        rec.extend(value);
        self.raw_attribute(id, name, 0, &rec);
    }
    fn raw_attribute(&mut self, id: u32, name: &str, at: u32, rec: &[u8]) {
        self.vol.edit(id, |r| r.set_flags(r.flags() | FLAG_HAS_ATTRIBUTES)).unwrap();
        let key = AttrKey { at, ..AttrKey::new(id, name) };
        self.vol.attributes.as_mut().unwrap().insert(&mut self.vol.cache, &key, rec).unwrap();
        self.vol.vh_changed = true;
    }
    fn symlink(&mut self, parent: u32, name: &str, target: &str) {
        let id = self.file(parent, name, target.as_bytes());
        self.vol
            .edit(id, |r| {
                r.set_mode(MODE_SYMLINK | 0o755);
                r.set_finder_type(TYPE_SYMLINK, CREATOR_SYMLINK);
            })
            .unwrap();
    }
    fn compressed(&mut self, parent: u32, name: &str, method: u32, data: &[u8]) {
        const CHUNK: usize = 65536;
        let id = self.vol.create(parent, &w(name), false).unwrap().rec.id();
        let mut head = b"fpmc".to_vec();
        head.extend(method.to_le_bytes());
        head.extend((data.len() as u64).to_le_bytes());
        let pack = |d: &[u8]| -> Vec<u8> {
            match method {
                3 | 4 => miniz_oxide::deflate::compress_to_vec_zlib(d, 6),
                11 | 12 => {
                    let mut out = Vec::new();
                    lzfse_rust::encode_bytes(d, &mut out).unwrap();
                    out
                }
                _ => [&[0x06], d].concat(),
            }
        };
        let chunks: Vec<Vec<u8>> = data.chunks(CHUNK).map(pack).collect();
        match method {
            3 | 7 | 11 => head.extend(&chunks[0]),
            4 => {
                let table = 4 + chunks.len() * 8;
                let mut body = (chunks.len() as u32).to_le_bytes().to_vec();
                let mut at = table;
                for c in &chunks {
                    body.extend((at as u32).to_le_bytes());
                    body.extend((c.len() as u32).to_le_bytes());
                    at += c.len();
                }
                body.extend(chunks.concat());
                let mut fork = vec![0u8; 256];
                put_be32(&mut fork, 0, 256);
                put_be32(&mut fork, 4, 256 + 4 + body.len() as u32);
                put_be32(&mut fork, 8, 4 + body.len() as u32);
                put_be32(&mut fork, 12, 50);
                fork.extend((body.len() as u32).to_be_bytes());
                fork.extend(body);
                fork.extend([0; 50]);
                self.fork(id, ForkKind::Resource, &fork);
            }
            _ => {
                let mut at = (chunks.len() as u32 + 1) * 4;
                let mut fork = at.to_le_bytes().to_vec();
                for c in &chunks {
                    at += c.len() as u32;
                    fork.extend(at.to_le_bytes());
                }
                fork.extend(chunks.concat());
                self.fork(id, ForkKind::Resource, &fork);
            }
        }
        self.attribute(id, decmpfs::ATTRIBUTE, &head);
        self.vol.edit(id, |r| r.set_owner_flags(BSD_COMPRESSED)).unwrap();
    }
    /// Several names for the same contents, linked with each other like macOS does it.
    fn hard_links(&mut self, private: u32, data: &[u8], names: &[(u32, &str)]) -> u32 {
        let id = self.file(private, "temp", data);
        self.vol.rename((private, &w("temp")), (private, &w(&format!("iNode{id}"))), false).unwrap();
        let date = self.vol.header().create_date();
        let links: Vec<u32> = names.iter().map(|(p, n)| self.vol.create(*p, &w(n), false).unwrap().rec.id()).collect();
        for (i, &link) in links.iter().enumerate() {
            let prev = if i == 0 { 0 } else { links[i - 1] };
            let next = links.get(i + 1).copied().unwrap_or(0);
            self.vol
                .edit(link, |r| {
                    r.set_finder_type(TYPE_HARD_LINK, CREATOR_HARD_LINK);
                    r.set_flags(r.flags() | FLAG_HAS_LINK_CHAIN);
                    r.set_special(id);
                    r.set_link_prev(prev);
                    r.set_link_next(next);
                    r.set_create_date(date);
                })
                .unwrap();
        }
        self.vol
            .edit(id, |r| {
                r.set_flags(r.flags() | FLAG_HAS_LINK_CHAIN);
                r.set_special(links.len() as u32);
                r.set_link_first(links[0]);
            })
            .unwrap();
        id
    }
    fn finish(mut self) -> Vec<u8> {
        self.vol.close_cleanly().unwrap();
        self.dev.snapshot()
    }
}

fn text(len: usize) -> Vec<u8> {
    (0..len).map(|i| b"Lorem ipsum dolor sit amet, "[i % 28] ^ (i / 9000) as u8).collect()
}

/// A volume with everything special on it.
fn special(name: &str) -> Vec<u8> {
    let mut b = Builder::new(name);
    let private = b.folder(ID_ROOT, PRIVATE_FILES);
    b.vol.edit(private, |r| r.set_finder_flags(FINDER_INVISIBLE)).unwrap();
    let docs = b.folder(ID_ROOT, "Dokumente");
    let deep = b.folder(docs, "tief");

    b.hard_links(private, &text(70_000), &[(docs, "Link A"), (docs, "Link B"), (deep, "Link C")]);
    b.hard_links(private, b"allein", &[(ID_ROOT, "einzelner Link")]);

    b.file(docs, "Ziel.txt", b"Inhalt des Ziels");
    b.file(docs, "a/b", b"Schraegstrich");
    let label = String::from_utf16(&b.vol.label().unwrap()).unwrap();
    b.symlink(ID_ROOT, "relativ", "Dokumente/Ziel.txt");
    b.symlink(deep, "hoch", "../../Dokumente/./tief/../Ziel.txt");
    b.symlink(ID_ROOT, "absolut", "/Dokumente/Ziel.txt");
    b.symlink(ID_ROOT, "mit Volume", &format!("/Volumes/{label}/Dokumente/Ziel.txt"));
    b.symlink(ID_ROOT, "ueber zwei", "relativ");
    b.symlink(ID_ROOT, "Doppelpunkt", "Dokumente/a:b");
    b.symlink(ID_ROOT, "auf Hardlink", "Dokumente/Link A");
    b.symlink(ID_ROOT, "Ordnerlink", "Dokumente");
    b.symlink(docs, "durch Ordnerlink", "../Ordnerlink/Ziel.txt");
    b.symlink(ID_ROOT, "kaputt", "/usr/bin/nichts");
    b.symlink(ID_ROOT, "Kreis 1", "Kreis 2");
    b.symlink(ID_ROOT, "Kreis 2", "Kreis 1");
    b.symlink(ID_ROOT, "hinaus", "../../../etc/passwd");

    let packed = b.folder(ID_ROOT, "gepackt");
    b.compressed(packed, "zlib klein", 3, &text(3000));
    b.compressed(packed, "zlib", 4, &text(200_000));
    b.compressed(packed, "lzvn roh", 8, &text(100_000));
    b.compressed(packed, "lzfse klein", 11, &text(5000));
    b.compressed(packed, "lzfse", 12, &text(300_000));

    // A classic Mac file with a resource fork, small attributes and one with its own blocks.
    let old = b.file(ID_ROOT, "Klassik", b"Daten");
    b.fork(old, ForkKind::Resource, &text(20_000));
    b.attribute(old, "com.apple.metadata:kMDItemWhereFroms", b"bplist00");
    let e = b.vol.allocate(None, 3, 1).unwrap();
    let mut rec = vec![0u8; 88];
    put_be32(&mut rec, 0, 0x20);
    let size = u64::from(b.vol.block_size()) * 3 - 5;
    let fork = ForkMap { size, clump: 0, blocks: 3, runs: vec![crate::btree::Run { at: 0, start: e.start, count: 3 }] };
    fork.to_fork_data().write(&mut rec[8..]);
    b.raw_attribute(old, "grosses Attribut", 0, &rec);

    // Names Windows cannot show.
    for name in ["Was? \"Ja\"", "Icon\r", "aux.txt", "a？b", "a?b", "Ende."] {
        b.file(ID_ROOT, name, name.as_bytes());
    }
    b.finish()
}

/// Two Time Machine backups that share a folder. Apple's checker for Linux crashes on linked
/// folders, so nobody but this test has confirmed that they are valid.
fn with_backups(name: &str) -> Vec<u8> {
    let mut b = Builder::new(name);
    b.file(ID_ROOT, "Datei", b"x");
    let private_dirs = b.folder(ID_ROOT, PRIVATE_FOLDERS);
    let backups = b.folder(ID_ROOT, "Backups.backupdb");
    let shared = b.folder(private_dirs, "temp");
    b.vol.rename((private_dirs, &w("temp")), (private_dirs, &w(&format!("dir_{shared}"))), false).unwrap();
    b.file(shared, "gesichert.txt", b"im Backup");
    let date = b.vol.header().create_date();
    let days: Vec<u32> = ["Montag", "Dienstag"].iter().map(|n| b.folder(backups, n)).collect();
    let links: Vec<u32> = days.iter().map(|d| b.vol.create(*d, &w("Bilder"), false).unwrap().rec.id()).collect();
    for (i, &link) in links.iter().enumerate() {
        b.vol
            .edit(link, |r| {
                r.set_finder_type(TYPE_FOLDER_ALIAS, CREATOR_FOLDER_ALIAS);
                r.set_finder_flags(0x8000);
                r.set_flags(r.flags() | FLAG_HAS_LINK_CHAIN);
                r.set_special(shared);
                r.set_link_prev(if i == 0 { 0 } else { links[0] });
                r.set_link_next(if i == 0 { links[1] } else { 0 });
                r.set_create_date(date);
            })
            .unwrap();
        b.fork(link, ForkKind::Resource, &[0; 300]);
    }
    b.attribute(shared, "com.apple.system.hfs.firstlink", format!("{}\0", links[0]).as_bytes());
    b.vol
        .edit(shared, |r| {
            r.set_flags(r.flags() | FLAG_HAS_LINK_CHAIN);
            r.set_special(2);
        })
        .unwrap();
    b.finish()
}

/// Makes the image that the tests with a real drive letter use.
#[test]
#[ignore = "only needed after changes to special()"]
fn save_special_image() {
    let data = miniz_oxide::deflate::compress_to_vec_zlib(&special("growing"), 9);
    std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/images/special.z"), data).unwrap();
}

#[test]
fn special_things_are_valid_and_readable() {
    for name in ["growing", "sensitive", "small512"] {
        let data = special(name);
        fsck(name, data.clone());
        let (_, fs) = mount(data, true);
        let content = text(70_000);
        for p in ["\\Dokumente\\Link A", "\\Dokumente\\Link B", "\\Dokumente\\tief\\Link C", "\\auf Hardlink"] {
            assert!(fs.get(p) == content, "{p}");
        }
        assert_eq!(fs.get("\\einzelner Link"), b"allein");
        for p in [
            "\\relativ",
            "\\Dokumente\\tief\\hoch",
            "\\absolut",
            "\\mit Volume",
            "\\ueber zwei",
            "\\Dokumente\\durch Ordnerlink",
        ] {
            assert_eq!(fs.get(p), b"Inhalt des Ziels", "{p}");
        }
        assert_eq!(fs.get("\\Doppelpunkt"), b"Schraegstrich");
        assert_eq!(fs.get("\\Dokumente\\a／b"), b"Schraegstrich");
        // These lead nowhere, so they show their target.
        assert_eq!(fs.get("\\Ordnerlink"), b"Dokumente");
        assert_eq!(fs.get("\\kaputt"), b"/usr/bin/nichts");
        assert_eq!(fs.get("\\Kreis 1"), b"Kreis 2");
        assert_eq!(fs.get("\\hinaus"), b"../../../etc/passwd");

        for (p, len) in
            [("zlib klein", 3000), ("zlib", 200_000), ("lzvn roh", 100_000), ("lzfse klein", 5000), ("lzfse", 300_000)]
        {
            let p = format!("\\gepackt\\{p}");
            assert!(fs.get(&p) == text(len), "{p}");
            let h = fs.at(&p);
            let mut b = [0; 100];
            let n = fs.read(&h, len as u64 - 50, &mut b).unwrap();
            assert_eq!((n, &b[..50]), (50, &text(len)[len - 50..]));
            fs.close(h).unwrap();
        }

        // Internal folders are invisible, special names get look-alikes and stay distinct.
        let names = fs.names("\\");
        assert!(!names.iter().any(|n| n.contains("Private")), "{names:?}");
        for (shown, content) in [
            ("Was？ ＂Ja＂", "Was? \"Ja\""),
            ("Icon␍", "Icon\r"),
            ("ａux.txt", "aux.txt"),
            ("a？b", "a？b"),
            ("a？b⁽2⁾", "a?b"),
            ("Ende．", "Ende."),
        ] {
            assert!(names.iter().any(|n| n == shown), "{shown} not in {names:?}");
            assert_eq!(fs.get(&format!("\\{shown}")), content.as_bytes(), "{shown}");
        }
    }
}

#[test]
fn time_machine_backups_are_read_and_never_changed() {
    let (dev, fs) = mount(with_backups("growing"), true);
    assert_eq!(fs.names("\\"), ["Backups.backupdb", "Datei"]);
    assert_eq!(fs.names("\\Backups.backupdb\\Dienstag\\Bilder"), ["gesichert.txt"]);
    assert_eq!(fs.get("\\Backups.backupdb\\Montag\\Bilder\\gesichert.txt"), b"im Backup");
    let before = dev.snapshot();
    let denied = |r: Result<()>| assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
    denied(fs.delete(&w("\\Backups.backupdb\\Montag\\Bilder")));
    denied(fs.delete(&w("\\Backups.backupdb\\Montag\\Bilder\\gesichert.txt")));
    denied(fs.can_delete(&w("\\Backups.backupdb\\Montag\\Bilder")));
    denied(fs.rename(&w("\\Backups.backupdb\\Montag"), &w("\\Montag"), false));
    denied(fs.rename(&w("\\Datei"), &w("\\Backups.backupdb\\x"), false));
    denied(fs.create(&w("\\Backups.backupdb\\x"), false, &Basics::default()).map(|_| ()));
    let h = fs.at("\\Backups.backupdb\\Montag\\Bilder\\gesichert.txt");
    denied(fs.write(&h, Some(0), b"x", false).map(|_| ()));
    denied(fs.set_size(&h, 0).map(|_| ()));
    denied(fs.set_basics(&h, &Basics::default()).map(|_| ()));
    fs.close(h).unwrap();
    fs.unmount().unwrap();
    assert!(dev.snapshot() == before);
}

#[test]
fn special_things_can_be_changed_safely() {
    let mut images = Vec::new();
    for name in ["growing", "sensitive"] {
        let (dev, fs) = mount(special(name), true);
        // Writing through one name changes the contents of all of them.
        fs.put("\\Dokumente\\Link B", b"neu");
        assert_eq!(fs.get("\\Dokumente\\tief\\Link C"), b"neu");
        fs.put("\\relativ", b"durch den Link");
        assert_eq!(fs.get("\\Dokumente\\Ziel.txt"), b"durch den Link");
        // Deleting a name keeps the contents until the last one is gone.
        fs.rm("\\Dokumente\\Link A");
        fs.mv("\\Dokumente\\Link B", "\\Link B");
        assert_eq!(fs.get("\\Link B"), b"neu");
        assert_eq!(fs.get("\\auf Hardlink"), b"Dokumente/Link A");
        images.push((format!("{name}-links"), { fs.unmount().unwrap(); dev.snapshot() }));
        let free = fs.volume_info().unwrap().free;
        let open = fs.at("\\Dokumente\\tief\\Link C");
        fs.rm("\\Dokumente\\tief\\Link C");
        assert_eq!(fs.info(&open).size, 3);
        fs.rm("\\Link B");
        assert_eq!(fs.read(&open, 0, &mut [0; 5]).unwrap(), 0);
        fs.close(open).unwrap();
        assert!(fs.volume_info().unwrap().free > free);
        fs.rm("\\einzelner Link");
        fs.rm("\\kaputt");

        // A compressed file becomes an ordinary one with the first change.
        let h = fs.at("\\gepackt\\zlib");
        fs.write(&h, Some(100_000), b"mittendrin", false).unwrap();
        fs.close(h).unwrap();
        let mut want = text(200_000);
        want[100_000..100_010].copy_from_slice(b"mittendrin");
        assert!(fs.get("\\gepackt\\zlib") == want);
        fs.put("\\gepackt\\lzfse", b"kurz");
        fs.rm("\\gepackt\\lzfse klein");
        fs.rm("\\Klassik");
        fs.mv("\\Was？ ＂Ja＂", "\\Dokumente\\Was？ ＂Ja＂");
        fs.mv("\\a？b⁽2⁾", "\\Dokumente\\a？b");

        fs.unmount().unwrap();
        images.push((format!("{name}-changed"), dev.snapshot()));

        let mut vol = Volume::open(MemDevice::new(dev.snapshot()), false).unwrap();
        let raw = |vol: &mut Volume, folder: &str| -> Vec<Item> {
            let id = vol.find_text(ID_ROOT, folder).unwrap().unwrap().rec.id();
            vol.children(id).unwrap()
        };
        let names: Vec<String> = raw(&mut vol, "Dokumente").iter().map(|i| s(&i.name)).collect();
        assert!(names.contains(&"Was? \"Ja\"".into()) && names.contains(&"a?b".into()), "{names:?}");
    }
    if let Err(e) = fsck_all(&images) {
        panic!("{e}");
    }
}

/// Walks through everything, as Explorer would, and ignores errors.
fn use_everything(fs: &FileSystem, folder: &str, depth: u32) {
    let Ok((h, _)) = fs.open(&w(&format!("{folder}\\"))) else { return };
    let list = fs.list(&h).unwrap_or_default();
    let _ = fs.close(h);
    for e in list.iter().take(300) {
        let path = format!("{folder}\\{}", s(&e.name));
        if e.info.folder && depth < 12 {
            use_everything(fs, &path, depth + 1);
        } else if let Ok((h, info)) = fs.open(&w(&path)) {
            let mut buf = vec![0; 100_000];
            let _ = fs.read(&h, 0, &mut buf);
            let _ = fs.read(&h, info.size.saturating_sub(1000), &mut buf);
            let _ = fs.close(h);
        }
    }
}

#[test]
fn damaged_volumes_never_cause_a_crash() {
    let start = std::time::Instant::now();
    let jobs: Vec<_> = ["growing", "sensitive", "small512", "tiny"]
        .into_iter()
        .enumerate()
        .map(|(n, name)| {
            std::thread::spawn(move || {
                let good = if name == "tiny" { with_backups(name) } else { special(name) };
                let vol = Volume::open(MemDevice::new(good.clone()), false).unwrap();
                let bs = u64::from(vol.block_size());
                // Places of all metadata: headers, journal, index files, free space map.
                let mut places: Vec<(u64, u64)> = vec![(1024, 162), (1024 + 272, 80)];
                for f in [&vol.catalog.fork, &vol.extents.fork, &vol.attributes.as_ref().unwrap().fork, &vol.bitmap] {
                    // The beginning is where the data is.
                    let r = f.runs[0];
                    places.push((u64::from(r.start) * bs, (u64::from(r.count) * bs).min(40_000)));
                    places.push((u64::from(r.start) * bs, 120));
                }
                if vol.is_journaled() {
                    places.push((u64::from(vol.vh.journal_info_block()) * bs, 1200));
                }
                let mut rng = Rng(4711 + n as u64);
                for round in 0..400 {
                    let mut data = good.clone();
                    for _ in 0..1 + rng.below(6) {
                        let (at, len) = places[rng.below(places.len())];
                        let pos = at as usize + rng.below(len as usize);
                        match rng.below(4) {
                            0 => data[pos] ^= 1 << rng.below(8),
                            1 => data[pos] = rng.next() as u8,
                            2 => data[pos..pos + 4].copy_from_slice(&[0xFF; 4]),
                            _ => {
                                let n = 1 + rng.below(64);
                                let garbage = rng.bytes(n);
                                data[pos..pos + n].copy_from_slice(&garbage);
                            }
                        }
                    }
                    let dev = MemDevice::new(data);
                    let Ok(vol) = Volume::open(dev, round % 2 == 0) else { continue };
                    let fs = FileSystem::new(vol);
                    use_everything(&fs, "", 0);
                    if round % 2 == 0 {
                        for i in 0..30 {
                            let path = w(&format!("\\Dokumente\\neu {i} mit einem recht langen Namen"));
                            if let Ok((h, _)) = fs.create(&path, i % 5 == 0, &Basics::default()) {
                                let _ = fs.write(&h, Some(0), &[1; 30_000], false);
                                let _ = fs.close(h);
                            }
                            if i % 3 == 0 {
                                let _ = fs.delete(&path);
                            }
                        }
                        for p in ["\\Dokumente\\Link A", "\\gepackt\\zlib", "\\Klassik", "\\relativ"] {
                            let _ = fs.delete(&w(p));
                        }
                    }
                    let _ = fs.unmount();
                }
            })
        })
        .collect();
    let failed = jobs.into_iter().map(|j| j.join()).filter(|r| r.is_err()).count();
    assert_eq!(failed, 0);
    assert!(start.elapsed().as_secs() < 120, "something nearly hung");
}
