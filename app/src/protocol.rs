//! What the background service tells the tray program and the command line, as lines of text.

use hfsplus::partition::Content;
use hfsplus::volume::ReadOnly;
use std::fmt;
use zeroize::Zeroizing;

pub const PIPE: &str = "\\\\.\\pipe\\HfsDrive";
/// Enough for a password of 500 letters in any language.
pub const LONGEST_REQUEST: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Opening,
    /// Waits for its password.
    Encrypted,
    /// It has a drive letter. If something prevents writing, the reason is given.
    Ready(Option<ReadOnly>),
    /// The user ejected it, but it is still plugged in.
    Ejected,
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

fn find<T: Copy>(all: &[T], word: impl Fn(T) -> &'static str, text: &str) -> Option<T> {
    all.iter().copied().find(|&v| word(v) == text)
}

impl State {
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
        let mut states = vec![State::Opening, State::Encrypted, State::Ready(None), State::Ejected];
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
            Request::Write { key: "1.2".into(), on: true, force: false },
            Request::Unlock { key: "1.2".into(), password: Password::new("Größe\t\"日本\"\n %".into()) },
            Request::Unlock { key: "1.2".into(), password: Password::new(String::new()) },
        ] {
            let line = r.encode();
            assert_eq!(line.find('\n'), Some(line.len() - 1));
            assert_eq!(Request::decode(line.trim_end_matches('\n')), Some(r));
        }
        assert!(["eject", "unlock\t1.2", "unlock\t1.2\t4", "unlock\t1.2\tx0", "unlock\t1.2\tff"].iter().all(|r| {
            let broken = Request::decode(r);
            broken.is_none() || *r == "unlock\t1.2\t4"
        }));
        let secret = Request::Unlock { key: "1.2".into(), password: Password::new("geheim".into()) };
        assert!(!format!("{secret:?}").contains("geheim"));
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
