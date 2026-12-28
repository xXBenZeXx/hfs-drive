//! What the volumes of a container have in common while they can change: the free space and the
//! checkpoints. That is why there is one lock for all of them.
//!
//! Locks are always taken in the order file, then container.

use super::container::{Container, Header};
use super::files::Moment;
use super::space::For;
use super::volume::Volume;
use super::writer::Writer;
use crate::crypt::Key;
use crate::device::{BlockDevice, Claim, SameDisk};
use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

/// Longest time a finished change waits in memory.
const COMMIT_AFTER: Duration = Duration::from_secs(4);
/// After this pause, everything goes to the disk, so that unplugging does no harm.
const COMMIT_WHEN_IDLE: Duration = Duration::from_secs(2);
/// Changed blocks that make a checkpoint necessary, at most.
const MOST_WAITING: u64 = 4096;
/// How often to try again if there is not enough space at first.
const MOST_ATTEMPTS: usize = 3;

/// What is meant to happen. On a full disk, some things have to work for longer than others.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Purpose {
    Add,
    /// Deleting, or writing to a part of a file that already exists.
    Keep,
}

pub(super) struct State {
    writer: Writer,
    volumes: BTreeMap<usize, Arc<Moment>>,
    /// Blocks that are kept for files that are still growing, by the number of volume and file.
    ahead: HashMap<(usize, u64), (u64, u64)>,
    /// How many blocks more files need for the size they already have. A program may set the size first
    /// and rely on it.
    promised: HashMap<(usize, u64), u64>,
    /// Writing failed, or the drive is gone. Nothing more is written.
    broken: bool,
    /// So many searches for what is left of a damaged list of files are going on, see [`Shared::begin_search`].
    searches: usize,
    /// Checks that still read an earlier state, see [`Shared::begin_check`]. They hear about it if that is not complete any more.
    checks: Vec<Arc<AtomicBool>>,
    last_change: Instant,
    last_commit: Instant,
}

pub struct Shared {
    pub(super) dev: Arc<SameDisk>,
    pub(super) container: Arc<Container>,
    state: Mutex<State>,
    /// One of the volumes is damaged. Files that were open before still get their contents, and nothing else is changed.
    stopping: AtomicBool,
    /// The computer sleeps. Nothing may be changed until it is certain that the disk is still the same.
    asleep: AtomicBool,
    awake: Condvar,
    /// Contents go to the disk without the lock above. Everybody who writes some holds this one for reading.
    contents: RwLock<()>,
    /// Contents of files were written since the last checkpoint.
    pub(super) data_written: AtomicBool,
    _claim: Claim,
}

impl State {
    pub fn volume(&self, number: usize) -> Result<&Arc<Moment>> {
        self.volumes.get(&number).ok_or(Error::NotFound)
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Blocks that have to stay free for the next checkpoint, and for deleting something.
    fn keep(&self, purpose: Purpose) -> u64 {
        let needed: u64 = self.volumes.values().map(|m| m.vol.needed()).sum();
        needed + if purpose == Purpose::Keep { 4 } else { self.spare() + self.promised.values().sum::<u64>() }
    }

    fn spare(&self) -> u64 {
        (self.writer.space.count() / 256).clamp(32, 2048)
    }

    /// Unused blocks for a volume, as programs should see it.
    pub fn free(&self, number: usize) -> u64 {
        let promised = |only: Option<usize>| -> u64 {
            self.promised.iter().filter(|(k, _)| only.is_none_or(|n| n == k.0)).map(|(_, n)| n).sum()
        };
        let free = self.writer.space.free().saturating_sub(self.spare() + promised(None));
        self.volumes.get(&number).map_or(0, |m| free.min(m.vol.left().saturating_sub(promised(Some(number)))))
    }

    /// Makes sure that a file can get that many blocks more later on.
    pub fn promise(&mut self, number: usize, file: u64, blocks: u64) -> Result<()> {
        let before = self.promised.remove(&(number, file));
        if blocks == 0 {
            return Ok(());
        }
        // Less than before is always possible.
        let ok = before.is_some_and(|n| blocks <= n) || blocks <= self.free(number);
        if let Some(n) = if ok { Some(blocks) } else { before } {
            self.promised.insert((number, file), n);
        }
        if ok { Ok(()) } else { Err(Error::NoSpace) }
    }

    /// The most parts of a file that can be removed in one change.
    pub fn step(&self) -> usize {
        (self.writer.space.room() / 6).clamp(8, 512)
    }

    /// Runs a change so that it happens completely or not at all.
    pub fn change<T>(
        &mut self,
        number: usize,
        purpose: Purpose,
        mut f: impl FnMut(&mut Volume, &mut Writer) -> Result<T>,
    ) -> Result<T> {
        if self.broken {
            return Err(Error::ReadOnly);
        }
        let limit = (self.writer.space.count() / 32).clamp(32, MOST_WAITING);
        if self.writer.blocks().waiting() as u64 > limit || self.writer.space.is_crowded() {
            self.commit()?;
            if self.writer.space.is_queue_half_full() {
                self.end_checks();
            }
            // On very large disks, not everything can become free in one step.
            while self.searches == 0 && self.writer.space.is_queue_half_full() && self.writer.space.has_waiting() {
                self.recycle()?;
                self.writer.mark_changed();
                self.commit()?;
            }
        }
        let mut result = self.attempt(number, purpose, &mut f);
        for _ in 0..MOST_ATTEMPTS {
            if !matches!(result, Err(Error::NoSpace)) || !self.make_space()? {
                break;
            }
            result = self.attempt(number, purpose, &mut f);
        }
        self.last_change = Instant::now();
        result
    }

    fn attempt<T>(
        &mut self,
        number: usize,
        purpose: Purpose,
        f: &mut impl FnMut(&mut Volume, &mut Writer) -> Result<T>,
    ) -> Result<T> {
        let before = self.volume(number)?.clone();
        let mut vol = before.vol.clone();
        let keep = self.keep(purpose);
        let w = &mut self.writer;
        w.begin(keep);
        let mut result = f(&mut vol, w);
        // The next checkpoint must not fail. It needs space for itself, and room in the queue for the
        // blocks that it replaces.
        let others = self.volumes.iter().filter(|(n, _)| **n != number).map(|(_, m)| m.vol.needed());
        let needed = others.sum::<u64>() + vol.needed() + 4;
        if result.is_ok() && (w.space.available() < needed || !w.has_room(needed as usize)) {
            result = Err(Error::NoSpace);
        }
        match result {
            Ok(_) => {
                vol.add_blocks(w.balance);
                if let Err(e) = w.accept() {
                    self.broken = true;
                    return Err(e);
                }
                self.volumes.insert(number, Arc::new(Moment { vol, ..*before }));
            }
            Err(_) => {
                if w.take_back().is_err() {
                    self.broken = true;
                }
            }
        }
        result
    }

    /// As long as somebody still reads this state, nothing that belongs to it is overwritten.
    fn update_hold(&mut self) {
        let is_needed = self.searches > 0 || !self.checks.is_empty();
        let hold = &mut self.writer.space.hold;
        *hold = if is_needed { hold.or(Some(self.writer.xid)) } else { None };
    }

    /// Writing is more important than a check.
    fn end_checks(&mut self) {
        self.checks.drain(..).for_each(|c| c.store(true, Ordering::Relaxed));
        self.update_hold();
    }

    /// Makes freed blocks available that the state on the disk does not need any more.
    fn recycle(&mut self) -> Result<()> {
        let r = self.writer.recycle();
        self.broken |= r.is_err();
        r
    }

    /// Tries to get more free space. Returns false if there is nothing to gain.
    fn make_space(&mut self) -> Result<bool> {
        self.end_checks();
        let reserved = !self.ahead.is_empty();
        for (_, (start, end)) in std::mem::take(&mut self.ahead) {
            self.writer.space.give_back(start, end);
        }
        if !self.writer.space.has_waiting() {
            return Ok(reserved);
        }
        self.commit()?;
        self.recycle()?;
        Ok(true)
    }

    /// Finds room for contents of a file, directly at `goal` if possible. If the file still grows, the
    /// blocks behind it are kept for what comes next, up to `ahead`. The result can be shorter than
    /// `want`. The caller has to use it or to give it back.
    pub fn reserve(
        &mut self,
        (number, file): (usize, u64),
        purpose: Purpose,
        goal: Option<u64>,
        want: u64,
        ahead: u64,
    ) -> Result<(u64, u64)> {
        if self.broken {
            return Err(Error::ReadOnly);
        }
        let id = (number, file);
        if want > self.volume(number)?.vol.left() {
            return Err(Error::NoSpace);
        }
        let mut found = self.ahead.remove(&id);
        if let Some((start, end)) = found.filter(|f| goal.is_some_and(|g| g != f.0)) {
            self.writer.space.give_back(start, end);
            found = None;
        }
        let (start, end) = match found {
            Some(f) => f,
            None => {
                let room = |s: &State| s.writer.space.available().saturating_sub(s.keep(purpose));
                if room(self) < want {
                    self.make_space()?;
                }
                let most = room(self);
                if most == 0 {
                    return Err(Error::NoSpace);
                }
                self.writer.space.reserve(goal, want.saturating_add(ahead).min(most), For::Contents)?
            }
        };
        let until = end.min(start + want);
        if until < end {
            self.ahead.insert(id, (until, end));
        }
        Ok((start, until))
    }

    /// Blocks that were reserved but not used.
    pub fn give_back(&mut self, blocks: (u64, u64)) {
        self.writer.space.give_back(blocks.0, blocks.1);
    }

    /// A file does not grow any more for now.
    pub fn stop_growing(&mut self, number: usize, file: u64) {
        if let Some(b) = self.ahead.remove(&(number, file)) {
            self.give_back(b);
        }
    }

    /// Whether these blocks can be overwritten, because the state on the disk does not know them.
    pub fn is_fresh(&self, start: u64, end: u64) -> bool {
        self.writer.space.is_fresh(start, end)
    }

    /// Brings all changes to the disk. Contents of files that were written before are safe, too.
    pub fn commit(&mut self) -> Result<()> {
        if self.broken {
            return Err(Error::unsaved());
        }
        let most = self.volumes.values().map(|m| m.vol.needed()).sum::<u64>() + 4;
        let changed = self.volumes.iter().filter(|(_, m)| m.vol.is_changed());
        let mut volumes: Vec<(usize, Moment)> = changed.map(|(&n, m)| (n, (**m).clone())).collect();
        self.last_commit = Instant::now();
        let r = self.writer.commit(volumes.iter_mut().map(|(_, m)| &mut m.vol), most);
        match r {
            Ok(()) => self.volumes.extend(volumes.into_iter().map(|(n, m)| (n, Arc::new(m)))),
            // The disk may be gone. What it knows is still complete.
            Err(_) => self.broken = true,
        }
        r
    }
}

impl Shared {
    /// Fails if this program must not write to the container. For `known` see [`Container::open_for`].
    pub fn open(dev: Arc<SameDisk>, known: Option<(usize, &Key)>) -> Result<Arc<Shared>> {
        let container = Arc::new(Container::open_for(dev.clone(), known)?);
        let writer = Writer::open(&container)?;
        let claim = dev.claim(true).ok_or_else(|| Error::corrupt("the latest state of another volume is not complete"))?;
        let state = State {
            writer,
            volumes: BTreeMap::new(),
            ahead: HashMap::new(),
            promised: HashMap::new(),
            broken: false,
            searches: 0,
            checks: Vec::new(),
            last_change: Instant::now(),
            last_commit: Instant::now(),
        };
        Ok(Arc::new(Shared {
            dev,
            container,
            state: Mutex::new(state),
            stopping: AtomicBool::new(false),
            asleep: AtomicBool::new(false),
            awake: Condvar::new(),
            contents: RwLock::new(()),
            data_written: AtomicBool::new(false),
            _claim: claim,
        }))
    }

    /// If an unexpected error has ended a change in the middle, it must never get to the disk.
    fn usable<'a>(state: LockResult<MutexGuard<'a, State>>) -> MutexGuard<'a, State> {
        state.unwrap_or_else(|e| {
            let mut s = e.into_inner();
            s.broken = true;
            s
        })
    }

    pub(super) fn lock_even_asleep(&self) -> MutexGuard<'_, State> {
        Self::usable(self.state.lock())
    }

    /// Locks the whole container.
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        let s = self.lock_even_asleep();
        Self::usable(self.awake.wait_while(s, |_| self.asleep.load(Ordering::Relaxed)))
    }

    /// The same for everything that adds, moves or removes items.
    pub(super) fn lock_list(&self) -> MutexGuard<'_, State> {
        let s = self.lock_even_asleep();
        Self::usable(self.awake.wait_while(s, |s| self.asleep.load(Ordering::Relaxed) || s.searches > 0))
    }

    /// Prepares a search for what is left of a damaged list of files. It can take minutes, so everything that was changed
    /// up to now goes to the disk at once. As long as the result exists, this state stays there complete.
    pub(super) fn begin_search(&self) -> Result<Held<'_>> {
        let mut s = self.lock();
        s.commit()?;
        s.searches += 1;
        s.update_hold();
        Ok(Held(self))
    }

    /// Prepares a check, which can take minutes. `open` gets to see the disk while nobody changes anything. As long as the second
    /// part of the result exists, everything in this state stays where it is. If the space is needed, that ends earlier.
    pub(super) fn begin_check<T>(self: &Arc<Self>, open: impl FnOnce() -> Result<T>) -> Result<(T, Kept)> {
        let mut s = self.lock();
        s.commit()?;
        let opened = open()?;
        let is_lost = Arc::new(AtomicBool::new(false));
        s.checks.push(is_lost.clone());
        s.update_hold();
        Ok((opened, Kept { shared: self.clone(), is_lost }))
    }

    /// Something is damaged, so nothing new can be written from now on.
    pub(super) fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    /// Writes contents of a file to blocks that were reserved for them. The caller must not hold the lock.
    pub(super) fn write_contents(&self, place: u64, data: &[u8]) -> Result<()> {
        loop {
            let writing = self.contents.read().unwrap_or_else(|e| e.into_inner());
            if !self.asleep.load(Ordering::Relaxed) {
                self.dev.write_at(place, data)?;
                self.data_written.store(true, Ordering::Relaxed);
                return Ok(());
            }
            drop(writing);
            drop(self.lock());
        }
    }

    /// Opens one of the volumes. Also returns why it cannot be changed, if that is the case.
    pub(super) fn open_volume(&self, number: usize, key: Option<&Key>) -> Result<(Volume, Option<String>)> {
        let mut s = self.lock_even_asleep();
        if let Some(m) = s.volumes.get(&number).filter(|m| m.vol.is_changed()) {
            // These changes still wait for a checkpoint. That is no reason to show them to everybody.
            return if m.vol.is_open_for(key) { Ok((m.vol.clone(), None)) } else { Err(Error::Encrypted) };
        }
        // Everything else that was known when the container was opened may have moved.
        let head = Header::new(s.writer.map().load(self.container.volume_oid(number)?)?)?;
        let mut vol = Volume::new(&self.container.blocks, s.writer.xid - 1, head, key)?;
        let refused = match vol.make_writable(&s.writer) {
            Ok(()) => None,
            Err(Error::Unsupported(why)) => Some(why),
            Err(e) => Some(e.to_string()),
        };
        let top = vol.root;
        s.volumes.insert(number, Arc::new(Moment { vol: vol.clone(), nth: 0, top }));
        Ok((vol, refused))
    }

    pub(super) fn close_volume(&self, number: usize) {
        let mut s = self.lock_even_asleep();
        if !s.volumes.get(&number).is_some_and(|m| m.vol.is_changed()) {
            s.volumes.remove(&number);
        }
    }

    /// Has to be called about once per second.
    pub fn tick(&self) -> Result<()> {
        let Ok(mut s) = self.state.try_lock() else { return Ok(()) };
        let data = self.data_written.load(Ordering::Relaxed);
        if self.asleep.load(Ordering::Relaxed) || s.broken || !(data || s.writer.is_changed()) {
            return Ok(());
        }
        if s.last_change.elapsed() >= COMMIT_WHEN_IDLE || s.last_commit.elapsed() >= COMMIT_AFTER {
            self.data_written.store(false, Ordering::Relaxed);
            s.commit()?;
        }
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        let mut s = self.lock();
        self.data_written.store(false, Ordering::Relaxed);
        s.commit()
    }

    /// Whether pulling out the drive right now would interrupt something.
    pub fn is_unfinished(&self) -> bool {
        let s = self.lock_even_asleep();
        !s.broken && (self.data_written.load(Ordering::Relaxed) || s.writer.is_changed())
    }

    fn finish(&self, s: &mut State) -> Result<()> {
        self.data_written.store(false, Ordering::Relaxed);
        s.commit()?;
        s.writer.finish()
    }

    /// Finishes everything before the drive goes away.
    pub fn unmount(&self) -> Result<()> {
        self.finish(&mut self.lock_even_asleep())
    }

    /// Finishes everything before the computer sleeps. Then all volumes have to wait until one of them is
    /// woken up.
    pub fn fall_asleep(&self) -> Result<()> {
        // What is just being written still arrives, and then nobody starts with anything new.
        let _nobody = self.contents.write().unwrap_or_else(|e| e.into_inner());
        let mut s = self.lock_even_asleep();
        if self.asleep.load(Ordering::Relaxed) {
            // Another volume was the first one, but what is lost concerns all of them.
            return if s.broken { Err(Error::unsaved()) } else { Ok(()) };
        }
        let r = self.finish(&mut s);
        self.asleep.store(true, Ordering::Relaxed);
        r
    }

    /// The computer is awake again. In the meantime the drive may have been used on a Mac. Then this
    /// returns `false`, and nothing is written any more, because everything in memory is outdated.
    /// With an error the disk does not answer yet and all changes keep waiting.
    pub fn wake_up(&self) -> Result<bool> {
        let mut s = self.lock_even_asleep();
        s.broken |= !self.dev.is_same()?;
        self.asleep.store(false, Ordering::Relaxed);
        self.awake.notify_all();
        Ok(!s.broken)
    }

    pub fn has_failed(&self) -> bool {
        self.lock_even_asleep().broken
    }

    /// No volume is open, and everything is on the disk. Then it makes no difference to begin again.
    pub fn is_unused(&self) -> bool {
        let s = self.lock_even_asleep();
        s.volumes.is_empty() && !s.broken && !s.writer.is_changed()
    }

    /// Something went badly wrong, or the drive is gone. Nothing more is written from here on.
    pub fn give_up(&self) {
        self.dev.close();
        let mut s = self.lock_even_asleep();
        s.broken = true;
        self.asleep.store(false, Ordering::Relaxed);
        self.awake.notify_all();
    }
}

/// For as long as this exists, nothing on the disk is overwritten that somebody could need who is searching.
pub(super) struct Held<'a>(&'a Shared);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut s = self.0.lock_even_asleep();
        s.searches -= 1;
        s.update_hold();
        self.0.awake.notify_all();
    }
}

/// The same for a check, but only until somebody needs the space.
pub(super) struct Kept {
    shared: Arc<Shared>,
    is_lost: Arc<AtomicBool>,
}

impl Kept {
    /// From now on, something of the earlier state can be missing.
    pub fn is_lost(&self) -> bool {
        self.is_lost.load(Ordering::Relaxed)
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let mut s = self.shared.lock_even_asleep();
        s.checks.retain(|c| !Arc::ptr_eq(c, &self.is_lost));
        s.update_hold();
    }
}
