//! A mounted volume. Translates between WinFsp and the file system.

use crate::forks;
use crate::mountmgr;
use crate::win::{self, chars, wide};
use crate::winfsp::{self, Api, DirInfo, FileInfo, Interface, OpenFileInfo, RawFileSystem, VolumeParams, flag, valid};
use hfsplus::Error;
use hfsplus::any::{FileSystem, Handle};
use hfsplus::format::windows_now;
use hfsplus::fs::{Basics, Entry, Info};
use hfsplus::volume::ReadOnly;
use std::cell::UnsafeCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, MutexGuard};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Storage::FileSystem::*;

type Fs = *mut RawFileSystem;
type Ctx = *mut c_void;

/// Everybody may do everything, as on any other removable drive. The owners and permissions
/// stored on the drive belong to accounts on the Mac and mean nothing here.
const SECURITY: &str = "O:BAG:BAD:P(A;;FA;;;WD)";
const FILE_DIRECTORY_FILE: u32 = 1;
/// So many different problems with files are written into the log for every drive.
const MOST_NOTES: usize = 50;
const CHANGES_CONTENT: u32 = FILE_WRITE_DATA | FILE_APPEND_DATA;
const USES_CONTENT: u32 = FILE_READ_DATA | FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_EXECUTE;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A new date for a file, if Windows gives one.
fn new_date(windows: u64) -> Option<u64> {
    // Zero and -1 both mean "leave it alone".
    (windows != 0 && windows <= i64::MAX as u64).then_some(windows)
}

/// Why an operation did not work.
enum Status {
    /// A Windows error code.
    Code(NTSTATUS),
    Failed(Error),
}

impl From<Error> for Status {
    fn from(e: Error) -> Self {
        Status::Failed(e)
    }
}

impl Status {
    fn code(&self) -> NTSTATUS {
        let e = match self {
            Status::Code(c) => return *c,
            Status::Failed(e) => e,
        };
        match e {
            Error::Io(e) => match e.raw_os_error().map(|c| c as u32) {
                Some(ERROR_DEVICE_NOT_CONNECTED | ERROR_NO_SUCH_DEVICE | ERROR_DEV_NOT_EXIST | ERROR_DEVICE_REMOVED) => {
                    STATUS_NO_SUCH_DEVICE
                }
                // The same for the drive or the NAS with an image.
                Some(
                    ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_FILE_INVALID | ERROR_BAD_NETPATH | ERROR_BAD_NET_NAME
                    | ERROR_NETNAME_DELETED | ERROR_UNEXP_NET_ERR | ERROR_NETWORK_UNREACHABLE | ERROR_HOST_UNREACHABLE,
                ) => STATUS_NO_SUCH_DEVICE,
                Some(ERROR_NOT_READY | ERROR_NO_MEDIA_IN_DRIVE) => STATUS_NO_MEDIA_IN_DEVICE,
                Some(ERROR_WRITE_PROTECT) => STATUS_MEDIA_WRITE_PROTECTED,
                Some(ERROR_CRC) => STATUS_CRC_ERROR,
                _ => STATUS_IO_DEVICE_ERROR,
            },
            Error::Corrupt(_) => STATUS_FILE_CORRUPT_ERROR,
            Error::Unsupported(_) => STATUS_NOT_SUPPORTED,
            Error::Encrypted | Error::WrongPassword | Error::HalfEncrypted => STATUS_FILE_ENCRYPTED,
            Error::OnlyInCloud => STATUS_FILE_IS_OFFLINE,
            Error::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
            Error::PathNotFound => STATUS_OBJECT_PATH_NOT_FOUND,
            Error::Exists => STATUS_OBJECT_NAME_COLLISION,
            Error::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
            Error::NoSpace => STATUS_DISK_FULL,
            Error::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
            Error::Denied(_) => STATUS_ACCESS_DENIED,
            Error::InvalidName => STATUS_OBJECT_NAME_INVALID,
            Error::NameTooLong => STATUS_NAME_TOO_LONG,
            Error::NotADirectory => STATUS_NOT_A_DIRECTORY,
            Error::IsADirectory => STATUS_FILE_IS_A_DIRECTORY,
        }
    }
}

type Outcome = Result<(), Status>;

/// Everything the callbacks need. Stays at the same address as long as the drive exists.
struct Shared {
    api: &'static Api,
    fs: FileSystem,
    security: Vec<u8>,
    /// Files that programs have open right now.
    in_use: AtomicUsize,
    /// The drive is about to be closed, so nobody can open files any more.
    is_locked: AtomicBool,
    /// Contents could not be written. Windows writes in the background, so the program they
    /// came from may never hear about it.
    lost_data: AtomicBool,
    /// WinFsp ended the drive on its own, for example because it was uninstalled.
    gone: AtomicBool,
    /// Something was read since the last look.
    used: AtomicBool,
    /// Problems with files that are already in the log.
    noted: Mutex<HashSet<String>>,
    /// Addresses of everything that is [`Open`].
    open: Mutex<HashSet<usize>>,
}

impl Shared {
    /// Writes a problem with a file into the log, unless it is a normal answer to a program. The
    /// name of the file is nobody's business. Programs try again and again, so once is enough.
    fn note(&self, e: &Error) {
        if !matches!(e, Error::Io(_) | Error::Corrupt(_) | Error::Unsupported(_)) {
            return;
        }
        let text = e.to_string();
        let mut noted = lock(&self.noted);
        if noted.len() < MOST_NOTES && noted.insert(text.clone()) {
            crate::log!("a file or folder could not be used: {text}");
        }
    }

    /// Something that a program has written does not get to the disk.
    fn has_lost(&self, e: &Error) {
        if !self.lost_data.swap(true, Ordering::Relaxed) {
            crate::log!("writing contents failed: {e}");
        }
    }

    /// Somebody wants to get to the contents of a file. That is not possible any more while the drive is being closed: what a program
    /// writes stays in the memory of Windows at first, and if it gets lost there, the program does not hear about it.
    fn claim(&self, options: u32, access: u32) -> Result<Option<Claim<'_>>, Status> {
        if access & USES_CONTENT == 0 || options & FILE_DIRECTORY_FILE != 0 {
            return Ok(None);
        }
        // First the number, then the question. Whoever closes the drive does it the other way round, so one of the two sees the other.
        self.in_use.fetch_add(1, Ordering::SeqCst);
        let claim = Claim(self);
        if self.is_locked.load(Ordering::SeqCst) { Err(Status::Code(STATUS_DEVICE_NOT_READY)) } else { Ok(Some(claim)) }
    }
}

/// Counted in [`Shared::in_use`] until it is dropped.
struct Claim<'a>(&'a Shared);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.in_use.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An open file or folder, as WinFsp hands it back to every callback.
struct Open {
    handle: Handle,
    /// Contents of a folder while a program reads them. Managed by WinFsp.
    listing: UnsafeCell<*mut c_void>,
    /// Something is missing in it.
    has_gaps: AtomicBool,
    forks: forks::Known,
    /// Counted in `Shared::in_use`.
    counted: AtomicBool,
}

/// Runs a callback. An unexpected error in it must not take down the whole program, and
/// nothing may be written afterwards.
fn guard(fs: Fs, f: impl FnOnce(&Shared) -> Outcome) -> NTSTATUS {
    let shared = unsafe { &*(*fs).user_context.cast::<Shared>() };
    match catch_unwind(AssertUnwindSafe(|| f(shared))) {
        Ok(Ok(())) => STATUS_SUCCESS,
        Ok(Err(status)) => {
            if let Status::Failed(e) = &status {
                shared.note(e);
            }
            status.code()
        }
        Err(_) => {
            let _ = catch_unwind(AssertUnwindSafe(|| shared.fs.give_up()));
            STATUS_INTERNAL_ERROR
        }
    }
}

unsafe fn opened<'a>(ctx: Ctx) -> &'a Open {
    unsafe { &*ctx.cast::<Open>() }
}

fn attributes(i: &Info) -> u32 {
    let mut a = 0;
    if i.folder {
        a |= FILE_ATTRIBUTE_DIRECTORY;
    }
    if i.hidden {
        a |= FILE_ATTRIBUTE_HIDDEN;
    }
    if i.read_only {
        a |= FILE_ATTRIBUTE_READONLY;
    }
    if i.offline {
        a |= FILE_ATTRIBUTE_OFFLINE;
    }
    if a == 0 { FILE_ATTRIBUTE_NORMAL } else { a }
}

fn file_info(i: &Info) -> FileInfo {
    FileInfo {
        attributes: attributes(i),
        reparse_tag: 0,
        allocation_size: i.allocated,
        file_size: i.size,
        creation_time: i.created,
        last_access_time: i.accessed,
        last_write_time: i.modified,
        change_time: i.changed,
        index_number: i.id,
        hard_links: 0,
        ea_size: 0,
    }
}

unsafe fn put_info(out: *mut FileInfo, i: &Info) {
    if !out.is_null() {
        unsafe { out.write(file_info(i)) };
    }
}

unsafe fn put_volume(s: &Shared, out: *mut winfsp::VolumeInfo) -> Outcome {
    let v = s.fs.volume_info()?;
    let mut len = v.label.len().min(32);
    // Never cut a character in half.
    if len < v.label.len() && (0xD800..0xDC00).contains(&v.label[len - 1]) {
        len -= 1;
    }
    let mut label = [0; 32];
    label[..len].copy_from_slice(&v.label[..len]);
    unsafe { out.write(winfsp::VolumeInfo { total_size: v.total, free_size: v.free, label_length: len as u16 * 2, label }) };
    Ok(())
}

unsafe fn put_security(s: &Shared, out: *mut c_void, size: *mut usize) -> Outcome {
    if size.is_null() {
        return Ok(());
    }
    unsafe {
        let room = size.replace(s.security.len());
        if room < s.security.len() {
            return Err(Status::Code(STATUS_BUFFER_OVERFLOW));
        }
        if !out.is_null() {
            std::ptr::copy_nonoverlapping(s.security.as_ptr(), out.cast(), s.security.len());
        }
    }
    Ok(())
}

/// Space for a directory entry with the longest possible name.
type DirInfoBuf = [u64; (size_of::<DirInfo>() + 256 * 2) / 8];

unsafe fn put_entry(out: *mut DirInfo, info: &Info, name: &[u16]) {
    let name = &name[..name.len().min(255)];
    unsafe {
        out.write(DirInfo {
            size: (size_of::<DirInfo>() + name.len() * 2) as u16,
            info: file_info(info),
            padding: [0; 3],
        });
        std::ptr::copy_nonoverlapping(name.as_ptr(), out.add(1).cast::<u16>(), name.len());
    }
}

unsafe extern "system" fn get_volume_info(fs: Fs, out: *mut winfsp::VolumeInfo) -> NTSTATUS {
    guard(fs, |s| unsafe { put_volume(s, out) })
}

unsafe extern "system" fn set_volume_label(fs: Fs, label: *const u16, out: *mut winfsp::VolumeInfo) -> NTSTATUS {
    guard(fs, |s| unsafe {
        s.fs.set_label(chars(label))?;
        put_volume(s, out)
    })
}

unsafe extern "system" fn get_security_by_name(
    fs: Fs,
    name: *const u16,
    attr: *mut u32,
    security: *mut c_void,
    size: *mut usize,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let info = s.fs.lookup(chars(name))?;
        if !attr.is_null() {
            *attr = attributes(&info);
        }
        put_security(s, security, size)
    })
}

/// Hands a new handle over to WinFsp. `name` is the path the program used.
unsafe fn finish_open(
    s: &Shared,
    h: Handle,
    info: &Info,
    name: &[u16],
    claim: Option<Claim>,
    ctx: *mut Ctx,
    out: *mut OpenFileInfo,
) {
    unsafe {
        (*out).info = file_info(info);
        let path = h.path();
        let same = win::same_name(name, path);
        let room = usize::from((*out).normalized_name_size) / 2;
        // WinFsp only accepts a name that differs in case.
        if same && !(*out).normalized_name.is_null() && path.len() <= room {
            std::ptr::copy_nonoverlapping(path.as_ptr(), (*out).normalized_name, path.len());
            (*out).normalized_name_size = path.len() as u16 * 2;
        }
        if (h.is_linked() || !same) && s.fs.is_open_for_writing() {
            // The same contents can change under a different name, so Windows must not cache them.
            const DISABLE_CACHE_AT: usize = 124;
            let context = (s.api.operation_context)();
            if !context.is_null() {
                *(*context).response.cast::<u8>().add(DISABLE_CACHE_AT).cast::<u32>() |= 1;
            }
        }
        let claim = claim.filter(|_| !info.folder);
        let counted = claim.is_some();
        // From now on, `Open` takes care of it.
        std::mem::forget(claim);
        let (listing, has_gaps) = (UnsafeCell::new(null_mut()), AtomicBool::new(false));
        let open = Open { handle: h, listing, has_gaps, forks: Default::default(), counted: AtomicBool::new(counted) };
        *ctx = Box::into_raw(Box::new(open)).cast();
        lock(&s.open).insert(*ctx as usize);
    }
}

unsafe extern "system" fn create(
    fs: Fs,
    name: *const u16,
    options: u32,
    access: u32,
    attr: u32,
    _security: *mut c_void,
    _allocation: u64,
    ctx: *mut Ctx,
    out: *mut OpenFileInfo,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let name = chars(name);
        if is_unwanted(name) {
            return Err(Status::Code(STATUS_ACCESS_DENIED));
        }
        let basics = Basics {
            hidden: Some(attr & FILE_ATTRIBUTE_HIDDEN != 0),
            read_only: Some(attr & FILE_ATTRIBUTE_READONLY != 0),
            ..Basics::default()
        };
        let claim = s.claim(options, access)?;
        let (h, info) = s.fs.create(name, options & FILE_DIRECTORY_FILE != 0, &basics)?;
        finish_open(s, h, &info, name, claim, ctx, out);
        Ok(())
    })
}

/// Folders Windows likes to put on every drive. They mean nothing to a Mac and would only
/// be in the way there.
fn is_unwanted(path: &[u16]) -> bool {
    let name = String::from_utf16_lossy(path);
    let name = name.trim_matches('\\');
    ["System Volume Information", "$RECYCLE.BIN"].iter().any(|n| n.eq_ignore_ascii_case(name))
}

unsafe extern "system" fn open(
    fs: Fs,
    name: *const u16,
    options: u32,
    access: u32,
    ctx: *mut Ctx,
    out: *mut OpenFileInfo,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let (name, claim) = (chars(name), s.claim(options, access)?);
        let (h, info) = s.fs.open(name)?;
        if !info.folder && access & CHANGES_CONTENT != 0 && s.fs.read_only().is_some() {
            s.fs.close(h)?;
            return Err(Error::ReadOnly.into());
        }
        finish_open(s, h, &info, name, claim, ctx, out);
        Ok(())
    })
}

unsafe extern "system" fn overwrite(
    fs: Fs,
    ctx: Ctx,
    attr: u32,
    replace: u8,
    _allocation: u64,
    out: *mut FileInfo,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let on = |bit: u32| (replace != 0 || attr & bit != 0).then_some(attr & bit != 0);
        let basics = Basics {
            hidden: on(FILE_ATTRIBUTE_HIDDEN),
            read_only: on(FILE_ATTRIBUTE_READONLY),
            ..Basics::default()
        };
        put_info(out, &s.fs.overwrite(&opened(ctx).handle, &basics)?);
        Ok(())
    })
}

unsafe extern "system" fn cleanup(fs: Fs, ctx: Ctx, name: *const u16, flags: u32) {
    use winfsp::cleanup::*;
    guard(fs, |s| unsafe {
        let o = opened(ctx);
        let _claim = o.counted.swap(false, Ordering::Relaxed).then(|| Claim(s));
        if flags & DELETE != 0 {
            s.fs.delete(chars(name))?;
        } else if flags & (SET_LAST_WRITE_TIME | SET_CHANGE_TIME) != 0 {
            let now = |bit| (flags & bit != 0).then(windows_now);
            let basics = Basics {
                modified: now(SET_LAST_WRITE_TIME),
                changed: now(SET_CHANGE_TIME),
                accessed: now(SET_LAST_ACCESS_TIME),
                ..Basics::default()
            };
            s.fs.set_basics(&o.handle, &basics)?;
        }
        Ok(())
    });
}

unsafe extern "system" fn close(fs: Fs, ctx: Ctx) {
    guard(fs, |s| unsafe {
        lock(&s.open).remove(&(ctx as usize));
        let mut o = Box::from_raw(ctx.cast::<Open>());
        let _claim = o.counted.swap(false, Ordering::Relaxed).then(|| Claim(s));
        (s.api.delete_dir_buffer)(o.listing.get_mut());
        // Nobody else hears about it if the end of a file could not be written.
        s.fs.close(o.handle).inspect_err(|e| s.has_lost(e))?;
        Ok(())
    });
}

unsafe extern "system" fn read(fs: Fs, ctx: Ctx, buf: *mut u8, off: u64, len: u32, done: *mut u32) -> NTSTATUS {
    guard(fs, |s| unsafe {
        s.used.store(true, Ordering::Relaxed);
        let buf = std::slice::from_raw_parts_mut(buf, len as usize);
        let n = s.fs.read(&opened(ctx).handle, off, buf)?;
        *done = n as u32;
        if n == 0 && len > 0 { Err(Status::Code(STATUS_END_OF_FILE)) } else { Ok(()) }
    })
}

unsafe extern "system" fn write(
    fs: Fs,
    ctx: Ctx,
    buf: *const u8,
    off: u64,
    len: u32,
    at_end: u8,
    constrained: u8,
    done: *mut u32,
    out: *mut FileInfo,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let data = std::slice::from_raw_parts(buf, len as usize);
        let off = (at_end == 0).then_some(off);
        let result = s.fs.write(&opened(ctx).handle, off, data, constrained != 0);
        // This is what Windows had in its memory, so the program was already told that everything is fine.
        if let Err(e) = &result
            && (constrained != 0 || matches!(e, Error::Io(_)))
        {
            s.has_lost(e);
        }
        let (n, info) = result?;
        *done = n as u32;
        put_info(out, &info);
        Ok(())
    })
}

unsafe extern "system" fn flush(fs: Fs, ctx: Ctx, out: *mut FileInfo) -> NTSTATUS {
    guard(fs, |s| unsafe {
        if ctx.is_null() {
            return Ok(s.fs.flush(None)?);
        }
        let o = opened(ctx);
        s.fs.flush(Some(&o.handle))?;
        put_info(out, &s.fs.info(&o.handle));
        Ok(())
    })
}

unsafe extern "system" fn get_file_info(fs: Fs, ctx: Ctx, out: *mut FileInfo) -> NTSTATUS {
    guard(fs, |s| unsafe {
        put_info(out, &s.fs.info(&opened(ctx).handle));
        Ok(())
    })
}

unsafe extern "system" fn set_basic_info(
    fs: Fs,
    ctx: Ctx,
    attr: u32,
    created: u64,
    accessed: u64,
    modified: u64,
    changed: u64,
    out: *mut FileInfo,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let on = |bit: u32| (attr != INVALID_FILE_ATTRIBUTES).then_some(attr & bit != 0);
        let basics = Basics {
            hidden: on(FILE_ATTRIBUTE_HIDDEN),
            read_only: on(FILE_ATTRIBUTE_READONLY),
            created: new_date(created),
            modified: new_date(modified),
            changed: new_date(changed),
            accessed: new_date(accessed),
        };
        put_info(out, &s.fs.set_basics(&opened(ctx).handle, &basics)?);
        Ok(())
    })
}

unsafe extern "system" fn set_file_size(fs: Fs, ctx: Ctx, size: u64, allocation: u8, out: *mut FileInfo) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let h = &opened(ctx).handle;
        let info = if allocation != 0 { s.fs.set_allocation(h, size)? } else { s.fs.set_size(h, size)? };
        put_info(out, &info);
        Ok(())
    })
}

unsafe extern "system" fn can_delete(fs: Fs, _ctx: Ctx, name: *const u16) -> NTSTATUS {
    guard(fs, |s| unsafe { Ok(s.fs.can_delete(chars(name))?) })
}

unsafe extern "system" fn rename(fs: Fs, _ctx: Ctx, old: *const u16, new: *const u16, replace: u8) -> NTSTATUS {
    guard(fs, |s| unsafe { Ok(s.fs.rename(chars(old), chars(new), replace != 0)?) })
}

unsafe extern "system" fn get_security(fs: Fs, _ctx: Ctx, out: *mut c_void, size: *mut usize) -> NTSTATUS {
    guard(fs, |s| unsafe { put_security(s, out, size) })
}

/// Everything in a folder, including the entries for the folder itself and the one above.
fn listing(s: &Shared, o: &Open) -> Result<Vec<Entry>, Error> {
    s.used.store(true, Ordering::Relaxed);
    let all = s.fs.list(&o.handle)?;
    o.has_gaps.store(!all.is_whole, Ordering::Relaxed);
    let mut list = all.entries;
    if o.handle.path().len() > 1 {
        let dots = |n: usize| vec![u16::from(b'.'); n];
        let own = s.fs.info(&o.handle);
        // If the folder above is damaged, that must not hide what is in this one.
        let above = s.fs.parent_info(&o.handle).unwrap_or_else(|_| own.clone());
        list.extend([Entry { name: dots(1), info: own }, Entry { name: dots(2), info: above }]);
    }
    Ok(list)
}

/// The length of a part of a folder without the mark that says that there is nothing more.
unsafe fn without_end(list: *const c_void, len: u32) -> u32 {
    let mut at = 0;
    while at + size_of::<u16>() <= len as usize {
        let size = unsafe { list.cast::<u8>().add(at).cast::<u16>().read_unaligned() };
        if size == 0 {
            return at as u32;
        }
        // Every entry begins at a multiple of 8.
        at += usize::from(size).next_multiple_of(8);
    }
    len
}

unsafe extern "system" fn read_directory(
    fs: Fs,
    ctx: Ctx,
    _pattern: *const u16,
    marker: *const u16,
    buf: *mut c_void,
    len: u32,
    done: *mut u32,
) -> NTSTATUS {
    /// The buffer has to be released again, whatever happens.
    struct Release(&'static Api, *mut *mut c_void);
    impl Drop for Release {
        fn drop(&mut self) {
            unsafe { (self.0.release_dir_buffer)(self.1) };
        }
    }
    guard(fs, |s| unsafe {
        let o = opened(ctx);
        let mut status = STATUS_SUCCESS;
        if (s.api.acquire_dir_buffer)(o.listing.get(), u8::from(marker.is_null()), &mut status) != 0 {
            let _release = Release(s.api, o.listing.get());
            let mut space: DirInfoBuf = [0; _];
            let entry = space.as_mut_ptr().cast::<DirInfo>();
            for e in listing(s, o)? {
                put_entry(entry, &e.info, &e.name);
                if (s.api.fill_dir_buffer)(o.listing.get(), entry, &mut status) == 0 {
                    break;
                }
            }
        }
        if status < 0 {
            return Err(Status::Code(status));
        }
        (s.api.read_dir_buffer)(o.listing.get(), marker, buf, len, done);
        if o.has_gaps.load(Ordering::Relaxed) {
            // Programs get everything that is there, and then an error instead of the end. So a copy cannot look
            // complete by mistake.
            *done = without_end(buf, *done);
            if *done == 0 {
                return Err(Status::Code(STATUS_FILE_CORRUPT_ERROR));
            }
        }
        Ok(())
    })
}

unsafe extern "system" fn get_dir_info_by_name(fs: Fs, ctx: Ctx, name: *const u16, out: *mut DirInfo) -> NTSTATUS {
    guard(fs, |s| unsafe {
        let e = s.fs.entry(&opened(ctx).handle, chars(name))?;
        put_entry(out, &e.info, &e.name);
        Ok(())
    })
}

/// Requests that belong to no other function. Only HFS Drive itself sends some, see [`forks`].
unsafe extern "system" fn control(
    fs: Fs,
    ctx: Ctx,
    request: u32,
    input: *const u8,
    input_len: u32,
    out: *mut u8,
    len: u32,
    done: *mut u32,
) -> NTSTATUS {
    guard(fs, |s| unsafe {
        s.used.store(true, Ordering::Relaxed);
        let o = opened(ctx);
        let input = if input_len == 0 { &[] } else { std::slice::from_raw_parts(input, input_len as usize) };
        let out = if len == 0 { &mut [] } else { std::slice::from_raw_parts_mut(out, len as usize) };
        let n = forks::answer(&s.fs, &o.handle, &o.forks, request, input, out)?;
        *done = n.ok_or(Status::Code(STATUS_INVALID_DEVICE_REQUEST))? as u32;
        Ok(())
    })
}

unsafe extern "system" fn dispatcher_stopped(fs: Fs, normally: u8) {
    if normally == 0 {
        guard(fs, |s| {
            s.gone.store(true, Ordering::Relaxed);
            Ok(())
        });
    }
}

static INTERFACE: Interface = Interface {
    get_volume_info,
    set_volume_label,
    get_security_by_name,
    create,
    open,
    overwrite,
    cleanup,
    close,
    read,
    write,
    flush,
    get_file_info,
    set_basic_info,
    set_file_size,
    can_delete,
    rename,
    get_security,
    set_security: 0,
    read_directory,
    reparse_points: [0; 4],
    get_stream_info: 0,
    get_dir_info_by_name,
    control,
    set_delete: 0,
    create_ex: 0,
    overwrite_ex: 0,
    extended_attributes: [0; 2],
    obsolete: 0,
    dispatcher_stopped,
    reserved: [0; 31],
};

/// A volume with a drive letter.
pub struct Drive {
    shared: Box<Shared>,
    raw: Fs,
    letter: char,
    /// Dropping the sender ends the thread that writes changes to disk every few seconds.
    ticker: Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

unsafe impl Send for Drive {}
unsafe impl Sync for Drive {}

fn nt(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32))
}

fn everybody() -> io::Result<Vec<u8>> {
    unsafe {
        let (mut sd, mut size) = (null_mut(), 0);
        let text = wide(SECURITY);
        win::ok(ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, &mut sd, &mut size))?;
        let bytes = std::slice::from_raw_parts(sd.cast::<u8>(), size as usize).to_vec();
        LocalFree(sd);
        Ok(bytes)
    }
}

fn volume_params(fs: &FileSystem, sector: u32) -> VolumeParams {
    let sector = sector.clamp(512, 4096).min(fs.block_size().max(512));
    let writable = fs.read_only().is_none();
    let mut flags =
        flag::CASE_PRESERVED_NAMES | flag::UNICODE_ON_DISK | flag::PASS_FILE_NAME | flag::DEVICE_CONTROL | flag::CONTEXT_PER_HANDLE;
    if fs.is_case_sensitive() {
        flags |= flag::CASE_SENSITIVE_SEARCH;
    }
    // On removable drives, a finished copy has to be a finished copy.
    flags |= if writable { flag::FLUSH_AND_PURGE_ON_CLEANUP } else { flag::READ_ONLY_VOLUME };
    let mut name = [0; 16];
    for (to, from) in name.iter_mut().zip(fs.format().encode_utf16()) {
        *to = from;
    }
    VolumeParams {
        version: size_of::<VolumeParams>() as u16,
        sector_size: sector as u16,
        sectors_per_allocation_unit: (fs.block_size() / sector).clamp(1, 0xFFFF) as u16,
        max_component_length: 255,
        volume_creation_time: fs.created(),
        volume_serial_number: fs.serial(),
        transact_timeout: 0,
        irp_timeout: 0,
        irp_capacity: 0,
        // Nobody else changes the volume, so Windows may remember everything.
        file_info_timeout: u32::MAX,
        flags,
        prefix: [0; 192],
        file_system_name: name,
        valid: valid::VOLUME_INFO_TIMEOUT | valid::DIR_INFO_TIMEOUT,
        volume_info_timeout: 1000,
        dir_info_timeout: 10_000,
        security_timeout: 0,
        stream_info_timeout: 0,
        ea_timeout: 0,
        fsext_control_code: 0,
        reserved32: 0,
        reserved64: [0; 2],
    }
}

impl Drive {
    /// Gives a volume a drive letter. `sector` is the sector size of the disk. With
    /// `for_everyone`, all users and programs see the drive, which needs administrator rights.
    pub fn mount(fs: FileSystem, letter: char, sector: u32, for_everyone: bool) -> io::Result<Drive> {
        let mut drive = Drive::new(fs, sector)?;
        drive.assign(letter, for_everyone)?;
        Ok(drive)
    }

    /// The volume is ready, but nobody can see it before it has a drive letter.
    pub fn new(mut fs: FileSystem, sector: u32) -> io::Result<Drive> {
        let api = Api::get()?;
        fs.convert_local_dates(win::utc_of_local);
        let params = volume_params(&fs, sector);
        let shared = Box::new(Shared {
            api,
            fs,
            security: everybody()?,
            in_use: AtomicUsize::new(0),
            is_locked: AtomicBool::new(false),
            lost_data: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            used: AtomicBool::new(false),
            noted: Mutex::default(),
            open: Mutex::default(),
        });
        let mut raw = null_mut();
        unsafe {
            nt((api.create)(wide(winfsp::DISK_DEVICE).as_ptr(), &params, &INTERFACE, &mut raw))?;
            (*raw).user_context = (&raw const *shared).cast_mut().cast();
        }
        let mut drive = Drive { shared, raw, letter: '?', ticker: None };
        nt(unsafe { (api.start_dispatcher)(raw, 0) })?;
        drive.start_ticker()?;
        Ok(drive)
    }

    /// Fails if somebody else already uses the letter. Another one can be tried then.
    pub fn assign(&mut self, letter: char, for_everyone: bool) -> io::Result<()> {
        let assign = |place: String| nt(unsafe { (self.shared.api.set_mount_point)(self.raw, wide(place).as_ptr()) });
        if for_everyone {
            mountmgr::assign(|| assign(format!("\\\\.\\{letter}:")))?;
        } else {
            assign(format!("{letter}:"))?;
        }
        self.letter = letter;
        Ok(())
    }

    fn start_ticker(&mut self) -> io::Result<()> {
        struct Pointer(*const Shared);
        unsafe impl Send for Pointer {}
        let shared = Pointer(&raw const *self.shared);
        let (tx, rx) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new().name("drive".into()).spawn(move || {
            let shared = shared;
            // The thread ends before the drive is dropped.
            let shared = unsafe { &*shared.0 };
            while rx.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
                match catch_unwind(AssertUnwindSafe(|| shared.fs.tick())) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => crate::log!("writing back changes failed: {e}"),
                    Err(_) => shared.fs.give_up(),
                }
            }
        })?;
        self.ticker = Some((tx, thread));
        Ok(())
    }

    pub fn letter(&self) -> char {
        self.letter
    }

    pub fn fs(&self) -> &FileSystem {
        &self.shared.fs
    }

    pub fn read_only(&self) -> Option<ReadOnly> {
        self.shared.fs.read_only()
    }

    /// Number of files that programs have open right now.
    pub fn files_in_use(&self) -> usize {
        self.shared.in_use.load(Ordering::SeqCst)
    }

    /// From now on, no program can open a file any more. If one of them still has some, that is not possible, and nothing changes.
    pub fn lock(&self) -> bool {
        self.shared.is_locked.store(true, Ordering::SeqCst);
        let is_free = self.files_in_use() == 0;
        if !is_free {
            self.unlock();
        }
        is_free
    }

    pub fn unlock(&self) {
        self.shared.is_locked.store(false, Ordering::SeqCst);
    }

    /// Something was changed that is not safely on the disk yet.
    pub fn is_unfinished(&self) -> bool {
        self.shared.fs.is_unfinished()
    }

    /// Whether contents were lost since the last call.
    pub fn take_lost_data(&self) -> bool {
        self.shared.lost_data.swap(false, Ordering::Relaxed)
    }

    /// Whether something was read since the last call.
    pub fn take_used(&self) -> bool {
        self.shared.used.swap(false, Ordering::Relaxed)
    }

    /// The drive no longer works because WinFsp was stopped.
    pub fn is_gone(&self) -> bool {
        self.shared.gone.load(Ordering::Relaxed)
    }

    /// Asks Windows to hand over everything it still has in memory for this drive.
    fn write_back(&self) {
        // The name of the volume follows the version number and the pointer to our data.
        let name = unsafe { chars(self.raw.cast::<u8>().add(16).cast::<u16>()) };
        let path = [&wide("\\\\?\\GLOBALROOT")[..14], name, &[0]].concat();
        unsafe {
            let h = CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            );
            if let Err(e) = win::Owned::check(h).and_then(|h| win::ok(FlushFileBuffers(h.0)))
                && self.files_in_use() > 0
            {
                crate::log!("Windows did not flush drive {}: {e}", self.letter);
            }
        }
    }

    /// Finishes all writing and removes the drive letter.
    pub fn eject(mut self) -> Result<(), Error> {
        self.finish()
    }

    /// The same for somebody who still wants to know something about the volume. Nobody can use it any more.
    pub fn finish(&mut self) -> Result<(), Error> {
        self.shared.is_locked.store(true, Ordering::SeqCst);
        self.fs().stop_searching();
        if self.fs().is_open_for_writing() && !self.is_gone() {
            self.write_back();
        }
        self.stop();
        self.shared.fs.unmount()
    }

    fn stop(&mut self) {
        if let Some((tx, thread)) = self.ticker.take() {
            drop(tx);
            let _ = thread.join();
        }
        if !self.raw.is_null() {
            unsafe {
                (self.shared.api.remove_mount_point)(self.raw);
                (self.shared.api.stop_dispatcher)(self.raw);
                (self.shared.api.delete)(self.raw);
                // Windows does not close everything before the end, and nobody will do it afterwards.
                // Whatever is left would keep the disk or the image in use.
                for left in lock(&self.shared.open).drain() {
                    let mut o = Box::from_raw(left as *mut Open);
                    (self.shared.api.delete_dir_buffer)(o.listing.get_mut());
                }
            }
            self.raw = null_mut();
        }
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        self.stop();
    }
}
