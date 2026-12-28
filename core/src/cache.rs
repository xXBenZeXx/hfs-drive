//! Keeps metadata pages in memory and collects changes until they are written in one go.

use crate::device::BlockDevice;
use crate::error::{Error, Result};
use crate::rescue::BadPlaces;
use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Range;
use std::sync::Arc;

pub const PAGE: usize = 4096;
/// Changes are noted in pieces of at least this size.
const SECTOR: usize = 512;
/// Pages fetched together on a miss. Metadata is usually read in order.
const READ_AHEAD: u64 = 16;
/// Largest piece handed to the journal at once.
const MAX_RUN: usize = 32 * 1024;

struct Page {
    data: Box<[u8]>,
    /// Changed, but not on disk yet: one bit per sector.
    dirty: u8,
    /// Differs from the disk on purpose and is never written (journal contents on read-only volumes).
    overlay: bool,
    used: u64,
}

/// What is known of a page whose other parts cannot be read.
#[derive(Clone)]
struct Part {
    data: Box<[u8]>,
    /// One bit per sector.
    known: u8,
}

/// The bits of these sectors of a page.
fn bits(sectors: Range<usize>) -> u8 {
    (0xFFu16 >> sectors.start) as u8 & (0xFF00u16 >> sectors.end) as u8
}

pub struct MetaCache {
    dev: Arc<dyn BlockDevice>,
    size: u64,
    pages: HashMap<u64, Page>,
    clock: u64,
    max_pages: usize,
    /// Pieces in which changes are written. A page can also hold parts of files or of the
    /// journal, which must never be written back from here.
    unit: usize,
    dirty_sectors: usize,
    /// State of every page before the current operation touched it.
    undo: Option<HashMap<u64, (Box<[u8]>, u8)>>,
    /// Places with bad spots, where pages have to be read one by one. Trying it again can take many seconds.
    slow: HashSet<u64>,
    /// Pages that cannot be read, see [`Self::remember_bad_pages`].
    bad: Option<BadPlaces>,
    /// The ones that the last search has found, and the ones that the next one already knows.
    found_bad: BadPlaces,
    known_bad: BadPlaces,
    /// Pages of which only an [`Self::overlay`] is known, because the disk could not read what is around it.
    incomplete: HashMap<u64, Part>,
}

impl MetaCache {
    pub fn new(dev: Arc<dyn BlockDevice>, max_bytes: usize) -> Self {
        let size = dev.size();
        MetaCache {
            dev,
            size,
            pages: HashMap::new(),
            clock: 0,
            max_pages: (max_bytes / PAGE).max(64),
            unit: SECTOR,
            dirty_sectors: 0,
            undo: None,
            slow: HashSet::new(),
            bad: None,
            found_bad: BadPlaces::default(),
            known_bad: BadPlaces::default(),
            incomplete: HashMap::new(),
        }
    }

    /// Another cache for the same disk, as long as nothing was changed.
    pub fn twin(&self) -> MetaCache {
        debug_assert!(self.dirty_sectors == 0);
        let copy = |p: &Page| Page { data: p.data.clone(), dirty: 0, overlay: true, used: 0 };
        let mut twin = MetaCache::new(self.dev.clone(), self.max_pages * PAGE);
        twin.pages = self.pages.iter().filter(|(_, p)| p.overlay).map(|(&no, p)| (no, copy(p))).collect();
        (twin.unit, twin.slow, twin.incomplete) = (self.unit, self.slow.clone(), self.incomplete.clone());
        twin
    }

    /// Sets the size of the pieces in which changes are written, a power of two up to [`PAGE`].
    pub fn set_unit(&mut self, unit: usize) {
        debug_assert!(self.dirty_sectors == 0);
        self.unit = unit.clamp(SECTOR, PAGE);
    }

    fn page_len(&self, no: u64) -> usize {
        (self.size - no * PAGE as u64).min(PAGE as u64) as usize
    }

    fn insert(&mut self, no: u64, data: &[u8]) {
        let used = self.clock;
        self.pages.entry(no).or_insert_with(|| Page { data: data.into(), dirty: 0, overlay: false, used });
    }

    fn load(&mut self, no: u64) -> Result<()> {
        self.clock += 1;
        let is_incomplete = self.incomplete.contains_key(&no);
        if let Some(p) = self.pages.get_mut(&no).filter(|_| !is_incomplete) {
            p.used = self.clock;
            return Ok(());
        }
        if is_incomplete || self.bad.as_ref().is_some_and(|b| b.is_hopeless(no)) {
            return Err(Error::Io(io::Error::other("this place cannot be read")));
        }
        self.make_room();
        let first = no - no % READ_AHEAD;
        if !self.slow.contains(&first) {
            let start = first * PAGE as u64;
            let len = (self.size - start).min(READ_AHEAD * PAGE as u64) as usize;
            let mut buf = vec![0u8; len];
            if self.dev.read_at(start, &mut buf).is_ok() {
                for (i, chunk) in buf.chunks(PAGE).enumerate() {
                    self.insert(first + i as u64, chunk);
                }
                return Ok(());
            }
            self.slow.insert(first);
        }
        // One bad sector nearby must not take the good ones with it.
        let mut one = vec![0u8; self.page_len(no)];
        let read = self.dev.read_at(no * PAGE as u64, &mut one);
        if let (Err(_), Some(bad)) = (&read, &mut self.bad) {
            bad.note(no);
        }
        read?;
        self.insert(no, &one);
        Ok(())
    }

    /// While this is on, a page that could not be read is not tried again.
    pub fn remember_bad_pages(&mut self, on: bool) {
        if on {
            self.bad = Some(std::mem::take(&mut self.known_bad));
        } else {
            self.found_bad = self.bad.take().unwrap_or_default();
        }
    }

    /// The next search does not have to find out again what the last one has found out about bad pages.
    pub(crate) fn know_found_bad_pages(&mut self) {
        self.known_bad = std::mem::take(&mut self.found_bad);
    }

    /// The next search does not have to find out about these pages again.
    pub(crate) fn know_bad_pages_of(&mut self, other: &mut MetaCache) {
        self.known_bad = std::mem::take(&mut other.found_bad);
    }

    /// Unless there are too many of them, bad pages can be tried once more now.
    pub fn begin_second_round(&mut self) {
        self.bad.iter_mut().for_each(BadPlaces::begin_second_round);
    }

    fn make_room(&mut self) {
        if self.pages.len() < self.max_pages {
            return;
        }
        let mut ages: Vec<u64> = self.pages.values().filter(|p| p.dirty == 0 && !p.overlay).map(|p| p.used).collect();
        if ages.is_empty() {
            return;
        }
        let nth = ages.len() / 4;
        let (_, &mut limit, _) = ages.select_nth_unstable(nth);
        self.pages.retain(|_, p| p.dirty != 0 || p.overlay || p.used > limit);
    }

    fn check(&self, off: u64, len: usize) -> Result<()> {
        match off.checked_add(len as u64) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(crate::Error::Corrupt(format!("reference beyond the end of the volume (offset {off}, length {len})"))),
        }
    }

    pub fn read(&mut self, mut off: u64, mut buf: &mut [u8]) -> Result<()> {
        self.check(off, buf.len())?;
        while !buf.is_empty() {
            let (no, at) = (off / PAGE as u64, (off % PAGE as u64) as usize);
            let n = (self.page_len(no) - at).min(buf.len());
            let data = match self.load(no) {
                Ok(()) => &self.pages[&no].data,
                Err(e) => {
                    let needed = bits(at / SECTOR..(at + n).div_ceil(SECTOR));
                    let known = self.incomplete.get(&no).filter(|p| needed & !p.known == 0);
                    &known.ok_or(e)?.data
                }
            };
            buf[..n].copy_from_slice(&data[at..at + n]);
            buf = &mut buf[n..];
            off += n as u64;
        }
        Ok(())
    }

    /// Everything is placed over the disk contents once more.
    pub fn begin_overlay(&mut self) {
        self.incomplete.clear();
    }

    /// Places data over the disk contents without ever writing it. This fails if the disk cannot read what is around it, but
    /// it is done anyway. From then on, nobody can read the rest of that page, because it might be older.
    pub fn overlay(&mut self, mut off: u64, mut data: &[u8]) -> Result<()> {
        self.check(off, data.len())?;
        let mut result = Ok(());
        while !data.is_empty() {
            let (no, at) = (off / PAGE as u64, (off % PAGE as u64) as usize);
            let len = self.page_len(no);
            let n = (len - at).min(data.len());
            if n == len {
                self.incomplete.remove(&no);
                self.clock += 1;
                self.pages.insert(no, Page { data: data[..n].into(), dirty: 0, overlay: true, used: self.clock });
            } else if let Err(e) = self.load(no) {
                let part = self.incomplete.entry(no).or_insert_with(|| Part { data: vec![0; len].into(), known: 0 });
                part.data[at..at + n].copy_from_slice(&data[..n]);
                part.known |= bits(at.div_ceil(SECTOR)..(at + n) / SECTOR);
                result = Err(e);
            } else if let Some(page) = self.pages.get_mut(&no) {
                page.data[at..at + n].copy_from_slice(&data[..n]);
                page.overlay = true;
            }
            data = &data[n..];
            off += n as u64;
        }
        result
    }

    pub fn write(&mut self, mut off: u64, mut data: &[u8]) -> Result<()> {
        self.check(off, data.len())?;
        while !data.is_empty() {
            let (no, at) = (off / PAGE as u64, (off % PAGE as u64) as usize);
            self.load(no)?;
            let page = self.pages.get_mut(&no).expect("just loaded");
            let n = (page.data.len() - at).min(data.len());
            if let Some(undo) = &mut self.undo {
                undo.entry(no).or_insert_with(|| (page.data.clone(), page.dirty));
            }
            page.data[at..at + n].copy_from_slice(&data[..n]);
            let from = at / self.unit * self.unit / SECTOR;
            let to = (at + n).next_multiple_of(self.unit) / SECTOR;
            let mask = bits(from..to);
            self.dirty_sectors += (mask & !page.dirty).count_ones() as usize;
            page.dirty |= mask;
            data = &data[n..];
            off += n as u64;
        }
        Ok(())
    }

    /// Pages that differ from the disk because of [`Self::overlay`], in disk order.
    pub fn overlay_pages(&self) -> Vec<(u64, Box<[u8]>)> {
        let mut out: Vec<_> =
            self.pages.iter().filter(|(_, p)| p.overlay).map(|(no, p)| (no * PAGE as u64, p.data.clone())).collect();
        out.sort_unstable_by_key(|(at, _)| *at);
        out
    }

    pub fn dirty_bytes(&self) -> usize {
        self.dirty_sectors * SECTOR
    }

    /// Everything that changed, in disk order, neighbours joined.
    pub fn dirty_runs(&self) -> Vec<(u64, Vec<u8>)> {
        let mut nos: Vec<u64> = self.pages.iter().filter(|(_, p)| p.dirty != 0).map(|(&n, _)| n).collect();
        nos.sort_unstable();
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        for no in nos {
            let page = &self.pages[&no];
            for (i, piece) in page.data.chunks(self.unit).enumerate() {
                if page.dirty & (0x80 >> (i * self.unit / SECTOR)) == 0 {
                    continue;
                }
                let off = no * PAGE as u64 + (i * self.unit) as u64;
                match runs.last_mut() {
                    Some((start, run)) if *start + run.len() as u64 == off && run.len() + piece.len() <= MAX_RUN => {
                        run.extend_from_slice(piece)
                    }
                    _ => runs.push((off, piece.to_vec())),
                }
            }
        }
        runs
    }

    /// Everything from [`Self::dirty_runs`] is on disk now.
    pub fn mark_written(&mut self) {
        for p in self.pages.values_mut() {
            p.dirty = 0;
        }
        self.dirty_sectors = 0;
    }

    /// Takes note of data that was written to disk directly, past this cache. With small
    /// blocks, a page can hold file contents right next to metadata.
    pub fn written_directly(&mut self, off: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let end = off + data.len() as u64;
        let (first, last) = (off / PAGE as u64, (end - 1) / PAGE as u64);
        let hit: Vec<u64> = if last - first < self.pages.len() as u64 {
            (first..=last).filter(|no| self.pages.contains_key(no)).collect()
        } else {
            self.pages.keys().copied().filter(|no| (first..=last).contains(no)).collect()
        };
        for no in hit {
            let start = no * PAGE as u64;
            let (from, to) = (start.max(off), (start + PAGE as u64).min(end));
            let piece = &data[(from - off) as usize..(to - off) as usize];
            let at = (from - start) as usize;
            if let Some(p) = self.pages.get_mut(&no) {
                p.data[at..at + piece.len()].copy_from_slice(piece);
            }
            // Taking back an operation must not bring old file contents back.
            if let Some((old, _)) = self.undo.as_mut().and_then(|u| u.get_mut(&no)) {
                old[at..at + piece.len()].copy_from_slice(piece);
            }
        }
    }

    /// Starts recording, so that a failed operation can be taken back completely.
    pub fn begin(&mut self) {
        debug_assert!(self.undo.is_none(), "operations do not nest");
        self.undo = Some(HashMap::new());
    }

    pub fn accept(&mut self) {
        self.undo = None;
    }

    pub fn take_back(&mut self) {
        for (no, (data, dirty)) in self.undo.take().unwrap_or_default() {
            if let Some(p) = self.pages.get_mut(&no) {
                p.data = data;
                self.dirty_sectors -= (p.dirty & !dirty).count_ones() as usize;
                p.dirty = dirty;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::RwLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The second page can be on a bad place.
    struct Disk(RwLock<Vec<u8>>, AtomicBool);
    impl Disk {
        fn with(b: u8) -> Arc<Disk> {
            Arc::new(Disk(RwLock::new(vec![b; 20_000]), AtomicBool::new(false)))
        }
    }
    impl BlockDevice for Disk {
        fn size(&self) -> u64 {
            self.0.read().unwrap().len() as u64
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&self, o: u64, b: &mut [u8]) -> std::io::Result<()> {
            if self.1.load(Ordering::Relaxed) && o < 8192 && o + b.len() as u64 > 4096 {
                return Err(std::io::Error::other("bad place"));
            }
            b.copy_from_slice(&self.0.read().unwrap()[o as usize..o as usize + b.len()]);
            Ok(())
        }
        fn write_at(&self, o: u64, b: &[u8]) -> std::io::Result<()> {
            self.0.write().unwrap()[o as usize..o as usize + b.len()].copy_from_slice(b);
            Ok(())
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_changed_pieces_are_written_back() {
        let mut c = MetaCache::new(Disk::with(0), 1 << 20);
        c.set_unit(1024);
        c.write(1500, &[1; 10]).unwrap();
        c.write(4000, &[2; 200]).unwrap();
        let places: Vec<_> = c.dirty_runs().iter().map(|(o, d)| (*o, d.len())).collect();
        assert_eq!(places, [(1024, 1024), (3072, 2048)]);
        assert_eq!(c.dirty_bytes(), 3072);
        // The last page is shorter than the others.
        c.mark_written();
        c.write(19_990, &[3; 10]).unwrap();
        assert_eq!(c.dirty_runs().iter().map(|(o, d)| (*o, d.len())).collect::<Vec<_>>(), [(19_456, 544)]);
    }

    #[test]
    fn operations_can_be_taken_back() {
        let mut c = MetaCache::new(Disk::with(0), 1 << 20);
        c.write(0, &[1; 100]).unwrap();
        c.begin();
        c.write(50, &[2; 100]).unwrap();
        c.write(600, &[2; 100]).unwrap();
        c.write(9000, &[2; 100]).unwrap();
        // File contents that go directly to disk stay, whatever happens to the operation.
        c.written_directly(1024, &[7; 512]);
        c.take_back();
        assert_eq!(c.dirty_bytes(), 512);
        let mut b = [0u8; 1536];
        c.read(0, &mut b).unwrap();
        assert!(b[..100] == [1; 100] && b[100..1024] == [0; 924] && b[1024..] == [7; 512]);
    }

    #[test]
    fn a_change_next_to_a_bad_place() {
        let disk = Disk::with(9);
        let mut c = MetaCache::new(disk.clone(), 1 << 20);
        let sector = |c: &mut MetaCache, n: u64| {
            let mut b = [0; 512];
            c.read(4096 + n * 512, &mut b).map(|()| b)
        };
        disk.1.store(true, Ordering::Relaxed);
        assert!(c.overlay(4096 + 512, &[1; 1024]).is_err());
        // The change is known, but nothing else in this page. That stays so, even if the disk can read it later, because
        // other changes were lost.
        for is_bad in [true, false] {
            disk.1.store(is_bad, Ordering::Relaxed);
            for c in [&mut c.twin(), &mut c] {
                assert!(sector(c, 1).unwrap() == [1; 512] && sector(c, 2).unwrap() == [1; 512]);
                assert!([0, 3, 7].into_iter().all(|n| sector(c, n).is_err()) && c.read(4096, &mut [0; 1024]).is_err());
                c.read(0, &mut [0; 512]).unwrap();
            }
        }
        assert!(c.overlay(4096 + 3584, &[2; 512]).is_err() && sector(&mut c, 7).unwrap() == [2; 512] && sector(&mut c, 0).is_err());
        // Now all of them once more.
        c.begin_overlay();
        c.overlay(4096 + 512, &[1; 1024]).unwrap();
        c.overlay(4096 + 3584, &[2; 512]).unwrap();
        let all: Vec<u8> = (0..8).map(|n| sector(&mut c, n).unwrap()[0]).collect();
        assert_eq!(all, [9, 1, 1, 9, 9, 9, 9, 2]);
        // If all of a page changes, nobody has to read it.
        disk.1.store(true, Ordering::Relaxed);
        let mut c = MetaCache::new(disk, 1 << 20);
        c.overlay(4096, &[3; 4096]).unwrap();
        c.overlay(4096 + 512, &[4; 512]).unwrap();
        assert!(sector(&mut c, 0).unwrap() == [3; 512] && sector(&mut c, 1).unwrap() == [4; 512]);
    }
}
