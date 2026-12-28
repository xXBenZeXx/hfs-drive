//! Looks for errors on a volume without changing anything.
//!
//! Usually, damage only shows when somebody gets to the damaged place. A check goes through all lists of a volume
//! and compares them with each other: whether everything can be read, whether every file and folder has its place, and
//! whether nobody else claims the space that files use. What is inside of files is not looked at.
//!
//! That can take minutes. So a check has its own view of the disk as it was when it began, and everybody else can
//! go on meanwhile.
//!
//! * [`used`]: sets of blocks
//! * [`hfs`]: checks HFS+
//! * [`apfs::check`](crate::apfs): checks APFS
//! * [`old_hfs`](crate::old_hfs) checks itself

pub(crate) mod hfs;
pub(crate) mod used;

use crate::apfs::check::View;
use crate::device::Still;
use crate::error::Error;
use crate::old_hfs;
use crate::rescue::Searching;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// So many names and notes are kept for every kind of problem.
pub const MOST_NAMES: usize = 500;
const MOST_NOTES: usize = 5;

/// What can be wrong with a volume. The worst comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Problem {
    /// Places in the lists that the disk cannot read.
    Unreadable,
    /// Places in the lists that are damaged, or that contradict others.
    Broken,
    /// Files and folders that are missing in the list. The names are those of the folders they were in.
    Lost,
    /// Files of which nobody knows any more where all of their contents are.
    Incomplete,
    /// Files that claim the same space as something else. At least one of them has wrong contents.
    Overlapping,
    /// Bytes that are in use although they count as free. The next change could destroy them.
    Unprotected,
    /// Damaged places that only older backups need.
    Backups,
    /// The newest changes cannot be read.
    ChangesLost,
    /// The start of the volume cannot be read, so its copy is in use.
    StartLost,
    /// A Mac has noted that there are errors.
    Marked,
    /// Another volume that shares its space with this one is damaged.
    Neighbour,

    // From here on, no file is affected.
    /// Numbers that do not fit to what they count.
    Numbers,
    /// Bytes that count as in use although nobody needs them. If there are names, these are empty files that they could belong to.
    Wasted,
    /// What is left of files that were deleted.
    Remains,
    /// The copy of the start of the volume cannot be used.
    NoCopy,
    /// The journal cannot be used. Nothing was waiting in it.
    Journal,
}

impl Problem {
    /// Nothing is missing because of it, and writing to the volume cannot destroy anything.
    pub fn is_harmless(self) -> bool {
        self >= Problem::Numbers
    }
}

/// How much there is of a problem.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// What is counted depends on the problem.
    pub count: u64,
    /// The first files or folders that are affected, as paths on the drive.
    pub names: Vec<String>,
    /// More about it for the log, without any names.
    pub notes: Vec<String>,
}

/// What a check has found out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub files: u64,
    pub folders: u64,
    pub problems: BTreeMap<Problem, Found>,
}

impl Report {
    pub fn is_fine(&self) -> bool {
        self.problems.is_empty()
    }

    /// Something is missing, or could get lost. Otherwise there are only small errors, or none at all.
    pub fn has_damage(&self) -> bool {
        self.problems.keys().any(|p| !p.is_harmless())
    }

    pub(crate) fn add(&mut self, problem: Problem, count: u64, note: impl FnOnce() -> String) {
        if count > 0 {
            let found = self.problems.entry(problem).or_default();
            found.count += count;
            if found.notes.len() < MOST_NOTES {
                found.notes.push(note());
            }
        }
    }

    /// Something about a list that could not be read or used.
    pub(crate) fn add_error(&mut self, e: &Error, what: &str) {
        let problem = if let Error::Io(_) = e { Problem::Unreadable } else { Problem::Broken };
        self.add(problem, 1, || format!("{what}: {e}"));
    }

    /// Not everything could be looked at. Whatever the reason was, this must never count as fine.
    pub(crate) fn is_incomplete(&mut self) {
        if !self.has_damage() {
            self.add(Problem::Broken, 1, || "something is missing for an unknown reason".into());
        }
    }

    pub(crate) fn name(&mut self, problem: Problem, names: impl IntoIterator<Item = String>) {
        if let Some(found) = self.problems.get_mut(&problem) {
            let mut names: Vec<String> = found.names.drain(..).chain(names).collect();
            names.sort_unstable();
            names.dedup();
            names.truncate(MOST_NAMES);
            found.names = names;
        }
    }

    /// Everything for the log, without any names.
    pub fn describe(&self) -> String {
        let mut out = format!("{} files, {} folders", self.files, self.folders);
        for (problem, found) in &self.problems {
            out += &format!("; {problem:?} {} ({})", found.count, found.notes.join(", "));
        }
        out
    }
}

/// Connects a check with whoever waits for it.
#[derive(Default)]
pub struct Progress {
    /// Bytes that were looked at, and all of them.
    done: AtomicU64,
    all: AtomicU64,
    searching: Searching,
}

impl Progress {
    /// How much is done, and how much there is. That is 0 as long as nobody knows it.
    pub fn now(&self) -> (u64, u64) {
        let all = self.all.load(Ordering::Relaxed);
        (self.done.load(Ordering::Relaxed).min(all), all)
    }
    /// Nobody wants to know the result any more.
    pub fn stop(&self) {
        self.searching.stop();
    }
    pub fn is_stopped(&self) -> bool {
        self.searching.is_stopped()
    }
    pub(crate) fn begin(&self, all: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.all.store(all, Ordering::Relaxed);
    }
    pub(crate) fn add(&self, done: u64) {
        self.done.fetch_add(done, Ordering::Relaxed);
    }
    pub(crate) fn searching(&self) -> &Searching {
        &self.searching
    }
}

/// Why there is no result.
#[derive(Debug)]
pub enum Ended {
    Stopped,
    /// Too much was written to the volume meanwhile.
    Disturbed,
    /// The disk does not answer any more.
    Failed(Error),
}

/// A check that can begin. It does not need the open volume any more.
pub struct Check(pub(crate) Kind);

pub(crate) enum Kind {
    Hfs(Still),
    Apfs(Box<View>),
    Old(Still),
}

impl Check {
    pub fn run(self, progress: &Progress) -> std::result::Result<Report, Ended> {
        let (result, is_disturbed) = match self.0 {
            Kind::Hfs(still) => {
                let still = Arc::new(still);
                (hfs::check(still.clone(), progress), still.is_lost())
            }
            Kind::Apfs(view) => {
                let result = view.check(progress);
                (result, view.is_lost())
            }
            Kind::Old(still) => (old_hfs::check(Arc::new(still)), false),
        };
        match result {
            _ if progress.is_stopped() => Err(Ended::Stopped),
            _ if is_disturbed => Err(Ended::Disturbed),
            r => r.map_err(Ended::Failed),
        }
    }
}

/// Finds out whether two lists have the same in them without keeping any of it, because there can be millions of entries. Each
/// one is a number for the thing that it is about, and one for everything else that it says.
#[derive(Clone, Copy, Default)]
pub(crate) struct Sum(u64);

impl Sum {
    pub fn add(&mut self, thing: u64, says: u64, is_in_first: bool) {
        // Spread over all bits, two sums are practically never the same by chance.
        let mix = |mut n: u64| {
            for factor in [0xFF51_AFD7_ED55_8CCD, 0xC4CE_B9FE_1A85_EC53] {
                n = (n ^ n >> 33).wrapping_mul(factor);
            }
            n ^ n >> 33
        };
        let n = mix(mix(thing.wrapping_add(0x9E37_79B9_7F4A_7C15)) ^ says);
        self.0 = if is_in_first { self.0.wrapping_add(n) } else { self.0.wrapping_sub(n) };
    }

    pub fn is_same(&self) -> bool {
        self.0 == 0
    }
}

/// Finds out for many things whether two numbers are the same, without keeping those that are. One comes from what counts
/// them, and the other one from finding them one by one.
pub(crate) struct Balance<K>(HashMap<K, i64>);

impl<K> Default for Balance<K> {
    fn default() -> Self {
        Balance(HashMap::new())
    }
}

impl<K: Copy + Eq + Hash + Ord> Balance<K> {
    pub fn add(&mut self, key: K, n: i64) {
        if n == 0 {
            return;
        }
        let sum = self.0.entry(key).or_default();
        *sum += n;
        if *sum == 0 {
            self.0.remove(&key);
        }
    }

    /// Everything that is not the same, and by how much, in the order of the keys.
    pub fn rest(self) -> Vec<(K, i64)> {
        let mut all: Vec<(K, i64)> = self.0.into_iter().collect();
        all.sort_unstable();
        all
    }
}

/// Folders that are only in each other, so that no way leads to them. `all` has every folder with the one it is in.
pub(crate) fn circles<K: Copy + Ord>(mut all: Vec<(K, K)>, top: K) -> Vec<K> {
    #[derive(Clone, Copy, PartialEq)]
    enum Way {
        Unknown,
        /// Somebody is just following it.
        Open,
        Good,
        Bad,
    }
    all.sort_unstable();
    let find = |id: K| all.binary_search_by_key(&id, |f| f.0).ok();
    let mut ways = vec![Way::Unknown; all.len()];
    let mut path = Vec::new();
    for start in 0..all.len() {
        let mut at = Some(start);
        let end = loop {
            match at {
                // Something else is wrong if it does not exist.
                None => break Way::Good,
                Some(i) if all[i].0 == top => break Way::Good,
                Some(i) if ways[i] == Way::Unknown => {
                    ways[i] = Way::Open;
                    path.push(i);
                    at = find(all[i].1);
                }
                Some(i) if ways[i] == Way::Open => break Way::Bad,
                Some(i) => break ways[i],
            }
        };
        path.drain(..).for_each(|i| ways[i] = end);
    }
    all.iter().zip(&ways).filter(|(_, w)| **w == Way::Bad).map(|(f, _)| f.0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_differs_is_left() {
        let mut b = Balance::default();
        for (key, n) in [(5, 3), (7, 1), (5, -1), (5, -2), (9, 0), (7, 1), (1, -4), (2, 1), (2, -1)] {
            b.add(key, n);
        }
        assert_eq!(b.rest(), [(1, -4), (7, 2)]);
    }

    #[test]
    fn sums_of_two_lists() {
        let sum = |first: &[(u64, u64)], second: &[(u64, u64)]| {
            let mut s = Sum::default();
            first.iter().for_each(|&(thing, says)| s.add(thing, says, true));
            second.iter().for_each(|&(thing, says)| s.add(thing, says, false));
            s.is_same()
        };
        assert!(sum(&[], &[]) && sum(&[(1, 7), (2, 8), (3, 8)], &[(3, 8), (1, 7), (2, 8)]));
        // Something is missing, is there twice, is different, or belongs to another thing.
        assert!(!sum(&[(1, 7), (2, 8)], &[(1, 7)]) && !sum(&[(1, 7)], &[(1, 7), (1, 7)]) && !sum(&[(0, 0)], &[]));
        assert!(!sum(&[(1, 7), (2, 8)], &[(1, 8), (2, 7)]) && !sum(&[(1, 7), (2, 8)], &[(1, 7), (2, 9)]));
    }

    #[test]
    fn folders_in_each_other() {
        // 2 is the top folder. 30 and 31 are in each other, and 32 and 33 below them. 41 is in one that does not exist, and 50 in itself.
        let all = vec![(2, 1), (10, 2), (11, 10), (12, 11), (30, 31), (31, 30), (32, 31), (33, 32), (41, 40), (50, 50), (13, 10)];
        assert_eq!(circles(all, 2), [30, 31, 32, 33, 50]);
        assert_eq!(circles(vec![(2, 2), (3, 2)], 2), []);
        // Very deep folders must not need more memory than there is.
        assert_eq!(circles((3..300_000).map(|i| (i, i - 1)).collect(), 2), []);
    }

    #[test]
    fn a_report_keeps_the_most_important() {
        let mut r = Report::default();
        r.name(Problem::Lost, ["nobody".into()]);
        r.add(Problem::Lost, 0, || unreachable!());
        assert!(r.is_fine() && !r.has_damage());
        r.add(Problem::Wasted, 4096, || "one".into());
        assert!(!r.is_fine() && !r.has_damage());
        (0..20).for_each(|i| r.add(Problem::Lost, 2, || format!("note {i}")));
        r.name(Problem::Lost, ["\\b".into(), "\\a".into()]);
        r.name(Problem::Lost, ["\\a".into(), "\\c".into()]);
        assert!(r.has_damage() && r.problems.keys().next() == Some(&Problem::Lost));
        let found = &r.problems[&Problem::Lost];
        assert_eq!((found.count, found.notes.len()), (40, MOST_NOTES));
        assert_eq!(found.names, ["\\a", "\\b", "\\c"]);
        r.name(Problem::Lost, (0..2 * MOST_NAMES).map(|i| i.to_string()));
        assert_eq!(r.problems[&Problem::Lost].names.len(), MOST_NAMES);
        assert!(!r.describe().contains('\\'), "names do not belong into the log");
    }
}
