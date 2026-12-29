//! The second part that files on a Mac can have. Somebody who copies a drive must get all of them, or hear about it.
mod support;
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::{BlockDevice, SubDevice};
use hfsplus::partition::scan;
use hfsplus::volume::ReadOnly;
use hfsplus::{Error, Result};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use support::apfs::Volume;
use support::crypt::Encryption;
use support::damage::Failing;
use support::forks::*;
use support::*;

/// Opens the only volume on a disk or in an image.
fn open(dev: Arc<dyn BlockDevice>, password: Option<&str>) -> Result<FileSystem> {
    let part = scan(&*dev)?.into_iter().find(|p| p.content.is_readable()).ok_or(Error::NotFound)?;
    if !Container::is_in(&part) {
        return FileSystem::open_volume(Arc::new(SubDevice::new(dev, part.offset, part.len)), false);
    }
    let container = Container::open(dev, &part)?;
    let key = password.map(|p| container.unlock(0, p)).transpose()?;
    container.open_volume(0, key.as_ref(), false)
}

fn list(fs: &FileSystem, folder: &str) -> Vec<(String, Option<u64>)> {
    let h = fs.at(folder);
    let mut all: Vec<_> = fs.resource_forks(&h).unwrap().iter().map(|(n, size)| (s(n), *size)).collect();
    fs.close(h).unwrap();
    all.sort();
    all
}

/// The notes of the Finder and the resource fork of a file, read in parts of a strange size.
fn fork_of(fs: &FileSystem, path: &str) -> Option<([u8; 32], Vec<u8>)> {
    let h = fs.at(path);
    let fork = fs.resource_fork(&h).unwrap_or_else(|e| panic!("{path}: {e}"));
    fs.close(h).unwrap();
    let fork = fork?;
    let (mut all, mut part) = (Vec::new(), [0; 4001]);
    while let n @ 1.. = fork.read(all.len() as u64, &mut part).unwrap() {
        all.extend_from_slice(&part[..n]);
    }
    assert_eq!(all.len() as u64, fork.size());
    let (finder, fork) = apart(&all);
    Some((finder.try_into().unwrap(), fork.to_vec()))
}

/// Notes of the Finder that only have the type of a file and the program it belongs to.
fn notes(kind: &[u8; 8]) -> [u8; 32] {
    let mut all = [0; 32];
    all[..8].copy_from_slice(kind);
    all
}

#[test]
fn on_hfs_plus() {
    let (large, other, small) = (Rng(1).bytes(300_000), Rng(2).bytes(250_000), b"klein".to_vec());
    for (name, step) in [("journaled", 1), ("sensitive", 2), ("small512", 7), ("plain", 1000)] {
        let (dev, fs) = mount(image(name), true);
        fs.mkdir("\\Schriften");
        fs.put("\\Schriften\\Überschrift", b"");
        fs.put("\\Programm", b"Daten");
        fs.put("\\Text.txt", b"nur Text");
        fs.put("\\Bild.jpg", &small);
        fs.unmount().unwrap();
        // The first two of them are in hundreds of pieces.
        let files: [WithFork; 3] = [("\\Schriften\\Überschrift", b"FFILDMOV", &large), ("\\Programm", b"APPLttxt", &other), ("\\Bild.jpg", b"JPEG8BIM", &small)];
        let data = with_forks(dev.snapshot(), step, &files);
        fsck(name, data.clone());
        let fs = open(MemDevice::new(data), None).unwrap();
        assert_eq!(list(&fs, "\\"), [("Bild.jpg".into(), Some(size_with(5))), ("Programm".into(), Some(size_with(250_000)))], "{name}");
        assert_eq!(list(&fs, "\\Schriften"), [("Überschrift".into(), Some(size_with(300_000)))]);
        for (path, kind, data) in files {
            assert!(fork_of(&fs, path) == Some((notes(kind), data.to_vec())), "{name}: {path}");
        }
        assert_eq!(fork_of(&fs, "\\Text.txt"), None);
        // The contents are what they were, and nobody else sees the forks.
        assert_eq!((fs.get("\\Schriften\\Überschrift"), fs.get("\\Programm")), (vec![], b"Daten".to_vec()));
        assert_eq!(fs.names("\\"), ["Bild.jpg", "Programm", "Schriften", "Text.txt"]);
        let h = fs.at("\\Bild.jpg");
        assert!(matches!(fs.resource_forks(&h), Err(Error::NotADirectory)));
        fs.close(h).unwrap();
        assert_eq!(fork_of(&fs, "\\Schriften"), None);
    }
}

/// Every link shows the file it leads to, so it has the resource fork of that file. macOS puts the contents of compressed
/// files into their resource forks, and those are none.
#[test]
fn links_and_compressed_files() {
    let data = with_forks(image("special"), 3, &[("\\Dokumente\\Ziel.txt", b"TEXTttxt", b"Stile")]);
    let fs = open(MemDevice::new(data), None).unwrap();
    let five = |names: &[&str]| names.iter().map(|n| (n.to_string(), Some(size_with(5)))).collect::<Vec<_>>();
    let mut top = five(&["absolut", "mit Volume", "relativ", "ueber zwei"]);
    top.insert(0, ("Klassik".into(), Some(size_with(20_000))));
    assert_eq!(list(&fs, "\\"), top);
    assert_eq!(list(&fs, "\\Dokumente"), five(&["Ziel.txt", "durch Ordnerlink"]));
    assert_eq!(list(&fs, "\\Dokumente\\tief"), five(&["hoch"]));
    assert_eq!(list(&fs, "\\gepackt"), []);
    assert_eq!((fork_of(&fs, "\\gepackt\\zlib"), fork_of(&fs, "\\Ordnerlink")), (None, None));
    assert_eq!(fork_of(&fs, "\\relativ"), Some((notes(b"TEXTttxt"), b"Stile".to_vec())));
}

/// The image was made by hfsutils, see `content` for what is in the files.
#[test]
fn on_old_hfs() {
    let content = |n: usize, len: usize| (0..len).map(|k| (31 * n + 7 * k + k / 251) as u8).collect::<Vec<u8>>();
    let fs = open(MemDevice::new(image("forks")), None).unwrap();
    assert_eq!(fs.read_only(), Some(ReadOnly::OldFormat));
    assert_eq!(list(&fs, "\\"), [("In many pieces".into(), Some(size_with(60_000)))]);
    assert_eq!(list(&fs, "\\Fonts"), [("Font".into(), Some(size_with(5000))), ("One byte".into(), Some(size_with(1))), ("Program".into(), Some(size_with(40_000)))]);
    let files = [("Font", b"FFILDMOV", 0, 0, 5000), ("Program", b"APPLttxt", 1, 3000, 40_000), ("One byte", b"rsrcRSED", 4, 1, 1)];
    for (name, kind, n, size, fork) in files {
        let (path, (finder, found)) = (format!("\\Fonts\\{name}"), fork_of(&fs, &format!("\\Fonts\\{name}")).unwrap());
        assert!(finder[..8] == *kind && found == content(n + 100, fork) && fs.get(&path) == content(n, size), "{name}");
    }
    let (finder, fork) = fork_of(&fs, "\\In many pieces").unwrap();
    // This one is hidden, and only the Finder knows that.
    assert!(finder[..10] == *b"APPLMANY\x40\0" && fork == content(105, 60_000) && fs.get("\\In many pieces") == content(5, 60_000));
    assert_eq!((fork_of(&fs, "\\Fonts\\Nothing"), fork_of(&fs, "\\Fonts\\Only contents"), fork_of(&fs, "\\Fonts")), (None, None, None));

    // More notes of the Finder are in another place. Some of them only mean something on this disk.
    let mut disk = image("forks");
    let name = disk.windows(5).position(|x| x == b"\x04Font").unwrap();
    let record = (name + 5).next_multiple_of(2);
    assert_eq!(disk[record..record + 2], [2, 0]);
    disk[record + 56..record + 72].copy_from_slice(b"IcUnusedSxCoFold");
    let (finder, fork) = fork_of(&open(MemDevice::new(disk), None).unwrap(), "\\Fonts\\Font").unwrap();
    assert!(finder[..8] == *b"FFILDMOV" && finder[16..] == *b"\0\0\0\0\0\0\0\0SxCo\0\0\0\0" && fork == content(100, 5000));
}

fn on_apfs_with(encryption: Option<Encryption>) -> support::apfs::Container {
    let mut v = Volume::new("Mac");
    v.encryption = encryption;
    v.folder("/Schriften");
    for (path, kind, fork, is_large) in [
        ("/Schriften/Überschrift", b"FFILDMOV", Rng(1).bytes(200_000), true),
        ("/Schriften/klein", b"FFILDMOV", Rng(2).bytes(500), false),
        ("/Programm", b"APPLttxt", Rng(3).bytes(9_000), true),
    ] {
        let f = v.file(path, if path == "/Programm" { b"Daten" } else { b"" });
        f.kind = *kind;
        f.attributes.push(("com.apple.ResourceFork", fork, is_large));
        f.attributes.push(("com.apple.quarantine", b"0081;".to_vec(), false));
    }
    // An empty one is none.
    v.file("/leer", b"x").attributes.push(("com.apple.ResourceFork", Vec::new(), false));
    v.file("/Text.txt", b"nur Text");
    v.compressed("/gepackt", 4, &[7; 100_000]);
    v.link("/Verweis", "Programm");
    v.link("/ins Leere", "nirgends");
    v.second_name("/zweiter Name", "/Programm");
    support::apfs::Container::with(600, vec![v])
}

fn check_apfs(fs: &FileSystem) {
    let top = ["Programm", "Verweis", "zweiter Name"].map(|n| (n.to_string(), Some(size_with(9000))));
    assert_eq!(list(fs, "\\"), top);
    assert_eq!(list(fs, "\\Schriften"), [("klein".into(), Some(size_with(500))), ("Überschrift".into(), Some(size_with(200_000)))]);
    let same = |path: &str, kind: &[u8; 8], fork: Vec<u8>| assert!(fork_of(fs, path) == Some((notes(kind), fork)), "{path}");
    same("\\Schriften\\Überschrift", b"FFILDMOV", Rng(1).bytes(200_000));
    same("\\Schriften\\klein", b"FFILDMOV", Rng(2).bytes(500));
    same("\\Programm", b"APPLttxt", Rng(3).bytes(9_000));
    same("\\Verweis", b"APPLttxt", Rng(3).bytes(9_000));
    for path in ["\\leer", "\\Text.txt", "\\gepackt", "\\ins Leere", "\\Schriften"] {
        assert_eq!(fork_of(fs, path), None, "{path}");
    }
    assert!(fs.get("\\gepackt") == [7; 100_000] && fs.get("\\Programm") == b"Daten");
}

#[test]
fn on_apfs() {
    check_apfs(&open(MemDevice::new(on_apfs_with(None).disk), None).unwrap());
    let secret = on_apfs_with(Some(Encryption::with(&["geheim"])));
    check_apfs(&open(MemDevice::new(secret.disk), Some("geheim")).unwrap());
}

/// Every backup has its own state of a file.
#[test]
fn in_older_backups() {
    let mut c = support::apfs::time_machine(None);
    let path = |date: &str| format!("/{date}.previous/Macintosh HD - Data/Brief.txt");
    let v = &mut c.volumes[0];
    v.item_at(&path(support::apfs::DATES[2])).attributes.push(("com.apple.ResourceFork", b"neu".to_vec(), false));
    c.commit();
    let fs = open(MemDevice::new(c.disk), None).unwrap();
    let forks = |date: &str| list(&fs, &format!("\\{date}\\Macintosh HD - Data"));
    let now = fs.names("\\").into_iter().find(|n| n.ends_with(".previous")).unwrap();
    let size = Some(size_with(3));
    assert_eq!(forks(&now), [("Brief.txt".into(), size), ("Verweis".into(), size)]);
    assert!(support::apfs::DATES.iter().all(|d| forks(d).is_empty()));
}

/// Somebody deletes a file while its resource fork is being read. Other files can get its place on the disk then.
#[test]
fn a_deleted_file() {
    let (dev, fs) = mount(image("plain"), true);
    fs.put("\\Programm", b"Daten");
    fs.unmount().unwrap();
    let data = with_forks(dev.snapshot(), 9, &[("\\Programm", b"APPLttxt", &[7; 20_000])]);
    let (_, fs) = mount(data, true);
    let h = fs.at("\\Programm");
    let fork = fs.resource_fork(&h).unwrap().unwrap();
    let mut part = [0; 5000];
    assert!(fork.read(0, &mut part).unwrap() == 5000 && part[BEFORE_FORK..] == [7; 5000 - BEFORE_FORK]);
    fs.rm("\\Programm");
    fs.flush(None).unwrap();
    fs.put("\\neu", &[9; 40_000]);
    assert!(matches!(fork.read(0, &mut part), Err(Error::NotFound)));
    fs.close(h).unwrap();
}

/// A disk that is away for a moment. Nobody may think that there are no resource forks.
#[test]
fn a_disk_without_an_answer() {
    let (dev, fs) = mount(image("plain"), true);
    const COUNT: usize = 1500;
    let names: Vec<String> = (0..COUNT).map(|i| format!("\\Datei {i:04}")).collect();
    names.iter().for_each(|n| fs.put(n, b""));
    fs.unmount().unwrap();
    let files: Vec<WithFork> = names.iter().map(|n| (n.as_str(), b"TEXTttxt", &b"Stil"[..])).collect();
    let mut v = Volume::new("Mac");
    names.iter().for_each(|n| v.file(&n.replace('\\', "/"), b"").attributes.push(("com.apple.ResourceFork", b"Stil".to_vec(), false)));
    for disk in [with_forks(dev.snapshot(), 1, &files), support::apfs::Container::with(1500, vec![v]).disk] {
        let used: Vec<u64> = disk.chunks(4096).zip(0..).filter(|(b, _)| b.iter().any(|x| *x != b[0])).map(|(_, i)| i).collect();
        let mut without = 0;
        // Something of the list can be in memory already, so the answer is missing from different places on.
        for &first in used.iter().step_by(used.len() / 20) {
            let dev = Failing::new(disk.clone(), Vec::new(), 0);
            let fs = open(dev.clone(), None).unwrap();
            let h = fs.at("\\");
            dev.fail_at(vec![first * 4096..u64::MAX], 0);
            match fs.resource_forks(&h) {
                Err(Error::Io(_)) => without += 1,
                Err(e) => panic!("{first}: {e}"),
                Ok(mut all) => {
                    all.sort();
                    // If only some places stay unreadable, that counts as damage. Then a file is missing in the list as
                    // well, or it cannot be opened, and whoever copies it hears about that.
                    let files = fs.list(&h).unwrap();
                    assert!(files.entries.len() == COUNT || !files.is_whole, "{first}");
                    assert!(fs.describe_damage().is_some() || all.iter().all(|f| f.1.is_some()), "{first}");
                    let is_listed = |name: &[u16]| all.binary_search_by(|f| f.0[..].cmp(name)).is_ok();
                    let cannot_be_opened = |name: &[u16]| fs.open(&[&w("\\"), name].concat()).is_err();
                    assert!(files.entries.iter().all(|e| is_listed(&e.name) || cannot_be_opened(&e.name)), "{first}");
                }
            }
            dev.fail_at(Vec::new(), 0);
            if fs.describe_damage().is_none() {
                assert_eq!(fs.resource_forks(&h).unwrap().len(), COUNT, "{first}");
            }
            fs.close(h).unwrap();
        }
        assert!(without > 0);
    }
}

/// All files with their contents and resource forks.
type All = BTreeMap<String, (Vec<u8>, Option<Vec<u8>>)>;

fn all_files(fs: &FileSystem, folder: &str, out: &mut All) {
    for name in fs.names(&format!("{folder}\\")) {
        let path = format!("{folder}\\{name}");
        if fs.lookup(&w(&path)).unwrap().folder {
            all_files(fs, &path, out);
        } else {
            out.insert(path.clone(), (fs.get(&path), fork_of(fs, &path).map(|f| f.1)));
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum How {
    Unreadable,
    Zeros,
    Garbage,
}

/// What has become of the resource forks.
#[derive(Debug, Default)]
struct Sums {
    good: usize,
    lost: usize,
    /// Parts of the good ones that are lost.
    gaps: usize,
    /// Files that never had one, but nobody knows that any more.
    unknown: Vec<String>,
    /// Files that lost theirs without a word.
    silent: Vec<String>,
}

/// Looks at everything that can still be found. A resource fork is right, or somebody hears about it.
fn check_broken(what: &str, fs: &FileSystem, folder: &str, right: &All, sums: &mut Sums) {
    let Ok((h, _)) = fs.open(&w(&format!("{folder}\\"))) else { return };
    let (Ok(entries), Ok(forks)) = (fs.list(&h), fs.resource_forks(&h)) else { return };
    fs.close(h).unwrap();
    for e in entries.entries {
        let path = format!("{folder}\\{}", s(&e.name));
        if e.info.folder {
            check_broken(what, fs, &path, right, sums);
            continue;
        }
        let Some((_, wanted)) = right.get(&path) else { continue };
        let Ok((h, _)) = fs.open(&w(&path)) else { continue };
        let (listed, fork) = (forks.iter().any(|f| f.0 == e.name), fs.resource_fork(&h));
        let _ = fs.close(h);
        match (wanted, fork) {
            (None, Err(Error::Corrupt(_))) if listed => sums.unknown.push(path),
            (None, fork) => assert!(matches!(fork, Ok(None)) && !listed, "{what}: {path} has got a resource fork"),
            (Some(_), Ok(None)) => sums.silent.push(path),
            (Some(_), Err(_)) => {
                assert!(listed, "{what}: {path} is not in the list");
                sums.lost += 1;
            }
            (Some(wanted), Ok(Some(fork))) => {
                assert!(listed && fork.size() == size_with(wanted.len()), "{what}: {path}");
                for (i, part) in wanted.chunks(4096).enumerate() {
                    let mut buf = vec![0; part.len()];
                    match fork.read((i * 4096 + BEFORE_FORK) as u64, &mut buf) {
                        // A few bytes cannot be told from anything else, see `is_contents`.
                        Ok(_) => assert!(buf == part || part.len() <= 8, "{what}: wrong contents in {path}"),
                        Err(_) => sums.gaps += 1,
                    }
                }
                sums.good += 1;
            }
        }
    }
}

const ALL: [How; 3] = [How::Unreadable, How::Zeros, How::Garbage];

/// A disk on which one place has something else, or cannot be read. All of them share the rest.
struct Broken {
    disk: Arc<Vec<u8>>,
    place: Range<usize>,
    new: Option<Vec<u8>>,
}

impl BlockDevice for Broken {
    fn size(&self) -> u64 {
        self.disk.len() as u64
    }
    fn sector_size(&self) -> u32 {
        512
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let all = offset as usize..offset as usize + buf.len();
        buf.copy_from_slice(self.disk.get(all.clone()).ok_or(std::io::ErrorKind::UnexpectedEof)?);
        let both = self.place.start.max(all.start)..self.place.end.min(all.end);
        if both.start < both.end {
            let Some(new) = &self.new else {
                // Nobody may use what a failed attempt leaves behind.
                buf.fill(0xEE);
                return Err(std::io::Error::other("bad place"));
            };
            buf[both.start - all.start..both.end - all.start].copy_from_slice(&new[both.start - self.place.start..both.end - self.place.start]);
        }
        Ok(())
    }
    fn write_at(&self, _: u64, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }
    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Every single block with something that is not contents of a file is broken once, in these ways. With contents, only
/// the disk can tell that something is wrong. `has_end_of` is about the few cases in which nobody can know everything.
fn every_place(name: &str, disk: Vec<u8>, block: usize, ways: &[How], has_end_of: fn(&[u8], usize, &str) -> Option<bool>) -> Sums {
    let mut right = All::new();
    all_files(&open(MemDevice::new(disk.clone()), None).unwrap(), "", &mut right);
    let contents: Vec<&[u8]> = right.values().flat_map(|(data, fork)| [Some(data), fork.as_ref()]).flatten().map(|d| &d[..]).collect();
    // The unused end of a block does not matter.
    let is_contents = |b: &[u8]| contents.iter().any(|c| c.chunks(block).any(|c| c.len() > 8 && b.starts_with(c)));
    let used: Vec<Range<usize>> = (0..disk.len() / block).map(|i| i * block..(i + 1) * block).filter(|r| disk[r.clone()].iter().any(|b| *b != disk[r.start])).collect();
    let (disk, total) = (Arc::new(disk.clone()), std::sync::Mutex::new(Sums::default()));
    for_all(used.len(), |n| {
        let place = used[n].clone();
        for &how in ways {
            let what = format!("{name}, {how:?} at {}", place.start);
            let new = match how {
                How::Unreadable => None,
                _ if is_contents(&disk[place.clone()]) => continue,
                How::Zeros => Some(vec![0; block]),
                How::Garbage => Some(Rng(n as u64 + 5).bytes(block)),
            };
            let mut now = Sums::default();
            if let Ok(fs) = open(Arc::new(Broken { disk: disk.clone(), place: place.clone(), new }), None) {
                check_broken(&what, &fs, "", &right, &mut now);
            }
            let ends = |path: &String| has_end_of(&disk, place.start, path);
            assert!(now.unknown.iter().all(|p| ends(p).is_some()), "{what}: {:?} should be known", now.unknown);
            assert!(now.silent.iter().all(|p| ends(p) == Some(true)), "{what}: {:?} are missing without a word", now.silent);
            let mut all = total.lock().unwrap();
            (all.good, all.lost, all.gaps) = (all.good + now.good, all.lost + now.lost, all.gaps + now.gaps);
            all.unknown.append(&mut now.unknown);
            all.silent.append(&mut now.silent);
        }
    });
    let all = total.into_inner().unwrap();
    println!("{name}: {} places, {} good, {} lost, {} parts, {} unknown, {} silent", used.len(), all.good, all.lost, all.gaps, all.unknown.len(), all.silent.len());
    all
}

fn never(_: &[u8], _: usize, _: &str) -> Option<bool> {
    None
}

#[test]
fn every_single_place_in_hfs_plus() {
    let (dev, fs) = mount(image("tiny"), true);
    fs.mkdir("\\Ordner");
    let names: Vec<String> = (0..60).map(|i| format!("\\{}Datei mit Nummer {i:02}", if i % 3 == 0 { "Ordner\\" } else { "" })).collect();
    names.iter().for_each(|n| fs.put(n, format!("Inhalt von {n}").as_bytes()));
    fs.unmount().unwrap();
    // Two of them are in many pieces.
    let forks: Vec<Vec<u8>> = (0..40).map(|i| Rng(i + 1).bytes(if i < 2 { 90_000 } else { 700 })).collect();
    let files: Vec<WithFork> = names.iter().zip(&forks).map(|(n, f)| (n.as_str(), b"TEXTttxt", &f[..])).collect();
    let all = every_place("HFS+", with_forks(dev.snapshot(), 1, &files), 4096, &ALL, never);
    assert!(all.good > 10 * all.lost && all.gaps > 0);
}

/// If this sector of the list of files on HFS+ says whether a file has a resource fork: whether its record is the last one in
/// its node. This looks at the disk without the help of the program.
fn has_end_of(disk: &[u8], sector: usize, path: &str) -> Option<bool> {
    let number = |at: usize, len: usize| disk[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b));
    let first = number(1024 + 272 + 16, 4) * number(1024 + 40, 4);
    let size = number(first + 14 + 18, 2);
    let node = first + (sector - first) / size * size;
    let place = |i: usize| node + number(node + size - 2 * (i + 1), 2);
    let (is_leaf, count) = (disk[node + 8] == 0xFF, number(node + 10, 2));
    // Two is the kind of a file. How large its resource fork is comes 80 bytes in front of the end.
    let name = [path[1..].encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>(), vec![0, 2]].concat();
    let is_it = |i: &usize| disk[place(*i) + 8..].starts_with(&name) && place(i + 1) - 80 < sector + 512 && place(i + 1) - 72 > sector;
    (0..count).filter(|_| is_leaf).find(is_it).map(|i| i + 1 == count)
}

/// Many programs that copy a failing disk put zeros in the place of every sector they could not read. The record of a file can
/// be cut between its two parts then, and the first one is still good. If it was the last record in its node, it looks as if
/// there had never been a second one, and nothing on the disk tells the difference.
#[test]
fn every_single_sector_in_hfs_plus() {
    let (dev, fs) = mount(image("plain"), true);
    // Some names are so long that there are sectors in which no record begins.
    let long = |i: usize| if i % 5 == 0 { 30 + i % 20 } else { i % 9 };
    let names: Vec<String> = (0..500).map(|i| format!("\\{i:03}{}", " Name".repeat(long(i)))).collect();
    names.iter().for_each(|n| fs.put(n, b"Inhalt"));
    fs.unmount().unwrap();
    let forks: Vec<Vec<u8>> = (0..500).map(|i| Rng(i + 1).bytes(300)).collect();
    let files: Vec<WithFork> = names.iter().zip(&forks).filter(|(n, _)| n.as_bytes()[2] % 2 == 0).map(|(n, f)| (n.as_str(), b"TEXTttxt", &f[..])).collect();
    let all = every_place("HFS+, sectors", with_forks(dev.snapshot(), 1, &files), 512, &[How::Zeros], has_end_of);
    assert!(all.good > 1000 * all.lost && all.lost > 20 && !all.unknown.is_empty() && !all.silent.is_empty());
}

#[test]
fn every_single_place_in_old_hfs() {
    let all = every_place("HFS", image("forks"), 512, &ALL, never);
    assert!(all.good > 10 * all.lost && all.gaps > 0);
}

#[test]
fn every_single_place_in_apfs() {
    let mut v = Volume::new("Mac");
    v.folder("/Ordner");
    for i in 0..60u64 {
        let f = v.file(&format!("/{}Datei mit Nummer {i:02}", if i % 3 == 0 { "Ordner/" } else { "" }), format!("Inhalt {i}").repeat(30).as_bytes());
        if i < 40 {
            // Two of these do not fit into one node, so a file and its resource fork are often in different ones.
            f.attributes.push(("com.apple.ResourceFork", Rng(i + 1).bytes([2500, 9000][i as usize % 2]), i % 2 == 1));
        }
    }
    let disk = support::apfs::Container::with(500, vec![v]).disk;
    let all = every_place("APFS", disk, 4096, &ALL, never);
    assert!(all.good > 10 * all.lost && all.gaps > 0 && all.lost > 0);
}

/// Wrong numbers in the lists of an old volume can look like anything. Nothing may crash or go on forever.
#[test]
fn strange_numbers_on_old_hfs() {
    let good = image("forks");
    let number = |at: usize, len: usize| good[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b));
    // Both lists begin with their first piece.
    let place = |at: usize| number(1024 + 28, 2) * 512 + number(1024 + at, 2) * number(1024 + 20, 4);
    let lists = [(1024, 162), (place(134), 512 * 6), (place(150), 512 * 8)];
    for_all(4000, |n| {
        let (mut rng, mut data) = (Rng(n as u64 * 31 + 7), good.clone());
        for _ in 0..1 + rng.below(4) {
            let (at, len) = lists[rng.below(lists.len())];
            let at = at + rng.below(len);
            data[at] = [0, 0xFF, data[at] ^ 1 << rng.below(8), rng.next() as u8][rng.below(4)];
        }
        let Ok(fs) = open(MemDevice::new(data), None) else { return };
        for folder in ["\\", "\\Fonts", "\\lost+found"] {
            let Ok((h, _)) = fs.open(&w(folder)) else { continue };
            let _ = fs.resource_forks(&h);
            for e in fs.list(&h).map(|l| l.entries).unwrap_or_default() {
                let Ok((h, _)) = fs.open(&[&w(folder)[..], &w("\\"), &e.name].concat()) else { continue };
                let _ = fs.resource_fork(&h).map(|f| f.map(|f| (f.read(0, &mut [0; 70_000]), f.read(u64::MAX - 3, &mut [0; 10]))));
            }
        }
    });
}

/// The place that says where a link leads to cannot be read. That has nothing to do with the other files in the folder.
#[test]
fn a_link_on_a_bad_place() {
    let on_hfs = with_forks(image("special"), 3, &[("\\Dokumente\\Ziel.txt", b"TEXTttxt", b"Stile")]);
    let mut v = Volume::new("Mac");
    v.folder("/Dokumente");
    v.file("/Dokumente/Ziel.txt", b"").attributes.push(("com.apple.ResourceFork", b"Stile".to_vec(), false));
    // Such a text is rarely so long that it has a place of its own.
    v.link("/Dokumente/durch Ordnerlink", "../Dokumente/Ziel.txt").attributes[0].2 = true;
    let on_apfs = support::apfs::Container::with(300, vec![v]).disk;
    for (disk, target) in [(on_hfs, "../Ordnerlink/Ziel.txt"), (on_apfs, "../Dokumente/Ziel.txt")] {
        let places: Vec<usize> = disk.windows(target.len()).enumerate().filter(|(_, x)| *x == target.as_bytes()).map(|(i, _)| i).collect();
        assert_eq!(places.len(), 1);
        let bad = places[0] as u64 / 4096 * 4096;
        let fs = open(Failing::new(disk.clone(), vec![bad..bad + 4096], 0), None).unwrap();
        // Nobody knows what the link shows, so somebody has to try.
        assert_eq!(list(&fs, "\\Dokumente"), [("Ziel.txt".into(), Some(size_with(5))), ("durch Ordnerlink".into(), None)]);
        assert!(matches!(fs.open(&w("\\Dokumente\\durch Ordnerlink")), Err(Error::Io(_))));
        assert_eq!(fs.describe_damage(), None);

        // It is different if the whole disk is away.
        let dev = Failing::new(disk, Vec::new(), 0);
        let fs = open(dev.clone(), None).unwrap();
        // Now the names in the folder are in memory, but not where the link leads to.
        let (folder, file) = (fs.at("\\Dokumente"), fs.at("\\Dokumente\\Ziel.txt"));
        dev.fail_at(vec![0..u64::MAX], 0);
        assert!(matches!(fs.resource_forks(&folder), Err(Error::Io(_))));
        dev.fail_at(Vec::new(), 0);
        assert_eq!(fs.resource_forks(&folder).unwrap().len(), 2);
        [folder, file].into_iter().for_each(|h| fs.close(h).unwrap());
    }
}

/// Only the list of files says how large the resource forks are. Their places are not needed before somebody reads one.
#[test]
fn places_of_resource_forks_on_apfs() {
    // The disk is read in pieces of many blocks, so there have to be more places than fit into one of them.
    const COUNT: u64 = 3000;
    let mut v = Volume::new("Mac");
    for i in 0..COUNT {
        v.file(&format!("/{i:04}"), b"").attributes.push(("com.apple.ResourceFork", vec![7; 100], true));
    }
    let disk = support::apfs::Container::with(8000, vec![v]).disk;
    let reads = |f: &dyn Fn(&FileSystem)| {
        let dev = Failing::new(disk.clone(), Vec::new(), 0);
        let fs = open(dev.clone(), None).unwrap();
        // From here on, everything that is not in memory yet is a bad place.
        let h = fs.at("\\");
        assert_eq!(fs.list(&h).unwrap().entries.len(), COUNT as usize);
        dev.fail_at(vec![0..u64::MAX], 0);
        f(&fs);
        fs.close(h).unwrap();
        dev.failed_reads()
    };
    let names = reads(&|fs| assert_eq!(fs.resource_forks(&fs.at("\\")).unwrap().len(), COUNT as usize));
    // The first and the last places are next to something that everybody needs.
    let contents = reads(&|fs| assert!(fs.resource_fork(&fs.at("\\1500")).is_err()));
    assert!(names == 0 && contents > 0, "{names} {contents}");
}
