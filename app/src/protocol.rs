//! What the background service tells the tray program and the command line, as lines of text.

use hfsplus::partition::Content;
use hfsplus::volume::ReadOnly;

pub const PIPE: &str = "\\\\.\\pipe\\HfsDrive";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Opening,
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
    /// Only readable with a password.
    Encrypted,
    /// In a variant of the format that is not supported.
    Unsupported,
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
    pub size: u64,
    pub external: bool,
    /// The switch on the card or stick is set to read-only.
    pub locked: bool,
    /// The user has allowed writing on this volume.
    pub write: bool,
    pub state: State,
}

/// Something the user should hear about once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The drive was unplugged while something was still being written.
    Unplugged,
    /// Windows had accepted contents that could not be written afterwards.
    LostData,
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
    ReadOnly::MarkedDamaged => "damaged",
    ReadOnly::HeaderDamaged => "header",
    ReadOnly::Locked => "locked",
    ReadOnly::ExternalJournal => "external-journal",
    ReadOnly::OldWrapper => "wrapper",
    ReadOnly::Protected => "protected",
    ReadOnly::WriteFailed => "write-failed",
    ReadOnly::Apfs => "apfs",
});
const READ_ONLY: [ReadOnly; 11] = [
    ReadOnly::Requested,
    ReadOnly::NotEjected,
    ReadOnly::JournalUnusable,
    ReadOnly::MarkedDamaged,
    ReadOnly::HeaderDamaged,
    ReadOnly::Locked,
    ReadOnly::ExternalJournal,
    ReadOnly::OldWrapper,
    ReadOnly::Protected,
    ReadOnly::WriteFailed,
    ReadOnly::Apfs,
];

words!(content: Content {
    Content::HfsStandard => "hfs",
    Content::CoreStorage => "core-storage",
    Content::AppleRaid => "raid",
    _ => "other",
});
const CONTENT: [Content; 4] = [Content::HfsStandard, Content::CoreStorage, Content::AppleRaid, Content::Other];

words!(problem: Problem {
    Problem::Damaged => "damaged",
    Problem::Unreadable => "unreadable",
    Problem::Encrypted => "encrypted",
    Problem::Unsupported => "unsupported",
    Problem::NoFreeLetter => "no-letter",
    Problem::NoWinFsp => "no-winfsp",
    Problem::Other => "other",
});
const PROBLEM: [Problem; 7] = [
    Problem::Damaged,
    Problem::Unreadable,
    Problem::Encrypted,
    Problem::Unsupported,
    Problem::NoFreeLetter,
    Problem::NoWinFsp,
    Problem::Other,
];

words!(notice: Notice {
    Notice::Unplugged => "unplugged",
    Notice::LostData => "lost-data",
});
const NOTICE: [Notice; 2] = [Notice::Unplugged, Notice::LostData];

fn find<T: Copy>(all: &[T], word: impl Fn(T) -> &'static str, text: &str) -> Option<T> {
    all.iter().copied().find(|&v| word(v) == text)
}

impl State {
    fn encode(self) -> String {
        match self {
            State::Ready(None) => "ready".into(),
            State::Ready(Some(r)) => format!("read-only:{}", read_only::word(r)),
            State::Opening => "opening".into(),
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
            let (external, locked, write) = (e.external as u8, e.locked as u8, e.write as u8);
            out += &format!(
                "volume\t{}\t{letter}\t{}\t{external}\t{locked}\t{write}\t{}\t{}\n",
                e.key,
                e.size,
                e.state.encode(),
                plain(&e.label)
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
            ["volume", key, letter, size, external, locked, write, state, label] => {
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
                    external: external == "1",
                    locked: locked == "1",
                    write: write == "1",
                    state,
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

impl Reply {
    pub fn encode(&self) -> String {
        match self {
            Reply::Done => "done".into(),
            Reply::DoneStillConnected => "still-connected".into(),
            Reply::InUse(n) => format!("in-use\t{n}"),
            Reply::NeedsAdmin => "needs-admin".into(),
            Reply::Unknown => "unknown".into(),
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
}

impl Request {
    pub fn encode(&self) -> String {
        let flag = |b: &bool| if *b { "1" } else { "0" };
        match self {
            Request::Watch(letters) => format!("watch\t{letters}"),
            Request::List => "list".into(),
            Request::Eject { key, force } => format!("eject\t{key}\t{}", flag(force)),
            Request::Open { key } => format!("open\t{key}"),
            Request::Write { key, on, force } => format!("write\t{key}\t{}\t{}", flag(on), flag(force)),
        }
    }
    pub fn decode(s: &str) -> Option<Request> {
        let f: Vec<&str> = s.split('\t').collect();
        Some(match f[..] {
            ["watch", letters] => Request::Watch(letters.parse().ok()?),
            ["list"] => Request::List,
            ["eject", key, force] => Request::Eject { key: key.into(), force: force == "1" },
            ["open", key] => Request::Open { key: key.into() },
            ["write", key, on, force] => Request::Write { key: key.into(), on: on == "1", force: force == "1" },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_survives_the_way_through_the_pipe() {
        let mut states = vec![State::Opening, State::Ready(None), State::Ejected];
        states.extend(READ_ONLY.map(|r| State::Ready(Some(r))));
        states.extend(CONTENT.map(State::Unsupported));
        states.extend(PROBLEM.map(State::Failed));
        let entries = states.into_iter().enumerate().map(|(i, state)| Entry {
            key: format!("3.{i}"),
            letter: (i % 2 == 0).then_some('E'),
            label: "Größe 日本 \"x\"".into(),
            size: 1 << 40,
            external: i % 3 == 0,
            locked: i % 5 == 0,
            write: i % 2 == 1,
            state,
        });
        let sent = Snapshot {
            entries: entries.collect(),
            notices: vec![(7, Notice::Unplugged, "A".into()), (8, Notice::LostData, "B".into())],
        };
        let mut received = Snapshot::default();
        sent.encode().lines().for_each(|l| received.add_line(l));
        assert_eq!(sent, received);

        for r in [Reply::Done, Reply::DoneStillConnected, Reply::InUse(3), Reply::NeedsAdmin, Reply::Unknown, Reply::Failed("x".into())] {
            assert_eq!(Reply::decode(&r.encode()), r);
        }
        for r in [
            Request::Watch(0x3FF_FFFF),
            Request::List,
            Request::Eject { key: "1.2".into(), force: true },
            Request::Open { key: "1.2".into() },
            Request::Write { key: "1.2".into(), on: true, force: false },
        ] {
            assert_eq!(Request::decode(&r.encode()), Some(r));
        }
        assert_eq!(Request::decode("eject"), None);
    }

    #[test]
    fn a_strange_name_cannot_fake_another_line() {
        let e = Entry {
            key: "1.1".into(),
            letter: None,
            label: "a\nvolume\t9\tZ".into(),
            size: 0,
            external: true,
            locked: false,
            write: false,
            state: State::Ejected,
        };
        let text = Snapshot { entries: vec![e], notices: vec![] }.encode();
        assert_eq!(text.lines().filter(|l| !l.is_empty()).count(), 1);
        assert_eq!(text.lines().next().unwrap().split('\t').count(), 9);
    }
}
