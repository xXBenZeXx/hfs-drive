//! Paths and open files on an APFS volume, the way Windows sees them.
//!
//! The volume does not change while it is open here, so everything that was read once stays valid.

use super::blocks::{Recent, lock};
use super::container::Container;
use super::crypt::Key;
use super::volume::{Child, Inode, Stream, Volume};
use crate::decmpfs::Compressed;
use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::fs::{BACKSLASH, Entry, Info, MAX_LINK_DEPTH, VolumeInfo, split};
use crate::names;
use crate::unicode;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use unicode_normalization::UnicodeNormalization;

/// Number of names that stay in memory for sure. It can be twice as much.
const NAMES: usize = 50_000;

/// Contents of a folder, with the names Windows gets to see. Those are always unique.
struct Folder {
    items: Vec<(Child, Vec<u16>)>,
    index: HashMap<Vec<u16>, usize>,
}

enum Contents {
    Plain(Stream),
    Compressed(Compressed),
    /// A symbolic link that cannot be followed shows where it points to.
    Text(Vec<u8>),
}

/// An open file or folder.
pub struct Handle {
    inode: Inode,
    info: Info,
    /// Many files are only opened to look at their properties, so this waits for the first read.
    contents: Mutex<Option<Arc<Contents>>>,
    /// Path as it is written on the drive.
    pub path: Vec<u16>,
}

pub struct FileSystem {
    container: Container,
    vol: Volume,
    free: u64,
    folders: Mutex<Recent<Arc<Folder>>>,
}

/// The name in the form Windows programs expect.
fn shown(name: &str) -> Vec<u16> {
    // The Finder shows a colon as a slash, and HFS+ stores it like that.
    let name: String = name.nfc().map(|c| if c == ':' { '/' } else { c }).collect();
    names::shortened(names::allowed(name.encode_utf16().collect()))
}

/// What a file system knows about an inode before links are followed.
fn info(inode: &Inode, name: &str) -> Info {
    Info {
        id: inode.id,
        folder: inode.is_folder(),
        size: if inode.is_folder() { 0 } else { inode.size },
        allocated: inode.allocated,
        created: inode.created,
        modified: inode.modified,
        changed: inode.changed,
        accessed: inode.accessed,
        hidden: name.starts_with('.') || inode.is_hidden(),
        // Windows uses this mark on folders for something else entirely.
        read_only: !inode.is_folder() && inode.is_locked(),
        offline: inode.is_dataless(),
    }
}

impl FileSystem {
    /// Opens the volume with this number, see [`Container::volumes`]. The key is only needed if
    /// it is encrypted.
    pub fn open_volume(dev: Arc<dyn BlockDevice>, index: usize, key: Option<&Key>) -> Result<FileSystem> {
        let container = Container::open(dev)?;
        let vol = Volume::open(&container, index, key)?;
        // Without a usable number, nothing is free. Nobody can write anyway.
        let free = container.free().unwrap_or(0);
        Ok(FileSystem { container, vol, free, folders: Mutex::new(Recent::new(NAMES)) })
    }

    // ---- about the volume ----

    pub fn volume_info(&self) -> VolumeInfo {
        let head = self.vol.header();
        let total = self.container.size();
        // A limit counts as the size of the volume.
        let limit = u64::from(self.block_size()).saturating_mul(head.quota());
        let total = if limit > 0 { total.min(limit) } else { total };
        VolumeInfo { total, free: self.free.min(total), label: shown(&head.label()) }
    }

    pub fn is_case_sensitive(&self) -> bool {
        self.vol.is_case_sensitive()
    }

    pub fn block_size(&self) -> u32 {
        self.container.blocks.size()
    }

    /// Date of formatting.
    pub fn created(&self) -> u64 {
        self.vol.header().created()
    }

    /// The number macOS uses to recognise the volume.
    pub fn id(&self) -> u128 {
        self.vol.header().id()
    }

    /// Whether the disk still is in the same state as when it was opened.
    pub fn is_unchanged(&self, dev: Arc<dyn BlockDevice>) -> Result<bool> {
        let now = Container::open(dev)?;
        Ok(now.id() == self.container.id() && now.xid() == self.container.xid())
    }

    // ---- finding and opening ----

    /// Names that are the same for the volume, for comparisons.
    fn key(&self, name: &[u16]) -> Vec<u16> {
        let name = unicode::decompose(name);
        if self.is_case_sensitive() { name } else { unicode::fold(&name) }
    }

    fn folder(&self, id: u64) -> Result<Arc<Folder>> {
        if let Some(f) = lock(&self.folders).get(id) {
            return Ok(f);
        }
        let mut items: Vec<(Child, Vec<u16>)> =
            self.vol.children(id)?.into_iter().map(|c| { let name = shown(&c.name); (c, name) }).collect();
        // Names without replaced characters keep precedence.
        let exact = |c: &Child, shown: &[u16]| c.name.nfc().eq(char::decode_utf16(shown.iter().copied()).flatten());
        names::make_unique(&mut items, exact, |n| self.key(n));
        let index = items.iter().enumerate().map(|(i, (_, name))| (self.key(name), i)).collect();
        let folder = Arc::new(Folder { items, index });
        lock(&self.folders).put(id, folder.clone(), folder.items.len() + 1);
        Ok(folder)
    }

    /// Finds the entry for a path without following a link at its end. Also returns the path in
    /// its proper spelling, and the number of the folder it is in.
    fn locate(&self, path: &[u16]) -> Result<(String, Inode, u64, Vec<u16>)> {
        let mut inode = self.inode(self.vol.root)?;
        let (mut name, mut parent) = (String::new(), self.vol.root);
        let mut proper = Vec::with_capacity(path.len());
        let mut parts = split(path).peekable();
        while let Some(part) = parts.next() {
            let missing = || if parts.peek().is_some() { Error::PathNotFound } else { Error::NotFound };
            if !inode.is_folder() {
                return Err(Error::PathNotFound);
            }
            let folder = self.folder(inode.id)?;
            let (child, shown) = folder.find(&self.key(part)).ok_or_else(missing)?;
            parent = inode.id;
            inode = self.inode(child.id)?;
            name.clone_from(&child.name);
            proper.push(BACKSLASH);
            proper.extend(shown);
        }
        if proper.is_empty() {
            proper.push(BACKSLASH);
        }
        Ok((name, inode, parent, proper))
    }

    fn inode(&self, id: u64) -> Result<Inode> {
        self.vol.inode(id).map_err(|e| match e {
            Error::NotFound => Error::Corrupt(format!("file {id} is missing")),
            e => e,
        })
    }

    /// Follows a link to a file. Links to folders are not followed, because copying a folder
    /// would never end if one of them leads back to it. Then the target is returned as text.
    fn follow(&self, inode: Inode, folder: u64) -> Result<(Inode, Option<String>)> {
        if !inode.is_link() {
            return Ok((inode, None));
        }
        let target = self.vol.link_target(inode.id)?;
        match self.walk(folder, &target, 0) {
            Ok(Some(i)) if !i.is_folder() => Ok((i, None)),
            Err(Error::Io(e)) => Err(e.into()),
            _ => Ok((inode, Some(target))),
        }
    }

    /// Follows a Unix path from a folder. `None` if it leads nowhere on this volume.
    fn walk(&self, folder: u64, path: &str, depth: u32) -> Result<Option<Inode>> {
        if depth > MAX_LINK_DEPTH {
            return Ok(None);
        }
        let mut rest = path;
        let mut cur = Some(self.inode(if path.starts_with('/') { self.vol.root } else { folder })?);
        // On a Mac, the volume itself is a folder below /Volumes.
        let label = self.vol.header().label().replace('/', ":");
        if let Some(inside) = path.strip_prefix("/Volumes/").and_then(|p| p.strip_prefix(label.as_str()))
            && (inside.is_empty() || inside.starts_with('/'))
        {
            rest = inside;
        }
        for part in rest.split('/').filter(|p| !p.is_empty() && *p != ".") {
            let Some(folder) = cur.filter(Inode::is_folder) else { return Ok(None) };
            if part == ".." {
                cur = if folder.id == self.vol.root { None } else { Some(self.inode(folder.parent)?) };
                continue;
            }
            let wanted: Vec<u16> = part.encode_utf16().collect();
            let list = self.folder(folder.id)?;
            let Some(child) = list.find_original(&self.key(&wanted), |n| self.key(n)) else { return Ok(None) };
            let inode = self.inode(child.id)?;
            cur = if inode.is_link() {
                self.walk(folder.id, &self.vol.link_target(inode.id)?, depth + 1)?
            } else {
                Some(inode)
            };
        }
        Ok(cur)
    }

    /// Everything Windows wants to know about an item, and what is behind it if it is a link.
    fn describe(&self, name: &str, inode: Inode, folder: u64) -> Result<(Inode, Info, Option<String>)> {
        let (inode, target) = self.follow(inode, folder)?;
        let mut info = info(&inode, name);
        if let Some(t) = &target {
            (info.size, info.allocated) = (t.len() as u64, 0);
        } else if inode.is_compressed() {
            info.size = self.vol.unpacked_size(&inode)?;
        }
        Ok((inode, info, target))
    }

    pub fn lookup(&self, path: &[u16]) -> Result<Info> {
        let (name, inode, folder, _) = self.locate(path)?;
        Ok(self.describe(&name, inode, folder)?.1)
    }

    pub fn open(&self, path: &[u16]) -> Result<(Handle, Info)> {
        let (name, inode, folder, path) = self.locate(path)?;
        let (inode, info, target) = self.describe(&name, inode, folder)?;
        let contents = Mutex::new(target.map(|t| Arc::new(Contents::Text(t.into_bytes()))));
        Ok((Handle { inode, info: info.clone(), contents, path }, info))
    }

    pub fn info(&self, h: &Handle) -> Info {
        h.info.clone()
    }

    /// One entry of a folder. Something unreadable must not hide the rest of the folder.
    fn entry_for(&self, folder: u64, child: &Child, name: &[u16]) -> Entry {
        let info = self.inode(child.id).and_then(|i| self.describe(&child.name, i, folder)).map(|(_, info, _)| info);
        let unknown = || Info {
            id: child.id,
            folder: child.folder,
            hidden: child.name.starts_with('.'),
            ..Info::default()
        };
        Entry { name: name.to_vec(), info: info.unwrap_or_else(|_| unknown()) }
    }

    pub fn list(&self, h: &Handle) -> Result<Vec<Entry>> {
        if !h.info.folder {
            return Err(Error::NotADirectory);
        }
        let folder = self.folder(h.inode.id)?;
        // Files with neighbouring numbers are close to each other on the disk.
        let mut items: Vec<&(Child, Vec<u16>)> = folder.items.iter().collect();
        items.sort_unstable_by_key(|(c, _)| c.id);
        Ok(items.into_iter().map(|(c, name)| self.entry_for(h.inode.id, c, name)).collect())
    }

    /// One entry of an open folder, with its name in the proper spelling.
    pub fn entry(&self, h: &Handle, name: &[u16]) -> Result<Entry> {
        if !h.info.folder {
            return Err(Error::NotADirectory);
        }
        let folder = self.folder(h.inode.id)?;
        let (child, shown) = folder.find(&self.key(name)).ok_or(Error::NotFound)?;
        Ok(self.entry_for(h.inode.id, child, shown))
    }

    /// Info about the folder above, for the entry "..".
    pub fn parent_info(&self, h: &Handle) -> Result<Info> {
        let id = if h.inode.id == self.vol.root { self.vol.root } else { h.inode.parent };
        Ok(info(&self.inode(id)?, ""))
    }

    // ---- contents ----

    fn contents(&self, h: &Handle) -> Result<Arc<Contents>> {
        let mut known = lock(&h.contents);
        if let Some(c) = &*known {
            return Ok(c.clone());
        }
        if h.info.offline {
            return Err(Error::OnlyInCloud);
        }
        let c = Arc::new(if h.inode.is_compressed() {
            Contents::Compressed(self.vol.unpacked(&h.inode)?)
        } else {
            Contents::Plain(self.vol.contents(&h.inode)?)
        });
        *known = Some(c.clone());
        Ok(c)
    }

    /// Reads up to the end of the file and returns the number of bytes.
    pub fn read(&self, h: &Handle, off: u64, buf: &mut [u8]) -> Result<usize> {
        if h.info.folder {
            return Err(Error::IsADirectory);
        }
        let n = h.info.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..n];
        match &*self.contents(h)? {
            Contents::Plain(s) => s.read(off, buf)?,
            Contents::Compressed(c) => c.read(off, buf)?,
            Contents::Text(t) => buf.copy_from_slice(&t[off as usize..][..n]),
        }
        Ok(n)
    }
}

impl Folder {
    fn find(&self, key: &[u16]) -> Option<(&Child, &[u16])> {
        let (child, shown) = &self.items[*self.index.get(key)?];
        Some((child, shown))
    }

    /// Finds an item by the name it has on the Mac, which can differ from the one shown here.
    fn find_original(&self, wanted: &[u16], key: impl Fn(&[u16]) -> Vec<u16>) -> Option<&Child> {
        let same = |c: &Child| key(&c.name.encode_utf16().collect::<Vec<u16>>()) == wanted;
        let likely = self.find(wanted).map(|(c, _)| c).filter(|c| same(c));
        likely.or_else(|| self.items.iter().map(|(c, _)| c).find(|c| same(c)))
    }
}
