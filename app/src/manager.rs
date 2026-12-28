//! Decides which volumes get a drive letter, and carries out what the user asks for.
//!
//! Every disk has its own thread. Old disks can take minutes to answer when they have bad
//! spots, and the others must not have to wait for them.

use crate::disk::{self, Change, DiskInfo, Watch};
use crate::drive::Drive;
use crate::mountmgr;
use crate::protocol::{Entry, Notice, Password, Problem, Reply, Snapshot, State};
use crate::settings::Settings;
use crate::winfsp::Api;
use hfsplus::Error;
use hfsplus::any::{Container, FileSystem};
use hfsplus::crypt::Key;
use hfsplus::describe::{self, Known};
use hfsplus::device::{BlockDevice, FileDevice, SubDevice};
use hfsplus::image::Image;
use hfsplus::partition::{self, Content, Partition, Scheme};
use hfsplus::rescue::Searching;
use hfsplus::volume::ReadOnly;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

/// How long a command may take. A disk with bad spots can be slow.
const PATIENCE: Duration = Duration::from_secs(90);
/// Windows does not wait forever for an answer about removing a device.
const REMOVAL_PATIENCE: Duration = Duration::from_secs(20);
const NOTICES: usize = 20;
/// How long a disk may need until it answers after a standby.
const AFTER_STANDBY: Duration = Duration::from_secs(10);
/// Seconds after which a computer that wanted to sleep is considered awake.
const AWAKE_AFTER: u32 = 15;
/// If a damaged list of files is searched for so long, the user should know why.
const LONG_SEARCH: Duration = Duration::from_secs(5);
/// Seconds between two looks at an image that a Mac may be changing.
const LOOK_AGAIN: u32 = 10;
/// Number of the first image. Those of disks always stay below.
const FIRST_IMAGE: u32 = 10_001;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where volumes come from: a real disk or an image of one.
pub trait Source: Send + 'static {
    fn info(&self) -> DiskInfo;
    fn open(&self, write: bool) -> io::Result<Arc<dyn BlockDevice>>;
    /// Opens an image that has a password.
    fn unlock(&self, _password: &str) -> Result<(), Error> {
        Ok(())
    }
    /// Whether somebody else can write to it while it is open here.
    fn can_change(&self) -> bool {
        false
    }
    /// Runs every second.
    fn rest(&self) {}
    /// More facts for a report about an error. Nothing private.
    fn describe(&self) -> Vec<String> {
        Vec::new()
    }
    fn has_media(&self) -> bool {
        true
    }
    fn is_write_protected(&self) -> bool {
        false
    }
    /// Reports when Windows wants to remove the disk.
    fn watch(&self, _: Box<dyn Fn(Change) -> bool + Send + Sync>) -> Option<Watch> {
        None
    }
    /// Switches off the device, so that it can be unplugged.
    fn eject(&self) -> io::Result<()> {
        Ok(())
    }
    /// See [`disk::remove_useless_letters`].
    fn remove_useless_letters(&self, _volumes: &[(u64, u64)]) -> bool {
        false
    }
}

struct Physical(String);

impl Source for Physical {
    fn info(&self) -> DiskInfo {
        disk::info(&self.0)
    }
    fn open(&self, write: bool) -> io::Result<Arc<dyn BlockDevice>> {
        Ok(Arc::new(disk::open(&self.0, write)?))
    }
    fn has_media(&self) -> bool {
        disk::has_media(&self.0)
    }
    fn is_write_protected(&self) -> bool {
        disk::is_write_protected(&self.0)
    }
    fn watch(&self, listener: Box<dyn Fn(Change) -> bool + Send + Sync>) -> Option<Watch> {
        Watch::removal(&self.0, listener).map_err(|e| crate::log!("removal of the disk is not reported: {e}")).ok()
    }
    fn eject(&self) -> io::Result<()> {
        disk::request_eject(&self.0)
    }
    fn remove_useless_letters(&self, volumes: &[(u64, u64)]) -> bool {
        disk::remove_useless_letters(&self.0, volumes)
    }
}

/// A disk image that the user has opened: a file, or a folder with a backup on a NAS.
pub struct Opened {
    path: PathBuf,
    /// Nothing until it could be read for the first time.
    image: Mutex<Option<Arc<Image>>>,
}

impl Opened {
    pub fn new(path: &Path) -> Opened {
        Opened { path: path.into(), image: Mutex::default() }
    }
    fn image(&self) -> Result<Arc<Image>, Error> {
        let mut image = lock(&self.image);
        if let Some(i) = &*image {
            return Ok(i.clone());
        }
        Ok(image.insert(Arc::new(Image::open(&self.path)?)).clone())
    }
    fn known(&self) -> Option<Arc<Image>> {
        lock(&self.image).clone()
    }
}

impl Source for Opened {
    fn info(&self) -> DiskInfo {
        let name = if self.path.is_dir() { self.path.file_stem() } else { self.path.file_name() };
        let name = name.unwrap_or(self.path.as_os_str()).to_string_lossy().into_owned();
        DiskInfo { name: "image".into(), image: Some(name), ..DiskInfo::default() }
    }
    fn open(&self, _write: bool) -> io::Result<Arc<dyn BlockDevice>> {
        Ok(self.image()?.disk()?)
    }
    fn unlock(&self, password: &str) -> Result<(), Error> {
        self.image()?.unlock(password)
    }
    fn can_change(&self) -> bool {
        self.known().is_some_and(|i| i.can_change())
    }
    fn rest(&self) {
        if let Some(i) = self.known() {
            i.rest();
        }
    }
    fn describe(&self) -> Vec<String> {
        self.known().map_or(Vec::new(), |i| i.describe())
    }
}

/// A file with the contents of a disk that behaves like a real one. For trying things out.
pub struct FakeDisk(pub PathBuf);

impl Source for FakeDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo { name: "Image".into(), external: true, ..DiskInfo::default() }
    }
    fn open(&self, write: bool) -> io::Result<Arc<dyn BlockDevice>> {
        Ok(Arc::new(FileDevice::open(&self.0, write)?))
    }
}

/// The current state of all volumes, for everybody who wants to show it.
#[derive(Default)]
pub struct Board {
    state: Mutex<BoardState>,
    changed: Condvar,
}

#[derive(Default)]
struct BoardState {
    disks: BTreeMap<u32, Vec<Entry>>,
    notices: VecDeque<(u64, Notice, String)>,
    last_notice: u64,
    version: u64,
}

impl Board {
    fn publish(&self, disk: u32, entries: Vec<Entry>) {
        let mut s = lock(&self.state);
        if s.disks.get(&disk) != Some(&entries) {
            s.disks.insert(disk, entries);
            s.version += 1;
            self.changed.notify_all();
        }
    }
    fn withdraw(&self, disk: u32) {
        let mut s = lock(&self.state);
        if s.disks.remove(&disk).is_some() {
            s.version += 1;
            self.changed.notify_all();
        }
    }
    /// Something else has changed that the programs of the users should look at.
    fn touch(&self) {
        lock(&self.state).version += 1;
        self.changed.notify_all();
    }
    fn notice(&self, kind: Notice, label: &str) {
        let mut s = lock(&self.state);
        s.last_notice += 1;
        let n = s.last_notice;
        s.notices.push_back((n, kind, label.to_string()));
        if s.notices.len() > NOTICES {
            s.notices.pop_front();
        }
        s.version += 1;
        self.changed.notify_all();
    }
    fn snapshot_of(s: &BoardState) -> Snapshot {
        Snapshot {
            entries: s.disks.values().flatten().cloned().collect(),
            notices: s.notices.iter().cloned().collect(),
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        Self::snapshot_of(&lock(&self.state))
    }
    /// Waits until something differs from version `seen`, or until the time is over.
    pub fn wait(&self, seen: u64, at_most: Duration) -> (u64, Snapshot) {
        let s = lock(&self.state);
        let (s, _) = self.changed.wait_timeout_while(s, at_most, |s| s.version == seen).unwrap_or_else(|e| e.into_inner());
        (s.version, Self::snapshot_of(&s))
    }
}

/// Drive letters nobody may take.
#[derive(Default)]
struct Letters {
    ours: HashSet<char>,
    /// Letters in use in the sessions of the users, for example network drives.
    users: u32,
}

fn bit(c: char) -> u32 {
    1 << (c as u32 - 'A' as u32)
}

impl Letters {
    fn ours(&self) -> u32 {
        self.ours.iter().fold(0, |m, &c| m | bit(c))
    }
    fn take(&mut self, preferred: Option<char>, refused: u32, reserved: u32, for_image: bool) -> Option<char> {
        let taken = unsafe { GetLogicalDrives() } | self.ours() | self.users | refused;
        let letter = choose(preferred, taken, reserved, for_image)?;
        self.ours.insert(letter);
        Some(letter)
    }
}

/// The preferred letter if possible, otherwise the first free one. Letters that Windows keeps for
/// other drives are only used if nothing else is left. Images start at the other end, like network
/// drives: Windows does not see the letters of a single user when it chooses one for a new disk.
fn choose(preferred: Option<char>, taken: u32, reserved: u32, for_image: bool) -> Option<char> {
    let mut all: Vec<char> = ('D'..='Z').collect();
    if for_image {
        all.reverse();
    }
    let free = |mask: u32| preferred.iter().chain(&all).copied().find(|&c| mask & bit(c) == 0);
    free(taken | reserved).or_else(|| free(taken))
}

enum Message {
    Eject { key: String, force: bool, reply: Sender<Reply> },
    Open { key: String, reply: Sender<Reply> },
    Unlock { key: String, password: Password, reply: Sender<Reply> },
    Write { key: String, on: bool, force: bool, admin: bool, reply: Sender<Reply> },
    /// Windows wants to remove the disk, `true` lets it.
    MayLeave(Sender<bool>),
    Stays,
    /// The disk is no longer there.
    Gone,
    Sleep(Sender<()>),
    WakeUp,
    Stop,
    Describe(Sender<Vec<String>>),
}

/// A volume.
struct Slot {
    part: Partition,
    /// Which one it is in its partition, if there can be several, see [`Container`].
    number: Option<usize>,
    entry: Entry,
    /// Name for the settings. Known once the volume was opened.
    id: Option<String>,
    drive: Option<Drive>,
    /// For an encrypted volume, from the password to ejecting.
    unlocked: Option<Key>,
    /// Windows asked for the disk, and gets it back if it stays.
    lent: bool,
    /// A Mac has written to the image after it was opened here.
    outdated: bool,
    /// The user knows that it takes a while to search the damaged list of files.
    is_told: bool,
    /// The volume was already damaged the last time, and nobody has repaired it since.
    damage: Option<ReadOnly>,
    /// Volumes of the same container have to know about each other.
    container: Option<Arc<Container>>,
}

struct Worker {
    number: u32,
    source: Box<dyn Source>,
    info: DiskInfo,
    slots: Vec<Slot>,
    had_media: bool,
    /// Seconds the computer has been awake since it announced to go to sleep.
    asleep: Option<u32>,
    /// Drive letters of the whole computer at the last look.
    letters: u32,
    watch: Option<Watch>,
    /// The disk is no longer there. Another one, or the same one again, can already have its name.
    gone: Arc<AtomicBool>,
    opening: Opening,
    sender: Sender<Message>,
    shared: Arc<Shared>,
}

/// Lets others end the search for what is left on a damaged volume while it is being opened, because until then, this disk
/// cannot do anything else.
type Opening = Arc<Mutex<Option<Arc<Searching>>>>;

fn stop_opening(opening: &Opening) {
    lock(opening).iter().for_each(|s| s.stop());
}

/// What all disks have in common.
struct Shared {
    board: Board,
    letters: Mutex<Letters>,
    /// Nothing is remembered about images.
    settings: Option<Settings>,
    /// Volumes that turned out to be damaged while they were open for writing, with their [stamp](FileSystem::stamp) after
    /// that. They are only opened for writing again after somebody else has changed them, for example to repair them.
    damaged: Mutex<HashMap<String, (u64, ReadOnly)>>,
    for_everyone: bool,
}

/// The state of a volume that could not be opened.
fn closed(e: &Error) -> State {
    State::Failed(match e {
        Error::Encrypted => return State::Encrypted,
        Error::Io(e) => match e.raw_os_error().map(|c| c as u32) {
            Some(ERROR_ACCESS_DENIED) => Problem::NoAccess,
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => Problem::InUse,
            _ if e.kind() == io::ErrorKind::NotFound => Problem::Other,
            _ => Problem::Unreadable,
        },
        Error::Corrupt(_) => Problem::Damaged,
        Error::Unsupported(_) => Problem::Unsupported,
        Error::HalfEncrypted => Problem::HalfEncrypted,
        _ => Problem::Other,
    })
}

/// Runs something that reads unknown contents. An unexpected error must not end the thread.
fn guarded<T>(f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(Error::Corrupt("unexpected contents".into())))
}

impl Slot {
    /// What everybody gets to see about an open drive.
    fn state_of(&self, d: &Drive) -> State {
        State::Ready(match d.read_only() {
            // It was only opened for reading because of that.
            Some(ReadOnly::Requested | ReadOnly::Apfs) if self.damage.is_some() => self.damage,
            r => r,
        })
    }
}

impl Worker {
    fn run(mut self, messages: Receiver<Message>) {
        if !self.is_gone() {
            self.search();
        }
        let mut checks = 0u32;
        loop {
            let message = messages.recv_timeout(Duration::from_secs(1));
            if let Some(n) = &mut self.asleep {
                // Normally Windows says when the computer is awake. If not, find out anyway.
                *n += 1;
                if message.is_err() && *n < AWAKE_AFTER {
                    continue;
                }
                self.wake_up();
            } else if matches!(message, Ok(Message::WakeUp)) {
                // It may have slept without saying so before.
                self.wake_up();
            }
            if self.is_gone() {
                self.vanished();
                break;
            }
            match message {
                Ok(Message::Eject { key, force, reply }) => {
                    let r = self.eject(&key, force);
                    self.answer(&reply, r);
                }
                Ok(Message::Open { key, reply }) => {
                    let r = self.slot(&key).map_or(Reply::Unknown, |i| {
                        self.mount(i);
                        Reply::Done
                    });
                    self.answer(&reply, r);
                }
                Ok(Message::Unlock { key, password, reply }) => {
                    let r = self.unlock(&key, &password);
                    self.answer(&reply, r);
                }
                Ok(Message::Write { key, on, force, admin, reply }) => {
                    let r = self.set_write(&key, on, force, admin);
                    self.answer(&reply, r);
                }
                Ok(Message::MayLeave(reply)) => {
                    let _ = reply.send(self.lend());
                }
                Ok(Message::Stays) => self.take_back(),
                Ok(Message::Sleep(done)) => {
                    self.fall_asleep();
                    let _ = done.send(());
                }
                Ok(Message::WakeUp | Message::Gone) => {}
                Ok(Message::Describe(reply)) => {
                    let _ = reply.send(self.describe());
                }
                Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    for i in 0..self.slots.len() {
                        let _ = self.unmount(i);
                    }
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    checks += 1;
                    self.check(checks);
                }
            }
            if self.asleep.is_none() {
                self.publish();
            }
        }
        self.shared.board.withdraw(self.number);
    }

    /// Facts about the disk and what is on it, for a report about an error. Nothing private.
    fn describe(&self) -> Vec<String> {
        let i = &self.info;
        let marks = [(i.external, ", external"), (i.removable_media, ", removable media"), (self.source.is_write_protected(), ", write-protected")];
        let marks: String = marks.iter().filter(|m| m.0).map(|m| m.1).collect();
        let mut out = vec![format!("disk {}: {}{marks}", self.number, i.name)];
        out.extend(self.source.describe().iter().map(|l| format!("  {l}")));
        let disk = match self.source.open(false) {
            Ok(d) => d,
            Err(e) => {
                out.push(format!("  cannot be opened: {e}"));
                return out;
            }
        };
        out.push(format!("  {} bytes in sectors of {}", disk.size(), disk.sector_size()));
        out.push(format!("  first sector: {}", describe::tables(&*disk)));
        let parts = partition::scan(&*disk).unwrap_or_else(|e| {
            out.push(format!("  the partitions cannot be read: {e}"));
            Vec::new()
        });
        for p in &parts {
            out.push(format!("  {}", describe::entry(p)));
            let known = |number| {
                let slot = self.slots.iter().find(|s| s.part == *p && s.number == number);
                slot.map_or(Known::default(), |s| Known { is_open: s.drive.is_some(), key: s.unlocked.clone() })
            };
            let facts = guarded(|| Ok(describe::volumes(&disk, p, &known)));
            out.extend(facts.unwrap_or_else(|e| vec![e.to_string()]).iter().map(|l| format!("    {l}")));
        }
        for s in &self.slots {
            let e = &s.entry;
            let files = s.drive.as_ref().map_or(0, |d| d.files_in_use());
            out.push(format!(
                "  {}: {:?}, letter {}, writing is allowed: {}, {files} open files",
                e.key, e.state, e.letter.unwrap_or('-'), e.write
            ));
        }
        out
    }

    /// Whoever gets an answer can already see what has changed.
    fn answer(&mut self, to: &Sender<Reply>, r: Reply) {
        self.publish();
        let _ = to.send(r);
    }

    fn publish(&mut self) {
        for s in &mut self.slots {
            let Some(d) = &s.drive else { continue };
            let now = s.state_of(d);
            if now != std::mem::replace(&mut s.entry.state, now) && matches!(now, State::Ready(Some(_))) {
                let damage = d.fs().describe_damage().map_or(String::new(), |d| format!(": {d}"));
                crate::log!("{} is now {now:?}{damage}", s.entry.key);
            }
        }
        self.shared.board.publish(self.number, self.slots.iter().map(|s| s.entry.clone()).collect());
    }

    fn slot(&self, key: &str) -> Option<usize> {
        self.slots.iter().position(|s| s.entry.key == key)
    }

    /// Something to show for an image before the volumes in it are known, or if there are none.
    fn whole(&self, state: State) -> Slot {
        let part = Partition { index: 0, offset: 0, len: 0, scheme: Scheme::None, content: Content::Other, mark: Vec::new() };
        self.new_slot(part, None, self.unnamed().clone(), state)
    }

    fn new_slot(&self, part: Partition, number: Option<usize>, label: String, state: State) -> Slot {
        let mut key = format!("{}.{}", self.number, part.index);
        if let Some(n) = number {
            key += &format!(".{n}");
        }
        let entry = Entry {
            key,
            letter: None,
            label,
            size: part.len,
            image: self.info.image.is_some(),
            external: self.info.external,
            locked: false,
            write: false,
            apfs: part.content == Content::Apfs,
            state,
            hint: String::new(),
        };
        let (lent, outdated, is_told) = (false, false, false);
        let (id, drive, unlocked, damage, container) = (None, None, None, None, None);
        Slot { part, number, entry, id, drive, unlocked, lent, outdated, is_told, damage, container }
    }

    /// What volumes without a name are called.
    fn unnamed(&self) -> &String {
        self.info.image.as_ref().unwrap_or(&self.info.name)
    }

    /// Looks for Mac volumes on the disk and opens them.
    fn search(&mut self) {
        self.slots.clear();
        self.had_media = !self.info.removable_media || self.source.has_media();
        if !self.had_media {
            return;
        }
        let is_image = self.info.image.is_some();
        if is_image {
            // A NAS can take a while to answer.
            self.slots.push(self.whole(State::Opening));
            self.publish();
        }
        let mut found = self.partitions();
        // A disk needs a moment after it was plugged in.
        for _ in 0..6 {
            if found.is_ok() || is_image || self.is_gone() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            found = self.partitions();
        }
        self.slots.clear();
        let parts = found.unwrap_or_else(|e| {
            crate::log!("disk {} ({}) could not be read: {e}", self.number, self.info.name);
            if is_image {
                self.slots.push(self.whole(closed(&e)));
            }
            Vec::new()
        });
        for part in parts.into_iter().filter(|p| p.content.is_mac()) {
            crate::log!("disk {} ({}), partition {}: {:?}", self.number, self.info.name, part.index, part.content);
            for (number, label) in self.volumes(&part) {
                let state = if part.content.is_readable() { State::Opening } else { State::Unsupported(part.content) };
                self.slots.push(self.new_slot(part.clone(), number, label, state));
            }
        }
        if is_image && self.slots.is_empty() {
            self.slots.push(self.whole(State::Failed(Problem::NothingInside)));
        }
        self.publish();
        self.check_letters();
        for i in 0..self.slots.len() {
            self.mount(i);
            self.publish();
        }
    }

    fn container(&self, part: &Partition) -> Result<Container, Error> {
        Container::open(self.source.open(false)?, part)
    }

    /// The volumes in a partition that are meant for the user, with their numbers and names.
    fn volumes(&self, part: &Partition) -> Vec<(Option<usize>, String)> {
        let unnamed = self.unnamed();
        if !Container::is_in(part) {
            return vec![(None, unnamed.clone())];
        }
        let Ok(container) = guarded(|| self.container(part)) else {
            // Opening any volume leads to the same error, and then the user hears about it.
            return vec![(Some(0), unnamed.clone())];
        };
        container.volumes().into_iter().map(|(n, name)| (Some(n), name.unwrap_or_else(|| unnamed.clone()))).collect()
    }

    /// Something about the drive letters of the computer is different. Windows may take a moment
    /// until it gives a letter to something it cannot read. Or somebody has formatted the disk,
    /// then the letter belongs to the new volume, and nothing must be written to it from here.
    fn check_letters(&mut self) {
        let letters = unsafe { GetLogicalDrives() };
        // Nothing of that can happen to an image.
        if self.slots.is_empty() || letters == self.letters || self.info.image.is_some() {
            return;
        }
        // Without an answer from the disk, nothing is certain, so this has to wait.
        let Ok(parts) = self.partitions() else { return };
        for i in (0..self.slots.len()).rev() {
            let s = &self.slots[i];
            let listed = parts.contains(&s.part);
            match s.drive.as_ref().map_or(Ok(true), |d| d.fs().is_still_there()) {
                Ok(there) if there && listed => {}
                Err(Error::Io(_)) if listed => return,
                _ => {
                    crate::log!("{} is no longer there, somebody has changed the disk", s.entry.key);
                    self.give_up(i);
                    self.slots.remove(i);
                }
            }
        }
        self.letters = letters;
        let volumes: Vec<(u64, u64)> = self.slots.iter().map(|s| (s.part.offset, s.part.len)).collect();
        if self.source.remove_useless_letters(&volumes) {
            self.shared.board.touch();
        }
    }

    /// Without this, Windows could not remove the disk safely while it is open here.
    fn watch_removal(&mut self) {
        if self.watch.is_some() {
            return;
        }
        let (sender, opening) = (Mutex::new(self.sender.clone()), self.opening.clone());
        self.watch = self.source.watch(Box::new(move |change| {
            let sender = lock(&sender).clone();
            match change {
                Change::WantsToLeave => {
                    stop_opening(&opening);
                    let (tx, rx) = mpsc::channel();
                    // Without an answer in time, the disk is still busy.
                    sender.send(Message::MayLeave(tx)).is_err() || rx.recv_timeout(REMOVAL_PATIENCE).unwrap_or(false)
                }
                _ => {
                    let _ = sender.send(Message::Stays);
                    true
                }
            }
        }));
    }

    fn partitions(&self) -> Result<Vec<Partition>, Error> {
        guarded(|| Ok(partition::scan(&*self.source.open(false)?)?))
    }

    fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }

    fn mount(&mut self, i: usize) {
        let slot = &self.slots[i];
        if slot.drive.is_some() || !slot.part.content.is_readable() || self.is_gone() {
            return;
        }
        if let Err(e) = Api::get() {
            crate::log!("{e}");
            self.slots[i].entry.state = State::Failed(Problem::NoWinFsp);
            return;
        }
        self.watch_removal();
        let opened = self.open_volume(i);
        *lock(&self.opening) = None;
        let state = match opened {
            Ok(drive) => {
                let s = &mut self.slots[i];
                let state = s.state_of(&drive);
                let damage = drive.fs().describe_damage().map_or(String::new(), |d| format!(", {d}"));
                crate::log!("{}: {} ({:?}{damage})", s.entry.key, drive.letter(), state);
                s.entry.letter = Some(drive.letter());
                s.drive = Some(drive);
                state
            }
            Err((State::Encrypted, _)) => {
                crate::log!("{} waits for its password", self.slots[i].entry.key);
                State::Encrypted
            }
            Err((state, message)) => {
                crate::log!("{} could not be opened: {message}", self.slots[i].entry.key);
                state
            }
        };
        if state == State::Encrypted {
            let s = &self.slots[i];
            let hint = guarded(|| Ok(self.container(&s.part)?.password_hint(s.number.unwrap_or(0))));
            self.slots[i].entry.hint = hint.unwrap_or_default();
        }
        self.slots[i].entry.state = state;
    }

    /// Opens something, and tells the user if that takes longer because of damage.
    fn while_watching<T>(&self, label: &str, searching: &Searching, is_told: &AtomicBool, open: impl FnOnce() -> T) -> T {
        std::thread::scope(|s| {
            let (tx, rx) = mpsc::channel::<()>();
            let board = &self.shared.board;
            s.spawn(move || {
                while rx.recv_timeout(LONG_SEARCH / 10) == Err(RecvTimeoutError::Timeout) {
                    if searching.time().is_some_and(|t| t >= LONG_SEARCH) && !is_told.swap(true, Ordering::Relaxed) {
                        board.notice(Notice::Searching, label);
                    }
                }
            });
            let result = open();
            drop(tx);
            result
        })
    }

    fn open_volume(&mut self, i: usize) -> Result<Drive, (State, String)> {
        let failed = |e: Error| (closed(&e), e.to_string());
        let locked = self.source.is_write_protected();
        let (part, number) = (self.slots[i].part.clone(), self.slots[i].number);
        let key = self.slots[i].unlocked.clone();
        let others: Vec<_> = self.slots.iter().filter(|s| s.part == part).filter_map(|s| s.container.clone()).collect();
        let (searching, is_told) = (Arc::new(Searching::default()), AtomicBool::new(self.slots[i].is_told));
        *lock(&self.opening) = Some(searching.clone());
        let read = |write: bool| {
            guarded(|| {
                let dev = self.source.open(write)?;
                let sector = dev.sector_size();
                let Some(n) = number else {
                    let dev = Arc::new(SubDevice::new(dev, part.offset, part.len));
                    return Ok((FileSystem::open_volume_with(dev, write, &searching)?, sector, None));
                };
                // Two of them must never write at the same time.
                let container = match others.iter().find(|c| write && c.is_writing()) {
                    Some(c) => c.clone(),
                    None => Arc::new(Container::open_beside(dev, &part, others.first().map(|c| &**c))?),
                };
                Ok((container.open_volume_with(n, key.as_ref(), write, &searching)?, sector, Some(container)))
            })
        };
        let open = |write: bool| self.while_watching(&self.slots[i].entry.label, &searching, &is_told, || read(write));
        let (mut fs, mut sector, mut container) = open(false).map_err(failed)?;
        let label = fs.volume_info().map_err(failed)?.label;
        let id = fs.id();
        let settings = self.shared.settings.as_ref();
        let write = settings.is_some_and(|s| s.write(&id));
        let known = lock(&self.shared.damaged).get(&id).copied();
        let damage = known.filter(|(stamp, _)| fs.stamp().is_ok_and(|s| s == *stamp)).map(|(_, reason)| reason);
        // With a damaged list of files, nothing could be written, and everything would be searched again.
        let is_damaged = damage.is_some() || matches!(fs.read_only(), Some(ReadOnly::ListDamaged | ReadOnly::MarkedDamaged | ReadOnly::ChangesLost));
        if write && !locked && !is_damaged {
            // First closed, then opened again, because both at once would be two opinions about one volume.
            drop((fs, container));
            (fs, sector, container) = open(true).map_err(failed)?;
        }
        let is_told = is_told.into_inner();
        let s = &mut self.slots[i];
        (s.damage, s.is_told) = (damage.filter(|_| write), is_told);
        if let Some(w) = fs.warning() {
            crate::log!("{}: {w}", s.entry.key);
        }
        s.entry.label = String::from_utf16_lossy(&label);
        (s.entry.write, s.entry.locked) = (write, locked);
        s.container = container;
        s.id = Some(id.clone());
        let mut drive = Drive::new(fs, sector).map_err(|e| (State::Failed(Problem::Other), e.to_string()))?;
        let mut refused = 0;
        // Without the mount manager, nothing is taken away from other drives.
        let reserved = if self.shared.for_everyone { mountmgr::reserved_letters() } else { 0 };
        loop {
            let preferred = settings.and_then(|s| s.letter(&id));
            let letter = lock(&self.shared.letters).take(preferred, refused, reserved, self.info.image.is_some());
            let Some(letter) = letter else {
                return Err((State::Failed(Problem::NoFreeLetter), "no free drive letter".into()));
            };
            match drive.assign(letter, self.shared.for_everyone) {
                Ok(()) => {
                    if let Some(s) = settings {
                        s.set_letter(&id, letter);
                    }
                    return Ok(drive);
                }
                Err(e) => {
                    crate::log!("letter {letter} was refused: {e}");
                    lock(&self.shared.letters).ours.remove(&letter);
                    refused |= bit(letter);
                }
            }
        }
    }

    /// Opens an encrypted volume, and others in the same container that have the same password.
    /// The password is not kept, only the keys it leads to.
    fn unlock(&mut self, key: &str, password: &Password) -> Reply {
        let Some(wanted) = self.slot(key) else { return Reply::Unknown };
        let is_locked = |s: &Slot| s.entry.state == State::Encrypted;
        if !is_locked(&self.slots[wanted]) {
            return Reply::Done;
        }
        let part = self.slots[wanted].part.clone();
        if !part.content.is_readable() {
            // The image itself is encrypted.
            match guarded(|| self.source.unlock(password.text())) {
                Ok(()) => self.search(),
                Err(Error::WrongPassword) => return Reply::WrongPassword,
                Err(e) => {
                    crate::log!("{key} could not be unlocked: {e}");
                    self.slots[wanted].entry.state = closed(&e);
                }
            }
            // The volumes in it can be encrypted as well, and often the password is the same.
            if let Some(inside) = self.slots.iter().find(|s| is_locked(s)).map(|s| s.entry.key.clone()) {
                self.unlock(&inside, password);
            }
            return Reply::Done;
        }
        let others = (0..self.slots.len()).filter(|&i| i != wanted);
        for i in std::iter::once(wanted).chain(others).collect::<Vec<_>>() {
            let s = &self.slots[i];
            let Some(number) = s.number.filter(|_| s.part == part && is_locked(s)) else { continue };
            match guarded(|| self.container(&part)?.unlock(number, password.text())) {
                Ok(key) => {
                    self.slots[i].unlocked = Some(key);
                    self.mount(i);
                }
                Err(_) if i != wanted => {}
                Err(Error::WrongPassword) => return Reply::WrongPassword,
                Err(e) => {
                    crate::log!("{key} could not be unlocked: {e}");
                    self.slots[i].entry.state = closed(&e);
                }
            }
        }
        Reply::Done
    }

    /// Finishes writing and gives up the drive letter.
    fn unmount(&mut self, i: usize) -> Result<(), Error> {
        let s = &mut self.slots[i];
        s.entry.letter = None;
        s.container = None;
        let Some(mut drive) = s.drive.take() else { return Ok(()) };
        let letter = drive.letter();
        // Files that were open when the damage turned out can still be finished, and that can fail now.
        let was_open = drive.fs().is_open_for_writing();
        let mut r = drive.finish();
        lock(&self.shared.letters).ours.remove(&letter);
        let has_failed = |r| matches!(r, ReadOnly::WriteFailed | ReadOnly::MarkedDamaged | ReadOnly::ListDamaged);
        if s.entry.write && !was_open && matches!(s.entry.state, State::Ready(Some(r)) if has_failed(r)) {
            // Everybody could already see that something is missing.
            r = Ok(());
        }
        if let Some(reason @ (ReadOnly::ListDamaged | ReadOnly::MarkedDamaged)) = drive.read_only()
            && let (Some(id), Ok(stamp)) = (&s.id, drive.fs().stamp())
        {
            lock(&self.shared.damaged).insert(id.clone(), (stamp, reason));
        }
        drop(drive);
        s.entry.state = State::Ejected;
        if let Err(e) = &r {
            crate::log!("{}: ejecting failed: {e}", s.entry.key);
        }
        r
    }

    /// Files that programs have open. Virus scanners and thumbnails get a moment to finish.
    fn files_in_use_for_long(&self, drives: &[usize]) -> usize {
        let count = || drives.iter().filter_map(|&i| self.slots[i].drive.as_ref()).map(|d| d.files_in_use()).sum();
        for _ in 0..20 {
            if count() == 0 {
                return 0;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        count()
    }

    /// Ejects the whole disk, because that is what gets unplugged.
    fn eject(&mut self, key: &str, force: bool) -> Reply {
        if self.slot(key).is_none() {
            return Reply::Unknown;
        }
        let all: Vec<usize> = (0..self.slots.len()).collect();
        let n = if force { 0 } else { self.files_in_use_for_long(&all) };
        if n > 0 {
            return Reply::InUse(n);
        }
        let mut result = Ok(());
        for i in 0..self.slots.len() {
            result = result.and(self.unmount(i));
            // Next time, the password is needed again.
            self.slots[i].unlocked = None;
        }
        self.publish();
        if let Err(e) = result {
            return Reply::Failed(e.to_string());
        }
        if !self.info.external {
            return Reply::Done;
        }
        // Windows asks all programs about the removal, but this one has already agreed.
        self.watch = None;
        if self.info.removable_media {
            // Nothing more to do for sticks and cards. Switching off a card reader would make
            // it unusable for the next card.
            return Reply::Done;
        }
        match self.source.eject() {
            Ok(()) => Reply::Done,
            Err(e) => {
                crate::log!("disk {} stays connected: {e}", self.number);
                Reply::DoneStillConnected
            }
        }
    }

    fn set_write(&mut self, key: &str, on: bool, force: bool, admin: bool) -> Reply {
        let Some(i) = self.slot(key) else { return Reply::Unknown };
        let Some(id) = self.slots[i].id.clone() else { return Reply::Unknown };
        if on && (self.slots[i].entry.state.is_only_for_reading() || self.info.image.is_some()) {
            // The state already says why. If the wish was noted, a later version that can write
            // would start doing so without being asked.
            return Reply::Done;
        }
        if on && !self.info.external && !admin {
            return Reply::NeedsAdmin;
        }
        let n = if force { 0 } else { self.files_in_use_for_long(&[i]) };
        if n > 0 {
            return Reply::InUse(n);
        }
        let mounted = self.slots[i].drive.is_some();
        if let Err(e) = self.unmount(i) {
            return Reply::Failed(e.to_string());
        }
        if let Some(s) = &self.shared.settings {
            s.set_write(&id, on);
        }
        self.slots[i].entry.write = on;
        if mounted {
            self.mount(i);
        }
        if on && self.slots[i].entry.state.is_only_for_reading() {
            // It only turned out now that this is not possible.
            if let Some(s) = &self.shared.settings {
                s.set_write(&id, false);
            }
            self.slots[i].entry.write = false;
        }
        Reply::Done
    }

    /// Windows wants to remove the disk safely.
    fn lend(&mut self) -> bool {
        let all: Vec<usize> = (0..self.slots.len()).collect();
        if self.files_in_use_for_long(&all) > 0 {
            return false;
        }
        for i in all {
            self.slots[i].lent = self.slots[i].drive.is_some();
            let _ = self.unmount(i);
        }
        true
    }

    fn take_back(&mut self) {
        for i in 0..self.slots.len() {
            if std::mem::take(&mut self.slots[i].lent) {
                self.mount(i);
            }
        }
    }

    /// Closes a volume that does not exist any more, without writing anything.
    fn give_up(&mut self, i: usize) {
        self.slots[i].container = None;
        self.slots[i].entry.letter = None;
        if let Some(d) = self.slots[i].drive.take() {
            d.fs().give_up();
            lock(&self.shared.letters).ours.remove(&d.letter());
        }
    }

    /// For every volume, whether something would be missing on it if it was given up now, and the user cannot
    /// know that yet. This has to come before the first one is given up, because others may depend on it.
    fn unfinished(&self) -> Vec<bool> {
        let is_unfinished = |s: &Slot| {
            let Some(d) = &s.drive else { return false };
            let failed = Some(ReadOnly::WriteFailed);
            let has_failed = s.entry.write && d.read_only() == failed && s.entry.state != State::Ready(failed);
            d.is_unfinished() || d.take_lost_data() || has_failed
        };
        self.slots.iter().map(is_unfinished).collect()
    }

    /// The disk was unplugged. Whatever was not written yet is lost.
    fn vanished(&mut self) {
        for (i, is_unfinished) in self.unfinished().into_iter().enumerate() {
            if is_unfinished {
                self.shared.board.notice(Notice::Unplugged, &self.slots[i].entry.label);
            }
            self.give_up(i);
        }
        self.watch = None;
    }

    fn fall_asleep(&mut self) {
        for s in &mut self.slots {
            let Some(d) = &s.drive else { continue };
            let was_open = d.fs().is_open_for_writing();
            if let Err(e) = d.fs().fall_asleep() {
                crate::log!("{}: saving before standby failed: {e}", s.entry.key);
                if was_open {
                    // Afterwards the drive is opened again, and nobody could see that something is missing.
                    self.shared.board.notice(Notice::LostData, &s.entry.label);
                    s.entry.state = State::Ready(Some(ReadOnly::WriteFailed));
                }
            }
            self.asleep = Some(0);
        }
    }

    /// Asks until there is an answer or the time is over. After a standby, a disk may need a while. If Windows
    /// takes it for a new one, it never answers here.
    fn ask_patiently<T>(&self, end: Instant, mut f: impl FnMut() -> Result<T, Error>) -> Option<T> {
        loop {
            match f() {
                Ok(answer) => return Some(answer),
                Err(_) if self.is_gone() || Instant::now() >= end => return None,
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }

    fn wake_up(&mut self) {
        self.asleep = None;
        if self.slots.iter().all(|s| s.drive.is_none()) {
            return;
        }
        let end = Instant::now() + AFTER_STANDBY;
        let unfinished = self.unfinished();
        // The space of a volume may belong to something else now, so this comes first. Nothing of that can
        // happen to an image.
        if self.info.image.is_none()
            && let Some(parts) = self.ask_patiently(end, || self.partitions())
            && self.slots.iter().any(|s| !parts.contains(&s.part))
        {
            crate::log!("disk {} was partitioned while the computer slept", self.number);
            for (i, is_unfinished) in unfinished.into_iter().enumerate() {
                if is_unfinished {
                    self.shared.board.notice(Notice::LostData, &self.slots[i].entry.label);
                }
                self.give_up(i);
            }
            return self.search();
        }
        let mut changed = Vec::new();
        for i in 0..self.slots.len() {
            let Some(d) = &self.slots[i].drive else { continue };
            let same = self.ask_patiently(end, || d.fs().wake_up());
            if self.is_gone() {
                return;
            }
            if same != Some(true) {
                crate::log!("{} was changed or does not answer after standby", self.slots[i].entry.key);
                if unfinished[i] {
                    self.shared.board.notice(Notice::LostData, &self.slots[i].entry.label);
                }
                changed.push(i);
            }
        }
        // First all of them are given up. A volume must not be opened next to one that is still asleep.
        changed.iter().for_each(|&i| self.give_up(i));
        changed.iter().for_each(|&i| self.mount(i));
    }

    /// A Mac may go on with a backup while it is open here. Then what is in memory does not fit to
    /// the rest any more.
    fn look_for_changes(&mut self) {
        for s in &mut self.slots {
            let Some(d) = s.drive.as_ref().filter(|d| !s.outdated && d.take_used()) else { continue };
            if let Ok(true) = guarded(|| d.fs().has_changed()) {
                s.outdated = true;
                crate::log!("{} was changed by somebody else", s.entry.key);
                self.shared.board.notice(Notice::Changed, &s.entry.label);
            }
        }
    }

    /// Runs every second.
    fn check(&mut self, checks: u32) {
        self.source.rest();
        if self.slots.iter().filter_map(|s| s.drive.as_ref()).any(|d| d.fs().is_outdated()) {
            // The computer has slept, and Windows did not say so.
            self.wake_up();
        }
        if self.source.can_change() && checks.is_multiple_of(LOOK_AGAIN) {
            self.look_for_changes();
        }
        for s in &mut self.slots {
            let time = s.drive.as_ref().and_then(|d| d.fs().searching());
            if time.is_some_and(|t| t >= LONG_SEARCH) && !std::mem::replace(&mut s.is_told, true) {
                self.shared.board.notice(Notice::Searching, &s.entry.label);
            }
        }
        self.check_letters();
        for i in 0..self.slots.len() {
            let Some(d) = &self.slots[i].drive else { continue };
            if d.take_lost_data() {
                self.shared.board.notice(Notice::LostData, &self.slots[i].entry.label);
            }
            if self.slots[i].drive.as_ref().is_some_and(|d| d.is_gone()) {
                let _ = self.unmount(i);
            }
        }
        if self.info.removable_media && checks.is_multiple_of(2) {
            let media = self.source.has_media();
            if media != self.had_media {
                if !media {
                    self.vanished();
                    self.slots.clear();
                }
                self.had_media = media;
                if media {
                    self.search();
                }
            }
        }
    }
}

/// The number of the disk to which a volume belongs.
pub fn number_of(key: &str) -> u32 {
    key.split('.').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

struct Disk {
    number: u32,
    sender: Sender<Message>,
    thread: JoinHandle<()>,
    gone: Arc<AtomicBool>,
    opening: Opening,
}

impl Disk {
    /// The thread has to let go of the disk, whatever it is doing right now.
    fn leave(&self) {
        self.gone.store(true, Ordering::Relaxed);
        stop_opening(&self.opening);
        let _ = self.sender.send(Message::Gone);
    }
}

pub struct Manager {
    shared: Arc<Shared>,
    disks: Mutex<HashMap<String, Disk>>,
    /// Threads of disks that are gone. After a standby, Windows can take a disk away and find it again at
    /// once. Then the new thread has to wait for the old one, because two of them must never write.
    leaving: Mutex<HashMap<String, JoinHandle<()>>>,
    next: Mutex<u32>,
    watch: Mutex<Option<Watch>>,
}

impl Manager {
    /// With `for_everyone`, all users see the drives. That needs administrator rights.
    pub fn new(settings: Settings, for_everyone: bool) -> Arc<Manager> {
        if for_everyone {
            mountmgr::repair();
        }
        Self::with(Some(settings), for_everyone, 1)
    }

    /// For the images a user opens. Only this user sees them, and only this user may have the right to
    /// read them, so the service cannot do it.
    pub fn for_images() -> Arc<Manager> {
        Self::with(None, false, FIRST_IMAGE)
    }

    fn with(settings: Option<Settings>, for_everyone: bool, first: u32) -> Arc<Manager> {
        Arc::new(Manager {
            shared: Arc::new(Shared {
                board: Board::default(),
                letters: Mutex::default(),
                settings,
                damaged: Mutex::default(),
                for_everyone,
            }),
            disks: Mutex::default(),
            leaving: Mutex::default(),
            next: Mutex::new(first),
            watch: Mutex::new(None),
        })
    }

    /// Takes care of all disks, now and whenever one is added.
    pub fn watch_disks(self: &Arc<Self>) -> io::Result<()> {
        let me = Arc::downgrade(self);
        let watch = Watch::all_disks(move |change| {
            let Some(m) = me.upgrade() else { return true };
            match change {
                Change::Arrived(path) => _ = m.add(path.clone(), Box::new(Physical(path))),
                Change::Gone(path) => m.remove(&path),
                _ => {}
            }
            true
        })?;
        *lock(&self.watch) = Some(watch);
        for path in disk::list() {
            self.add(path.clone(), Box::new(Physical(path)));
        }
        Ok(())
    }

    /// Returns the number of the disk. All keys of its volumes start with it.
    pub fn add(&self, name: String, source: Box<dyn Source>) -> u32 {
        let mut disks = lock(&self.disks);
        if let Some(known) = disks.get(&name) {
            return known.number;
        }
        let number = {
            let mut n = lock(&self.next);
            *n += 1;
            *n - 1
        };
        let (sender, messages) = mpsc::channel();
        let (gone, opening) = (Arc::new(AtomicBool::new(false)), Opening::default());
        let before = lock(&self.leaving).remove(&name);
        let (shared, own_sender, own_gone, own_opening) = (self.shared.clone(), sender.clone(), gone.clone(), opening.clone());
        let thread = std::thread::Builder::new().name(format!("disk {number}")).spawn(move || {
            if let Some(b) = before {
                let _ = b.join();
            }
            let info = source.info();
            let worker = Worker {
                number,
                source,
                info,
                slots: Vec::new(),
                had_media: true,
                asleep: None,
                letters: 0,
                watch: None,
                gone: own_gone,
                opening: own_opening,
                sender: own_sender,
                shared,
            };
            worker.run(messages)
        });
        match thread {
            Ok(thread) => {
                disks.insert(name, Disk { number, sender, thread, gone, opening });
            }
            Err(e) => crate::log!("no thread for a new disk: {e}"),
        }
        number
    }

    pub fn remove(&self, name: &str) {
        if let Some(d) = lock(&self.disks).remove(name) {
            d.leave();
            let mut leaving = lock(&self.leaving);
            leaving.retain(|_, t| !t.is_finished());
            leaving.insert(name.into(), d.thread);
        }
    }

    /// Opens an image. If it is already open, this only returns its number.
    pub fn open_image(&self, path: &Path) -> u32 {
        self.add(path.to_string_lossy().to_lowercase(), Box::new(Opened::new(path)))
    }

    /// Closes the image with this number.
    pub fn close_image(&self, number: u32) {
        lock(&self.disks).retain(|_, d| {
            let stays = d.number != number;
            if !stays {
                d.leave();
            }
            stays
        });
    }

    /// The letters that are in use here.
    pub fn letters(&self) -> u32 {
        lock(&self.shared.letters).ours()
    }

    pub fn board(&self) -> &Board {
        &self.shared.board
    }

    /// Drive letters a user already has. The own ones do not count.
    pub fn letters_of_user(&self, mask: u32) {
        let mut l = lock(&self.shared.letters);
        l.users = l.ours.iter().fold(mask, |m, &c| m & !bit(c));
    }

    fn ask(&self, key: &str, message: impl FnOnce(Sender<Reply>) -> Message) -> Reply {
        let number = number_of(key);
        let sender = lock(&self.disks).values().find(|d| d.number == number).map(|d| d.sender.clone());
        let Some(sender) = sender else { return Reply::Unknown };
        let (tx, rx) = mpsc::channel();
        if sender.send(message(tx)).is_err() {
            return Reply::Unknown;
        }
        rx.recv_timeout(PATIENCE).unwrap_or_else(|_| Reply::Failed("the disk does not answer".into()))
    }

    pub fn eject(&self, key: &str, force: bool) -> Reply {
        let number = number_of(key);
        lock(&self.disks).values().filter(|d| d.number == number).for_each(|d| stop_opening(&d.opening));
        self.ask(key, |reply| Message::Eject { key: key.into(), force, reply })
    }

    pub fn open(&self, key: &str) -> Reply {
        self.ask(key, |reply| Message::Open { key: key.into(), reply })
    }

    pub fn unlock(&self, key: &str, password: Password) -> Reply {
        self.ask(key, |reply| Message::Unlock { key: key.into(), password, reply })
    }

    pub fn set_write(&self, key: &str, on: bool, force: bool, admin: bool) -> Reply {
        self.ask(key, |reply| Message::Write { key: key.into(), on, force, admin, reply })
    }

    /// Facts about all disks for a report about an error, see [`describe`]. A disk that does not
    /// answer in time is worth a line as well.
    pub fn describe(&self, at_most: Duration) -> Vec<String> {
        let answers: BTreeMap<u32, Receiver<Vec<String>>> = lock(&self.disks)
            .values()
            .map(|d| {
                let (tx, rx) = mpsc::channel();
                let _ = d.sender.send(Message::Describe(tx));
                (d.number, rx)
            })
            .collect();
        let end = Instant::now() + at_most;
        let answer = |(number, rx): (u32, Receiver<Vec<String>>)| {
            let rest = end.saturating_duration_since(Instant::now());
            rx.recv_timeout(rest).unwrap_or_else(|e| vec![format!("disk {number}: no answer ({e})")])
        };
        answers.into_iter().flat_map(answer).collect()
    }

    /// Brings everything to disk before the computer sleeps. Returns whether all disks have answered in time.
    pub fn fall_asleep(&self, at_most: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        for d in lock(&self.disks).values() {
            let _ = d.sender.send(Message::Sleep(tx.clone()));
        }
        drop(tx);
        let end = Instant::now() + at_most;
        loop {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(()) => {}
                Err(e) => return e == RecvTimeoutError::Disconnected,
            }
        }
    }

    pub fn wake_up(&self) {
        for d in lock(&self.disks).values() {
            let _ = d.sender.send(Message::WakeUp);
        }
    }

    /// Ejects everything.
    pub fn stop(&self) {
        *lock(&self.watch) = None;
        let disks: Vec<Disk> = lock(&self.disks).drain().map(|(_, d)| d).collect();
        for d in &disks {
            stop_opening(&d.opening);
            let _ = d.sender.send(Message::Stop);
        }
        let leaving: Vec<JoinHandle<()>> = lock(&self.leaving).drain().map(|(_, t)| t).collect();
        for t in disks.into_iter().map(|d| d.thread).chain(leaving) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_of_other_drives_come_last() {
        let mask = |letters: &str| letters.chars().fold(0, |m, c| m | bit(c));
        assert_eq!(choose(None, mask("C"), 0, false), Some('D'));
        assert_eq!(choose(Some('K'), mask("C"), 0, false), Some('K'));
        assert_eq!(choose(Some('K'), mask("CK"), 0, false), Some('D'));
        // E belongs to a stick that is not plugged in.
        assert_eq!(choose(None, mask("CD"), mask("CE"), false), Some('F'));
        assert_eq!(choose(Some('E'), mask("C"), mask("CE"), false), Some('D'));
        // Nothing else is left.
        assert_eq!(choose(None, mask("CD"), mask("EFGHIJKLMNOPQRSTUVWXYZ"), false), Some('E'));
        assert_eq!(choose(None, mask("DEFGHIJKLMNOPQRSTUVWXYZ"), 0, false), None);
        assert_eq!(choose(None, mask("CZ"), 0, true), Some('Y'));
    }
}
