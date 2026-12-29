//! What the background service tells the tray program and the command line, as lines of text.

use crate::health::Health;
use hfsplus::check::{self, Found, Report};
use hfsplus::create::Kind;
use hfsplus::partition::Content;
use hfsplus::volume::ReadOnly;
use std::fmt;
use zeroize::Zeroizing;

pub const PIPE: &str = "\\\\.\\pipe\\HfsDrive";
/// Enough for a password of 500 letters in any language, and for as many parts of a disk as possible, with long names.
pub const LONGEST_REQUEST: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Opening,
    /// Waits for its password.
    Encrypted,
    /// It has a drive letter. If something prevents writing, the reason is given.
    Ready(Option<ReadOnly>),
    /// The user ejected it, but it is still plugged in.
    Ejected,
    /// The same, but Windows still uses another part of the disk, so it must not be unplugged yet.
    StillConnected,
    /// Made by a Mac, but not something this program can open.
    Unsupported(Content),
    Failed(Problem),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The contents contradict each other.
    Damaged,
    /// The disk does not answer properly.
    Unreadable,
    /// A Mac has to finish encrypting or decrypting it first.
    HalfEncrypted,
    /// In a variant of the format that is not supported.
    Unsupported,
    /// An image without a Mac volume in it.
    NothingInside,
    /// Windows does not let this user read it.
    NoAccess,
    /// Another program does not share it.
    InUse,
    NoFreeLetter,
    NoWinFsp,
    Other,
}

/// One volume, as shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Names the volume in commands.
    pub key: String,
    pub letter: Option<char>,
    pub label: String,
    /// 0 if it is not known yet.
    pub size: u64,
    /// It is in a disk image and not on a disk. The service never has any of those.
    pub image: bool,
    pub external: bool,
    /// The switch on the card or stick is set to read-only.
    pub locked: bool,
    /// The user has allowed writing on this volume.
    pub write: bool,
    /// It uses APFS. Writing to that is still new.
    pub apfs: bool,
    pub state: State,
    /// What the owner has written down to remember the password. Often empty.
    pub hint: String,
}

/// A password. It is wiped from memory when it is no longer needed, and never shown.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(Zeroizing<String>);

impl Password {
    pub fn new(text: String) -> Password {
        Password(Zeroizing::new(text))
    }
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password")
    }
}

/// Something the user should hear about once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The drive was unplugged while something was still being written.
    Unplugged,
    /// Windows had accepted contents that could not be written afterwards.
    LostData,
    /// A Mac writes to the image while it is open here.
    Changed,
    /// The list of files cannot be read completely, and it takes a while to find everything that is left.
    Searching,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub entries: Vec<Entry>,
    /// Number, kind and name of the volume. The numbers only go up.
    pub notices: Vec<(u64, Notice, String)>,
}

/// What a command led to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Done,
    /// Ejected, but Windows still uses another part of the same disk.
    DoneStillConnected,
    /// So many files are open.
    InUse(usize),
    /// Only administrators may do this.
    NeedsAdmin,
    /// The volume is not there any more.
    Unknown,
    WrongPassword,
    Failed(String),
}

macro_rules! words {
    ($name:ident: $kind:ty { $($value:pat => $word:literal,)* }) => {
        mod $name {
            use super::*;
            #[allow(unreachable_patterns)]
            pub fn word(v: $kind) -> &'static str {
                match v { $($value => $word,)* }
            }
        }
    };
}

words!(read_only: ReadOnly {
    ReadOnly::Requested => "requested",
    ReadOnly::NotEjected => "not-ejected",
    ReadOnly::JournalUnusable => "journal",
    ReadOnly::ChangesLost => "changes-lost",
    ReadOnly::MarkedDamaged => "damaged",
    ReadOnly::HeaderDamaged => "header",
    ReadOnly::Locked => "locked",
    ReadOnly::ExternalJournal => "external-journal",
    ReadOnly::OldWrapper => "wrapper",
    ReadOnly::Protected => "protected",
    ReadOnly::WriteFailed => "write-failed",
    ReadOnly::Apfs => "apfs",
    ReadOnly::ApfsSpecial => "apfs-special",
    ReadOnly::Unconfirmed => "unconfirmed",
    ReadOnly::OldFormat => "old-format",
    ReadOnly::OldDamaged => "old-damaged",
    ReadOnly::ListDamaged => "list-damaged",
});
const READ_ONLY: [ReadOnly; 17] = [
    ReadOnly::Requested,
    ReadOnly::NotEjected,
    ReadOnly::JournalUnusable,
    ReadOnly::ChangesLost,
    ReadOnly::MarkedDamaged,
    ReadOnly::HeaderDamaged,
    ReadOnly::Locked,
    ReadOnly::ExternalJournal,
    ReadOnly::OldWrapper,
    ReadOnly::Protected,
    ReadOnly::WriteFailed,
    ReadOnly::Apfs,
    ReadOnly::ApfsSpecial,
    ReadOnly::Unconfirmed,
    ReadOnly::OldFormat,
    ReadOnly::OldDamaged,
    ReadOnly::ListDamaged,
];

words!(content: Content {
    Content::AppleRaid => "raid",
    _ => "other",
});
const CONTENT: [Content; 2] = [Content::AppleRaid, Content::Other];

words!(problem: Problem {
    Problem::Damaged => "damaged",
    Problem::Unreadable => "unreadable",
    Problem::HalfEncrypted => "half-encrypted",
    Problem::Unsupported => "unsupported",
    Problem::NothingInside => "nothing",
    Problem::NoAccess => "no-access",
    Problem::InUse => "in-use",
    Problem::NoFreeLetter => "no-letter",
    Problem::NoWinFsp => "no-winfsp",
    Problem::Other => "other",
});
const PROBLEM: [Problem; 10] = [
    Problem::Damaged,
    Problem::Unreadable,
    Problem::HalfEncrypted,
    Problem::Unsupported,
    Problem::NothingInside,
    Problem::NoAccess,
    Problem::InUse,
    Problem::NoFreeLetter,
    Problem::NoWinFsp,
    Problem::Other,
];

words!(notice: Notice {
    Notice::Unplugged => "unplugged",
    Notice::LostData => "lost-data",
    Notice::Changed => "changed",
    Notice::Searching => "searching",
});
const NOTICE: [Notice; 4] = [Notice::Unplugged, Notice::LostData, Notice::Changed, Notice::Searching];

words!(finding: check::Problem {
    check::Problem::Unreadable => "unreadable",
    check::Problem::Broken => "broken",
    check::Problem::Lost => "lost",
    check::Problem::Incomplete => "incomplete",
    check::Problem::Overlapping => "overlapping",
    check::Problem::Unprotected => "unprotected",
    check::Problem::Backups => "backups",
    check::Problem::ChangesLost => "changes-lost",
    check::Problem::StartLost => "start-lost",
    check::Problem::Marked => "marked",
    check::Problem::Neighbour => "neighbour",
    check::Problem::Numbers => "numbers",
    check::Problem::Wasted => "wasted",
    check::Problem::Remains => "remains",
    check::Problem::NoCopy => "no-copy",
    check::Problem::Journal => "journal",
});
pub const FINDINGS: [check::Problem; 16] = [
    check::Problem::Unreadable,
    check::Problem::Broken,
    check::Problem::Lost,
    check::Problem::Incomplete,
    check::Problem::Overlapping,
    check::Problem::Unprotected,
    check::Problem::Backups,
    check::Problem::ChangesLost,
    check::Problem::StartLost,
    check::Problem::Marked,
    check::Problem::Neighbour,
    check::Problem::Numbers,
    check::Problem::Wasted,
    check::Problem::Remains,
    check::Problem::NoCopy,
    check::Problem::Journal,
];

fn find<T: Copy>(all: &[T], word: impl Fn(T) -> &'static str, text: &str) -> Option<T> {
    all.iter().copied().find(|&v| word(v) == text)
}

impl State {
    /// The user has ejected the volume.
    pub fn is_ejected(self) -> bool {
        matches!(self, State::Ejected | State::StillConnected)
    }

    /// The volume is open, but there is no way to change anything on it. The state says why.
    pub fn is_only_for_reading(self) -> bool {
        matches!(self, State::Ready(Some(ReadOnly::ApfsSpecial | ReadOnly::OldFormat))) || self.has_gaps()
    }

    /// Some files can be missing, because the list of them is damaged or the last changes cannot be read.
    pub fn has_gaps(self) -> bool {
        matches!(self, State::Ready(Some(ReadOnly::OldDamaged | ReadOnly::ListDamaged | ReadOnly::ChangesLost)))
    }

    fn encode(self) -> String {
        match self {
            State::Ready(None) => "ready".into(),
            State::Ready(Some(r)) => format!("read-only:{}", read_only::word(r)),
            State::Opening => "opening".into(),
            State::Encrypted => "encrypted".into(),
            State::Ejected => "ejected".into(),
            State::StillConnected => "still-connected".into(),
            State::Unsupported(c) => format!("unsupported:{}", content::word(c)),
            State::Failed(p) => format!("failed:{}", problem::word(p)),
        }
    }
    fn decode(s: &str) -> Option<State> {
        let (kind, detail) = s.split_once(':').unwrap_or((s, ""));
        Some(match kind {
            "ready" => State::Ready(None),
            "read-only" => State::Ready(Some(find(&READ_ONLY, read_only::word, detail)?)),
            "opening" => State::Opening,
            "encrypted" => State::Encrypted,
            "ejected" => State::Ejected,
            "still-connected" => State::StillConnected,
            "unsupported" => State::Unsupported(find(&CONTENT, content::word, detail)?),
            "failed" => State::Failed(find(&PROBLEM, problem::word, detail)?),
            _ => return None,
        })
    }
}

/// Names come from the drive and may contain anything, but tabs and line ends have a meaning here.
fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

impl Snapshot {
    /// Ends with an empty line.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for e in &self.entries {
            let letter = e.letter.unwrap_or('-');
            let (external, locked, write, apfs) = (e.external as u8, e.locked as u8, e.write as u8, e.apfs as u8);
            out += &format!(
                "volume\t{}\t{letter}\t{}\t{external}\t{locked}\t{write}\t{apfs}\t{}\t{}\t{}\n",
                e.key,
                e.size,
                e.state.encode(),
                plain(&e.label),
                plain(&e.hint)
            );
        }
        for (n, kind, label) in &self.notices {
            out += &format!("notice\t{n}\t{}\t{}\n", notice::word(*kind), plain(label));
        }
        out + "\n"
    }

    /// Reads one line into the snapshot. Unknown lines are skipped.
    pub fn add_line(&mut self, line: &str) {
        let f: Vec<&str> = line.split('\t').collect();
        match f[..] {
            ["volume", key, letter, size, external, locked, write, apfs, state, label, hint] => {
                let Some(state) = State::decode(state) else { return };
                // The key ends up in command lines, so nothing else may be hidden in it.
                if key.is_empty() || !key.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                    return;
                }
                self.entries.push(Entry {
                    key: key.into(),
                    letter: letter.chars().next().filter(|c| c.is_ascii_uppercase()),
                    label: label.into(),
                    size: size.parse().unwrap_or(0),
                    image: false,
                    external: external == "1",
                    locked: locked == "1",
                    write: write == "1",
                    apfs: apfs == "1",
                    state,
                    hint: hint.into(),
                });
            }
            ["notice", n, kind, label] => {
                if let (Ok(n), Some(kind)) = (n.parse(), find(&NOTICE, notice::word, kind)) {
                    self.notices.push((n, kind, label.into()));
                }
            }
            _ => {}
        }
    }
}

/// Lines of text, with an empty one at the end.
pub fn encode_lines(lines: &[String]) -> String {
    let lines = lines.iter().map(|l| plain(l)).filter(|l| !l.is_empty());
    lines.map(|l| l + "\n").collect::<String>() + "\n"
}

impl Reply {
    pub fn encode(&self) -> String {
        match self {
            Reply::Done => "done".into(),
            Reply::DoneStillConnected => "still-connected".into(),
            Reply::InUse(n) => format!("in-use\t{n}"),
            Reply::NeedsAdmin => "needs-admin".into(),
            Reply::Unknown => "unknown".into(),
            Reply::WrongPassword => "wrong-password".into(),
            Reply::Failed(m) => format!("failed\t{}", plain(m)),
        }
    }
    pub fn decode(s: &str) -> Reply {
        let (kind, detail) = s.split_once('\t').unwrap_or((s, ""));
        match kind {
            "done" => Reply::Done,
            "still-connected" => Reply::DoneStillConnected,
            "in-use" => Reply::InUse(detail.parse().unwrap_or(1)),
            "needs-admin" => Reply::NeedsAdmin,
            "unknown" => Reply::Unknown,
            "wrong-password" => Reply::WrongPassword,
            _ => Reply::Failed(detail.into()),
        }
    }
}

/// How a check of a volume ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckEnd {
    /// Without the notes for the log.
    Done(Report),
    /// The user did not want to wait any longer.
    Stopped,
    /// The volume was ejected or opened in another way.
    Closed,
    /// Too much was written to it meanwhile.
    Disturbed,
    /// The disk does not answer any more.
    Failed(String),
    /// The volume is not open.
    Unknown,
}

impl Health {
    /// One line. Without anything in it, the drive knows nothing about itself.
    pub fn encode(health: Option<Health>) -> String {
        let number = |n: Option<i64>| n.map_or("-".into(), |n| n.to_string());
        health.map_or("health\n".into(), |h| {
            let (used, temperature, hours) = (number(h.used.map(i64::from)), number(h.temperature.map(i64::from)), number(h.hours.map(|n| n as i64)));
            let (is_failing, is_too_hot) = (u8::from(h.is_failing), u8::from(h.is_too_hot));
            format!("health\t{is_failing}\t{}\t{}\t{}\t{is_too_hot}\t{used}\t{temperature}\t{hours}\n", h.unreadable, h.replaced, h.errors)
        })
    }
    /// The first `Option` is about whether the line means anything.
    pub fn decode(line: &str) -> Option<Option<Health>> {
        let f: Vec<&str> = line.split('\t').collect();
        match f[..] {
            ["health"] => Some(None),
            ["health", is_failing, unreadable, replaced, errors, is_too_hot, used, temperature, hours] => Some(Some(Health {
                is_failing: is_failing == "1",
                unreadable: unreadable.parse().ok()?,
                replaced: replaced.parse().ok()?,
                errors: errors.parse().ok()?,
                is_too_hot: is_too_hot == "1",
                used: used.parse().ok(),
                temperature: temperature.parse().ok(),
                hours: hours.parse().ok(),
            })),
            _ => None,
        }
    }
}

/// Whether a disk can be erased and set up for a Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fitness {
    Good,
    /// The switch on the card or stick is set to read-only.
    Locked,
    /// It is too small, or has unusual sectors.
    Unsuitable,
}

words!(fitness: Fitness {
    Fitness::Good => "good",
    Fitness::Locked => "locked",
    Fitness::Unsuitable => "unsuitable",
});
const FITNESS: [Fitness; 3] = [Fitness::Good, Fitness::Locked, Fitness::Unsuitable];

words!(kind: Kind {
    Kind::HfsPlus => "hfs",
    Kind::Apfs => "apfs",
    Kind::ExFat => "exfat",
});
const KIND: [Kind; 3] = [Kind::HfsPlus, Kind::Apfs, Kind::ExFat];

/// The format that somebody has written in a command.
pub fn kind_of(word: &str) -> Option<Kind> {
    find(&KIND, kind::word, word)
}

/// An external disk, whatever is on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskEntry {
    /// Names the disk in commands. It never gets another meaning.
    pub number: u32,
    pub name: String,
    pub size: u64,
    /// Depends on what is on it. If it is different later, there is another card in the reader, or somebody has formatted it.
    pub seen: String,
    pub fitness: Fitness,
    /// Letters and names of everything that Windows or this program shows from it.
    pub volumes: Vec<(Option<char>, String)>,
}

impl DiskEntry {
    /// Ends with an empty line. `silent` is the number of disks that did not answer.
    pub fn encode_all(all: &[DiskEntry], silent: usize) -> String {
        let mut out = format!("silent\t{silent}\n");
        for d in all {
            out += &format!("disk\t{}\t{}\t{}\t{}\t{}\n", d.number, d.size, d.seen, fitness::word(d.fitness), plain(&d.name));
            d.volumes.iter().for_each(|(l, label)| out += &format!("on-it\t{}\t{}\n", l.unwrap_or('-'), plain(label)));
        }
        out + "\n"
    }

    /// Reads one line into a list. Unknown lines are skipped.
    pub fn add_line((all, silent): &mut (Vec<DiskEntry>, usize), line: &str) {
        let f: Vec<&str> = line.split('\t').collect();
        match f[..] {
            ["disk", number, size, seen, fitness, name] => {
                let parsed = (number.parse(), size.parse(), find(&FITNESS, fitness::word, fitness));
                if let (Ok(number), Ok(size), Some(fitness)) = parsed {
                    all.push(DiskEntry { number, name: name.into(), size, seen: seen.into(), fitness, volumes: Vec::new() });
                }
            }
            ["silent", n] => *silent = n.parse().unwrap_or(0),
            ["on-it", letter, label] => {
                if let Some(d) = all.last_mut() {
                    d.volumes.push((letter.chars().next().filter(|c| c.is_ascii_uppercase()), label.into()));
                }
            }
            _ => {}
        }
    }
}

/// One part of a disk that is going to be set up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub kind: Kind,
    pub label: String,
    /// In bytes. The last part gets everything that is left.
    pub size: u64,
}

/// What a disk is going to be, and which one it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
    pub disk: u32,
    /// See [`DiskEntry::seen`].
    pub seen: String,
    /// From the start of the disk to its end.
    pub parts: Vec<Part>,
    /// Goes on although files on the Mac volumes of the disk are open.
    pub force: bool,
}

/// How setting up a disk ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupEnd {
    /// Everything is there. These are the drive letters of the parts, as far as they are open already.
    Done(Vec<Option<char>>),
    /// The user did not want to wait any longer. If that is true, the disk is empty now, and otherwise nothing has happened.
    Stopped(bool),
    /// So many files on it are open. Nothing has happened.
    InUse(usize),
    /// Another program uses something on it. Nothing has happened.
    Busy,
    /// There is something else on it than the user has seen. Nothing has happened.
    Changed,
    /// This disk may not or cannot be erased.
    Refused,
    /// No administrator has allowed it.
    Denied,
    /// The disk is not there any more.
    Unknown,
    /// The disk does not keep what is written to it. Nobody can tell whether the old contents are still there.
    Forgetful,
    /// There was an error. If it is `empty`, everything that was on it is gone.
    Failed { message: String, empty: bool },
}

/// What a line about setting up a disk says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupNews {
    /// An administrator has to confirm it with [`Request::Allow`] and this code.
    Permission(String),
    Progress(u64, u64),
    End(SetupEnd),
}

impl SetupNews {
    pub fn encode(&self) -> String {
        let end = match self {
            SetupNews::Permission(code) => return format!("permission\t{code}\n"),
            SetupNews::Progress(done, all) => return format!("progress\t{done}\t{all}\n"),
            SetupNews::End(end) => end,
        };
        (match end {
            SetupEnd::Done(letters) => format!("done\t{}", letters.iter().map(|l| l.unwrap_or('-')).collect::<String>()),
            SetupEnd::Stopped(empty) => format!("stopped\t{}", u8::from(*empty)),
            SetupEnd::InUse(n) => format!("in-use\t{n}"),
            SetupEnd::Busy => "busy".into(),
            SetupEnd::Changed => "changed".into(),
            SetupEnd::Refused => "refused".into(),
            SetupEnd::Denied => "denied".into(),
            SetupEnd::Unknown => "unknown".into(),
            SetupEnd::Forgetful => "forgetful".into(),
            SetupEnd::Failed { message, empty } => format!("failed\t{}\t{}", u8::from(*empty), plain(message)),
        }) + "\n"
    }

    pub fn decode(line: &str) -> Option<SetupNews> {
        let f: Vec<&str> = line.split('\t').collect();
        Some(SetupNews::End(match f[..] {
            ["permission", code] => return Some(SetupNews::Permission(code.into())),
            ["progress", done, all] => return Some(SetupNews::Progress(done.parse().ok()?, all.parse().ok()?)),
            ["done", letters] => SetupEnd::Done(letters.chars().map(|c| Some(c).filter(char::is_ascii_uppercase)).collect()),
            ["stopped", empty] => SetupEnd::Stopped(empty == "1"),
            ["in-use", n] => SetupEnd::InUse(n.parse().ok()?),
            ["busy"] => SetupEnd::Busy,
            ["changed"] => SetupEnd::Changed,
            ["refused"] => SetupEnd::Refused,
            ["denied"] => SetupEnd::Denied,
            ["unknown"] => SetupEnd::Unknown,
            ["forgetful"] => SetupEnd::Forgetful,
            ["failed", empty, message] => SetupEnd::Failed { message: message.into(), empty: empty == "1" },
            _ => return None,
        }))
    }
}

/// Hundreds of folders can be in each other. Of a path that is too long for a line, the end says more than the beginning.
fn shortened(path: &str) -> String {
    const LONGEST: usize = 8000;
    match path.char_indices().rev().nth(LONGEST) {
        Some((at, _)) => format!("…{}", &path[at..]),
        None => path.into(),
    }
}

/// What a line about a check says.
pub enum CheckNews {
    /// So much is done of so much. The second number is 0 as long as nobody knows it.
    Progress(u64, u64),
    End(CheckEnd),
}

impl CheckNews {
    /// Several lines at the end, otherwise one.
    pub fn encode(&self) -> String {
        match self {
            CheckNews::Progress(done, all) => format!("progress\t{done}\t{all}\n"),
            CheckNews::End(CheckEnd::Done(r)) => {
                let mut out = String::new();
                for (problem, found) in &r.problems {
                    out += &format!("problem\t{}\t{}\n", finding::word(*problem), found.count);
                    found.names.iter().for_each(|n| out += &format!("name\t{}\n", plain(&shortened(n))));
                }
                out + &format!("done\t{}\t{}\n", r.files, r.folders)
            }
            CheckNews::End(CheckEnd::Stopped) => "stopped\n".into(),
            CheckNews::End(CheckEnd::Closed) => "closed\n".into(),
            CheckNews::End(CheckEnd::Disturbed) => "disturbed\n".into(),
            CheckNews::End(CheckEnd::Failed(m)) => format!("failed\t{}\n", plain(m)),
            CheckNews::End(CheckEnd::Unknown) => "unknown\n".into(),
        }
    }
}

/// Puts the lines about a check together again.
#[derive(Default)]
pub struct CheckLines {
    report: Report,
    last: Option<check::Problem>,
}

impl CheckLines {
    /// Unknown lines are skipped.
    pub fn add(&mut self, line: &str) -> Option<CheckNews> {
        let f: Vec<&str> = line.split('\t').collect();
        Some(CheckNews::End(match f[..] {
            ["progress", done, all] => return Some(CheckNews::Progress(done.parse().ok()?, all.parse().ok()?)),
            ["problem", word, count] => {
                self.last = find(&FINDINGS, finding::word, word);
                let found = Found { count: count.parse().ok()?, ..Found::default() };
                self.report.problems.extend(self.last.map(|p| (p, found)));
                return None;
            }
            ["name", name] => {
                self.report.problems.get_mut(&self.last?)?.names.push(name.into());
                return None;
            }
            ["done", files, folders] => {
                (self.report.files, self.report.folders) = (files.parse().ok()?, folders.parse().ok()?);
                CheckEnd::Done(std::mem::take(&mut self.report))
            }
            ["stopped"] => CheckEnd::Stopped,
            ["closed"] => CheckEnd::Closed,
            ["disturbed"] => CheckEnd::Disturbed,
            ["unknown"] => CheckEnd::Unknown,
            ["failed", message] => CheckEnd::Failed(message.into()),
            _ => return None,
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Sends a snapshot now and after every change. The bits stand for drive letters the
    /// user already has, including network drives the service cannot see.
    Watch(u32),
    List,
    Eject { key: String, force: bool },
    /// Opens an ejected volume again.
    Open { key: String },
    Write { key: String, on: bool, force: bool },
    Unlock { key: String, password: Password },
    /// Asks for facts about all disks, for a report about an error.
    Describe,
    /// Looks for errors on a volume. The answer has a line several times per second until it is done. If nobody reads it any more,
    /// the check ends.
    Check { key: String },
    /// Asks what the disk with this volume says about its hardware.
    Health { key: String },
    /// Asks for all disks that can be erased.
    Disks,
    /// Erases a disk and sets it up for a Mac. The answer is like that for a check. Unless an administrator asks, one has to allow it
    /// first, because any program could send this.
    Setup(Setup),
    /// An administrator allows what somebody else has asked for.
    Allow { code: String },
}

impl Request {
    /// One line, with its end.
    pub fn encode(&self) -> Zeroizing<String> {
        let flag = |b: &bool| if *b { "1" } else { "0" };
        let mut line = Zeroizing::new(String::with_capacity(LONGEST_REQUEST));
        *line += &match self {
            Request::Watch(letters) => format!("watch\t{letters}"),
            Request::List => "list".into(),
            Request::Describe => "describe".into(),
            Request::Eject { key, force } => format!("eject\t{key}\t{}", flag(force)),
            Request::Open { key } => format!("open\t{key}"),
            Request::Check { key } => format!("check\t{key}"),
            Request::Health { key } => format!("health\t{key}"),
            Request::Disks => "disks".into(),
            Request::Setup(s) => {
                let parts = s.parts.iter().map(|p| format!("\t{}\t{}\t{}", kind::word(p.kind), p.size, plain(&p.label)));
                format!("setup\t{}\t{}\t{}{}", s.disk, s.seen, flag(&s.force), parts.collect::<String>())
            }
            Request::Allow { code } => format!("allow\t{code}"),
            Request::Write { key, on, force } => format!("write\t{key}\t{}\t{}", flag(on), flag(force)),
            Request::Unlock { key, .. } => format!("unlock\t{key}\t"),
        };
        if let Request::Unlock { password, .. } = self {
            // It may contain anything, so it is written in digits.
            for b in password.text().bytes() {
                line.extend([b >> 4, b & 15].map(|d| char::from_digit(d.into(), 16).unwrap()));
            }
        }
        line.push('\n');
        line
    }
    pub fn decode(s: &str) -> Option<Request> {
        let f: Vec<&str> = s.split('\t').collect();
        Some(match f[..] {
            ["watch", letters] => Request::Watch(letters.parse().ok()?),
            ["list"] => Request::List,
            ["describe"] => Request::Describe,
            ["eject", key, force] => Request::Eject { key: key.into(), force: force == "1" },
            ["open", key] => Request::Open { key: key.into() },
            ["check", key] => Request::Check { key: key.into() },
            ["health", key] => Request::Health { key: key.into() },
            ["disks"] => Request::Disks,
            // Anything that does not look exactly like this must not erase a disk.
            ["setup", disk, seen, force @ ("0" | "1"), ref parts @ ..] if !parts.is_empty() && parts.len() % 3 == 0 => {
                let part = |p: &[&str]| Some(Part { kind: kind_of(p[0])?, size: p[1].parse().ok()?, label: p[2].into() });
                let parts = parts.chunks(3).map(part).collect::<Option<_>>()?;
                Request::Setup(Setup { disk: disk.parse().ok()?, seen: seen.into(), parts, force: force == "1" })
            }
            ["allow", code] => Request::Allow { code: code.into() },
            ["write", key, on, force] => Request::Write { key: key.into(), on: on == "1", force: force == "1" },
            ["unlock", key, digits] => {
                let mut bytes = Zeroizing::new(Vec::with_capacity(digits.len() / 2));
                for pair in digits.as_bytes().chunks(2) {
                    bytes.push(u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?);
                }
                Request::Unlock { key: key.into(), password: Password::new(std::str::from_utf8(&bytes).ok()?.into()) }
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_survives_the_way_through_the_pipe() {
        let mut states = vec![State::Opening, State::Encrypted, State::Ready(None), State::Ejected, State::StillConnected];
        states.extend(READ_ONLY.map(|r| State::Ready(Some(r))));
        states.extend(CONTENT.map(State::Unsupported));
        states.extend(PROBLEM.map(State::Failed));
        let entries = states.into_iter().enumerate().map(|(i, state)| Entry {
            key: format!("3.{i}"),
            letter: (i % 2 == 0).then_some('E'),
            label: "Größe 日本 \"x\"".into(),
            size: 1 << 40,
            image: false,
            external: i % 3 == 0,
            locked: i % 5 == 0,
            write: i % 2 == 1,
            apfs: i % 4 == 1,
            state,
            hint: ["", "wie immer"][i % 2].into(),
        });
        let sent = Snapshot {
            entries: entries.collect(),
            notices: vec![(7, Notice::Unplugged, "A".into()), (8, Notice::LostData, "B".into()), (9, Notice::Changed, "C".into())],
        };
        let mut received = Snapshot::default();
        sent.encode().lines().for_each(|l| received.add_line(l));
        assert_eq!(sent, received);

        for r in [Reply::Done, Reply::DoneStillConnected, Reply::InUse(3), Reply::NeedsAdmin, Reply::Unknown, Reply::WrongPassword, Reply::Failed("x".into())] {
            assert_eq!(Reply::decode(&r.encode()), r);
        }
        for r in [
            Request::Watch(0x3FF_FFFF),
            Request::List,
            Request::Describe,
            Request::Eject { key: "1.2".into(), force: true },
            Request::Open { key: "1.2".into() },
            Request::Check { key: "1.2".into() },
            Request::Health { key: "1.2".into() },
            Request::Disks,
            Request::Setup(Setup { disk: 7, seen: "0af3".into(), parts: vec![part(Kind::Apfs, "Größe 1", 0)], force: true }),
            Request::Setup(Setup {
                disk: 8,
                seen: "1".into(),
                parts: vec![part(Kind::HfsPlus, "日本", 1 << 40), part(Kind::ExFat, "Windows", 5 << 30), part(Kind::Apfs, "1", 0)],
                force: false,
            }),
            Request::Setup(Setup { disk: u32::MAX, seen: "f".repeat(64), parts: vec![part(Kind::HfsPlus, &"日".repeat(100), u64::MAX); hfsplus::create::MOST_PARTS], force: false }),
            Request::Allow { code: "12ab".into() },
            Request::Write { key: "1.2".into(), on: true, force: false },
            Request::Unlock { key: "1.2".into(), password: Password::new("Größe\t\"日本\"\n %".into()) },
            Request::Unlock { key: "1.2".into(), password: Password::new(String::new()) },
        ] {
            let line = r.encode();
            assert!(line.find('\n') == Some(line.len() - 1) && line.len() < LONGEST_REQUEST, "{}", line.len());
            assert_eq!(Request::decode(line.trim_end_matches('\n')), Some(r));
        }
        assert!(["eject", "unlock\t1.2", "unlock\t1.2\t4", "unlock\t1.2\tx0", "unlock\t1.2\tff"].iter().all(|r| {
            let broken = Request::decode(r);
            broken.is_none() || *r == "unlock\t1.2\t4"
        }));
        let secret = Request::Unlock { key: "1.2".into(), password: Password::new("geheim".into()) };
        assert!(!format!("{secret:?}").contains("geheim"));
        // The second one is how older versions have asked for it.
        for r in ["7\t0af3\t1", "7\t0af3\tapfs\t1\tGröße 1", "7\t0af3\t1\thfs\tx\tMac", "7\t0af3\t1\tntfs\t0\tMac", "7\t0af3\t1\thfs\t0", "7\t0af3\tx\thfs\t0\tMac"] {
            assert_eq!(Request::decode(&format!("setup\t{r}")), None, "{r}");
        }
    }

    fn part(kind: Kind, label: &str, size: u64) -> Part {
        Part { kind, label: label.into(), size }
    }

    #[test]
    fn setting_up_a_disk_survives_as_well() {
        let disk = |number, fitness, volumes| DiskEntry { number, name: "Größe 1 USB".into(), size: 1 << 41, seen: "ab12".into(), fitness, volumes };
        let all = [
            disk(3, Fitness::Good, vec![(Some('E'), "Fotos".into()), (None, "日本".into()), (Some('F'), String::new())]),
            disk(9, Fitness::Locked, Vec::new()),
            disk(10, Fitness::Unsuitable, Vec::new()),
        ];
        let mut read = Default::default();
        DiskEntry::encode_all(&all, 2).lines().for_each(|l| DiskEntry::add_line(&mut read, l));
        assert_eq!(read, (all.to_vec(), 2));
        let failed = |empty| SetupEnd::Failed { message: "x y".into(), empty };
        let ends = [
            SetupEnd::Done(vec![Some('E'), None, Some('F')]), SetupEnd::Done(vec![None]), SetupEnd::Stopped(true), SetupEnd::Stopped(false), SetupEnd::InUse(3), SetupEnd::Busy,
            SetupEnd::Changed, SetupEnd::Refused, SetupEnd::Denied, SetupEnd::Unknown, SetupEnd::Forgetful, failed(true), failed(false),
        ];
        let news = ends.into_iter().map(SetupNews::End).chain([SetupNews::Permission("ab".into()), SetupNews::Progress(5, 1 << 40)]);
        for n in news {
            assert_eq!(SetupNews::decode(n.encode().trim_end_matches('\n')), Some(n));
        }
        // Names come from the disk and can have anything in them.
        let odd = [DiskEntry { name: "a\ndisk\t1".into(), ..disk(1, Fitness::Good, vec![(None, "x\ty\n".into())]) }];
        let mut read = Default::default();
        DiskEntry::encode_all(&odd, 0).lines().for_each(|l| DiskEntry::add_line(&mut read, l));
        let read = read.0;
        assert!(read.len() == 1 && read[0].volumes == [(None, "x y ".into())] && read[0].name == "a disk 1");
    }

    #[test]
    fn the_result_of_a_check_survives_as_well() {
        let through = |news: CheckNews| {
            let mut lines = CheckLines::default();
            let all: Vec<CheckNews> = news.encode().lines().filter_map(|l| lines.add(l)).collect();
            assert_eq!(all.len(), 1);
            all.into_iter().next().unwrap()
        };
        let mut report = Report { files: 12_345, folders: 678, ..Report::default() };
        for (i, p) in FINDINGS.into_iter().enumerate() {
            let names = (0..i % 4).map(|n| format!("\\Größe {n}\\日本 \"x\"")).collect();
            report.problems.insert(p, Found { count: i as u64 + 1, names, notes: Vec::new() });
        }
        assert_eq!(report.problems.len(), FINDINGS.len(), "every problem is in the list once");
        for r in [report.clone(), Report::default()] {
            let CheckNews::End(end) = through(CheckNews::End(CheckEnd::Done(r.clone()))) else { panic!() };
            assert_eq!(end, CheckEnd::Done(r));
        }
        for end in [CheckEnd::Stopped, CheckEnd::Closed, CheckEnd::Disturbed, CheckEnd::Unknown, CheckEnd::Failed("x y".into())] {
            assert!(matches!(through(CheckNews::End(end.clone())), CheckNews::End(e) if e == end));
        }
        assert!(matches!(through(CheckNews::Progress(5, 1 << 40)), CheckNews::Progress(5, all) if all == 1 << 40));
        // Names come from the drive and can have anything in them.
        let deep = "\\Ordner 日本".repeat(10_000);
        report.problems.get_mut(&check::Problem::Lost).unwrap().names = vec!["\\a\ndone\t1\t1".into(), "\\b\tc".into(), deep.clone()];
        let CheckNews::End(CheckEnd::Done(r)) = through(CheckNews::End(CheckEnd::Done(report))) else { panic!() };
        let names = &r.problems[&check::Problem::Lost].names;
        assert_eq!((r.files, &names[..2]), (12_345, &["\\a done 1 1".into(), "\\b c".into()][..]));
        assert!(names[2].len() < 1 << 15 && deep.ends_with(names[2].strip_prefix('…').unwrap()));
    }

    #[test]
    fn the_state_of_the_hardware_survives_as_well() {
        let some = Health { is_failing: true, unreadable: 3, replaced: 8, errors: 1 << 40, is_too_hot: false, used: Some(103), temperature: Some(-5), hours: Some(29_876) };
        let other = Health { is_too_hot: true, hours: Some(1), ..Health::default() };
        for h in [Some(some), Some(other), Some(Health::default()), None] {
            let line = Health::encode(h);
            assert_eq!(line.find('\n'), Some(line.len() - 1));
            assert_eq!(Health::decode(line.trim_end_matches('\n')), Some(h));
        }
        assert!(Health::decode("done").is_none() && Health::decode("health\t1").is_none());
    }

    #[test]
    fn a_strange_name_cannot_fake_another_line() {
        let e = Entry {
            key: "1.1".into(),
            letter: None,
            label: "a\nvolume\t9\tZ".into(),
            size: 0,
            image: false,
            external: true,
            locked: false,
            write: false,
            apfs: false,
            state: State::Ejected,
            hint: "b\tc".into(),
        };
        let text = Snapshot { entries: vec![e], notices: vec![] }.encode();
        assert_eq!(text.lines().filter(|l| !l.is_empty()).count(), 1);
        assert_eq!(text.lines().next().unwrap().split('\t').count(), 11);
    }
}
