//! Changing files and folders by their paths, the way Windows does it.
//!
//! New contents always go to blocks that nobody else needs. First they are written there, without
//! holding up anybody who only looks around on the volume. Then the file gets to know about them. On an
//! encrypted volume, this is where they are encrypted.

use super::blocks::lock;
use super::files::{Body, Contents, File, FileSystem, Handle, Located, Moment};
use super::modify::{Description, Piece};
use super::names::{folded, for_new_item, for_renamed_item, shown};
use super::shared::{Purpose, Shared, State};
use super::volume::{Child, Inode, ROOT, USER_IMMUTABLE};
use crate::crypt::UNIT;
use crate::error::{Error, Result};
use crate::format::windows_now;
use crate::fs::{BACKSLASH, Basics, Info, split};
use std::sync::{Arc, MutexGuard, OnceLock};

/// Files that grow step by step get at most this much additional space in advance.
const ADVANCE: u64 = 16 * 1024 * 1024;
/// How much is copied at once.
const PIECE: u64 = 1024 * 1024;
/// So many parts of a file can be looked up again at any time.
const FEW: usize = 32;

#[cfg(test)]
thread_local! {
    /// The volume of this test is damaged on purpose.
    pub(super) static DAMAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether something can be wrong that otherwise would be a mistake in this program.
fn is_damaged() -> bool {
    #[cfg(test)]
    return DAMAGED.get();
    #[cfg(not(test))]
    false
}

/// Nanoseconds since 1970, from a date as Windows counts it. APFS cannot store later ones than the
/// year 2262.
fn date(windows: u64) -> u64 {
    const BETWEEN: i64 = 116_444_736_000_000_000;
    (windows as i64 - BETWEEN).saturating_mul(100) as u64
}

fn apply(d: &mut Description, b: &Basics, dot: bool) {
    if let Some(on) = b.hidden.filter(|_| !dot) {
        d.set_hidden(on);
    }
    if let Some(on) = b.read_only.filter(|_| !d.is_folder()) {
        d.mark(USER_IMMUTABLE, on);
    }
    let dates = [b.created, b.modified, Some(b.changed.unwrap_or_else(windows_now)), b.accessed];
    for (nth, new) in dates.into_iter().enumerate() {
        if let Some(new) = new {
            d.set_date(nth, date(new));
        }
    }
}

/// A part of a write: blocks of the file, and where they go.
struct Target {
    at: u64,
    block: u64,
    count: u64,
    /// The blocks do not belong to the file yet.
    is_new: bool,
}

impl FileSystem {
    /// Locks everything for a change.
    fn changing(&self) -> Result<(&Shared, MutexGuard<'_, State>)> {
        let shared = self.shared.as_ref().filter(|_| self.refused().is_none()).ok_or(Error::ReadOnly)?;
        let s = shared.lock();
        if s.is_broken() { Err(Error::ReadOnly) } else { Ok((shared, s)) }
    }

    /// The same for everything that adds, moves or removes items. While a list of files is being searched, that has to
    /// wait, and if it is damaged, it is not possible any more.
    fn changing_list(&self) -> Result<(&Shared, MutexGuard<'_, State>)> {
        let shared = self.shared.as_ref().filter(|_| self.refused().is_none()).ok_or(Error::ReadOnly)?;
        let s = shared.lock_list();
        if s.is_broken() || shared.is_stopping() { Err(Error::ReadOnly) } else { Ok((shared, s)) }
    }

    /// Whether anything can still be written. If something is damaged, that is only what belongs to files that were open
    /// before.
    pub fn is_open_for_writing(&self) -> bool {
        self.refused().is_none() && self.shared.as_ref().is_some_and(|s| !s.has_failed())
    }

    /// Writing has failed, or the drive was changed by somebody else.
    pub fn has_failed(&self) -> bool {
        self.refused().is_none() && self.shared.as_ref().is_some_and(|s| s.has_failed())
    }

    fn bytes(&self) -> u64 {
        self.block_size().into()
    }

    pub fn set_label(&self, label: &[u16]) -> Result<()> {
        let (shared, mut s) = self.changing_list()?;
        let old = s.volume(self.number)?.vol.header().label();
        let new = for_renamed_item(&old, label, shared.container.characters())?;
        s.change(self.number, Purpose::Add, |v, _| v.set_label(&new))
    }

    // ---- contents ----

    /// Whether a file can get new contents.
    fn check_contents(&self, f: &File) -> Result<()> {
        if self.shared.is_none() || self.refused().is_some() || f.is_late {
            Err(Error::ReadOnly)
        } else if f.folder {
            Err(Error::IsADirectory)
        } else if f.offline {
            Err(Error::OnlyInCloud)
        } else {
            Ok(())
        }
    }

    /// Before the first change, a compressed file becomes an ordinary one, and a copy gets its own list
    /// of where its contents are.
    fn prepare(&self, f: &File, b: &mut Body) -> Result<()> {
        if b.is_own {
            return Ok(());
        }
        let id = f.id;
        if !b.inode.is_ordinary_file() && !b.inode.is_link() {
            return Err(Error::Denied("this is not an ordinary file"));
        }
        match self.contents(f, b)? {
            Contents::Text(_) => return Err(Error::Denied("this link leads to a folder or to nowhere")),
            Contents::Compressed(_) => self.unpack(f, b)?,
            Contents::Plain(_) => {
                let (_, mut s) = self.changing()?;
                if s.volume(self.number)?.vol.is_shared(&b.inode)? {
                    s.change(self.number, Purpose::Add, |v, w| v.unshare(w, id))?;
                    b.inode = self.inode(s.volume(self.number)?, id)?;
                }
            }
        }
        if b.inode.is_unfinished {
            // Otherwise, a Mac would cut off later on what is written now.
            let size = b.size;
            self.cut(f, b, size)?;
        }
        b.is_own = true;
        Ok(())
    }

    fn unpack(&self, f: &File, b: &mut Body) -> Result<()> {
        let id = f.id;
        let Some(Contents::Compressed(packed)) = b.contents.get() else { return Ok(()) };
        let (size, mut pieces) = (packed.size, Vec::<Piece>::new());
        let mut copy = || -> Result<Inode> {
            let (mut buf, mut at) = (vec![0; PIECE as usize], 0);
            while at < size {
                let n = (size - at).min(PIECE);
                buf.fill(0);
                packed.read(at, &mut buf[..n as usize])?;
                let (mut done, count) = (0, n.div_ceil(self.bytes()));
                while done < count {
                    let goal = pieces.last().map(|p| p.block + p.count);
                    let rest = (size - at).div_ceil(self.bytes()) - done;
                    let (start, end) = self.changing()?.1.reserve((self.number, id), Purpose::Add, goal, count - done, rest)?;
                    match pieces.last_mut().filter(|p| p.block + p.count == start) {
                        Some(p) => p.count += end - start,
                        None => pieces.push(Piece { at: at + done * self.bytes(), block: start, count: end - start }),
                    }
                    let part = (done * self.bytes()) as usize..((done + end - start) * self.bytes()) as usize;
                    self.write_bytes(start, 0, &buf[part])?;
                    done += end - start;
                }
                at += n;
            }
            let (_, mut s) = self.changing()?;
            s.change(self.number, Purpose::Add, |v, w| {
                let inode = v.drop_compression(w, id)?;
                if pieces.is_empty() { Ok(inode) } else { v.put_contents(w, id, &pieces, size, size) }
            })
        };
        let result = copy();
        let (_, mut s) = self.changing()?;
        s.stop_growing(self.number, id);
        match result {
            Ok(inode) => {
                let stream = s.volume(self.number)?.vol.contents(&inode)?;
                (b.inode, b.size, b.valid) = (inode, size, size);
                b.contents = Contents::Plain(stream).into();
                Ok(())
            }
            Err(e) => {
                pieces.iter().for_each(|p| s.give_back((p.block, p.block + p.count)));
                Err(e)
            }
        }
    }

    /// Finds a place for every block from `first` up to `last`. What the state on the disk does not know
    /// yet can be overwritten, everything else gets new blocks.
    fn targets(&self, f: &File, b: &Body, purpose: Purpose, first: u64, last: u64) -> Result<Vec<Target>> {
        let (id, Contents::Plain(stream)) = (f.id, self.contents(f, b)?) else { return Err(Error::ReadOnly) };
        let (_, mut s) = self.changing()?;
        let size = self.bytes();
        let mut out: Vec<Target> = Vec::new();
        let mut at = first;
        while at < last {
            let known = stream.part_at(at * size);
            let count = known.map_or(last - at, |p| (p.len / size).min(last - at));
            if let Some(p) = known.filter(|p| p.block != 0 && s.is_fresh(p.block, p.block + count)) {
                // They are from this program, so they are encrypted for the place where they are.
                debug_assert!(self.vault().is_none() || p.encrypted_at == p.block);
                out.push(Target { at: at * size, block: p.block, count, is_new: false });
                at += count;
                continue;
            }
            // Best is the place behind what comes before.
            let before = || at.checked_sub(1).and_then(|n| stream.part_at(n * size)).filter(|p| p.block != 0).map(|p| p.block + 1);
            let goal = out.last().map(|t| t.block + t.count).or_else(before);
            let growing = at * size >= stream.end();
            let rest = b.size.div_ceil(size).saturating_sub(last);
            let ahead = if growing { rest.max(b.valid.min(ADVANCE) / size) } else { 0 };
            match s.reserve((self.number, id), purpose, goal, count, ahead) {
                Ok((start, end)) => {
                    out.push(Target { at: at * size, block: start, count: end - start, is_new: true });
                    at += end - start;
                }
                Err(e) => {
                    out.iter().filter(|t| t.is_new).for_each(|t| s.give_back((t.block, t.block + t.count)));
                    return Err(e);
                }
            }
        }
        Ok(out)
    }

    /// Writes contents that begin inside the file or directly at its end.
    fn put(&self, f: &File, b: &mut Body, off: u64, data: &[u8]) -> Result<()> {
        let end = off + data.len() as u64;
        if end > b.size {
            return self.put_as(Purpose::Add, f, b, off, data);
        }
        match self.put_as(Purpose::Keep, f, b, off, data) {
            // On a full disk, there may only be space for a part of the new contents, until the blocks
            // with the old ones are free.
            Err(Error::NoSpace) if off / self.bytes() != (end - 1) / self.bytes() => {
                let middle = ((off + end) / 2).next_multiple_of(self.bytes()).min((end - 1) / self.bytes() * self.bytes());
                let (first, second) = data.split_at((middle - off) as usize);
                self.put(f, b, off, first)?;
                self.put(f, b, middle, second)
            }
            r => r,
        }
    }

    fn put_as(&self, purpose: Purpose, f: &File, b: &mut Body, off: u64, data: &[u8]) -> Result<()> {
        debug_assert!(off <= b.valid && !data.is_empty());
        let (id, size) = (f.id, self.bytes());
        let end = off + data.len() as u64;
        let targets = self.targets(f, b, purpose, off / size, end.div_ceil(size))?;
        let result = self.put_at(b, &targets, off, data).and_then(|()| {
            let pieces: Vec<Piece> =
                targets.iter().filter(|t| t.is_new).map(|t| Piece { at: t.at, block: t.block, count: t.count }).collect();
            if pieces.is_empty() && end <= b.valid {
                // Only blocks were overwritten that nobody else knows about.
                return Ok(());
            }
            let (_, mut s) = self.changing()?;
            let (valid, written) = (b.valid.max(end), data.len() as u64);
            let inode = s.change(self.number, purpose, |v, w| v.put_contents(w, id, &pieces, valid, written))?;
            (b.inode, b.valid) = (inode, valid);
            let known = self.promise(&mut s, id, b).and_then(|()| self.update_parts(&s, b, off, end));
            if known.is_err() {
                // The file has its new contents. Where they are can be looked up again.
                b.contents = OnceLock::new();
            }
            Ok(())
        });
        if result.is_err()
            && let Ok((_, mut s)) = self.changing()
        {
            targets.iter().filter(|t| t.is_new).for_each(|t| s.give_back((t.block, t.block + t.count)));
        }
        result
    }

    fn put_at(&self, b: &Body, targets: &[Target], off: u64, data: &[u8]) -> Result<()> {
        let Some(Contents::Plain(stream)) = b.contents.get() else { return Err(Error::ReadOnly) };
        let (size, end) = (self.bytes(), off + data.len() as u64);
        for t in targets {
            let (from, to) = (off.max(t.at), end.min(t.at + t.count * size));
            let part = &data[(from - off) as usize..(to - off) as usize];
            // New blocks also need what was there before and is not written now. The others already hold it, but
            // only whole units can be encrypted.
            let unit = if t.is_new { size } else if self.vault().is_some() { UNIT as u64 } else { 1 };
            let (first, last) = (from / unit * unit, to.next_multiple_of(unit));
            if (first, last) == (from, to) {
                self.write_bytes(t.block, first - t.at, part)?;
                continue;
            }
            let mut whole = vec![0; (last - first) as usize];
            let before = from.min(b.valid);
            if before > first {
                stream.read(first, &mut whole[..(before - first) as usize])?;
            }
            let behind = last.min(b.valid);
            if behind > to {
                stream.read(to, &mut whole[(to - first) as usize..(behind - first) as usize])?;
            }
            whole[(from - first) as usize..(to - first) as usize].copy_from_slice(part);
            self.write_bytes(t.block, first - t.at, &whole)?;
        }
        Ok(())
    }

    /// Writes contents to blocks that were reserved for them, `at` bytes behind the start of the first one.
    fn write_bytes(&self, block: u64, at: u64, data: &[u8]) -> Result<()> {
        let shared = self.shared.as_ref().ok_or(Error::ReadOnly)?;
        let place = block * self.bytes() + at;
        let Some(vault) = self.vault() else { return shared.write_contents(place, data) };
        let mut closed = data.to_vec();
        vault.encrypt(block, at, &mut closed);
        shared.write_contents(place, &closed)
    }

    /// Takes over where the contents are after a change.
    fn update_parts(&self, s: &State, b: &mut Body, from: u64, end: u64) -> Result<()> {
        let vol = &s.volume(self.number)?.vol;
        let size = self.bytes();
        let parts = vol.parts_at(&b.inode, from / size * size, end.next_multiple_of(size))?;
        let inode = b.inode.clone();
        let Some(Contents::Plain(stream)) = b.contents.get_mut() else { return Ok(()) };
        stream.replace(&parts, inode.size);
        // If the tree is damaged, this can be wrong, and then a write would go to blocks that belong to somebody
        // else by now. For most files it costs nothing to make sure.
        let is_checked = cfg!(debug_assertions) || stream.parts().len() <= FEW;
        if is_checked && stream.parts() != vol.contents(&inode)?.parts() {
            debug_assert!(is_damaged(), "the parts of file {} are not {:?}", inode.id, stream.parts());
            return Err(Error::corrupt("nobody knows where the contents of a file are"));
        }
        Ok(())
    }

    /// Keeps space for everything a file does not have blocks for yet.
    fn promise(&self, s: &mut State, id: u64, b: &Body) -> Result<()> {
        s.promise(self.number, id, b.size.saturating_sub(b.inode.allocated).div_ceil(self.bytes()))
    }

    /// Fills the file with zeros up to a position.
    fn put_zeros(&self, f: &File, b: &mut Body, until: u64) -> Result<()> {
        if b.valid >= until {
            return Ok(());
        }
        let zero = vec![0; (until - b.valid).min(PIECE) as usize];
        while b.valid < until {
            // Whole blocks from the second step on.
            let n = (PIECE - b.valid % self.bytes()).min(until - b.valid) as usize;
            self.put(f, b, b.valid, &zero[..n.min(zero.len())])?;
        }
        Ok(())
    }

    /// Fills the part of a file that was reserved but never written with zeros. And the other way round:
    /// what is left of a write that failed must not make the file longer.
    fn fill_gap(&self, f: &File) -> Result<()> {
        if f.folder || { let b = f.read(); b.valid == b.size } {
            return Ok(());
        }
        let mut b = f.write();
        if b.deleted {
            return Ok(());
        }
        self.take_back(f, &mut b)?;
        let size = b.size;
        self.put_zeros(f, &mut b, size)
    }

    /// Removes what a write that failed has left behind the end of a file.
    fn take_back(&self, f: &File, b: &mut Body) -> Result<()> {
        if b.valid <= b.size {
            return Ok(());
        }
        let size = b.size;
        let r = self.cut(f, b, size);
        // Whatever happens, the file still ends where it did before.
        b.size = size;
        r
    }

    /// Writes at a position, or at the end without one. A `constrained` write never makes the
    /// file longer: Windows writes back whole memory pages that way.
    pub fn write(&self, h: &Handle, off: Option<u64>, data: &[u8], constrained: bool) -> Result<(usize, Info)> {
        self.check_contents(&h.file)?;
        let mut b = h.file.write();
        if b.deleted {
            return Ok((data.len(), self.info_of(h, &b, &b.inode)));
        }
        let off = off.unwrap_or(b.size);
        let len = if constrained { b.size.saturating_sub(off).min(data.len() as u64) as usize } else { data.len() };
        if len == 0 {
            return Ok((0, self.info_of(h, &b, &b.inode)));
        }
        let end = off.checked_add(len as u64).filter(|&e| e < 1 << 56).ok_or(Error::NoSpace)?;
        self.prepare(&h.file, &mut b)?;
        self.take_back(&h.file, &mut b)?;
        let size = b.size;
        let r = self.put_zeros(&h.file, &mut b, off).and_then(|()| self.put(&h.file, &mut b, off, &data[..len]));
        if let Err(e) = r {
            // Without the data, the file does not get longer either. If that is not possible now, it has to
            // happen before the file is closed.
            self.take_back(&h.file, &mut b)?;
            return Err(e);
        }
        b.size = size.max(end);
        Ok((len, self.info_of(h, &b, &b.inode)))
    }

    /// Makes a file shorter or longer.
    pub fn set_size(&self, h: &Handle, size: u64) -> Result<Info> {
        self.check_contents(&h.file)?;
        let mut b = h.file.write();
        if b.deleted || size == b.size {
            return Ok(self.info_of(h, &b, &b.inode));
        }
        let id = h.file.id;
        if size == 0 && b.inode.is_compressed() {
            let (_, mut s) = self.changing()?;
            b.inode = s.change(self.number, Purpose::Keep, |v, w| v.drop_compression(w, id))?;
            (b.size, b.valid, b.contents) = (0, 0, OnceLock::new());
        }
        self.prepare(&h.file, &mut b)?;
        self.take_back(&h.file, &mut b)?;
        if size < b.valid {
            self.cut(&h.file, &mut b, size)?;
        }
        let before = std::mem::replace(&mut b.size, size);
        if let Err(e) = self.promise(&mut self.changing()?.1, id, &b) {
            b.size = before;
            return Err(e);
        }
        Ok(self.info_of(h, &b, &b.inode))
    }

    /// Makes a file shorter that has contents beyond this size.
    fn cut(&self, f: &File, b: &mut Body, size: u64) -> Result<()> {
        // Nothing of what follows may appear again if the file gets longer later on.
        let rest = size % self.bytes();
        let mut kept = vec![0; rest as usize];
        if rest > 0
            && let Contents::Plain(stream) = self.contents(f, b)?
        {
            stream.read(size - rest, &mut kept)?;
        }
        loop {
            let (_, mut s) = self.changing()?;
            s.stop_growing(self.number, f.id);
            let step = s.step();
            b.inode = s.change(self.number, Purpose::Keep, |v, w| v.shorten(w, f.id, size, step))?;
            let (now, end) = (b.inode.size, b.inode.allocated);
            (b.valid, b.size) = (now, now);
            if let Some(Contents::Plain(stream)) = b.contents.get_mut() {
                stream.cut(end);
            }
            // The last part may have become shorter.
            if self.update_parts(&s, b, end.saturating_sub(self.bytes()), end).is_err() {
                b.contents = OnceLock::new();
            }
            if now <= size && !b.inode.is_unfinished {
                break;
            }
        }
        if rest > 0 {
            b.valid = size - rest;
            let r = self.put(f, b, size - rest, &kept);
            b.valid = size;
            // On a full disk it has to do that this program never shows what is behind the end.
            return if matches!(r, Err(Error::NoSpace)) { Ok(()) } else { r };
        }
        Ok(())
    }

    /// Prepares space without changing the size, unless the file is longer than that.
    pub fn set_allocation(&self, h: &Handle, bytes: u64) -> Result<Info> {
        if bytes < h.file.read().size {
            return self.set_size(h, bytes);
        }
        self.check_contents(&h.file)?;
        let b = h.file.read();
        let needed = bytes.div_ceil(self.bytes()).saturating_sub(b.inode.allocated / self.bytes());
        if !b.deleted && needed > self.changing()?.1.free(self.number) {
            return Err(Error::NoSpace);
        }
        Ok(self.info_of(h, &b, &b.inode))
    }

    // ---- files and folders ----

    /// Splits a path into the folder and the last name.
    fn parent_of<'a>(&self, now: &Arc<Moment>, path: &'a [u16]) -> Result<(u64, &'a [u16])> {
        let name = split(path).next_back().ok_or(Error::InvalidName)?;
        let end = path.len() - path.iter().rev().take_while(|&&c| c == BACKSLASH).count() - name.len();
        let folder = self.locate(now, &path[..end]).map_err(|e| match e {
            Error::NotFound => Error::PathNotFound,
            e => e,
        })?;
        if folder.inode.is_folder() { Ok((folder.inode.id, name)) } else { Err(Error::PathNotFound) }
    }

    /// Refuses changes in locked folders.
    fn check_place(&self, m: &Moment, folder: u64) -> Result<()> {
        if self.inode(m, folder)?.is_locked() { Err(Error::Denied("the folder is locked")) } else { Ok(()) }
    }

    pub fn create(&self, path: &[u16], folder: bool, basics: &Basics) -> Result<(Handle, Info)> {
        let (shared, mut s) = self.changing_list()?;
        let now = s.volume(self.number)?.clone();
        let (parent, name) = self.parent_of(&now, path)?;
        self.check_place(&now, parent)?;
        if self.folder(&now, parent)?.find(&self.key(name)).is_some() {
            return Err(Error::Exists);
        }
        let name = for_new_item(name, shared.container.characters())?;
        let dot = name.starts_with('.');
        let id = s.change(self.number, Purpose::Add, |v, w| {
            let id = v.create(w, parent, &name, folder)?;
            if basics.hidden == Some(true) || basics.read_only == Some(true) {
                v.edit(w, id, |d| apply(d, basics, dot))?;
            }
            Ok(id)
        })?;
        self.update_folder(parent, None, Some(Child { name, id, folder }));
        let now = s.volume(self.number)?.clone();
        self.open_at(&now, path)
    }

    /// Empties an existing file, because it is about to get new contents.
    pub fn overwrite(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        self.set_size(h, 0)?;
        self.set_basics(h, &Basics { modified: Some(windows_now()), ..*basics })
    }

    pub fn set_basics(&self, h: &Handle, basics: &Basics) -> Result<Info> {
        let mut b = h.file.write();
        let (_, mut s) = self.changing()?;
        if h.file.is_late {
            return Err(Error::ReadOnly);
        }
        if !b.deleted {
            b.inode = s.change(self.number, Purpose::Add, |v, w| v.edit(w, h.file.id, |d| apply(d, basics, h.dot)))?;
        }
        drop(s);
        Ok(self.info_of(h, &b, &b.inode))
    }

    /// Whether [`Self::delete`] would work.
    pub fn can_delete(&self, path: &[u16]) -> Result<()> {
        let (_, s) = self.changing_list()?;
        let now = s.volume(self.number)?;
        let at = self.locate(now, path)?;
        self.check_deletion(now, &at)
    }

    fn check_deletion(&self, now: &Moment, at: &Located) -> Result<()> {
        if at.inode.id == ROOT {
            return Err(Error::Denied("this is the volume itself"));
        }
        self.check_place(now, at.folder)?;
        if at.inode.is_folder() && !self.folder(now, at.inode.id)?.is_empty() {
            return Err(Error::NotEmpty);
        }
        now.vol.check_removal(at.folder, &at.name)
    }

    /// Runs `f` while nobody reads or writes the file that a path leads to, because it is about to
    /// disappear. Without such a file, there is nobody to wait for.
    fn without_users<T>(
        &self,
        path: &[u16],
        mut f: impl FnMut(&mut State, Option<Located>, Option<&mut Body>) -> Result<T>,
    ) -> Result<T> {
        loop {
            // Files have to be locked first, but only now it is clear which one it is.
            let find = |s: &State| -> Result<(Option<Located>, Option<Arc<File>>)> {
                let at = match self.locate(s.volume(self.number)?, path) {
                    Err(Error::NotFound) => None,
                    r => Some(r?),
                };
                let file = at.as_ref().and_then(|a| lock(&self.open).get(&a.inode.id).map(|f| f.0.clone()));
                Ok((at, file))
            };
            let file = find(&self.changing_list()?.1)?.1;
            let mut body = file.as_ref().map(|f| f.write());
            let (_, mut s) = self.changing_list()?;
            let (at, now) = find(&s)?;
            if now.map(|f| Arc::as_ptr(&f)) == file.as_ref().map(Arc::as_ptr) {
                return f(&mut s, at, body.as_deref_mut());
            }
        }
    }

    /// Whether the contents of a file are in so many parts that removing them could be too much for one
    /// change.
    fn is_in_many_parts(&self, s: &State, inode: &Inode) -> Result<bool> {
        if inode.is_folder() || inode.has_several_names() {
            return Ok(false);
        }
        let vol = &s.volume(self.number)?.vol;
        Ok(!vol.is_shared(inode)? && vol.parts(inode, s.step() + 1)? > s.step())
    }

    /// Deletes an item, or one name of it. Many parts disappear step by step.
    fn remove(&self, s: &mut State, folder: u64, name: &str, mut inode: Inode, mut body: Option<&mut Body>) -> Result<()> {
        while self.is_in_many_parts(s, &inode)? {
            let step = s.step();
            inode = s.change(self.number, Purpose::Keep, |v, w| v.shorten(w, inode.id, 0, step))?;
            if let Some(b) = &mut body {
                (b.size, b.valid, b.contents) = (inode.size, inode.size, OnceLock::new());
                b.inode = inode.clone();
            }
        }
        if let Some(id) = s.change(self.number, Purpose::Keep, |v, w| v.remove(w, folder, name))? {
            self.forget(s, id, body);
        }
        Ok(())
    }

    /// Contents of a deleted file are gone, even if it is still open somewhere.
    fn forget(&self, s: &mut State, id: u64, body: Option<&mut Body>) {
        s.stop_growing(self.number, id);
        let _ = s.promise(self.number, id, 0);
        if let Some(b) = body {
            b.deleted = true;
            b.contents = Contents::Text(Vec::new()).into();
            (b.size, b.valid) = (0, 0);
        }
    }

    pub fn delete(&self, path: &[u16]) -> Result<()> {
        self.without_users(path, |s, at, body| {
            let at = at.ok_or(Error::NotFound)?;
            self.check_deletion(s.volume(self.number)?, &at)?;
            self.remove(s, at.folder, &at.name, at.inode, body)?;
            self.update_folder(at.folder, Some(&at.name), None);
            Ok(())
        })
    }

    pub fn rename(&self, path: &[u16], new_path: &[u16], replace: bool) -> Result<()> {
        self.without_users(new_path, |s, target, body| {
            let now = s.volume(self.number)?.clone();
            let at = self.locate(&now, path)?;
            if at.inode.id == ROOT {
                return Err(Error::Denied("this is the volume itself"));
            }
            let (folder, name) = self.parent_of(&now, new_path)?;
            self.check_place(&now, at.folder)?;
            self.check_place(&now, folder)?;
            let characters = self.shared.as_ref().ok_or(Error::ReadOnly)?.container.characters();
            let mut new = for_renamed_item(&at.name, name, characters)?;
            // The new name can also be the old one in upper case.
            let target = target.filter(|t| (t.folder, &t.name) != (at.folder, &at.name));
            let mut aside = None;
            if let Some(t) = &target {
                if !replace {
                    return Err(Error::Exists);
                }
                if t.inode.is_folder() != at.inode.is_folder() {
                    return Err(if t.inode.is_folder() { Error::IsADirectory } else { Error::NotADirectory });
                }
                self.check_deletion(&now, t)?;
                // At any time, the old file or the new one has to be there in one piece. If the old one cannot
                // disappear in the same step, it only gets out of the way.
                aside = self.is_in_many_parts(s, &t.inode)?.then(|| format!(".hfsdrive-replaced-{}", t.inode.id));
                let same = |a, b| folded(a, !self.is_case_sensitive()) == folded(b, !self.is_case_sensitive());
                if !same(&new, &t.name) {
                    new.clone_from(&t.name);
                }
            }
            // If something disappears, there is more space afterwards.
            let purpose = if target.is_some() { Purpose::Keep } else { Purpose::Add };
            let gone = s.change(self.number, purpose, |v, w| {
                let gone = match (&target, &aside) {
                    (Some(t), Some(aside)) => v.rename(w, (t.folder, &t.name), (t.folder, aside)).map(|()| None)?,
                    (Some(t), None) => v.remove(w, t.folder, &t.name)?,
                    (None, _) => None,
                };
                v.rename(w, (at.folder, &at.name), (folder, &new))?;
                Ok(gone)
            })?;
            if let Some(t) = &target {
                self.update_folder(t.folder, Some(&t.name), None);
            }
            self.update_folder(at.folder, Some(&at.name), None);
            self.update_folder(folder, None, Some(Child { name: new.clone(), id: at.inode.id, folder: at.inode.is_folder() }));
            debug_assert!(!shown(&new).is_empty());
            if let (Some(t), Some(aside)) = (target, aside) {
                // The new file is there, and that is what counts. At worst, some space stays in use.
                let _ = self.remove(s, t.folder, &aside, t.inode, body);
            } else if let Some(id) = gone {
                self.forget(s, id, body);
            }
            Ok(())
        })
    }

    // ---- while the drive is in use ----

    /// Must be called once for every handle. Brings the file into its final state.
    pub fn close(&self, h: Handle) -> Result<()> {
        if self.shared.is_none() {
            return Ok(());
        }
        let filled = if self.refused().is_none() { self.fill_gap(&h.file) } else { Ok(()) };
        let last = {
            let mut open = lock(&self.open);
            match open.get_mut(&h.file.id) {
                Some((f, n)) if Arc::ptr_eq(f, &h.file) => {
                    *n -= 1;
                    *n == 0 && open.remove(&h.file.id).is_some()
                }
                _ => false,
            }
        };
        if last && let Ok((_, mut s)) = self.changing() {
            s.stop_growing(self.number, h.file.id);
            s.promise(self.number, h.file.id, 0)?;
        }
        filled
    }

    /// Brings one file, or everything, safely to disk.
    pub fn flush(&self, h: Option<&Handle>) -> Result<()> {
        if self.refused().is_some() {
            return Ok(());
        }
        if let Some(h) = h {
            self.fill_gap(&h.file)?;
        }
        self.shared.as_ref().map_or(Ok(()), |s| s.flush())
    }

    pub fn flush_file(&self, h: &Handle) -> Result<()> {
        self.flush(Some(h))
    }

    /// Has to be called about once per second.
    pub fn tick(&self) -> Result<()> {
        self.shared.as_ref().map_or(Ok(()), |s| s.tick())
    }

    /// Whether pulling out the drive right now would interrupt something.
    pub fn is_unfinished(&self) -> bool {
        let Some(shared) = self.shared.as_ref().filter(|s| !s.has_failed()) else { return false };
        shared.is_unfinished() || lock(&self.open).values().any(|(f, _)| f.is_incomplete())
    }

    /// Finishes everything before the drive goes away.
    pub fn unmount(&self) -> Result<()> {
        let Some(shared) = self.shared.as_ref().filter(|_| self.refused().is_none()) else { return Ok(()) };
        let files: Vec<Arc<File>> = lock(&self.open).values().map(|(f, _)| f.clone()).collect();
        // Even if one of them cannot be finished, the others can.
        let mut filled = Ok(());
        for f in &files {
            filled = filled.and(self.fill_gap(f));
        }
        filled.and(shared.unmount())
    }

    /// Finishes everything before the computer sleeps. Changes have to wait until it is awake again.
    pub fn fall_asleep(&self) -> Result<()> {
        // Windows only waits for some seconds, so gaps in files stay for now. What is on the disk never
        // counts them as contents.
        self.shared.as_ref().map_or(Ok(()), |s| s.fall_asleep())
    }

    /// Something went badly wrong, or the drive is gone. Nothing more is written from here on.
    pub fn give_up(&self) {
        if let Some(s) = &self.shared {
            s.give_up();
        }
    }
}

impl Drop for FileSystem {
    fn drop(&mut self) {
        if let Some(s) = &self.shared {
            s.close_volume(self.number);
        }
    }
}
