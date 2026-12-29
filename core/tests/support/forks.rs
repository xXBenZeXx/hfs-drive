//! Resource forks for tests. HFS Drive never writes any, so they get onto a volume by hand here.

use super::*;
use hfsplus::btree::ForkMap;
use hfsplus::format::{ForkKind, ID_ROOT};
use hfsplus::unicode::decompose;

/// What macOS always has in front of a resource fork.
pub const BEFORE_FORK: usize = 3810;

/// The size of the file for a resource fork of this size.
pub fn size_with(fork: usize) -> u64 {
    (BEFORE_FORK + fork) as u64
}

/// What is between the notes of the Finder and the resource fork: an empty list of attributes, and a mark in the space for them.
pub fn behind_the_notes() -> Vec<u8> {
    let list = [&b"\0\0ATTR\0\0\0\0"[..], &[0, 0, 0x0E, 0xE2, 0, 0, 0, 120], &[0; 20], b"HFS Drive"].concat();
    [&list[..], &vec![0; BEFORE_FORK - 82 - list.len()]].concat()
}

/// Takes the file for a resource fork apart, without the help of the program: the notes of the Finder and the fork.
pub fn apart(double: &[u8]) -> (&[u8], &[u8]) {
    let number = |at: usize, len: usize| double[at..at + len].iter().fold(0, |n, b| n << 8 | usize::from(*b));
    assert_eq!((number(0, 4), number(4, 4), number(24, 2)), (0x51607, 0x20000, 2), "two parts of a file with version 2");
    let part = |at: usize| (number(at, 4), &double[number(at + 4, 4)..][..number(at + 8, 4)]);
    let ((notes, finder), (resources, fork)) = (part(26), part(38));
    assert_eq!((notes, resources, double.len()), (9, 2, BEFORE_FORK + fork.len()));
    let (finder, rest) = finder.split_at(32);
    assert!(rest == behind_the_notes(), "not like macOS");
    (finder, fork)
}

/// A file with a resource fork: its path, the type of the file with the program it belongs to, and the fork.
pub type WithFork<'a> = (&'a str, &'a [u8; 8], &'a [u8]);

/// Gives files on an HFS+ volume resource forks. They grow in turns, by so many blocks at once, so that they lie on the
/// disk in many pieces.
pub fn with_forks(image: Vec<u8>, step: u32, files: &[WithFork]) -> Vec<u8> {
    let dev = MemDevice::new(image);
    let mut vol = Volume::open(dev.clone(), true).unwrap();
    let bs = vol.block_size();
    let mut id = |path: &str| {
        path.split('\\').filter(|p| !p.is_empty()).fold(ID_ROOT, |folder, name| {
            vol.find(folder, &decompose(&w(name))).unwrap().unwrap_or_else(|| panic!("{path}")).rec.id()
        })
    };
    let ids: Vec<u32> = files.iter().map(|f| id(f.0)).collect();
    let mut maps = vec![ForkMap::default(); files.len()];
    let mut blocks = 0;
    while files.iter().zip(&maps).any(|(f, m)| (f.2.len() as u64) > u64::from(m.blocks) * u64::from(bs)) {
        blocks += step;
        for ((f, map), &id) in files.iter().zip(&mut maps).zip(&ids) {
            vol.resize(id, ForkKind::Resource, map, blocks.min(f.2.len().div_ceil(bs as usize) as u32)).unwrap();
        }
    }
    for ((f, map), &id) in files.iter().zip(&mut maps).zip(&ids) {
        let half = |at: usize| u32::from_be_bytes(f.1[at..at + 4].try_into().unwrap());
        map.size = f.2.len() as u64;
        vol.edit(id, |r| {
            r.set_fork(ForkKind::Resource, &map.to_fork_data());
            r.set_finder_type(half(0), half(4));
        })
        .unwrap();
    }
    vol.close_cleanly().unwrap();
    for (f, map) in files.iter().zip(&maps) {
        let mut rest = f.2;
        for (at, len) in map.locate(bs, 0, map.size).unwrap() {
            let (part, more) = rest.split_at(len as usize);
            dev.write_at(at, part).unwrap();
            rest = more;
        }
    }
    dev.snapshot()
}
