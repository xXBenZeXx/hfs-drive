//! Tests with things only a Mac creates: hard links, copies that share their contents, compressed
//! files, files with holes, links and large attributes. They are put together by hand here.

use super::*;
use crate::any;
use crate::apfs::container::Container;
use crate::apfs::files::FileSystem;
use crate::apfs::shared::{Purpose, Shared};
use crate::crafted::support::blank::*;
use crate::crafted::support::check::{Report, check};
use crate::crafted::support::*;
use crate::device::BlockDevice;
use crate::fs::Basics;
use std::sync::Mutex;
use std::sync::atomic::Ordering as Atomic;

/// A folder for images that a Mac is going to judge, see `tests/apfs_for_mac.rs`.
fn for_mac() -> Option<std::ffi::OsString> {
    std::env::var_os("APFS_FOR_MAC")
}

fn share(disk: &Arc<Disk>) -> Arc<Shared> {
    Shared::open(Container::watch(disk.clone()).unwrap()).unwrap()
}

/// One of the volumes, the way everybody else gets it.
fn volume_of(shared: &Arc<Shared>, number: usize) -> any::FileSystem {
    any::FileSystem::Apfs(FileSystem::open_shared(shared, number, None).unwrap(), None)
}

struct Crafted {
    disk: Arc<Disk>,
    shared: Arc<Shared>,
    fs: any::FileSystem,
    /// Every state that was checked, for another program that knows the format.
    states: Mutex<Vec<(String, u64, Contents)>>,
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
        Crafted { fs: volume_of(&shared, 0), disk, shared, states }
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
        check(self.disk.count(), &self.disk.contents()).unwrap_or_else(|e| panic!("state {no}: {e}"))
    }

    /// The end of a test. Another program looks at every state, except for the first ones.
    #[track_caller]
    fn judge(self, skip: usize) {
        let states = self.states.lock().unwrap();
        if let Some(folder) = for_mac() {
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
        Crafted::open(self.disk, self.states)
    }

    fn id(&self, path: &str) -> u64 {
        self.fs.lookup(&w(path)).unwrap().id
    }

    /// Writes contents that belong to an attribute or a file.
    fn fill(&self, v: &mut Volume, w: &mut Writer, stream: u64, at: u64, data: &[u8]) -> Result<()> {
        let (start, end) = w.space.reserve(None, data.len().div_ceil(SIZE) as u64, crate::apfs::space::For::Contents)?;
        assert!((end - start) as usize * SIZE >= data.len());
        self.disk.write_at(start * SIZE as u64, data)?;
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
                [stream, data.len() as u64, blocks, 0, data.len() as u64, 0].map(u64::to_le_bytes).concat()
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
            v.put_part(w, id, Part { at: size, len: 20 * size, block: 0 })?;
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
                    c.disk.write_at(block * SIZE as u64, &vec![i as u8; 3 * SIZE])?;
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
            c.disk.write_at(block * SIZE as u64, &[letter; SIZE])?;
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
        let refused = shared.open_volume(0, None).unwrap().1;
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
        v.put_part(w, id, Part { at: 0, len: 16 * size, block: 0 })?;
        let mut d = v.describe(id)?;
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
            v.put_part(w, id, Part { at: size, len: 20 * size, block: 0 })?;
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
