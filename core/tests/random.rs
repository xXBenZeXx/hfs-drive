//! Long sequences of random work. A simple model in memory says what the result has to be,
//! and Apple's checker says whether the volume is still in order.
mod support;
use hfsplus::Error;
use hfsplus::fs::{Basics, FileSystem, Handle};
use std::collections::BTreeMap;
use support::*;

/// `None` stands for a folder.
type Model = BTreeMap<String, Option<Vec<u8>>>;

struct Run {
    rng: Rng,
    model: Model,
    open: Vec<(Handle, String)>,
}

const NAMES: [&str; 12] = [
    "a", "Brief.txt", "Übersicht", "日本語", "ein etwas längerer Name, damit die Einträge wachsen",
    ".versteckt", "x y z", "Ω", "Zeitplan 2024.numbers", "b", "c.jpg", "emoji 🎄",
];

impl Run {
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

    fn step(&mut self, fs: &FileSystem) {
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
                    Err(Error::NoSpace) => {}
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

fn tree(fs: &FileSystem, folder: &str, out: &mut Model) {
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

fn compare(fs: &FileSystem, model: &Model, what: &str) {
    let mut found = Model::new();
    tree(fs, "", &mut found);
    let (a, b): (Vec<_>, Vec<_>) = (found.keys().collect(), model.keys().collect());
    assert_eq!(a, b, "{what}: different files");
    for (path, content) in model {
        assert!(found[path] == *content, "{what}: {path} has the wrong contents");
    }
}

#[test]
fn random_work_matches_the_model() {
    let jobs: Vec<_> = ["plain", "journaled", "sensitive", "small512", "big8k", "nodes", "growing", "tiny"]
        .iter()
        .enumerate()
        .map(|(i, &name)| {
            std::thread::spawn(move || {
                let mut run = Run { rng: Rng(1000 + i as u64), model: Model::new(), open: Vec::new() };
                let mut data = image(name);
                let mut images = Vec::new();
                for round in 0..5 {
                    let (dev, fs) = mount(data, true);
                    assert_eq!(fs.read_only(), None);
                    compare(&fs, &run.model, name);
                    for _ in 0..600 {
                        run.step(&fs);
                    }
                    for (h, _) in run.open.drain(..) {
                        fs.close(h).unwrap();
                    }
                    fs.unmount().unwrap();
                    data = dev.snapshot();
                    images.push((format!("{name}-{round}"), data.clone()));
                }
                images
            })
        })
        .collect();
    let images: Vec<_> = jobs.into_iter().flat_map(|j| j.join().unwrap()).collect();
    // Look at the first and the last state of every volume.
    let picked: Vec<_> = images.into_iter().filter(|(n, _)| n.ends_with("-0") || n.ends_with("-4")).collect();
    if let Err(e) = fsck_all(&picked) {
        panic!("{e}");
    }
}
