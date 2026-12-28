//! How the resource forks of files get from a Mac drive to the copies of them.
//!
//! Programs on Windows do not know such a second part of a file, so drives do not show it. Whoever copies a whole drive
//! has to ask for it, with requests that only HFS Drive understands. The answer is a file as macOS makes it on drives that
//! have no place for resource forks, see [`AppleDouble`].

use crate::win;
use hfsplus::{Error, Result};
use hfsplus::any::{FileSystem, Handle};
use hfsplus::apple_double::AppleDouble;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_READ_DATA};
use windows_sys::Win32::System::IO::DeviceIoControl;

/// Windows passes on requests with such numbers without knowing what they mean, see CTL_CODE in its documentation.
const fn request(n: u32) -> u32 {
    const OURS: u32 = 0xC853;
    OURS << 16 | FILE_READ_DATA << 14 | (0x800 + n) << 2
}

/// For a folder: the files in it that have a resource fork, from this one on.
const LIST: u32 = request(0);
/// For a file: how large the file for its resource fork is, or 0 if it has none.
const SIZE: u32 = request(1);
/// The contents of that file from a position on.
const READ: u32 = request(2);
/// For any file or folder: whether the drive already has such a list, 1 or 0. Nothing is read from the disk for this.
const HAS_LIST: u32 = request(3);

/// WinFsp does not allow longer answers.
const LONGEST: usize = 4096;
/// In front of every name in a list are the size and the length of the name.
const BEFORE_NAME: usize = 10;

// ---- on the side of the drive ----

/// What was found out for an open file or folder. It stays the same until it is closed.
#[derive(Default)]
pub struct Known {
    list: OnceLock<Vec<(Vec<u16>, Option<u64>)>>,
    fork: OnceLock<Option<AppleDouble>>,
}

/// Answers a request and returns the length of the answer. Nothing if it is an unknown request.
pub fn answer(fs: &FileSystem, h: &Handle, known: &Known, request: u32, input: &[u8], out: &mut [u8]) -> Result<Option<usize>> {
    let at = input.first_chunk().map_or(0, |b| u64::from_le_bytes(*b));
    if request == LIST {
        let list = match known.list.get() {
            Some(l) => l,
            None => {
                let l = fs.resource_forks(h)?;
                known.list.get_or_init(|| l)
            }
        };
        let mut done = 0;
        for (name, size) in list.iter().skip(usize::try_from(at).unwrap_or(usize::MAX)) {
            let name: Vec<u8> = name.iter().flat_map(|c| c.to_le_bytes()).collect();
            // Without a size, it cannot be read. That turns out as soon as somebody tries.
            let entry = [&size.unwrap_or(0).to_le_bytes()[..], &(name.len() as u16).to_le_bytes(), &name].concat();
            match out.get_mut(done..done + entry.len()) {
                Some(place) => place.copy_from_slice(&entry),
                // An empty answer would mean that there are no more.
                None if done == 0 => return Err(Error::Unsupported("an answer without space for a name".into())),
                None => break,
            }
            done += entry.len();
        }
        return Ok(Some(done));
    }
    if request == HAS_LIST {
        let Some(out) = out.first_mut() else { return Ok(Some(0)) };
        *out = fs.lists_resource_forks().into();
        return Ok(Some(1));
    }
    if request != SIZE && request != READ {
        return Ok(None);
    }
    let fork = match known.fork.get() {
        Some(f) => f,
        None => {
            let f = fs.resource_fork(h)?;
            known.fork.get_or_init(|| f)
        }
    };
    Ok(Some(match fork {
        Some(f) if request == READ => f.read(at, out)?,
        None if request == READ => 0,
        fork => match out.first_chunk_mut() {
            Some(out) => {
                *out = fork.as_ref().map_or(0, AppleDouble::size).to_le_bytes();
                out.len()
            }
            None => 0,
        },
    }))
}

// ---- on the side of those who copy ----

fn ask(f: &File, request: u32, at: u64, out: &mut [u8]) -> io::Result<usize> {
    let (input, mut n) = (at.to_le_bytes(), 0);
    let (from, to) = (input.as_ptr().cast(), out.as_mut_ptr().cast());
    win::ok(unsafe { DeviceIoControl(f.as_raw_handle(), request, from, input.len() as u32, to, out.len() as u32, &mut n, null_mut()) })?;
    Ok(n as usize)
}

fn open_folder(folder: &Path) -> io::Result<File> {
    OpenOptions::new().access_mode(FILE_LIST_DIRECTORY).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(folder)
}

/// What a drive knows about resource forks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Forks {
    /// Nothing, because it does not come from HFS Drive.
    Unknown,
    /// The list of files says which of them have one, so it does no harm to ask.
    Listed,
    /// More has to be read from the disk for that. This can be too much for a drive that is failing.
    Elsewhere,
}

pub fn what_is_known(folder: &Path) -> io::Result<Forks> {
    let mut has_list = [0];
    match ask(&open_folder(folder)?, HAS_LIST, 0, &mut has_list).map_err(|e| (e.raw_os_error().map(|c| c as u32), e)) {
        Ok(_) => Ok(if has_list == [1] { Forks::Listed } else { Forks::Elsewhere }),
        // Others do not know what the question means.
        Err((Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED), _)) => Ok(Forks::Unknown),
        Err((_, e)) => Err(e),
    }
}

/// The names of all files in a folder that have a resource fork, and how large the files for them are. 0 stands for one
/// that cannot be read, or nobody knows whether there is one.
pub fn list(folder: &Path) -> io::Result<Vec<(Vec<u16>, u64)>> {
    let f = open_folder(folder)?;
    let (mut all, mut part) = (Vec::new(), [0; LONGEST]);
    loop {
        let n = ask(&f, LIST, all.len() as u64, &mut part)?;
        let (mut rest, before) = (&part[..n], all.len());
        while let Some((head, more)) = rest.split_first_chunk::<BEFORE_NAME>() {
            let (size, len) = head.split_at(8);
            let size = u64::from_le_bytes(size.try_into().expect("8 bytes"));
            let len = usize::from(u16::from_le_bytes(len.try_into().expect("2 bytes")));
            let Some((name, more)) = more.split_at_checked(len) else { break };
            let name = name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            all.push((name, size));
            rest = more;
        }
        if all.len() == before {
            return Ok(all);
        }
    }
}

/// The size of the file for the resource fork of an open file, or 0 if it has none.
pub fn size(f: &File) -> io::Result<u64> {
    let mut size = [0; 8];
    ask(f, SIZE, 0, &mut size)?;
    Ok(u64::from_le_bytes(size))
}

/// Reads from that file, and fills the buffer as far as it goes.
pub fn read(f: &File, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let end = buf.len().min(done + LONGEST);
        match ask(f, READ, pos + done as u64, &mut buf[done..end])? {
            0 => break,
            n => done += n,
        }
    }
    Ok(done)
}
