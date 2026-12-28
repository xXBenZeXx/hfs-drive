//! The part of WinFsp this program uses. WinFsp is loaded when the program runs, so that a
//! missing installation leads to a clear message instead of a cryptic one from Windows.
//!
//! WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos
//! <https://github.com/winfsp/winfsp>

use crate::win::{self, wide};
use std::ffi::c_void;
use std::io;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{HMODULE, NTSTATUS};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;

pub const DISK_DEVICE: &str = "WinFsp.Disk";

/// Bits of `VolumeParams::flags`.
pub mod flag {
    pub const CASE_SENSITIVE_SEARCH: u32 = 1;
    pub const CASE_PRESERVED_NAMES: u32 = 1 << 1;
    pub const UNICODE_ON_DISK: u32 = 1 << 2;
    pub const READ_ONLY_VOLUME: u32 = 1 << 9;
    pub const PASS_FILE_NAME: u32 = 1 << 13;
    pub const FLUSH_AND_PURGE_ON_CLEANUP: u32 = 1 << 14;
    /// Programs can send requests that only this one knows.
    pub const DEVICE_CONTROL: u32 = 1 << 15;
    /// Callbacks get the context of the handle. Otherwise all handles of a file share one.
    pub const CONTEXT_PER_HANDLE: u32 = 1 << 16;
}

/// Bits of `VolumeParams::valid`.
pub mod valid {
    pub const VOLUME_INFO_TIMEOUT: u32 = 1;
    pub const DIR_INFO_TIMEOUT: u32 = 1 << 1;
}

/// Reasons in the last argument of `cleanup`.
pub mod cleanup {
    pub const DELETE: u32 = 1;
    pub const SET_LAST_ACCESS_TIME: u32 = 0x20;
    pub const SET_LAST_WRITE_TIME: u32 = 0x40;
    pub const SET_CHANGE_TIME: u32 = 0x80;
}

#[repr(C)]
pub struct VolumeParams {
    pub version: u16,
    pub sector_size: u16,
    pub sectors_per_allocation_unit: u16,
    pub max_component_length: u16,
    pub volume_creation_time: u64,
    pub volume_serial_number: u32,
    pub transact_timeout: u32,
    pub irp_timeout: u32,
    pub irp_capacity: u32,
    pub file_info_timeout: u32,
    pub flags: u32,
    pub prefix: [u16; 192],
    pub file_system_name: [u16; 16],
    pub valid: u32,
    pub volume_info_timeout: u32,
    pub dir_info_timeout: u32,
    pub security_timeout: u32,
    pub stream_info_timeout: u32,
    pub ea_timeout: u32,
    pub fsext_control_code: u32,
    pub reserved32: u32,
    pub reserved64: [u64; 2],
}

#[repr(C)]
pub struct VolumeInfo {
    pub total_size: u64,
    pub free_size: u64,
    pub label_length: u16,
    pub label: [u16; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileInfo {
    pub attributes: u32,
    pub reparse_tag: u32,
    pub allocation_size: u64,
    pub file_size: u64,
    pub creation_time: u64,
    pub last_access_time: u64,
    pub last_write_time: u64,
    pub change_time: u64,
    pub index_number: u64,
    pub hard_links: u32,
    pub ea_size: u32,
}

/// What `create` and `open` really get instead of a plain `FileInfo`.
#[repr(C)]
pub struct OpenFileInfo {
    pub info: FileInfo,
    pub normalized_name: *mut u16,
    pub normalized_name_size: u16,
}

/// Followed by the name in UTF-16.
#[repr(C)]
pub struct DirInfo {
    pub size: u16,
    pub info: FileInfo,
    pub padding: [u64; 3],
}

#[repr(C)]
pub struct RawFileSystem {
    pub version: u16,
    pub user_context: *mut c_void,
    // More follows that is none of our business.
}

#[repr(C)]
pub struct OperationContext {
    pub request: *mut c_void,
    pub response: *mut c_void,
}

const _: () = {
    assert!(size_of::<VolumeParams>() == 504);
    assert!(std::mem::offset_of!(VolumeParams, valid) == 456);
    assert!(size_of::<VolumeInfo>() == 88);
    assert!(size_of::<FileInfo>() == 72);
    assert!(size_of::<OpenFileInfo>() == 88);
    assert!(size_of::<DirInfo>() == 104);
    assert!(size_of::<Interface>() == 64 * size_of::<usize>());
};

type Fs = *mut RawFileSystem;
type Ctx = *mut c_void;
type Unused = usize;

/// Functions WinFsp calls. The order is fixed, zero means "not supported".
#[repr(C)]
pub struct Interface {
    pub get_volume_info: unsafe extern "system" fn(Fs, *mut VolumeInfo) -> NTSTATUS,
    pub set_volume_label: unsafe extern "system" fn(Fs, *const u16, *mut VolumeInfo) -> NTSTATUS,
    pub get_security_by_name: unsafe extern "system" fn(Fs, *const u16, *mut u32, *mut c_void, *mut usize) -> NTSTATUS,
    pub create: unsafe extern "system" fn(
        Fs,
        *const u16,
        u32,
        u32,
        u32,
        *mut c_void,
        u64,
        *mut Ctx,
        *mut OpenFileInfo,
    ) -> NTSTATUS,
    pub open: unsafe extern "system" fn(Fs, *const u16, u32, u32, *mut Ctx, *mut OpenFileInfo) -> NTSTATUS,
    pub overwrite: unsafe extern "system" fn(Fs, Ctx, u32, u8, u64, *mut FileInfo) -> NTSTATUS,
    pub cleanup: unsafe extern "system" fn(Fs, Ctx, *const u16, u32),
    pub close: unsafe extern "system" fn(Fs, Ctx),
    pub read: unsafe extern "system" fn(Fs, Ctx, *mut u8, u64, u32, *mut u32) -> NTSTATUS,
    pub write: unsafe extern "system" fn(Fs, Ctx, *const u8, u64, u32, u8, u8, *mut u32, *mut FileInfo) -> NTSTATUS,
    pub flush: unsafe extern "system" fn(Fs, Ctx, *mut FileInfo) -> NTSTATUS,
    pub get_file_info: unsafe extern "system" fn(Fs, Ctx, *mut FileInfo) -> NTSTATUS,
    pub set_basic_info: unsafe extern "system" fn(Fs, Ctx, u32, u64, u64, u64, u64, *mut FileInfo) -> NTSTATUS,
    pub set_file_size: unsafe extern "system" fn(Fs, Ctx, u64, u8, *mut FileInfo) -> NTSTATUS,
    pub can_delete: unsafe extern "system" fn(Fs, Ctx, *const u16) -> NTSTATUS,
    pub rename: unsafe extern "system" fn(Fs, Ctx, *const u16, *const u16, u8) -> NTSTATUS,
    pub get_security: unsafe extern "system" fn(Fs, Ctx, *mut c_void, *mut usize) -> NTSTATUS,
    pub set_security: Unused,
    pub read_directory:
        unsafe extern "system" fn(Fs, Ctx, *const u16, *const u16, *mut c_void, u32, *mut u32) -> NTSTATUS,
    pub reparse_points: [Unused; 4],
    pub get_stream_info: Unused,
    pub get_dir_info_by_name: unsafe extern "system" fn(Fs, Ctx, *const u16, *mut DirInfo) -> NTSTATUS,
    pub control: unsafe extern "system" fn(Fs, Ctx, u32, *const u8, u32, *mut u8, u32, *mut u32) -> NTSTATUS,
    pub set_delete: Unused,
    pub create_ex: Unused,
    pub overwrite_ex: Unused,
    pub extended_attributes: [Unused; 2],
    pub obsolete: Unused,
    pub dispatcher_stopped: unsafe extern "system" fn(Fs, u8),
    pub reserved: [Unused; 31],
}

macro_rules! api {
    ($($field:ident = $name:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// The functions of the WinFsp library.
        pub struct Api {
            $(pub $field: unsafe extern "system" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Api {
            unsafe fn load(lib: HMODULE) -> io::Result<Api> {
                Ok(Api {
                    $($field: unsafe {
                        let f = GetProcAddress(lib, concat!($name, "\0").as_ptr())
                            .ok_or_else(|| io::Error::other(concat!("WinFsp lacks the function ", $name)))?;
                        #[allow(clippy::missing_transmute_annotations)]
                        std::mem::transmute(f)
                    },)*
                })
            }
        }
    };
}

api! {
    version = "FspVersion": fn(*mut u32) -> NTSTATUS;
    create = "FspFileSystemCreate": fn(*const u16, *const VolumeParams, *const Interface, *mut Fs) -> NTSTATUS;
    delete = "FspFileSystemDelete": fn(Fs);
    set_mount_point = "FspFileSystemSetMountPoint": fn(Fs, *const u16) -> NTSTATUS;
    remove_mount_point = "FspFileSystemRemoveMountPoint": fn(Fs);
    start_dispatcher = "FspFileSystemStartDispatcher": fn(Fs, u32) -> NTSTATUS;
    stop_dispatcher = "FspFileSystemStopDispatcher": fn(Fs);
    operation_context = "FspFileSystemGetOperationContext": fn() -> *mut OperationContext;
    acquire_dir_buffer = "FspFileSystemAcquireDirectoryBuffer": fn(*mut *mut c_void, u8, *mut NTSTATUS) -> u8;
    fill_dir_buffer = "FspFileSystemFillDirectoryBuffer": fn(*mut *mut c_void, *mut DirInfo, *mut NTSTATUS) -> u8;
    release_dir_buffer = "FspFileSystemReleaseDirectoryBuffer": fn(*mut *mut c_void);
    read_dir_buffer = "FspFileSystemReadDirectoryBuffer": fn(*mut *mut c_void, *const u16, *mut c_void, u32, *mut u32);
    delete_dir_buffer = "FspFileSystemDeleteDirectoryBuffer": fn(*mut *mut c_void);
}

/// The version of WinFsp that is installed.
pub fn version() -> io::Result<String> {
    let mut version = 0;
    unsafe { (Api::get()?.version)(&mut version) };
    Ok(format!("{}.{}", version >> 16, version & 0xFFFF))
}

/// Oldest version with everything this program relies on (2.0).
const MIN_VERSION: u32 = 2 << 16;

impl Api {
    /// Loads WinFsp once per process.
    pub fn get() -> io::Result<&'static Api> {
        static API: OnceLock<Api> = OnceLock::new();
        if let Some(a) = API.get() {
            return Ok(a);
        }
        let missing = || io::Error::new(io::ErrorKind::NotFound, "WinFsp is not installed");
        let dir = ["SOFTWARE\\WOW6432Node\\WinFsp", "SOFTWARE\\WinFsp"]
            .iter()
            .find_map(|k| win::registry_text(HKEY_LOCAL_MACHINE, k, "InstallDir"))
            .ok_or_else(missing)?;
        let name = if cfg!(target_arch = "aarch64") { "winfsp-a64.dll" } else { "winfsp-x64.dll" };
        let file = std::path::Path::new(&dir).join("bin").join(name);
        if !file.exists() {
            return Err(missing());
        }
        let api = unsafe {
            let lib = LoadLibraryExW(
                wide(&file).as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if lib.is_null() {
                return Err(io::Error::last_os_error());
            }
            Api::load(lib)?
        };
        let mut version = 0;
        if unsafe { (api.version)(&mut version) } < 0 || version < MIN_VERSION {
            return Err(io::Error::other("this version of WinFsp is too old"));
        }
        Ok(API.get_or_init(|| api))
    }
}
