//! Random work with a volume, and a simple model in memory that says what the result has to be.

use super::blank::Disk;
use super::*;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem, Handle};
use hfsplus::fs::Basics;
use hfsplus::partition::scan;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `None` stands for a folder.
pub type Model = BTreeMap<String, Option<Vec<u8>>>;

pub struct Run {
    pub rng: Rng,
    pub model: Model,
    pub open: Vec<(Handle, String)>,
}

const NAMES: [&str; 12] = [
    "a", "Brief.txt", "Übersicht", "日本語", "ein etwas längerer Name, damit die Einträge wachsen",
    ".versteckt", "x y z", "Ω", "Zeitplan 2024.numbers", "b", "c.jpg", "emoji 🎄",
];

impl Run {
    pub fn new(seed: u64) -> Run {
        Run { rng: Rng(seed), model: Model::new(), open: Vec::new() }
    }
    /// Closes everything that is still open.
    pub fn finish(&mut self, fs: &FileSystem) {
        for (h, _) in self.open.drain(..) {
            fs.close(h).unwrap();
        }
    }
    fn folders(&self) -> Vec<String> {
        let inside = self.model.iter().filter(|(_, c)| c.is_none()).map(|(p, _)| p.clone());
        std::iter::once(String::new()).chain(inside).collect()
    }
    fn pick(&mut self, files: bool) -> Option<String> {
        let list: Vec<&String> = self.model.iter().filter(|(_, c)| c.is_some() == files).map(|(p, _)| p).collect();
        (!list.is_empty()).then(|| list[self.rng.below(list.len())].clone())
    }
    fn new_path(&mut self) -> String {
        let folders = self.folders();
        let folder = &folders[self.rng.below(folders.len())];
        let name = NAMES[self.rng.below(NAMES.len())];
        format!("{folder}\\{name}{}", self.rng.below(40))
    }
    fn is_open(&self, path: &str) -> bool {
        self.open.iter().any(|(_, p)| p == path || p.starts_with(&format!("{path}\\")))
    }

    pub fn step(&mut self, fs: &FileSystem) {
        match self.rng.below(100) {
            0..=19 => {
                let path = self.new_path();
                let r = fs.create(&w(&path), false, &Basics::default());
                if self.model.contains_key(&path) {
                    assert!(matches!(r, Err(Error::Exists)), "{path}");
                    return;
                }
                match r {
                    Ok((h, _)) => {
                        self.model.insert(path.clone(), Some(Vec::new()));
                        self.open.push((h, path));
                    }
                    Err(Error::NoSpace) => {}
                    Err(e) => panic!("{path}: {e}"),
                }
            }
            20..=27 => {
                let path = self.new_path();
                match fs.create(&w(&path), true, &Basics::default()) {
                    Ok((h, _)) => {
                        assert!(self.model.insert(path, None).is_none());
                        fs.close(h).unwrap();
                    }
                    Err(Error::Exists) => assert!(self.model.contains_key(&path)),
                    Err(Error::NoSpace) => {}
                    Err(e) => panic!("{path}: {e}"),
                }
            }
            28..=55 if !self.open.is_empty() => {
                let i = self.rng.below(self.open.len());
                let len = [1, 700, 4096, 60_000, 200_000][self.rng.below(5)];
                let data = self.rng.bytes(len);
                let (h, path) = &self.open[i];
                let content = self.model.get_mut(path).unwrap().as_mut().unwrap();
                let off = match self.rng.below(4) {
                    0 => self.rng.below(content.len() + 1),
                    1 => content.len() + self.rng.below(50_000),
                    _ => content.len(),
                };
                match fs.write(h, Some(off as u64), &data, false) {
                    Ok((n, info)) => {
                        assert_eq!(n, len);
                        if content.len() < off + len {
                            content.resize(off + len, 0);
                        }
                        content[off..off + len].copy_from_slice(&data);
                        assert_eq!(info.size, content.len() as u64);
                    }
                    Err(Error::NoSpace) => {
                        // On a full disk, APFS may only have space for some of the new contents.
                        let mut now = vec![0; content.len() + 1];
                        assert_eq!(fs.read(h, 0, &mut now).unwrap(), content.len(), "{path}: size after an error");
                        now.truncate(content.len());
                        for (at, (old, new)) in content.iter().zip(&now).enumerate().filter(|(_, (a, b))| a != b) {
                            let wanted = at.checked_sub(off).and_then(|i| data.get(i));
                            assert_eq!(wanted, Some(new), "{path}: byte {at} was {old}");
                        }
                        *content = now;
                    }
                    Err(e) => panic!("{path}: {e}"),
                }
            }
            56..=61 if !self.open.is_empty() => {
                let i = self.rng.below(self.open.len());
                let (h, path) = &self.open[i];
                let content = self.model.get_mut(path).unwrap().as_mut().unwrap();
                let size = self.rng.below(content.len() * 3 / 2 + 1000);
                match fs.set_size(h, size as u64) {
                    Ok(_) => content.resize(size, 0),
                    Err(Error::NoSpace) => assert!(size > content.len()),
                    Err(e) => panic!("{path}: {e}"),
                }
            }
            62..=71 if !self.open.is_empty() => {
                let i = self.rng.below(self.open.len());
                fs.close(self.open.swap_remove(i).0).unwrap();
            }
            72..=77 => {
                if let Some(path) = self.pick(true) {
                    self.open.push((fs.at(&path), path));
                }
            }
            78..=85 => {
                let files = self.rng.below(4) != 0;
                let Some(path) = self.pick(files) else { return };
                if self.is_open(&path) {
                    return;
                }
                let full = self.model.keys().any(|p| p.starts_with(&format!("{path}\\")));
                match fs.delete(&w(&path)) {
                    Ok(()) => {
                        assert!(!full);
                        self.model.remove(&path);
                    }
                    Err(Error::NotEmpty) => assert!(full, "{path}"),
                    Err(e) => panic!("{path}: {e}"),
                }
            }
            86..=94 => {
                let files = self.rng.below(3) != 0;
                let Some(from) = self.pick(files) else { return };
                let to = self.new_path();
                let replace = self.rng.below(2) == 0;
                if self.is_open(&to) || to == from {
                    return;
                }
                let r = fs.rename(&w(&from), &w(&to), replace);
                let into_itself = to.starts_with(&format!("{from}\\"));
                let target = self.model.get(&to).map(|c| c.is_none());
                let target_full = self.model.keys().any(|p| p.starts_with(&format!("{to}\\")));
                match r {
                    Ok(()) => {
                        assert!(!into_itself && (target.is_none() || replace), "{from} -> {to}");
                        self.model.remove(&to);
                        let moved: Vec<String> = self
                            .model
                            .keys()
                            .filter(|p| **p == from || p.starts_with(&format!("{from}\\")))
                            .cloned()
                            .collect();
                        for old in moved {
                            let new = format!("{to}{}", &old[from.len()..]);
                            for (_, p) in self.open.iter_mut().filter(|(_, p)| *p == old) {
                                *p = new.clone();
                            }
                            let content = self.model.remove(&old).unwrap();
                            self.model.insert(new, content);
                        }
                    }
                    Err(Error::Exists) => assert!(target.is_some() && !replace),
                    Err(Error::Denied(_)) => assert!(into_itself),
                    Err(Error::NotEmpty) => assert!(target_full),
                    Err(Error::IsADirectory) => assert!(files && target == Some(true)),
                    Err(Error::NotADirectory) => assert!(!files && target == Some(false)),
                    // The index has to grow on a volume that is completely full.
                    Err(Error::NoSpace) => {}
                    Err(e) => panic!("{from} -> {to}: {e}"),
                }
            }
            95 => fs.flush(None).unwrap(),
            96 => fs.tick().unwrap(),
            _ => {
                if let Some(path) = self.pick(true) {
                    let want = self.model[&path].as_ref().unwrap();
                    assert!(fs.get(&path) == *want, "{path}");
                }
            }
        }
    }
}

pub fn tree(fs: &FileSystem, folder: &str, out: &mut Model) {
    for name in fs.names(&format!("{folder}\\")) {
        let path = format!("{folder}\\{name}");
        if fs.lookup(&w(&path)).unwrap().folder {
            out.insert(path.clone(), None);
            tree(fs, &path, out);
        } else {
            out.insert(path.clone(), Some(fs.get(&path)));
        }
    }
}

/// All files in a folder and below, links included.
pub fn files(fs: &FileSystem, folder: &str) -> Vec<String> {
    let mut out = Vec::new();
    for name in fs.names(&format!("{folder}\\")) {
        let path = format!("{folder}\\{name}");
        if fs.lookup(&w(&path)).unwrap().folder { out.extend(files(fs, &path)) } else { out.push(path) }
    }
    out
}

/// The checksum of a file that may be too large for the memory.
pub fn sum(fs: &FileSystem, path: &str) -> Result<String, Error> {
    use sha2::{Digest, Sha256};
    let (h, info) = fs.open(&w(path))?;
    let (mut sum, mut part, mut at) = (Sha256::new(), vec![0; 4 << 20], 0);
    while at < info.size {
        let n = fs.read(&h, at, &mut part)?;
        assert!(n > 0, "{path} ends at {at}");
        sum.update(&part[..n]);
        at += n as u64;
    }
    fs.close(h)?;
    Ok(sum.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The checksums of all files, for the Mac.
pub fn sums(fs: &FileSystem) -> String {
    // What Windows only shows as another character has another name on the Mac.
    let other = |c| matches!(c, '\u{2400}'..='\u{241F}' | '\u{FF00}'..='\u{FF5E}' | '⁽' | '∕' | '␠' | '․');
    let paths = files(fs, "").into_iter().filter(|p| !p.contains(other));
    paths.map(|p| format!("{}  .{}\n", sum(fs, &p).unwrap(), p.replace('\\', "/"))).collect()
}

/// Opens a volume, with one of the usual passwords if it needs one.
pub fn volume_in(container: &Container, number: usize, write: bool) -> FileSystem {
    try_volume_in(container, number, write).unwrap()
}

pub fn try_volume_in(container: &Container, number: usize, write: bool) -> Result<FileSystem, Error> {
    match container.open_volume(number, None, write) {
        Err(Error::Encrypted) => {
            let mut keys = check::PASSWORDS.iter().map(|p| container.unlock(number, p));
            let key = keys.find(|k| !matches!(k, Err(Error::WrongPassword))).expect("one of the usual passwords")?;
            container.open_volume(number, Some(&key), write)
        }
        fs => fs,
    }
}

/// Opens a volume of a container without a partition table for writing.
pub fn open_apfs(disk: &Arc<Disk>, number: usize) -> FileSystem {
    let part = &scan(&**disk).unwrap()[0];
    let fs = volume_in(&Container::open(disk.clone(), part).unwrap(), number, true);
    assert_eq!(fs.read_only(), None, "{:?}", fs.warning());
    fs
}

pub fn compare(fs: &FileSystem, model: &Model, what: &str) {
    let mut found = Model::new();
    tree(fs, "", &mut found);
    let (a, b): (Vec<_>, Vec<_>) = (found.keys().collect(), model.keys().collect());
    assert_eq!(a, b, "{what}: different files");
    for (path, content) in model {
        assert!(found[path] == *content, "{what}: {path} has the wrong contents");
    }
}

/// Carries out a write, or only some sectors of it.
pub fn apply(disk: &mut blank::Contents, op: &Op, mut happens: impl FnMut() -> bool) {
    let Op::Write(off, data) = op else { return };
    for (i, sector) in data.chunks(512).enumerate() {
        if happens() {
            blank::store(disk, off + i as u64 * 512, sector);
        }
    }
}

/// Writes a container into a folder, and lists of what is in its volumes, so that a Mac can compare.
pub fn save_for_mac(folder: &Path, name: &str, count: u64, contents: &blank::Contents) {
    save_in(folder, name, count, contents, None)
}

/// The volume on a disk that this program has set up for a Mac, without the partition table: how many blocks, and what is in them.
pub fn formatted(size: u64, kind: hfsplus::create::Kind) -> (u64, blank::Contents) {
    let disk = Disk::new(size / blank::SIZE as u64, blank::Contents::new());
    let part = hfsplus::create::WantedPart { kind, label: w("Aus Windows"), size: 0 };
    let plan = hfsplus::create::plan(disk.size(), 512, &hfsplus::create::Wanted { parts: vec![part], time_zone: 3600 }).unwrap();
    plan.write(&*disk, &Default::default()).unwrap();
    let place = &plan.volumes()[0];
    let (first, count) = (place.start / blank::SIZE as u64, (place.end - place.start) / blank::SIZE as u64);
    let inside = disk.contents().into_iter().filter(|(no, _)| (first..first + count).contains(no));
    (count, inside.map(|(no, b)| (no - first, b)).collect())
}

/// The same with the image it comes from, if that only has parts of a very large disk.
pub fn save_in(folder: &Path, name: &str, count: u64, contents: &blank::Contents, sparse: Option<&[u8]>) {
    check::check_from_mac(count, contents).unwrap_or_else(|e| panic!("{name}: {e}"));
    let is_new = ["dmg", "sparseimage"].iter().all(|end| !folder.join(format!("{name}.{end}")).exists());
    assert!(is_new, "there already is an image with the name {name}");
    if let Some(image) = sparse {
        std::fs::write(folder.join(format!("{name}.sparseimage")), blank::save_sparse(image, contents)).unwrap();
    } else {
        let mut data = vec![0; count as usize * blank::SIZE];
        contents.iter().for_each(|(no, b)| data[*no as usize * blank::SIZE..][..blank::SIZE].copy_from_slice(&b[..]));
        std::fs::write(folder.join(format!("{name}.dmg")), data).unwrap();
    }
    let disk = Disk::new(count, contents.clone());
    let container = Container::open(disk.clone(), &scan(&*disk).unwrap()[0]).unwrap();
    for (n, label) in container.volumes() {
        let fs = volume_in(&container, n, false);
        std::fs::write(folder.join(format!("{name}.{n}.txt")), format!("{}\n{}", label.unwrap(), sums(&fs))).unwrap();
    }
    println!("{name}: {count} blocks");
}

/// A folder that a script on a Mac names in a variable.
pub fn folder(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable).map(PathBuf::from)
}

/// Some images are nearly full, and some files of a Mac are neither files nor folders.
#[track_caller]
pub fn done_or_refused<T>(r: Result<T, Error>) -> bool {
    match r {
        Ok(_) => true,
        Err(Error::Denied(why)) => {
            // Links and special files are nothing unusual.
            if !why.contains("link") && !why.contains("ordinary") {
                println!("refused: {why}");
            }
            false
        }
        Err(Error::NoSpace) => false,
        Err(e) => panic!("{e}"),
    }
}

pub fn images_in(folder: &Path) -> Vec<PathBuf> {
    let mut all: Vec<_> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()).collect();
    all.retain(|p| p.extension().is_some_and(|e| e == "dmg" || e == "sparseimage"));
    all.sort();
    all
}

/// Names with every character there is, then names with numbers at the edges that have no character, and
/// names that are nearly too long. Characters a Mac may not know yet are never mixed with older ones.
pub fn all_characters() -> (Vec<String>, Vec<String>, Vec<String>) {
    let source = include_str!("../../src/apfs/characters.rs").split("static ADDED").nth(1).unwrap();
    let source = source.split("];").next().unwrap();
    let (mut every, mut ranges) = (Vec::new(), Vec::new());
    for list in source.split('"').skip(1).step_by(2) {
        let hex = |s| u32::from_str_radix(s, 16).unwrap();
        let list: Vec<(u32, u32)> =
            list.split_whitespace().filter(|r| *r != "\\").map(|r| r.split_once('-').unwrap_or((r, r))).map(|(a, b)| (hex(a), hex(b))).collect();
        // Those for private use are all the same, and Windows does not allow some of the first ones.
        let usable = |c: &u32| *c > 0x9F && !(0xE100..0xF800).contains(c) && !(0xF_0010..0xF_FFF0).contains(c) && *c < 0x10_0010;
        let all: Vec<char> = list.iter().flat_map(|r| r.0..=r.1).filter(usable).filter_map(char::from_u32).collect();
        // A letter in between, because accents must not come in long rows.
        every.extend(all.chunks(60).map(|c| format!("{:x} {}", c[0] as u32, c.iter().map(|c| format!("{c}x")).collect::<String>())));
        ranges.extend(list);
    }
    ranges.sort();
    let edges = ranges.iter().flat_map(|r| [r.0.wrapping_sub(1), r.1 + 1]);
    let has_none = |c: &u32| !ranges.iter().any(|r| (r.0..=r.1).contains(c));
    let mut none: Vec<char> = edges.filter(has_none).filter_map(char::from_u32).collect();
    none.sort();
    none.dedup();
    let mut limits = Vec::new();
    for n in 27..36 {
        limits.extend(["a", "ấ", "q\u{323}"].map(|c| format!("{n} {c}{}", "\u{301}".repeat(n))));
    }
    for c in ["x", "ä", "日", "🎄"] {
        let most = 255 / c.encode_utf16().count();
        limits.extend([most, most + 1].map(|n| c.repeat(n)));
    }
    (every, none.into_iter().map(|c| format!("{:x} {c}x", c as u32)).collect(), limits)
}
