//! Tests with things only a Mac creates: hard links, copies that share their contents, compressed
//! files, files with holes, links and large attributes. They are put together by hand here.
//!
//! Most of them run a second time with an encrypted volume, see the end.

use super::super::tree::{FIXED as FIXED_SIZES, Node, ROOT as ROOT_NODE};
use super::*;
use crate::any;
use crate::apfs::container::Container;
use crate::apfs::files::FileSystem;
use crate::apfs::shared::{Purpose, Shared};
use crate::crafted::support::blank::*;
use crate::crafted::support::check::{Report, check, check_from_mac};
use crate::crypt::Key;
use crate::crafted::support::*;
use crate::device::BlockDevice;
use crate::fs::Basics;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::Ordering as Atomic;

/// A folder for images that a Mac is going to judge, see `tests/apfs_for_mac.rs`.
fn for_mac() -> Option<std::ffi::OsString> {
    std::env::var_os("APFS_FOR_MAC")
}

fn share(disk: &Arc<Disk>) -> Arc<Shared> {
    Shared::open(Container::watch(disk.clone()).unwrap(), None).unwrap()
}

fn key_of(shared: &Shared, number: usize) -> Option<Key> {
    let is_encrypted = shared.container.volume(number).unwrap().is_encrypted();
    is_encrypted.then(|| shared.container.unlock(number, PASSWORD).unwrap())
}

/// One of the volumes, the way everybody else gets it.
fn volume_of(shared: &Arc<Shared>, number: usize) -> any::FileSystem {
    let fs = FileSystem::open_shared(shared, number, key_of(shared, number).as_ref()).unwrap();
    assert_eq!(fs.refused(), None);
    any::FileSystem::Apfs(fs, None)
}

struct Crafted {
    disk: Arc<Disk>,
    shared: Arc<Shared>,
    fs: any::FileSystem,
    /// Every state that was checked, for another program that knows the format.
    states: Mutex<Vec<(String, u64, Contents)>>,
    /// Something is as only a Mac does it.
    like_a_mac: bool,
}

impl Crafted {
    fn new() -> Crafted {
        // The other program does not accept smaller ones, but for a Mac they should not be large.
        Crafted::with(if for_mac().is_some() { 20_000 } else { 140_000 })
    }

    fn with(blocks: u64) -> Crafted {
        Crafted::open(blank(blocks, &[volume("Mac")]), Mutex::default())
    }

    fn open(disk: Arc<Disk>, states: Mutex<Vec<(String, u64, Contents)>>) -> Crafted {
        let shared = share(&disk);
        Crafted { fs: volume_of(&shared, 0), disk, shared, states, like_a_mac: false }
    }

    fn change<T>(&self, f: impl FnMut(&mut Volume, &mut Writer) -> Result<T>) -> T {
        self.shared.lock().change(0, Purpose::Add, f).unwrap()
    }

    /// Everything has to be in order after every step.
    #[track_caller]
    fn check(&self) -> Report {
        self.fs.flush(None).unwrap();
        let mut states = self.states.lock().unwrap();
        let no = states.len();
        states.push((format!("state-{no}"), self.disk.count(), self.disk.contents()));
        let check = if self.like_a_mac { check_from_mac } else { check };
        check(self.disk.count(), &self.disk.contents()).unwrap_or_else(|e| panic!("state {no}: {e}"))
    }

    /// The end of a test. Another program looks at every state, except for the first ones.
    #[track_caller]
    fn judge(self, skip: usize) {
        let states = self.states.lock().unwrap();
        if for_mac().is_some() && ENCRYPTED.get() != only_encrypted() {
            // It has its turn with the others of its kind.
        } else if let Some(folder) = for_mac() {
            let test = std::thread::current().name().unwrap().rsplit("::").next().unwrap().replace('_', "-");
            for (i, (_, count, contents)) in states.iter().enumerate().filter(|(i, _)| i % 4 == 3 || i + 1 == states.len() || *i == 0) {
                work::save_for_mac(folder.as_ref(), &format!("special-{test}-{i}"), *count, contents);
            }
        } else if let Err(e) = apfsck_all(&states[skip..], false) {
            panic!("{e}");
        }
    }

    /// The names of folders are not known yet if something was changed behind their back.
    fn again(self) -> Crafted {
        self.check();
        Crafted { like_a_mac: self.like_a_mac, ..Crafted::open(self.disk, self.states) }
    }

    fn id(&self, path: &str) -> u64 {
        self.fs.lookup(&w(path)).unwrap().id
    }

    /// Brings contents to the disk the way they have to be there.
    fn store(&self, v: &Volume, block: u64, data: &[u8]) -> Result<()> {
        let mut data = data.to_vec();
        data.resize(data.len().next_multiple_of(SIZE), 0);
        if let Some(vault) = &v.vault {
            vault.encrypt(block, 0, &mut data);
        }
        Ok(self.disk.write_at(block * SIZE as u64, &data)?)
    }

    /// Writes contents that belong to an attribute or a file.
    fn fill(&self, v: &mut Volume, w: &mut Writer, stream: u64, at: u64, data: &[u8]) -> Result<()> {
        let (start, end) = w.space.reserve(None, data.len().div_ceil(SIZE) as u64, crate::apfs::space::For::Contents)?;
        assert!((end - start) as usize * SIZE >= data.len());
        self.store(v, start, data)?;
        v.put_piece(w, stream, Piece { at, block: start, count: end - start }).map(|_| ())
    }

    fn attribute(&self, id: u64, name: &str, data: &[u8], large: bool, extra: u16) {
        self.change(|v, w| {
            let name = zero_ended(name);
            let key = [&key(id, ATTRIBUTE)[..], &(name.len() as u16).to_le_bytes(), &name].concat();
            let content = if large {
                let stream = v.new_id();
                self.fill(v, w, stream, 0, data)?;
                let blocks = data.len().next_multiple_of(SIZE) as u64;
                let key = if v.vault.is_some() { VOLUME_KEY } else { 0 };
                [stream, data.len() as u64, blocks, key, data.len() as u64, 0].map(u64::to_le_bytes).concat()
            } else {
                data.to_vec()
            };
            let head = [(if large { 1 } else { 2 }) | extra, content.len() as u16].map(u16::to_le_bytes).concat();
            v.put(w, &key, &[head, content].concat())
        });
    }

    /// Gives a file a second name, as `ln` does it on a Mac.
    fn second_name(&self, folder: u64, name: &str, new: &str) {
        self.change(|v, w| {
            let mut first = v.entry(folder, name)?;
            let id = first.id();
            let mut names = Vec::new();
            if first.link()?.is_none() {
                names.push((name, first.key.clone()));
            }
            names.push((new, v.name_key(folder, new)));
            for (name, k) in names {
                let link = v.new_id();
                let mut fields = Fields::default();
                fields.set(LINK_FIELD, NOT_COPIED, link.to_le_bytes().to_vec());
                first.value.truncate(18);
                fields.write(&mut first.value);
                v.put(w, &k, &first.value)?;
                let raw = zero_ended(name);
                let value = [&folder.to_le_bytes()[..], &(raw.len() as u16).to_le_bytes(), &raw].concat();
                v.put(w, &key_at(id, LINK, link), &value)?;
                v.put(w, &key(link, LINK_OWNER), &id.to_le_bytes())?;
            }
            let mut d = v.describe(id)?;
            let count = d.count() + 1;
            put_le32(&mut d.raw, 56, count);
            v.save_description(w, &d)?;
            v.touch_folder(w, folder, 1, now())
        });
    }

    /// Copies a file without its contents, as the Finder does it.
    fn copy(&self, from: &str, name: &str) {
        let id = self.id(from);
        let stream = self.change(|v, _| Ok(v.describe(id)?.stream()));
        self.change(|v, w| {
            let new = v.create(w, ROOT, name, false)?;
            let mut d = v.describe(id)?;
            // The first one gets the mark as well. Otherwise, macOS thinks that its contents are its own.
            d.set_flags(0, 0x400 | WAS_CLONED);
            v.save_description(w, &d)?;
            let (size, blocks) = d.sizes().unwrap();
            let mut c = v.describe(new)?;
            put_le64(&mut c.raw, 8, stream);
            c.set_flags(0, 0x400 | WAS_CLONED);
            if v.vault.is_some() {
                c.set_volume_key()?;
            }
            c.set_sizes(size, blocks, 0);
            v.save_description(w, &c)?;
            let key = key(stream, STREAM);
            let users = le32(&v.value(&key)?.unwrap(), 0) + 1;
            v.put(w, &key, &users.to_le_bytes())
        });
    }

    /// Runs something, and looks at what is left if the power fails behind any of the writes. Returns how
    /// many there were.
    fn with_power_failures(&self, f: impl FnOnce(), mut look: impl FnMut(&Crafted)) -> usize {
        self.fs.flush(None).unwrap();
        let mut left = self.disk.contents();
        self.disk.start_log();
        f();
        self.fs.flush(None).unwrap();
        let mut writes = 0;
        for op in self.disk.take_log() {
            let Op::Write(at, data) = op else { continue };
            store(&mut left, at, &data);
            writes += 1;
            check(self.disk.count(), &left).unwrap_or_else(|e| panic!("after {writes} writes: {e}"));
            look(&Crafted::open(Disk::new(self.disk.count(), left.clone()), Mutex::default()));
        }
        writes
    }

    fn write_at(&self, path: &str, off: u64, data: &[u8]) {
        let h = self.fs.at(path);
        self.fs.write(&h, Some(off), data, false).unwrap();
        self.fs.close(h).unwrap();
    }

    fn set_size(&self, path: &str, size: u64) {
        let h = self.fs.at(path);
        self.fs.set_size(&h, size).unwrap();
        self.fs.close(h).unwrap();
    }
}

#[test]
fn a_file_with_several_names() {
    let c = Crafted::new();
    c.fs.put("\\eins", b"Inhalt");
    c.second_name(ROOT, "eins", "zwei");
    c.second_name(ROOT, "eins", "drei");
    let c = c.again();
    assert_eq!(c.fs.names("\\"), ["drei", "eins", "zwei"]);
    assert!(c.fs.at("\\zwei").is_linked());
    // The contents change under all names.
    c.write_at("\\zwei", 6, b" und mehr");
    c.check();
    assert_eq!(c.fs.get("\\eins"), b"Inhalt und mehr");
    c.fs.mkdir("\\Ordner");
    c.fs.mv("\\zwei", "\\Ordner\\zwei");
    c.check();
    // Somebody who looks for errors sees as many files as in the Explorer.
    let r = c.fs.begin_check(&[]).unwrap().run(&crate::check::Progress::default()).unwrap();
    assert!(r.is_fine() && (r.files, r.folders) == (3, 1), "{}", r.describe());
    // The name that counts is gone, so another one takes its place.
    c.fs.rm("\\eins");
    c.check();
    c.fs.mv("\\drei", "\\vier");
    c.check();
    c.fs.put("\\Ordner\\neu", b"ersetzt");
    c.fs.rename(&w("\\Ordner\\neu"), &w("\\Ordner\\zwei"), true).unwrap();
    c.check();
    assert_eq!((c.fs.get("\\vier"), c.fs.get("\\Ordner\\zwei")), (b"Inhalt und mehr".to_vec(), b"ersetzt".to_vec()));
    c.fs.rm("\\vier");
    c.fs.rm("\\Ordner\\zwei");
    c.fs.rm("\\Ordner");
    assert_eq!(c.check().nodes, 1);
    c.judge(0);
}

#[test]
fn copies_that_share_their_contents() {
    let data = Rng(1).bytes(50_000);
    let c = Crafted::new();
    c.fs.put("\\a", &data);
    c.copy("\\a", "b");
    c.copy("\\a", "c");
    let c = c.again();
    assert_eq!((c.fs.get("\\b"), c.fs.get("\\c")), (data.clone(), data.clone()));
    // Every change only concerns one of them.
    c.write_at("\\b", 10_000, b"nur in b");
    c.check();
    let mut b = data.clone();
    b[10_000..10_008].copy_from_slice(b"nur in b");
    assert_eq!((c.fs.get("\\a"), c.fs.get("\\b"), c.fs.get("\\c")), (data.clone(), b.clone(), data.clone()));
    c.set_size("\\a", 20_000);
    c.check();
    c.write_at("\\c", 50_000, b"laenger");
    c.check();
    assert_eq!((c.fs.get("\\a"), c.fs.get("\\b")), (data[..20_000].to_vec(), b.clone()));
    assert_eq!(c.fs.get("\\c"), [&data[..], b"laenger"].concat());
    c.fs.rm("\\c");
    c.check();
    c.fs.put("\\a", b"ganz neu");
    c.check();
    assert_eq!(c.fs.get("\\b"), b);
    c.copy("\\b", "d");
    let c = c.again();
    c.fs.rm("\\b");
    c.check();
    assert_eq!(c.fs.get("\\d"), b);
    c.fs.rm("\\d");
    c.fs.rm("\\a");
    assert_eq!(c.check().nodes, 1);
    // The first one goes, although its contents keep its number for the others.
    c.fs.put("\\erste", &data);
    c.copy("\\erste", "zweite");
    c.copy("\\erste", "dritte");
    let c = c.again();
    c.fs.rm("\\erste");
    c.check();
    c.write_at("\\zweite", 0, b"anders");
    c.check();
    assert_eq!(c.fs.get("\\dritte"), data);
    c.fs.rm("\\dritte");
    c.check();
    assert_eq!(c.fs.get("\\zweite"), [b"anders", &data[6..]].concat());
    c.fs.rm("\\zweite");
    assert_eq!(c.check().nodes, 1);
    c.judge(0);
}

#[test]
fn compressed_files() {
    let zlib = |d: &[u8]| miniz_oxide::deflate::compress_to_vec_zlib(d, 6);
    let text: Vec<u8> = (0..20_000).flat_map(|i| format!("Zeile {i}\n").into_bytes()).collect();
    let c = Crafted::new();
    for (name, method, data) in [("klein", 3, &text[..500]), ("groß", 4, &text[..]), ("auch groß", 4, &text[..]), ("weg", 4, &text[..])] {
        let path = format!("\\{name}");
        c.fs.put(&path, b"");
        let id = c.id(&path);
        let (head, fork) = packed(method, data, zlib);
        c.attribute(id, "com.apple.decmpfs", &head, false, 0);
        if !fork.is_empty() {
            c.attribute(id, "com.apple.ResourceFork", &fork, true, 0);
        }
        c.attribute(id, "com.apple.quarantine", b"0081;", false, 0);
        c.change(|v, w| v.edit(w, id, |d| {
            d.mark(COMPRESSED, true);
            d.set_flags(NO_RESOURCE_FORK, UNCOMPRESSED_SIZE_KNOWN | if fork.is_empty() { NO_RESOURCE_FORK } else { HAS_RESOURCE_FORK });
            put_le64(&mut d.raw, 84, data.len() as u64);
        }));
    }
    let c = c.again();
    assert_eq!((c.fs.get("\\klein"), c.fs.get("\\groß")), (text[..500].to_vec(), text.clone()));
    // With the first change, they become ordinary files.
    c.write_at("\\klein", 500, b"Ende");
    c.check();
    assert_eq!(c.fs.get("\\klein"), [&text[..500], b"Ende"].concat());
    c.write_at("\\groß", 70_000, b"mittendrin");
    c.check();
    let mut wanted = text.clone();
    wanted[70_000..70_010].copy_from_slice(b"mittendrin");
    assert_eq!(c.fs.get("\\groß"), wanted);
    c.fs.put("\\auch groß", b"ersetzt");
    c.check();
    c.fs.rm("\\weg");
    c.check();
    let c = c.again();
    assert_eq!((c.fs.get("\\groß"), c.fs.get("\\auch groß")), (wanted, b"ersetzt".to_vec()));
    // Other attributes stay.
    let id = c.id("\\groß");
    c.change(|v, _| {
        let left = |name: &str| v.attribute(id, name).map(|a| a.is_some());
        assert_eq!((left("com.apple.quarantine")?, left("com.apple.decmpfs")?, left("com.apple.ResourceFork")?), (true, false, false));
        Ok(())
    });
    // The other program does not accept the resource forks that were put together by hand here.
    c.judge(4);
}

#[test]
fn files_with_holes() {
    let c = Crafted::new();
    let size = SIZE as u64;
    for name in ["\\a", "\\b", "\\c"] {
        c.fs.put(name, &[1; SIZE]);
        let id = c.id(name);
        c.change(|v, w| {
            v.put_part(w, id, Part { at: size, len: 20 * size, ..Part::default() })?;
            c.fill(v, w, id, 21 * size, &[2; SIZE])?;
            let mut d = v.describe(id)?;
            d.set_sizes(22 * size, 22 * size, 0);
            d.set_flags(0, SPARSE);
            d.fields.set(SPARSE_BYTES, BY_SYSTEM | TO_CHILDREN, (20 * size).to_le_bytes().to_vec());
            v.save_description(w, &d)
        });
    }
    let c = c.again();
    let mut wanted = [vec![1; SIZE], vec![0; 20 * SIZE], vec![2; SIZE]].concat();
    assert_eq!(c.fs.get("\\a"), wanted);
    for (off, len) in [(5 * SIZE + 7, 100), (0, SIZE + 1), (10 * SIZE, 3 * SIZE), (SIZE, 20 * SIZE)] {
        let data = Rng(off as u64 + 1).bytes(len);
        c.write_at("\\a", off as u64, &data);
        wanted[off..off + len].copy_from_slice(&data);
        c.check();
        assert_eq!(c.fs.get("\\a"), wanted);
    }
    // Nothing is left of the holes.
    let id = c.id("\\a");
    c.change(|v, _| {
        let d = v.describe(id)?;
        assert!(d.flags() & SPARSE == 0 && d.fields.get(SPARSE_BYTES).is_none());
        Ok(())
    });
    c.set_size("\\b", 10 * size + 5);
    c.check();
    c.set_size("\\b", 12 * size);
    c.check();
    assert_eq!(c.fs.get("\\b"), [vec![1; SIZE], vec![0; 11 * SIZE]].concat());
    c.set_size("\\b", 100);
    c.check();
    c.fs.rm("\\c");
    c.check();
    c.judge(0);
}

#[test]
fn links_and_large_attributes() {
    let c = Crafted::new();
    c.fs.mkdir("\\Ordner");
    c.fs.put("\\Ordner\\Ziel", b"Ziel");
    for (name, target) in [("Verweis", "Ordner/Ziel"), ("zum Ordner", "Ordner"), ("ins Leere", "nirgends")] {
        c.fs.put(&format!("\\{name}"), b"");
        let id = c.id(&format!("\\{name}"));
        c.attribute(id, "com.apple.fs.symlink", &zero_ended(target), false, 4);
        c.change(|v, w| {
            let mut d = v.describe(id)?;
            put_le16(&mut d.raw, 80, 0o120_755);
            v.count(0o100_644, -1);
            v.count(0o120_755, 1);
            v.save_description(w, &d)?;
            let mut e = v.entry(ROOT, name)?;
            put_le16(&mut e.value, 16, 10);
            v.put(w, &e.key, &e.value)
        });
    }
    c.fs.put("\\mit Anhang", b"x");
    c.attribute(c.id("\\mit Anhang"), "com.example.groß", &Rng(2).bytes(100_000), true, 0);
    let c = c.again();
    // Writing goes to the file behind the link.
    c.write_at("\\Verweis", 4, b" erreicht");
    c.check();
    assert_eq!((c.fs.get("\\Ordner\\Ziel"), c.fs.get("\\Verweis")), (b"Ziel erreicht".to_vec(), b"Ziel erreicht".to_vec()));
    let h = c.fs.at("\\ins Leere");
    assert!(matches!(c.fs.write(&h, Some(0), b"x", false), Err(Error::Denied(_))));
    c.fs.close(h).unwrap();
    c.fs.mv("\\zum Ordner", "\\Ordner\\umbenannt");
    c.check();
    for name in ["\\Verweis", "\\ins Leere", "\\Ordner\\umbenannt", "\\mit Anhang"] {
        c.fs.rm(name);
        c.check();
    }
    // Deleting a link leaves its target alone.
    assert_eq!(c.fs.get("\\Ordner\\Ziel"), b"Ziel erreicht");
    c.judge(0);
}

/// Somebody deletes a file while its resource fork is being read. Other files can get its place on the disk then.
#[test]
fn the_resource_fork_of_a_deleted_file() {
    let c = Crafted::new();
    c.fs.put("\\Programm", b"Daten");
    let (id, data) = (c.id("\\Programm"), Rng(3).bytes(100_000));
    c.attribute(id, RESOURCE_FORK, &data, true, 0);
    c.change(|v, w| {
        let mut d = v.describe(id)?;
        d.set_flags(NO_RESOURCE_FORK, HAS_RESOURCE_FORK);
        v.save_description(w, &d)
    });
    let c = c.again();
    let h = c.fs.at("\\Programm");
    let (fork, mut part) = (c.fs.resource_fork(&h).unwrap().unwrap(), [0; 5000]);
    assert!(fork.read(0, &mut part).unwrap() == 5000 && part[3810..] == data[..1190]);
    c.fs.rm("\\Programm");
    c.fs.put("\\neu", &[9; 200_000]);
    assert!(matches!(fork.read(0, &mut part), Err(Error::NotFound)));
    c.fs.close(h).unwrap();
}

/// macOS notes files that it may delete if it needs space. The notes look like entries in a folder that does not exist.
#[test]
fn files_that_macos_may_delete() {
    const PURGEABLE: u64 = 7;
    let c = Crafted::new();
    ["\\a", "\\b"].iter().for_each(|name| c.fs.put(name, &[7; 9000]));
    c.change(|v, w| {
        let (entry, key) = (v.entry(ROOT, "a")?, v.name_key(PURGEABLE, "a"));
        v.put(w, &key, &entry.value)
    });
    c.fs.flush(None).unwrap();
    let r = c.fs.begin_check(&[]).unwrap().run(&crate::check::Progress::default()).unwrap();
    assert!(r.is_fine() && r.files == 2, "{}", r.describe());
}

/// Somebody has deleted a file while a program had it open, and then the drive was pulled out. For a Mac, such a file has an entry
/// in a hidden folder, but that does not count as a name, and the file does not count either. The next time that a Mac uses the
/// drive, it is gone. Until then, nothing is wrong with the volume.
#[test]
fn a_deleted_file_that_was_still_open() {
    let volumes = [false, true].map(|has_new_name| {
        let c = Crafted::new();
        for name in ["bleibt", "weg"] {
            c.fs.put(&format!("\\{name}"), &[7; 9000]);
        }
        let id = c.id("\\weg");
        c.change(|v, w| {
            let (e, hidden) = (v.entry(ROOT, "weg")?, format!("{id:#x}-dead"));
            v.remove_record(w, &e.key)?;
            let key = v.name_key(PRIVATE, &hidden);
            v.put(w, &key, &e.value)?;
            v.touch_folder(w, ROOT, -1, now())?;
            v.touch_folder(w, PRIVATE, 1, now())?;
            v.count(0o100644, -1);
            let mut d = v.describe(id)?;
            if has_new_name {
                d.set_name(ROOT, &hidden);
            }
            put_le32(&mut d.raw, 56, 0);
            v.save_description(w, &d)
        });
        c.fs.flush(None).unwrap();
        let r = c.fs.begin_check(&[]).unwrap().run(&crate::check::Progress::default()).unwrap();
        assert!(r.is_fine() && r.files == 1, "{}", r.describe());
        (format!("new-name-{has_new_name}"), c.disk.count(), c.disk.contents())
    });
    apfsck_all(&volumes, false).unwrap_or_else(|e| panic!("{e}"));
}

/// During a check, nothing that belongs to its state is used again. After it, everything that was freed meanwhile is free.
#[test]
fn nothing_waits_for_a_check_that_is_over() {
    let c = Crafted::new();
    c.fs.put("\\groß", &[1; 400_000]);
    let waiting = || {
        for n in 0..3 {
            c.fs.put("\\klein", &[n; 5000]);
            c.fs.flush(None).unwrap();
        }
        c.check().waiting
    };
    let check = c.fs.begin_check(&[]).unwrap();
    c.fs.rm("\\groß");
    let during = waiting();
    drop(check);
    let after = waiting();
    assert!(during > 97 && after < 97, "{during} {after}");
}

#[test]
fn what_needs_more_care_is_left_alone() {
    let c = Crafted::new();
    c.fs.put("\\iCloud", b"1");
    c.fs.mkdir("\\Ordner");
    c.fs.put("\\Ordner\\a", b"2");
    let set = |path: &str, flag: u64| {
        let id = c.id(path);
        c.change(|v, w| {
            let mut d = v.describe(id)?;
            d.set_flags(0, flag);
            v.save_description(w, &d)
        });
    };
    set("\\iCloud", 0x20_0000);
    // This folder counts how much is in it.
    set("\\Ordner", 0x2);
    let before = c.check();
    let denied = |r: Result<()>| assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
    denied(c.fs.delete(&w("\\iCloud")));
    denied(c.fs.rename(&w("\\iCloud"), &w("\\b"), false));
    denied(c.fs.create(&w("\\Ordner\\neu"), false, &Basics::default()).map(|_| ()));
    denied(c.fs.delete(&w("\\Ordner\\a")));
    denied(c.fs.rename(&w("\\Ordner\\a"), &w("\\a"), false));
    let h = c.fs.at("\\iCloud");
    denied(c.fs.write(&h, Some(0), b"x", false).map(|_| ()));
    c.fs.close(h).unwrap();
    assert_eq!(c.check().free, before.free);
    assert_eq!(c.fs.names("\\"), ["Ordner", "iCloud"]);
}

/// A bad spot on the disk in the middle of a change must not leave anything half done.
#[test]
fn a_change_happens_completely_or_not_at_all() {
    let build = || {
        let c = Crafted::with(3000);
        for i in 0..150 {
            c.fs.put(&format!("\\Datei {i}"), &vec![i as u8; i * 40]);
        }
        c.fs.mkdir("\\Ordner");
        c.again()
    };
    let works: [(&str, fn(&any::FileSystem) -> Result<()>); 5] = [
        ("delete", |fs| fs.delete(&w("\\Datei 7"))),
        ("move", |fs| fs.rename(&w("\\Datei 8"), &w("\\Ordner\\neu"), false)),
        ("replace", |fs| fs.rename(&w("\\Datei 9"), &w("\\Datei 10"), true)),
        ("create", |fs| fs.create(&w("\\Ordner\\neu"), true, &Basics::default()).and_then(|(h, _)| fs.close(h))),
        ("write", |fs| {
            let (h, _) = fs.open(&w("\\Datei 100"))?;
            let r = fs.write(&h, Some(100), &[9; 9000], false).map(|_| ());
            fs.close(h).and(r)
        }),
    ];
    for (name, work) in works {
        let c = build();
        let (count, contents) = (c.disk.count(), c.disk.contents());
        let mut failures = 0;
        for reads in 1.. {
            let disk = Disk::new(count, contents.clone());
            let fs = volume_of(&share(&disk), 0);
            disk.reads_left.store(reads, Atomic::Relaxed);
            let r = work(&fs);
            disk.reads_left.store(0, Atomic::Relaxed);
            let is_done = r.is_ok();
            if !is_done {
                assert!(matches!(r, Err(Error::Io(_))), "{name}: {r:?}");
                failures += 1;
                assert_eq!(fs.names("\\").len(), 151, "{name} after {reads} reads");
                // Now that the disk answers again, it works.
                work(&fs).unwrap();
            }
            fs.unmount().unwrap();
            check(count, &disk.contents()).unwrap_or_else(|e| panic!("{name} after {reads} reads: {e}"));
            if is_done {
                break;
            }
        }
        assert!(failures > 1, "{name} never failed");
    }
}

/// Files in many different places of a large disk. The next checkpoint would need new versions of more
/// lists than there is room for, so some of them have to wait.
#[test]
fn files_all_over_a_large_disk() {
    const CHUNK: u64 = 32_768;
    let c = Crafted::with(6_000_000);
    let names: Vec<String> = (0..180).map(|i| format!("\\Datei {i}")).collect();
    let spread = |rounds: u64| {
        for (i, name) in names.iter().enumerate() {
            c.fs.put(name, b"");
            let id = c.id(name);
            for round in 0..rounds {
                c.change(|v, w| {
                    let goal = i as u64 * CHUNK + 7000 + round * 50;
                    let (block, end) = w.space.reserve(Some(goal), 3, crate::apfs::space::For::Contents)?;
                    c.store(v, block, &vec![i as u8; 3 * SIZE])?;
                    let at = round * 3 * SIZE as u64;
                    assert_eq!((block, end), (goal, goal + 3));
                    v.put_contents(w, id, &[Piece { at, block, count: 3 }], at + 3 * SIZE as u64, 0).map(|_| ())
                });
            }
        }
    };
    let before = c.check();
    spread(4);
    c.check();
    for n in names.iter().rev() {
        c.fs.rm(n);
    }
    let mut now = c.check();
    // Everything becomes free again, step by step.
    for i in 0..40 {
        c.fs.put("\\immer neu", &[i; 100]);
        now = c.check();
    }
    assert!(now.waiting < 100 && now.free + now.waiting + 10 > before.free + before.waiting, "{before:?} {now:?}");
    // The same without a pause in between.
    spread(1);
    for n in &names {
        c.fs.rm(n);
    }
    c.check();
}

/// Two files that got their blocks in turns, so that there are more parts than one step can remove. They
/// are full of the same letter.
fn in_many_parts(c: &Crafted, names: [&str; 2], letter: u8) -> usize {
    let ids = names.map(|n| {
        c.fs.put(&format!("\\{n}"), b"");
        c.id(&format!("\\{n}"))
    });
    let parts = 2 * c.shared.lock().step() + 5;
    for i in 0..2 * parts {
        let at = (i / 2 * SIZE) as u64;
        c.change(|v, w| {
            let (block, end) = w.space.reserve(None, 1, crate::apfs::space::For::Contents)?;
            c.store(v, block, &[letter; SIZE])?;
            v.put_contents(w, ids[i % 2], &[Piece { at, block, count: end - block }], at + SIZE as u64, 0).map(|_| ())
        });
    }
    parts * SIZE
}

/// Programs save a file by writing a new one and putting it in the place of the old one. Whatever
/// happens, one of them has to be there.
#[test]
fn a_file_in_many_parts_is_replaced() {
    let c = Crafted::new();
    let size = in_many_parts(&c, ["Ziel", "anderes"], b'x');
    let old = vec![b'x'; size];
    c.fs.put("\\neu", b"neu");
    c.fs.put("\\seltsam", b"seltsam");
    let c = c.again();
    let replace = |c: &Crafted, with: &str| c.fs.rename(&w(with), &w("\\Ziel"), true);

    // This one needs more care, so it stays where it is.
    let id = c.id("\\seltsam");
    let set_flags = |off: u64, on: u64| c.change(|v, w| {
        let mut d = v.describe(id)?;
        d.set_flags(off, on);
        v.save_description(w, &d)
    });
    set_flags(0, 0x10_0000);
    assert!(matches!(replace(&c, "\\seltsam"), Err(Error::Denied(_))));
    // A Mac that goes on with this image has to find an ordinary file.
    set_flags(0x10_0000, 0);
    c.check();
    assert!(c.fs.get("\\Ziel") == old && c.fs.get("\\seltsam") == b"seltsam");

    let mut states = std::collections::BTreeSet::new();
    let replaced = || {
        let h = c.fs.at("\\Ziel");
        replace(&c, "\\neu").unwrap();
        assert_eq!(c.fs.info(&h).size, 0);
        c.fs.close(h).unwrap();
        assert_eq!(c.fs.names("\\"), ["Ziel", "anderes", "seltsam"]);
    };
    c.with_power_failures(replaced, |left| {
        let found = left.fs.get("\\Ziel");
        assert!(found == old || found == b"neu", "{} bytes", found.len());
        states.insert(found.len());
        let mut names = left.fs.names("\\");
        // The rest of the old file is hidden, on a Mac as well.
        names.retain(|n| !n.starts_with(".hfsdrive-replaced-"));
        assert_eq!(names.len(), if found == b"neu" { 3 } else { 4 }, "{names:?}");
    });
    assert_eq!(states.len(), 2);
    let c = c.again();
    assert_eq!(c.fs.get("\\Ziel"), b"neu");
    assert!(c.fs.get("\\anderes") == old);
    c.fs.rm("\\anderes");
    c.check();
    c.judge(0);
}

/// The same, but so much else waits for the next checkpoint that there is one in the middle of it.
#[test]
fn a_checkpoint_while_a_file_is_replaced() {
    let c = Crafted::with(4000);
    (0..1500).for_each(|i| c.fs.put(&format!("\\{i}"), b""));
    let old = vec![b'z'; in_many_parts(&c, ["Ziel", "anderes"], b'z')];
    c.fs.put("\\neu", b"neu");
    let c = c.again();
    let hidden = Basics { hidden: Some(true), ..Basics::default() };
    let mut rests = 0;
    for others in (0..1500).step_by(150) {
        let c = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
        let work = || {
            for i in 0..others {
                let h = c.fs.at(&format!("\\{i}"));
                c.fs.set_basics(&h, &hidden).unwrap();
                c.fs.close(h).unwrap();
            }
            c.fs.rename(&w("\\neu"), &w("\\Ziel"), true).unwrap();
        };
        c.with_power_failures(work, |left| {
            let found = left.fs.get("\\Ziel");
            assert!(found == old || found == b"neu", "{} bytes", found.len());
            rests += left.fs.names("\\").iter().filter(|n| n.starts_with(".hfsdrive-replaced-")).count();
        });
        assert_eq!((c.fs.get("\\Ziel"), c.fs.names("\\").len()), (b"neu".to_vec(), 1502));
    }
    assert!(rests > 0, "there was never a checkpoint in the middle");
}

/// If a file cannot be deleted, it has to keep its contents.
#[test]
fn a_file_with_something_unknown_stays() {
    const UNKNOWN: u8 = 13;
    let c = Crafted::with(20_000);
    let size = in_many_parts(&c, ["fremd", "anderes"], b'y');
    let c = c.again();
    let id = c.id("\\fremd");
    c.change(|v, w| v.put(w, &key_at(id, UNKNOWN, 0), &[1; 8]));
    c.fs.put("\\neu", b"neu");
    let denied = [
        c.fs.can_delete(&w("\\fremd")),
        c.fs.delete(&w("\\fremd")),
        c.fs.rename(&w("\\neu"), &w("\\fremd"), true),
    ];
    assert!(denied.iter().all(|r| matches!(r, Err(Error::Denied(_)))), "{denied:?}");
    assert_eq!(c.fs.names("\\"), ["anderes", "fremd", "neu"]);
    assert!(c.fs.get("\\fremd") == vec![b'y'; size]);
    // Without that, it goes.
    c.change(|v, w| v.remove_record(w, &key_at(id, UNKNOWN, 0)));
    ["\\fremd", "\\anderes", "\\neu"].iter().for_each(|n| c.fs.rm(n));
    assert_eq!(c.check().nodes, 1);
}

/// A write far behind the end first fills the gap. If it fails in the middle and the disk does not answer
/// either, the zeros have to disappear later on.
#[test]
fn a_failed_write_does_not_make_a_file_longer() {
    let c = Crafted::with(20_000);
    c.fs.put("\\a", &[5; 100]);
    let c = c.again();
    let h = c.fs.at("\\a");
    for (nth, is_dead) in [(1, true), (2, true), (3, true), (3, false)] {
        c.disk.write_fails_in.store(nth, Atomic::Relaxed);
        // The contents in front of the gap are needed to cut the rest off.
        c.disk.reads_fail_then.store(is_dead, Atomic::Relaxed);
        assert!(matches!(c.fs.write(&h, Some(6_000_000), b"Ende", false), Err(Error::Io(_))));
        c.disk.reads_left.store(0, Atomic::Relaxed);
        assert_eq!(c.fs.info(&h).size, 100);
        c.fs.flush(Some(&h)).unwrap();
        c.check();
        let after = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
        assert_eq!(after.fs.get("\\a"), [5; 100], "write {nth}");
    }
    c.fs.close(h).unwrap();
    c.fs.rm("\\a");
    assert_eq!(c.check().nodes, 1);
}

/// After an unexpected error in the middle of a change, nobody knows what is in memory.
#[test]
fn a_change_that_was_never_finished() {
    let c = Crafted::with(20_000);
    c.fs.put("\\sicher", b"sicher");
    c.check();
    let before = c.disk.contents();
    let crash = || c.change(|v, w| -> Result<()> {
        v.create(w, ROOT, "halb", false)?;
        panic!("on purpose");
    });
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(crash)).is_err());
    assert!(matches!(c.fs.create(&w("\\neu"), false, &Basics::default()), Err(Error::ReadOnly)));
    std::thread::sleep(std::time::Duration::from_millis(2100));
    c.fs.tick().unwrap();
    assert!(c.fs.flush(None).is_err() && c.fs.unmount().is_err());
    assert!(c.disk.contents() == before);
}

/// Some properties of a file only fit to the contents it had when they were written.
#[test]
fn properties_that_depend_on_the_contents() {
    const OLD: u8 = 200;
    const OTHER: u8 = 201;
    let c = Crafted::new();
    for name in ["\\a", "\\b", "\\c", "\\d"] {
        c.fs.put(name, &[1; 9000]);
        let id = c.id(name);
        c.change(|v, w| {
            v.edit(w, id, |d| {
                d.fields.set(OLD, ABOUT_CONTENTS | BY_SYSTEM, vec![1; 8]);
                d.fields.set(OTHER, BY_SYSTEM, vec![2; 8]);
            })
        });
    }
    let c = c.again();
    c.write_at("\\a", 100, b"anders");
    c.set_size("\\b", 5000);
    c.fs.mv("\\c", "\\e");
    c.fs.put("\\d", b"");
    let fields = |name: &str| {
        let id = c.id(name);
        c.change(|v, _| Ok([OLD, OTHER].map(|k| v.describe(id).unwrap().fields.get(k).is_some())))
    };
    assert_eq!(["\\a", "\\b", "\\e", "\\d"].map(fields), [[false, true], [false, true], [true, true], [false, true]]);
}

/// Files that belong together, and the power fails in the middle of a change to one of them.
#[test]
fn power_failures_with_links_and_copies() {
    let zlib = |d: &[u8]| miniz_oxide::deflate::compress_to_vec_zlib(d, 6);
    let c = Crafted::with(20_000);
    let data = Rng(9).bytes(60_000);
    c.fs.put("\\Name 1", &data);
    c.second_name(ROOT, "Name 1", "Name 2");
    c.fs.put("\\Kopie 1", &data);
    c.copy("\\Kopie 1", "Kopie 2");
    c.copy("\\Kopie 1", "Kopie 3");
    let text = data.iter().map(|b| b'a' + b % 4).collect::<Vec<u8>>();
    c.fs.put("\\gepackt", b"");
    let id = c.id("\\gepackt");
    let (head, fork) = packed(4, &text, zlib);
    c.attribute(id, "com.apple.decmpfs", &head, false, 0);
    c.attribute(id, "com.apple.ResourceFork", &fork, true, 0);
    c.change(|v, w| v.edit(w, id, |d| {
        d.mark(COMPRESSED, true);
        d.set_flags(NO_RESOURCE_FORK, UNCOMPRESSED_SIZE_KNOWN | HAS_RESOURCE_FORK);
        put_le64(&mut d.raw, 84, text.len() as u64);
    }));
    let mut c = c.again();

    let changed = |old: &[u8], at: usize, with: &[u8]| {
        let mut new = old.to_vec();
        new[at..at + with.len()].copy_from_slice(with);
        new
    };
    type Step<'a> = (&'a str, Box<dyn Fn(&Crafted)>, Option<Vec<u8>>);
    let steps: [Step; 9] = [
        ("Kopie 1", Box::new(|c| c.write_at("\\Kopie 1", 20_000, b"anders")), Some(changed(&data, 20_000, b"anders"))),
        ("Name 2", Box::new(|c| c.write_at("\\Name 1", 5, b"beide")), Some(changed(&data, 5, b"beide"))),
        ("gepackt", Box::new(|c| c.write_at("\\gepackt", 100, b"!!")), Some(changed(&text, 100, b"!!"))),
        ("Name 1", Box::new(|c| c.fs.rm("\\Name 1")), None),
        ("Kopie 2", Box::new(|c| c.set_size("\\Kopie 2", 100)), Some(data[..100].to_vec())),
        ("Kopie 1", Box::new(|c| c.fs.rm("\\Kopie 1")), None),
        ("Kopie 3", Box::new(|c| c.fs.rename(&w("\\gepackt"), &w("\\Kopie 3"), true).unwrap()), Some(changed(&text, 100, b"!!"))),
        ("Name 2", Box::new(|c| c.fs.rm("\\Name 2")), None),
        ("Kopie 2", Box::new(|c| c.fs.rm("\\Kopie 2")), None),
    ];
    let all = |c: &Crafted| -> std::collections::BTreeMap<String, Vec<u8>> {
        c.fs.names("\\").into_iter().map(|n| (n.clone(), c.fs.get(&format!("\\{n}")))).collect()
    };
    for (name, step, wanted) in steps {
        let before = all(&c);
        let mut seen = [0, 0];
        c.with_power_failures(|| step(&c), |left| {
            let left = all(left);
            let is_done = left.get(name) == wanted.as_ref();
            seen[usize::from(is_done)] += 1;
            assert!(is_done || left == before, "{name}: {:?}", left.keys());
        });
        assert!(seen[0] > 0 && seen[1] > 0, "{name}: {seen:?}");
        c = c.again();
        assert_eq!(all(&c).get(name), wanted.as_ref(), "{name}");
    }
    assert_eq!(c.fs.names("\\"), ["Kopie 3"]);
}

/// Every checkpoint needs space for new versions of the maps. How much was kept for it is compared with
/// what it takes every time something is saved, and this is the worst case: hundreds of thousands of
/// objects, and the few that have moved are all in different places.
#[test]
fn the_map_of_a_very_large_volume() {
    const FIRST: u64 = 1 << 40;
    const OBJECTS: u64 = 150_000;
    let c = Crafted::with(1_200_000);
    for from in (0..OBJECTS).step_by(5000) {
        c.change(|v, _| {
            (from..from + 5000).for_each(|i| _ = v.map.set_place(FIRST + i, Some(5)));
            v.changed = true;
            Ok(())
        });
        c.fs.flush(None).unwrap();
    }
    let mut rng = Rng(3);
    for moved in [1, 3, 10, 40, 200, 1000] {
        c.change(|v, _| {
            (0..moved).for_each(|_| _ = v.map.set_place(FIRST + rng.next() % OBJECTS, Some(6)));
            v.changed = true;
            Ok(())
        });
        c.fs.flush(None).unwrap();
    }
}

/// Snapshots need older versions of everything. If one of them is still there, it is not clear any more which
/// blocks can go.
#[test]
fn remains_of_a_snapshot() {
    for had_snapshots in [true, false] {
        let c = Crafted::with(20_000);
        for i in 0..200 {
            c.fs.put(&format!("\\Datei {i}"), b"");
        }
        let c = c.again();
        // A second version of the part of the tree with this file.
        let id = c.id("\\Datei 100");
        c.change(|v, w| {
            let first = v.tree.from(|k| owner(k) < (id, INODE))?.next()?.unwrap();
            let node = le64(&first.block, 8);
            let no = le64(&v.head.0, MAP);
            let mut head = v.blocks.at(no, kind::OBJECT_MAP)?.to_vec();
            let mut map = Tree::at(&v.blocks, le64(&head, 48))?;
            let place = map.last(|k| le64(k, 0) <= node)?.unwrap().value().to_vec();
            let key = [node, 1].map(u64::to_le_bytes).concat();
            map.put(w, &|k| (le64(k, 0), le64(k, 8)).cmp(&(node, 1)), &key, &place)?;
            put_le64(&mut head, 48, map.root.block.oid());
            put_le64(&mut head, LATEST_SNAPSHOT, u64::from(had_snapshots));
            let no = w.put_at(Some(no), head)?.oid();
            v.edit_head(|h| put_le64(h, MAP, no));
            Ok(())
        });
        c.shared.flush().unwrap();
        let before = c.disk.contents();
        let shared = share(&c.disk);
        let refused = shared.open_volume(0, key_of(&shared, 0).as_ref()).unwrap().1;
        assert_eq!(refused.is_some(), had_snapshots, "{refused:?}");
        if !had_snapshots {
            let fs = volume_of(&shared, 0);
            assert_eq!(fs.names("\\").len(), 200);
            let r = fs.delete(&w("\\Datei 100"));
            assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
            assert_eq!(fs.names("\\").len(), 200);
            fs.unmount().unwrap();
        }
        assert!(c.disk.contents() == before);
    }
}

/// Unix has files that lead to a program or a device. They have no contents of their own, and a Mac
/// calls it damage if there are any.
#[test]
fn special_files_get_no_contents() {
    let c = Crafted::new();
    for (name, mode) in [("Rohr", 0o010_644u16), ("Gerät", 0o020_644), ("Platte", 0o060_644), ("Buchse", 0o140_644)] {
        c.fs.put(&format!("\\{name}"), b"");
        let id = c.id(&format!("\\{name}"));
        c.change(|v, w| {
            let mut d = v.describe(id)?;
            put_le16(&mut d.raw, 80, mode);
            v.count(0o100_644, -1);
            v.count(mode, 1);
            v.save_description(w, &d)?;
            let mut e = v.entry(ROOT, name)?;
            put_le16(&mut e.value, 16, mode >> 12);
            v.put(w, &e.key, &e.value)
        });
    }
    let c = c.again();
    for name in c.fs.names("\\") {
        let h = c.fs.at(&format!("\\{name}"));
        let denied = [
            c.fs.write(&h, Some(0), b"x", false).map(|_| ()),
            c.fs.set_size(&h, 5).map(|_| ()),
        ];
        assert!(denied.iter().all(|r| matches!(r, Err(Error::Denied(_)))), "{name}: {denied:?}");
        c.fs.close(h).unwrap();
        assert!(c.fs.get(&format!("\\{name}")).is_empty());
    }
    c.check();
    // Their names are like all others.
    c.fs.mv("\\Rohr", "\\Röhre");
    ["\\Röhre", "\\Gerät", "\\Platte", "\\Buchse"].iter().for_each(|n| c.fs.rm(n));
    assert_eq!(c.check().nodes, 1);
}

/// Somebody has pulled the drive out of a Mac while files became longer or shorter. The Mac cuts them off
/// the next time it sees them, so they have to look like that here, too. And nothing may be left to cut
/// off as soon as this program has changed them.
#[test]
fn a_mac_was_interrupted() {
    let c = Crafted::new();
    let size = SIZE as u64;
    let data = Rng(5).bytes(3 * SIZE + 700);
    let old = data.len() as u64;
    for name in ["länger", "kürzer", "umbenannt", "weg", "viele Teile", "auch viele"] {
        c.fs.put(&format!("\\{name}"), &data);
    }
    c.fs.put("\\Loch", b"");
    let garbage = Rng(6).bytes(6 * SIZE);
    for name in ["länger", "kürzer", "umbenannt", "weg"] {
        let id = c.id(&format!("\\{name}"));
        c.change(|v, w| {
            c.fill(v, w, id, 4 * size, &garbage)?;
            let mut d = v.describe(id)?;
            if name == "kürzer" {
                d.set_sizes(old, 10 * size, 0);
                d.set_flags(0, BEING_SHORTENED);
            } else {
                d.set_sizes(9 * size + 10, 10 * size, 0);
                d.fields.set(PREVIOUS_SIZE, 0, old.to_le_bytes().to_vec());
            }
            v.save_description(w, &d)
        });
    }
    // Nothing to cut off, and not even a note about the contents.
    c.fs.put("\\leer", b"");
    let id = c.id("\\leer");
    c.change(|v, w| {
        let mut d = v.describe(id)?;
        assert!(d.sizes().is_none());
        d.set_flags(0, BEING_SHORTENED);
        v.save_description(w, &d)
    });
    // A real Mac has left this: the size was already there, but nothing was written yet.
    let id = c.id("\\Loch");
    c.change(|v, w| {
        v.put(w, &key(id, STREAM), &1u32.to_le_bytes())?;
        v.put_part(w, id, Part { at: 0, len: 16 * size, ..Part::default() })?;
        let mut d = v.describe(id)?;
        if v.vault.is_some() {
            d.set_volume_key()?;
        }
        d.set_sizes(16 * size, 16 * size, 0);
        d.set_flags(0, SPARSE);
        d.fields.set(SPARSE_BYTES, BY_SYSTEM | TO_CHILDREN, (16 * size).to_le_bytes().to_vec());
        d.fields.set(PREVIOUS_SIZE, 0, 0u64.to_le_bytes().to_vec());
        v.save_description(w, &d)
    });
    // More parts than can go in one step. They take turns, so that they do not grow together.
    let both = ["\\viele Teile", "\\auch viele"].map(|n| c.id(n));
    for i in 0..1400 {
        c.change(|v, w| c.fill(v, w, both[i % 2], (4 + i as u64 / 2) * size, &[7; SIZE]));
    }
    for (id, flag) in both.into_iter().zip([0, BEING_SHORTENED]) {
        c.change(|v, w| {
            let mut d = v.describe(id)?;
            d.set_sizes(if flag == 0 { 700 * size } else { old }, 704 * size, 0);
            d.set_flags(0, flag);
            if flag == 0 {
                d.fields.set(PREVIOUS_SIZE, 0, old.to_le_bytes().to_vec());
            }
            v.save_description(w, &d)
        });
    }

    let c = c.again();
    let is_unfinished = |name: &str| {
        let id = c.id(name);
        c.shared.lock().volume(0).unwrap().vol.inode(id).unwrap().is_unfinished
    };
    for name in ["länger", "kürzer", "umbenannt", "weg", "viele Teile", "auch viele"] {
        let path = format!("\\{name}");
        assert_eq!(c.fs.lookup(&w(&path)).unwrap().size, old, "{name}");
        assert!(c.fs.get(&path) == data && is_unfinished(&path), "{name}");
    }
    assert_eq!(c.fs.get("\\Loch"), b"");

    // The Mac still has to cut this one off.
    c.fs.mv("\\umbenannt", "\\anders");
    assert!(is_unfinished("\\anders"));
    c.fs.rm("\\weg");
    let end = |path: &str, data: &[u8]| {
        let h = c.fs.at(path);
        c.fs.write(&h, None, data, false).unwrap();
        c.fs.close(h).unwrap();
    };
    for path in ["\\länger", "\\viele Teile", "\\auch viele"] {
        end(path, b"mehr");
        c.check();
        assert!(c.fs.get(path) == [&data[..], b"mehr"].concat() && !is_unfinished(path), "{path}");
    }
    end("\\Loch", b"neu");
    end("\\leer", b"voll");
    assert!(c.fs.get("\\leer") == b"voll" && !is_unfinished("\\leer"));
    c.set_size("\\kürzer", 8 * size);
    c.check();
    assert_eq!(c.fs.get("\\Loch"), b"neu");
    assert_eq!(c.fs.get("\\kürzer"), [&data[..], &vec![0; 8 * SIZE - data.len()]].concat());
    assert!(!is_unfinished("\\Loch") && !is_unfinished("\\kürzer"));
    let c = c.again();
    assert_eq!(c.fs.get("\\anders"), data);
    c.fs.rm("\\anders");
    assert_eq!(c.fs.get("\\länger"), [&data[..], b"mehr"].concat());
    c.check();
    c.judge(0);
}

/// Two volumes. The first one has some of everything that only a Mac creates.
fn with_everything(blocks: u64) -> Contents {
    let c = Crafted::open(blank(blocks, &[volume("Mac"), volume("Zwei")]), Mutex::default());
    for i in 0..60 {
        c.fs.put(&format!("\\Datei {i}"), &Rng(i + 1).bytes(i as usize * 977 % 30_000));
    }
    c.fs.mkdir("\\Ordner");
    (0..5).for_each(|i| c.fs.put(&format!("\\Ordner\\x{i}"), &Rng(i + 100).bytes(9000)));
    c.fs.put("\\eins", &Rng(77).bytes(20_000));
    ["zwei", "drei"].iter().for_each(|n| c.second_name(ROOT, "eins", n));
    for i in 0..3 {
        c.fs.put(&format!("\\Kopie {i}"), &Rng(200 + i).bytes(60_000));
        ["b", "c"].iter().for_each(|n| c.copy(&format!("\\Kopie {i}"), &format!("Kopie {i}{n}")));
    }
    let size = SIZE as u64;
    for name in ["\\Loch 1", "\\Loch 2"] {
        c.fs.put(name, &[1; SIZE]);
        let id = c.id(name);
        c.change(|v, w| {
            v.put_part(w, id, Part { at: size, len: 20 * size, ..Part::default() })?;
            c.fill(v, w, id, 21 * size, &[2; SIZE])?;
            let mut d = v.describe(id)?;
            d.set_sizes(22 * size, 22 * size, 0);
            d.set_flags(0, SPARSE);
            d.fields.set(SPARSE_BYTES, BY_SYSTEM | TO_CHILDREN, (20 * size).to_le_bytes().to_vec());
            v.save_description(w, &d)
        });
    }
    let text: Vec<u8> = (0..20_000).flat_map(|i| format!("Zeile {i}\n").into_bytes()).collect();
    for (name, method, data) in [("\\klein", 3, &text[..500]), ("\\gepackt 1", 4, &text), ("\\gepackt 2", 4, &text)] {
        c.fs.put(name, b"");
        let id = c.id(name);
        let (head, fork) = packed(method, data, |d| miniz_oxide::deflate::compress_to_vec_zlib(d, 6));
        c.attribute(id, "com.apple.decmpfs", &head, false, 0);
        if !fork.is_empty() {
            c.attribute(id, "com.apple.ResourceFork", &fork, true, 0);
        }
        c.attribute(id, "com.example.gross", &Rng(5).bytes(20_000), true, 0);
        c.change(|v, w| v.edit(w, id, |d| {
            d.mark(COMPRESSED, true);
            d.set_flags(NO_RESOURCE_FORK, UNCOMPRESSED_SIZE_KNOWN | if fork.is_empty() { NO_RESOURCE_FORK } else { HAS_RESOURCE_FORK });
            put_le64(&mut d.raw, 84, data.len() as u64);
        }));
    }
    c.fs.unmount().unwrap();
    check(blocks, &c.disk.contents()).unwrap_or_else(|e| panic!("{e}"));
    c.disk.contents()
}

#[test]
fn random_work_in_trouble() {
    let open = |disk: &Arc<Disk>| {
        let shared = share(disk);
        vec![volume_of(&shared, 0), volume_of(&shared, 1)]
    };
    let in_order = |what: &str, disk: &Disk| _ = check(disk.count(), &disk.contents()).unwrap_or_else(|e| panic!("{what}: {e}"));
    let sizes = [4000, 2500].map(|blocks| (blocks, with_everything(blocks)));
    trouble::many(&sizes, &open, &in_order);
}

/// macOS can move contents without encrypting them again, for example when it makes an APFS volume out of an
/// encrypted one with HFS+. They still have to be decrypted for the place where they were before.
#[test]
fn contents_that_were_encrypted_somewhere_else() {
    ENCRYPTED.set(true);
    let size = SIZE as u64;
    let c = Crafted { like_a_mac: true, ..Crafted::with(20_000) };
    let data = Rng(21).bytes(40 * SIZE);
    for name in ["\\a", "\\b", "\\c", "\\d", "\\letzte"] {
        c.fs.put(name, b"");
        let id = c.id(name);
        c.change(|v, w| {
            // Two parts that are next to each other, but were not when they were encrypted.
            let count = if name == "\\letzte" { 42 } else { 40 };
            let (start, end) = w.space.reserve(None, count, crate::apfs::space::For::Contents)?;
            assert_eq!(end - start, count);
            let mut parts = Vec::new();
            for (from, count, before) in [(0, 25, 70_000), (25, 15, 90_000)] {
                let mut part = data[from * SIZE..(from + count) * SIZE].to_vec();
                v.vault.as_ref().unwrap().encrypt(before, 0, &mut part);
                c.disk.write_at((start + from as u64) * size, &part)?;
                parts.push(Part { at: from as u64 * size, len: count as u64 * size, block: start + from as u64, encrypted_at: before, properties: CLOSED });
            }
            v.put_contents(w, id, &[Piece { at: 0, block: start, count: 40 }], 40 * size, 0)?;
            v.clear_part_for_test(w, id, &parts)?;
            if count > 40 {
                // New contents directly behind them must not become one with them.
                c.store(v, start + 40, &[7; 2 * SIZE])?;
                v.put_contents(w, id, &[Piece { at: 40 * size, block: start + 40, count: 2 }], 42 * size, 0)?;
                let parts = v.parts_at(&v.inode(id)?, 0, 42 * size)?;
                assert_eq!(parts.iter().map(|p| (p.len / size, p.encrypted_at)).collect::<Vec<_>>(), [(25, 70_000), (15, 90_000), (2, start + 40)]);
            }
            Ok(())
        });
    }
    c.copy("\\d", "Kopie");
    let c = c.again();
    assert!(["\\a", "\\b", "\\c", "\\d", "\\Kopie"].iter().all(|n| c.fs.get(n) == data));
    let mut a = data.clone();
    for (off, len) in [(3 * SIZE + 100, 50), (24 * SIZE + 10, 2 * SIZE), (39 * SIZE, 3 * SIZE), (0, 1)] {
        let new = Rng(off as u64 + 5).bytes(len);
        c.write_at("\\a", off as u64, &new);
        a.resize(a.len().max(off + len), 0);
        a[off..off + len].copy_from_slice(&new);
        assert!(c.fs.get("\\a") == a);
        c.check();
        assert!(c.fs.get("\\a") == a);
    }
    c.set_size("\\b", 30 * size + 77);
    c.check();
    c.set_size("\\b", 31 * size);
    c.check();
    assert!(c.fs.get("\\b") == [&data[..30 * SIZE + 77], &vec![0; SIZE - 77]].concat());
    assert!(c.fs.get("\\letzte") == [&data[..], &[7; 2 * SIZE]].concat());
    c.write_at("\\c", 40 * size, &[8; 3 * SIZE]);
    c.write_at("\\Kopie", 10 * size, &[9; 2 * SIZE]);
    c.check();
    let c = c.again();
    assert!(c.fs.get("\\a") == a && c.fs.get("\\d") == data);
    assert!(c.fs.get("\\c") == [&data[..], &[8; 3 * SIZE]].concat());
    assert!(c.fs.get("\\Kopie") == [&data[..10 * SIZE], &[9; 2 * SIZE], &data[12 * SIZE..]].concat());
    // Everybody who only knows the format finds the same.
    let found = &crate::crafted::support::check::everything(c.disk.count(), &c.disk.contents())[0];
    assert!(["\\a", "\\b", "\\c", "\\d", "\\Kopie"].iter().all(|n| found[*n].as_ref() == Some(&c.fs.get(n))));
    ["\\d", "\\a", "\\letzte", "\\b", "\\Kopie", "\\c"].iter().for_each(|n| c.fs.rm(n));
    assert_eq!(c.check().nodes, 1);
    c.judge(0);
}

/// If a volume is encrypted or decrypted when there is already something on it, everything gets a new mark. It
/// tells a Mac what it still has to do, so new nodes need the same one.
#[test]
fn volumes_that_were_encrypted_later() {
    for is_encrypted in [true, false] {
        ENCRYPTED.set(is_encrypted);
        let c = Crafted { like_a_mac: true, ..Crafted::with(20_000) };
        (0..300).for_each(|i| c.fs.put(&format!("\\{i}"), &[i as u8; 700]));
        c.change(|v, w| {
            let no = le64(&v.head.0, MAP);
            let mut head = v.blocks.at(no, kind::OBJECT_MAP)?.to_vec();
            put_le32(&mut head, 32, GENERATION);
            let no = w.put_at(Some(no), head)?.oid();
            v.edit_head(|h| put_le64(h, MAP, no));
            // From here on, this is what everything gets. Every node has to move once.
            v.map = Arc::new(v.map.with_properties_for_test(GENERATION));
            v.tree.map.as_mut().unwrap().0 = v.map.clone();
            (0..300).try_for_each(|i| v.edit(w, 16 + i, |d| d.set_date(0, 1)).map(|_| ()))
        });
        let c = c.again();
        for i in (0..300).step_by(3) {
            c.fs.rm(&format!("\\{i}"));
        }
        c.write_at("\\100", 100, b"neu");
        (0..400).for_each(|i| c.fs.put(&format!("\\neu {i}"), b"neu"));
        assert!(c.check().nodes > 10);
        let c = c.again();
        assert_eq!(c.fs.names("\\").len(), 600);
        assert_eq!(c.fs.get("\\100")[99..104], [100, b'n', b'e', b'u', 100]);

        // If only some of them have the mark, a Mac is not done yet, and nobody else may change anything.
        c.change(|v, _| {
            v.map = Arc::new(v.map.with_properties_for_test(0));
            v.tree.map.as_mut().unwrap().0 = v.map.clone();
            Ok(())
        });
        assert!(matches!(c.fs.delete(&w("\\100")), Err(Error::Corrupt(_))));
        assert_eq!(c.fs.names("\\").len(), 600);
    }
}

/// If a Mac has decrypted a volume, the files still say how they were protected.
#[test]
fn volumes_that_were_decrypted_again() {
    ENCRYPTED.set(false);
    let c = Crafted::with(20_000);
    (0..60).for_each(|i| c.fs.put(&format!("\\{i}"), &[i as u8; 5000]));
    c.change(|v, w| {
        v.edit_head(|h| put_le64(h, FEATURES, le64(h, FEATURES) | ENCRYPTION_HAS_CHANGED));
        (0..60).try_for_each(|i| v.edit(w, 16 + i, |d| put_le32(&mut d.raw, 60, PROTECTED)).map(|_| ()))
    });
    let c = c.again();
    for i in 0..60 {
        let name = format!("\\{i}");
        match i % 4 {
            0 => c.fs.rm(&name),
            1 => c.write_at(&name, 4000, &[9; 3000]),
            2 => c.fs.mv(&name, &format!("\\neu {i}")),
            _ => c.fs.put(&format!("\\dazu {i}"), &[8; 9000]),
        }
    }
    c.check();
    assert_eq!(c.fs.get("\\1"), [&[1; 4000][..], &[9; 3000]].concat());
    assert_eq!(c.fs.get("\\neu 2"), [2; 5000]);
}

/// A Mac has not finished to encrypt or decrypt one of the volumes, or it has something nobody here knows. That is
/// no reason to show an older state, and until it is over, nothing in the container may change.
#[test]
fn a_volume_only_a_mac_can_open() {
    for (at, value) in [(976, 5), (FEATURES, 1 << 40)] {
        let c = Crafted::open(blank(20_000, &[volume("Eins"), volume("Zwei")]), Mutex::default());
        let second = volume_of(&c.shared, 1);
        c.fs.put("\\a", b"a");
        second.put("\\alt", b"alt");
        c.check();
        second.put("\\neu", b"neu");
        c.change(|v, _| {
            v.edit_head(|h| put_le64(h, at, le64(h, at) | value));
            Ok(())
        });
        c.fs.flush(None).unwrap();

        let disk = Disk::new(c.disk.count(), c.disk.contents());
        let open = any::Container::open(disk.clone(), &crate::partition::scan(&*disk).unwrap()[0]).unwrap();
        let r = work::try_volume_in(&open, 0, true).map(|_| ());
        let is_right = if at == 976 { matches!(r, Err(Error::HalfEncrypted)) } else { matches!(r, Err(Error::Unsupported(_))) };
        assert!(is_right, "{r:?}");
        let second = work::try_volume_in(&open, 1, true).unwrap();
        assert!(second.read_only().is_some());
        assert_eq!(second.names("\\"), ["alt", "neu"], "this is the latest state");
        assert!(matches!(second.delete(&w("\\alt")), Err(Error::ReadOnly)));
        assert!(disk.contents() == c.disk.contents());
    }
}

/// Without the record for the key, nothing was ever written to an encrypted volume, not even by a Mac.
#[test]
fn an_encrypted_volume_nobody_has_used() {
    ENCRYPTED.set(true);
    let c = Crafted::with(20_000);
    c.change(|v, w| v.remove_record(w, &key(VOLUME_KEY, KEY)));
    c.fs.flush(None).unwrap();
    let shared = share(&c.disk);
    let (vol, refused) = shared.open_volume(0, key_of(&shared, 0).as_ref()).unwrap();
    assert!(refused.is_some() && vol.children(ROOT).unwrap().is_empty());
}

/// Damage can look like anything. It must not lead to a crash or an endless loop.
#[test]
fn descriptions_that_cannot_be_right() {
    let c = Crafted::with(20_000);
    c.fs.put("\\kurz", &[1; 10_000]);
    c.fs.put("\\neu", b"neu");
    let id = c.id("\\kurz");
    c.change(|v, w| {
        let mut d = v.describe(id)?;
        d.fields.0.iter_mut().find(|f| f.0 == CONTENTS).unwrap().2.truncate(32);
        v.save_description(w, &d)
    });
    // This one does not begin where a block of the file begins.
    c.fs.put("\\schief", &[1; 3 * SIZE]);
    let id = c.id("\\schief");
    c.change(|v, w| {
        let p = v.part_before(id, u64::MAX)?.unwrap();
        v.remove_record(w, &key_at(id, EXTENT, 0))?;
        v.put_part(w, id, Part { at: 5, ..p })
    });
    let far = [c.disk.count(), c.disk.count() - 1, 1 << 40, u64::MAX - 1, u64::MAX];
    for (i, block) in far.into_iter().enumerate() {
        c.fs.put(&format!("\\weit {i}"), &[1; 3 * SIZE]);
        let id = c.id(&format!("\\weit {i}"));
        c.change(|v, w| {
            let p = v.part_before(id, u64::MAX)?.unwrap();
            v.put_part(w, id, Part { block, ..p })
        });
    }
    c.fs.flush(None).unwrap();
    let c = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
    let mut names = vec!["\\kurz".to_string(), "\\schief".to_string()];
    names.extend((0..far.len()).map(|i| format!("\\weit {i}")));
    in_time("this", move || {
        for name in names {
            let h = c.fs.at(&name);
            let results = [
                c.fs.set_size(&h, 100).map(|_| ()),
                c.fs.write(&h, Some(5000), b"x", false).map(|_| ()),
                c.fs.rename(&w("\\neu"), &w(&name), true),
                c.fs.delete(&w(&name)),
            ];
            let _ = c.fs.close(h);
            assert!(results.iter().all(|r| matches!(r, Err(Error::Corrupt(_)))), "{name}: {results:?}");
        }
        assert_eq!(c.fs.get("\\neu"), b"neu");
    });
}

/// Fails if something takes forever.
fn in_time(what: &str, work: impl FnOnce() + Send + 'static) {
    let is_encrypted = ENCRYPTED.get();
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let thread = std::thread::spawn(move || {
        let _done = done;
        ENCRYPTED.set(is_encrypted);
        work();
    });
    let result = wait.recv_timeout(std::time::Duration::from_secs(60));
    assert_ne!(result, Err(std::sync::mpsc::RecvTimeoutError::Timeout), "{what} never ends");
    if let Err(e) = thread.join() {
        eprintln!("{what} has failed");
        std::panic::resume_unwind(e);
    }
}

#[derive(Clone, Copy)]
enum Which {
    /// Everything about files and folders.
    Files,
    /// Which blocks are in use.
    Used,
    /// Where the nodes of the first one are.
    Places,
}

/// All nodes of a tree with the places they are in. The first one is the root.
fn nodes(tree: &Tree, node: &Node, place: &dyn Fn(u64) -> u64, out: &mut Vec<(u64, Vec<u8>)>) {
    out.push((place(node.block.oid()), node.block.to_vec()));
    for i in (0..node.count).filter(|_| node.level > 0) {
        nodes(tree, &tree.child(node, i).unwrap(), place, out);
    }
}

/// Changes nodes of the first volume behind everybody's back. They get a correct checksum, so that nobody
/// notices it before the numbers are used.
fn change_nodes(disk: &Arc<Disk>, which: Which, change: impl FnOnce(&mut Vec<(u64, Vec<u8>)>)) {
    let shared = share(disk);
    let (vol, _) = shared.open_volume(0, key_of(&shared, 0).as_ref()).unwrap();
    let mut all = Vec::new();
    let vault = match which {
        Which::Files => {
            nodes(&vol.tree, &vol.tree.root, &|oid| vol.map.place(oid).unwrap(), &mut all);
            vol.vault.as_ref()
        }
        Which::Used | Which::Places => {
            let map = vol.blocks.at(le64(&vol.head.0, MAP), kind::OBJECT_MAP).unwrap();
            let is_map = matches!(which, Which::Places);
            let tree = if is_map { Tree::at(&vol.blocks, le64(&map, 48)).unwrap() } else { vol.used.clone().unwrap() };
            nodes(&tree, &tree.root, &|no| no, &mut all);
            None
        }
    };
    let before = all.clone();
    change(&mut all);
    for ((place, new), _) in all.into_iter().zip(before).filter(|(new, old)| new != old) {
        let mut new = crate::apfs::blocks::sealed(new);
        if let Some(v) = vault {
            v.encrypt(place, 0, &mut new);
        }
        disk.write_at(place * SIZE as u64, &new).unwrap();
    }
}

/// Where the keys and values of a node are, unless that makes no sense any more.
fn records(node: &[u8]) -> Vec<(Range<usize>, Range<usize>)> {
    let node = Node::new(Block::own(node.to_vec()), le16(node, 32) & ROOT_NODE != 0);
    // Only in the map of objects, all records have the same size.
    node.map_or(Vec::new(), |n| (0..n.count).filter_map(|i| n.place(i, (16, 16)).ok()).collect())
}

fn is_part(node: &[u8], key: &Range<usize>) -> bool {
    key.len() == 16 && node[key.start + 7] >> 4 == EXTENT
}

/// One search finds a part, and another one does not. Without noticing that, nobody would ever be done with it.
#[test]
fn parts_that_cannot_be_found() {
    const BLOCK: u64 = SIZE as u64;
    let c = Crafted::with(20_000);
    let ids = ["\\Loch", "\\Teile"].map(|name| {
        c.fs.put(name, b"x");
        c.id(name)
    });
    c.change(|v, w| {
        for at in [1, 21] {
            v.put_part(w, ids[0], Part { at: at * BLOCK, len: 20 * BLOCK, ..Part::default() })?;
        }
        (1..40).try_for_each(|i| c.fill(v, w, ids[1], 2 * i * BLOCK, &[i as u8; SIZE]))
    });
    c.fs.unmount().unwrap();
    change_nodes(&c.disk, Which::Files, |all| {
        for b in all.iter_mut().map(|n| &mut n.1) {
            for key in parts(b, &ids) {
                let at = le64(b, key.start + 8) / BLOCK;
                let new = match ids.iter().position(|&id| id == le64(b, key.start) << 4 >> 4) {
                    // The same place twice.
                    Some(0) if at == 21 => 1,
                    // Almost all of them are behind the last one.
                    Some(1) if at > 0 && at < 78 => at + 1000,
                    _ => at,
                };
                put_le64(b, key.start + 8, new * BLOCK);
            }
        }
    });
    let c = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
    in_time("this", move || {
        let mut s = c.shared.lock();
        let r = s.change(0, Purpose::Keep, |v, w| v.clear(w, ids[0], 5 * BLOCK, 21 * BLOCK));
        assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
        let r = s.change(0, Purpose::Keep, |v, w| v.shorten(w, ids[1], 100, 1000)).map(|i| i.size);
        assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    });
}

/// Files in many parts, because somebody else always gets the blocks behind them.
struct Neighbours {
    contents: Contents,
    /// What is in the healthy ones.
    good: Vec<Vec<u8>>,
    /// The other ones.
    bad: Vec<u64>,
}

impl Neighbours {
    const BLOCKS: u64 = 5000;

    fn new() -> Neighbours {
        let (c, mut rng) = (Crafted::with(Self::BLOCKS), Rng(11));
        let (mut good, names) = (vec![Vec::new(); 3], (0..8).map(|i| if i < 3 { Self::good(i) } else { Self::bad(i - 3) }));
        let names: Vec<String> = names.collect();
        names.iter().for_each(|n| c.fs.put(n, b""));
        for _ in 0..100 {
            for (i, name) in names.iter().enumerate() {
                let len = SIZE * (1 + rng.below(2));
                let (data, h) = (rng.bytes(len), c.fs.at(name));
                c.fs.write(&h, None, &data, false).unwrap();
                c.fs.close(h).unwrap();
                good.get_mut(i).into_iter().for_each(|g| g.extend(&data));
            }
        }
        let bad = names[3..].iter().map(|n| c.id(n)).collect();
        c.fs.unmount().unwrap();
        Neighbours { contents: c.disk.contents(), good, bad }
    }

    fn good(i: usize) -> String {
        format!("\\gut {i}")
    }

    fn bad(i: usize) -> String {
        format!("\\schlecht {i}")
    }

    /// Changes places in the tree, so that parts of the other files are not found, or found where they are not.
    fn damaged(&self, rng: &mut Rng) -> Arc<Disk> {
        let disk = Disk::new(Self::BLOCKS, self.contents.clone());
        change_nodes(&disk, Which::Files, |all| {
            for b in all.iter_mut().map(|n| &mut n.1) {
                // In a leaf, this is noticed as soon as somebody opens the file.
                let one_in = if le16(b, 34) == 0 { 300 } else { 2 };
                for key in parts(b, &self.bad) {
                    if rng.below(one_in) == 0 {
                        let at = le64(b, key.start + 8);
                        let far = [0, 5, 1 << 40, u64::MAX << 13 >> 1][rng.below(4)];
                        let near = (rng.below(12) * SIZE) as u64;
                        put_le64(b, key.start + 8, [at + near, at.saturating_sub(near), 10 * near, far][rng.below(4)]);
                    }
                }
            }
        });
        disk
    }
}

/// Where the keys of all parts are that belong to one of these files.
fn parts(node: &[u8], ids: &[u64]) -> Vec<Range<usize>> {
    let keys = records(node).into_iter().map(|r| r.0);
    keys.filter(|k| is_part(node, k) && ids.contains(&(le64(node, k.start) << 4 >> 4))).collect()
}

/// Whatever somebody does with a damaged file, it has to come to an end, and all files next to it stay as they
/// are.
#[test]
fn neighbours_of_damaged_files() {
    let files = Arc::new(Neighbours::new());
    for seed in runs(8) {
        let files = files.clone();
        in_time(&format!("seed {seed}"), move || work_next_to_others(&files, &mut Rng(seed * 7919 + 5)));
    }
}

fn work_next_to_others(files: &Neighbours, rng: &mut Rng) {
    crate::apfs::write::DAMAGED.set(true);
    let disk = files.damaged(rng);
    let open = || volume_of(&share(&disk), 0);
    let (mut fs, mut good, mut saved) = (open(), files.good.clone(), files.good.clone());
    let compare = |fs: &any::FileSystem, good: &[Vec<u8>], what: &str| {
        good.iter().enumerate().for_each(|(i, g)| assert!(fs.get(&Neighbours::good(i)) == *g, "{what}: file {i}"));
    };
    for step in 0..100 {
        let path = w(&Neighbours::bad(rng.below(files.bad.len())));
        if let Ok((h, info)) = fs.open(&path) {
            let size = info.size.min(1 << 20) as usize;
            for _ in 0..1 + rng.below(4) {
                let len = 1 + rng.below(9000);
                let _ = match rng.below(5) {
                    0 | 1 => fs.write(&h, Some(rng.below(size + 1) as u64), &vec![7; len], false).map(|_| ()),
                    2 => fs.write(&h, None, &vec![8; len], false).map(|_| ()),
                    3 => fs.set_size(&h, (size - rng.below(size + 1) / 4) as u64).map(|_| ()),
                    _ => fs.read(&h, 0, &mut vec![0; size]).map(|_| ()),
                };
                // A healthy file gets the blocks that are free now.
                let i = rng.below(good.len());
                let (at, len) = (rng.below(good[i].len()), 1 + rng.below(12_000));
                let (data, healthy) = (rng.bytes(len), fs.at(&Neighbours::good(i)));
                if fs.write(&healthy, Some(at as u64), &data, false).is_ok() {
                    let end = good[i].len().max(at + len);
                    good[i].resize(end, 0);
                    good[i][at..at + len].copy_from_slice(&data);
                }
                let _ = fs.close(healthy);
            }
            let _ = fs.close(h);
        }
        if fs.read_only().is_none() {
            compare(&fs, &good, &format!("step {step}"));
        }
        let is_saved = step % 40 == 39 && fs.unmount().is_ok();
        if is_saved || step % 8 == 7 && fs.flush(None).is_ok() {
            saved.clone_from(&good);
        }
        if is_saved || fs.read_only().is_some() {
            // It goes on with what is on the disk.
            drop(fs);
            fs = open();
            good.clone_from(&saved);
            compare(&fs, &good, &format!("step {step}, on the disk"));
        }
    }
}

#[test]
fn nodes_that_cannot_be_right() {
    // The root knows about fewer nodes than there are, and at some point it runs out of them.
    let c = Crafted::with(20_000);
    let names: Vec<String> = (0..600).map(|i| format!("\\Datei {i}")).collect();
    names.iter().for_each(|n| c.fs.put(n, b"x"));
    c.fs.unmount().unwrap();
    change_nodes(&c.disk, Which::Files, |all| {
        let (count, root) = (all.len() as u64, &mut all[0].1);
        assert_eq!(le64(root, SIZE - 8), count);
        put_le64(root, SIZE - 8, 1);
    });
    let c = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
    let results: Vec<_> = names.iter().map(|n| c.fs.delete(&w(n))).collect();
    assert!(results.iter().all(|r| matches!(r, Ok(()) | Err(Error::Corrupt(_)))), "{results:?}");
    assert!(results.iter().any(|r| r.is_err()));

    // All records of this one have the same size, and that is zero.
    let disk = blank(20_000, &[volume("Mac")]);
    change_nodes(&disk, Which::Used, |all| {
        let flags = le16(&all[0].1, 32);
        assert_eq!((flags & FIXED_SIZES, le64(&all[0].1, SIZE - 32)), (0, 0));
        put_le16(&mut all[0].1, 32, flags | FIXED_SIZES);
    });
    let shared = share(&disk);
    let r = FileSystem::open_shared(&shared, 0, key_of(&shared, 0).as_ref()).map(|fs| fs.refused().is_some());
    assert!(matches!(r, Err(Error::Corrupt(_)) | Ok(true)), "{r:?}");

    // A single record that is larger than a node, because its key and its value overlap.
    let c = Crafted::with(20_000);
    c.fs.put("\\a", b"a");
    c.fs.unmount().unwrap();
    change_nodes(&c.disk, Which::Files, |all| {
        let b = &mut all[0].1;
        let last = 56 + 8 * (le32(b, 36) as usize - 1);
        [3000; 3].into_iter().enumerate().for_each(|(i, n)| put_le16(b, last + 2 + 2 * i, n));
    });
    let c = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
    let r = c.fs.create(&w("\\b"), false, &Basics::default()).map(|_| ());
    assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    assert_eq!(c.fs.names("\\"), ["a"]);
}

/// Whatever is wrong with a tree, no change goes on until there is no memory left.
#[test]
fn a_change_without_an_end() {
    let c = Crafted::new();
    c.fs.put("\\a", &[1; 10_000]);
    for is_new in [false, true] {
        let r: Result<()> = c.shared.lock().change(0, Purpose::Add, |v, w| {
            // The same record again and again, or always another one.
            (0..).try_for_each(|i| v.put(w, &key_at(1000, EXTENT, if is_new { i } else { 0 }), &[0; 24]))
        });
        assert!(matches!(&r, Err(Error::Corrupt(why)) if why.contains("an end")), "{r:?}");
        // Nothing of it is left.
        c.check();
    }
    assert_eq!(c.fs.get("\\a"), [1; 10_000]);
    c.fs.put("\\b", b"b");
    c.judge(0);
}

/// Puts strange numbers into a node, mostly where they mean something.
fn strange_numbers(b: &mut [u8], rng: &mut Rng) {
    const STRANGE: [u64; 14] =
        [0, 1, 2, 3999, 4000, 4095, 4096, 1 << 32, 1 << 55, 1 << 56, 1 << 60, u64::MAX, u64::MAX - 1, u64::MAX >> 1];
    for _ in 0..1 + rng.below(3) {
        let strange = if rng.below(4) == 0 { rng.below(4096) as u64 } else { STRANGE[rng.below(STRANGE.len())] };
        let mut known = records(b);
        if rng.below(2) == 0 && known.iter().any(|r| is_part(b, &r.0)) {
            known.retain(|r| is_part(b, &r.0));
        }
        let kind = if known.is_empty() { rng.below(4) } else { rng.below(7) };
        let at = [56 + rng.below(400), 2000 + rng.below(2088), 32 + rng.below(4056)][rng.below(3)];
        match kind {
            0 => b[at] ^= 1 << rng.below(8),
            1 => put_le64(b, at, strange),
            2 => put_le16(b, at, strange as u16),
            // How long the keys and values are, and where.
            3 => (0..1 + rng.below(4)).for_each(|i| put_le16(b, 56 + (at / 2 * 2) % 400 + 2 * i, rng.below(4000) as u16)),
            _ => {
                let (key, value) = known.swap_remove(rng.below(known.len()));
                let spots: Vec<usize> = key.clone().skip(8).chain(value.clone()).step_by(8).filter(|s| s + 8 <= b.len()).collect();
                if !spots.is_empty() {
                    put_le64(b, spots[rng.below(spots.len())], strange);
                }
            }
        }
    }
}

/// Uses every file of a damaged volume in many ways. Errors are fine, but nothing else.
fn use_everything(disk: &Arc<Disk>, rng: &mut Rng) -> Result<()> {
    let open = || -> Result<any::FileSystem> {
        let shared = Shared::open(Container::watch(disk.clone())?, None)?;
        let key = if ENCRYPTED.get() { Some(shared.container.unlock(0, PASSWORD)?) } else { None };
        Ok(any::FileSystem::Apfs(FileSystem::open_shared(&shared, 0, key.as_ref())?, None))
    };
    let mut fs = open()?;
    let names: Vec<String> = fs.open(&w("\\")).and_then(|(h, _)| fs.list(&h))?.entries.iter().map(|e| s(&e.name)).collect();
    if let Ok((h, _)) = fs.open(&w("\\")) {
        let _ = fs.resource_forks(&h);
        let _ = fs.close(h);
    }
    for name in names {
        let path = w(&format!("\\{name}"));
        if let Ok((h, _)) = fs.open(&path) {
            let _ = fs.resource_fork(&h).map(|f| f.map(|f| f.read(0, &mut [0; 9000])));
            let _ = fs.close(h);
        }
        let is_renamed = rng.below(3) == 0;
        for step in 0..5 {
            let done = match step {
                4 if is_renamed => fs.rename(&path, &w("\\Datei 1"), true),
                4 => fs.delete(&path),
                _ => fs.open(&path).and_then(|(h, info)| {
                    let size = info.size.min(1 << 22);
                    let r = match step {
                        0 => fs.read(&h, 0, &mut vec![0; size.min(1 << 20) as usize]).map(|_| ()),
                        1 => fs.write(&h, Some(size / 2), &[7; 5000], false).map(|_| ()),
                        2 => fs.set_size(&h, size / 3).map(|_| ()),
                        _ => fs.write(&h, None, &[8; 700], false).map(|_| ()),
                    };
                    fs.close(h).and(r)
                }),
            };
            if done.is_err() && fs.read_only().is_some() {
                fs = open()?;
            }
        }
        if rng.below(10) == 0 {
            let _ = fs.flush(None);
        }
    }
    fs.flush(None)
}

/// Damage can look like anything. No matter which numbers are in a node, nothing may crash or go on forever.
#[test]
fn strange_numbers_in_nodes() {
    const BLOCKS: u64 = 4000;
    let contents = with_everything(BLOCKS);
    for seed in runs(40) {
        let contents = contents.clone();
        in_time(&format!("seed {seed}"), move || {
            crate::apfs::write::DAMAGED.set(true);
            let (mut rng, disk) = (Rng(seed * 104_729 + 7), Disk::new(BLOCKS, contents));
            let which = [Which::Files, Which::Files, Which::Used, Which::Places][rng.below(4)];
            change_nodes(&disk, which, |all| {
                let n = rng.below(all.len());
                strange_numbers(&mut all[n].1, &mut rng);
            });
            let _ = use_everything(&disk, &mut rng);
        });
    }
}

/// Nobody knows what it means if parts of a file say something else about their encryption than usual. Such a
/// file can still be read, but it stays as it is.
#[test]
fn parts_with_unknown_properties() {
    let c = Crafted::with(20_000);
    let is_encrypted = ENCRYPTED.get();
    let unusual: &[fn(&mut Part)] = if is_encrypted {
        &[|p| p.properties = 0, |p| p.properties = 3, |p| (p.block, p.encrypted_at) = (0, 7), |p| (p.block, p.properties) = (0, 2)]
    } else {
        &[|p| p.properties = CLOSED, |p| p.encrypted_at = 7, |p| (p.block, p.properties) = (0, CLOSED), |p| (p.block, p.encrypted_at) = (0, 7)]
    };
    for (i, change) in unusual.iter().enumerate() {
        c.fs.put(&format!("\\{i}"), &[1; 3 * SIZE]);
        let id = c.id(&format!("\\{i}"));
        c.change(|v, w| {
            let mut p = v.part_before(id, u64::MAX)?.unwrap();
            change(&mut p);
            v.put_part(w, id, p)
        });
    }
    // And this one refers to a key that does not exist.
    let last = unusual.len();
    c.fs.put(&format!("\\{last}"), &[1; 3 * SIZE]);
    let id = c.id(&format!("\\{last}"));
    if is_encrypted {
        c.change(|v, w| {
            let mut d = v.describe(id)?;
            put_le64(&mut d.fields.0.iter_mut().find(|f| f.0 == CONTENTS).unwrap().2, 16, u64::MAX);
            v.save_description(w, &d)
        });
    }
    c.fs.flush(None).unwrap();
    let c = Crafted::open(Disk::new(c.disk.count(), c.disk.contents()), Mutex::default());
    let newest = || Container::open(c.disk.clone()).unwrap().xid();
    let before = newest();
    if is_encrypted {
        let h = c.fs.at(&format!("\\{last}"));
        assert!(matches!(c.fs.write(&h, Some(5), b"x", false), Err(Error::Denied(_))));
        c.fs.close(h).unwrap();
        assert_eq!(c.fs.get(&format!("\\{last}")), [1; 3 * SIZE]);
    }
    for i in 0..last {
        let h = c.fs.at(&format!("\\{i}"));
        let denied = [
            c.fs.write(&h, Some(5), b"x", false).map(|_| ()),
            c.fs.write(&h, None, b"x", false).map(|_| ()),
            c.fs.set_size(&h, 5).map(|_| ()),
            c.fs.delete(&w(&format!("\\{i}"))),
        ];
        assert!(denied.iter().all(|r| matches!(r, Err(Error::Denied(_)))), "{i}: {denied:?}");
        c.fs.close(h).unwrap();
    }
    c.fs.unmount().unwrap();
    assert_eq!(newest(), before, "there was nothing to save");
}

/// Everything above, with an encrypted volume.
macro_rules! encrypted {
    ($($name:ident)*) => {
        mod encrypted {
            $(#[test]
            fn $name() {
                if !super::only_encrypted() {
                    super::ENCRYPTED.set(true);
                    super::$name();
                }
            })*
        }
    };
}
encrypted! {
    a_file_with_several_names
    copies_that_share_their_contents
    compressed_files
    files_with_holes
    links_and_large_attributes
    what_needs_more_care_is_left_alone
    a_change_happens_completely_or_not_at_all
    files_all_over_a_large_disk
    a_file_in_many_parts_is_replaced
    a_checkpoint_while_a_file_is_replaced
    a_file_with_something_unknown_stays
    a_failed_write_does_not_make_a_file_longer
    a_change_that_was_never_finished
    properties_that_depend_on_the_contents
    power_failures_with_links_and_copies
    remains_of_a_snapshot
    parts_with_unknown_properties
    a_volume_only_a_mac_can_open
    descriptions_that_cannot_be_right
    parts_that_cannot_be_found
    neighbours_of_damaged_files
    nodes_that_cannot_be_right
    a_change_without_an_end
    strange_numbers_in_nodes
    special_files_get_no_contents
    a_mac_was_interrupted
    random_work_in_trouble
}

/// While somebody searches a damaged list of files, others go on with writing. As long as that takes, everything in the state
/// that was on the disk before has to stay there, however many checkpoints follow.
#[test]
fn nobody_overwrites_what_is_searched() {
    let c = Crafted::with(3000);
    (0..300).for_each(|i| c.fs.put(&format!("\\Datei {i}"), &[i as u8; 100]));
    c.fs.put("\\offen", b"x");
    let h = c.fs.at("\\offen");
    let write = |count: usize| {
        for i in 0..count {
            c.fs.write(&h, Some(0), &[i as u8; 20_000], false).unwrap();
            c.fs.flush(None).unwrap();
        }
    };
    // Only what a search really reads: all nodes of the volume, where they are now.
    let nodes = || -> Vec<u64> {
        let s = c.shared.lock();
        let vol = s.volume(0).unwrap().vol.on_disk();
        vol.map.all().into_iter().filter_map(|oid| vol.map.place_of(oid)).collect()
    };
    let read = |all: &[u64]| -> Vec<Vec<u8>> {
        let block = |no: &u64| { let mut b = vec![0; SIZE]; c.disk.read_at(no * SIZE as u64, &mut b).unwrap(); b };
        all.iter().map(block).collect()
    };
    let held = c.shared.begin_search().unwrap();
    let all = nodes();
    let before = read(&all);
    assert!(all.len() > 20);
    write(60);
    assert!(read(&all) == before, "a node was overwritten");
    drop(held);
    // Afterwards, the space is used again as always.
    write(60);
    assert!(read(&all) != before);
    c.fs.close(h).unwrap();
    c.fs.unmount().unwrap();
}
