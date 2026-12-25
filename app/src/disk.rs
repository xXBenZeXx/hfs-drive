//! Real disks: finding them, reading and writing their sectors, and hearing from Windows when
//! one is added or is about to be removed.

use crate::win::{self, Owned, ok, wide};
use hfsplus::device::{AlignedDevice, SectorIo};
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::time::Duration;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::Properties::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::Threading::CreateEventW;

/// What Windows knows about a disk without looking at its contents.
#[derive(Clone, Debug, Default)]
pub struct DiskInfo {
    pub name: String,
    /// It can be unplugged while the computer is running.
    pub external: bool,
    /// Media come and go without the device, as in a card reader.
    pub removable_media: bool,
    /// Name of the file, if it is only an image of a disk. It is private, so the log must not have it.
    pub image: Option<String>,
}

/// The names of all disks. They stay the same as long as a disk is connected.
pub fn list() -> Vec<String> {
    unsafe {
        let mut len = 0;
        let (class, flags) = (&GUID_DEVINTERFACE_DISK, CM_GET_DEVICE_INTERFACE_LIST_PRESENT);
        if CM_Get_Device_Interface_List_SizeW(&mut len, class, null(), flags) != CR_SUCCESS {
            return Vec::new();
        }
        // Another disk may appear in between.
        let mut buf = vec![0u16; len as usize + 1024];
        if CM_Get_Device_Interface_ListW(class, null(), buf.as_mut_ptr(), buf.len() as u32, flags) != CR_SUCCESS {
            return Vec::new();
        }
        buf.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(|s| clean(&String::from_utf16_lossy(s))).collect()
    }
}

/// Windows is not consistent about upper and lower case in device names.
fn clean(path: &str) -> String {
    path.to_lowercase()
}

/// Opens a disk without touching its contents.
fn open_device(path: &str, access: u32, flags: u32) -> io::Result<Owned> {
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    unsafe { Owned::check(CreateFileW(wide(path).as_ptr(), access, share, null(), OPEN_EXISTING, flags, null_mut())) }
}

unsafe fn control<I, O>(h: &Owned, code: u32, input: Option<&I>, out: *mut O, out_len: usize) -> io::Result<u32> {
    let mut n = 0;
    let (ptr, len) = input.map_or((null(), 0), |i| ((&raw const *i).cast::<c_void>(), size_of::<I>() as u32));
    unsafe {
        ok(DeviceIoControl(h.0, code, ptr, len, out.cast(), out_len as u32, &mut n, null_mut()))?;
    }
    Ok(n)
}

fn property(path: &str, key: &DEVPROPKEY) -> Option<Vec<u16>> {
    let (mut kind, mut buf, mut size) = (0, [0u16; 512], 1024);
    let r = unsafe {
        CM_Get_Device_Interface_PropertyW(wide(path).as_ptr(), key, &mut kind, buf.as_mut_ptr().cast(), &mut size, 0)
    };
    (r == CR_SUCCESS).then(|| buf[..size as usize / 2].to_vec())
}

/// The device behind a disk name.
fn device_node(path: &str) -> Option<u32> {
    const INSTANCE_ID: DEVPROPKEY =
        DEVPROPKEY { fmtid: windows_sys::core::GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57), pid: 256 };
    let id = property(path, &INSTANCE_ID)?;
    let mut node = 0;
    (unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } == CR_SUCCESS).then_some(node)
}

const CAPABILITIES: u32 = 17;
const REMOVAL_POLICY: u32 = 33;

/// One of the numbers that Windows knows about a device.
fn device_number(node: u32, pid: u32) -> Option<u32> {
    let key = DEVPROPKEY { fmtid: windows_sys::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid };
    let (mut kind, mut value, mut size) = (0, 0u32, 4);
    let r = unsafe { CM_Get_DevNode_PropertyW(node, &key, &mut kind, (&raw mut value).cast(), &mut size, 0) };
    (r == CR_SUCCESS).then_some(value)
}

fn parent(node: u32) -> Option<u32> {
    let mut p = 0;
    (unsafe { CM_Get_Parent(&mut p, node, 0) } == CR_SUCCESS).then_some(p)
}

/// Some USB devices consist of several parts, for example a disk and a button.
fn is_part_of_usb_device(node: u32) -> bool {
    let mut id = [0u16; 201];
    unsafe { CM_Get_Device_IDW(node, id.as_mut_ptr(), id.len() as u32, 0) };
    let id = win::text(&id).to_uppercase();
    id.starts_with("USB\\") && id.contains("&MI_")
}

/// What has to be switched off before the disk can be unplugged. That is the disk itself if
/// Windows can do this, for example with a virtual one, otherwise the USB device it is in. It
/// is never a controller, because other disks may depend on it.
fn device_to_eject(disk: u32) -> Option<u32> {
    let can_leave = |&node: &u32| {
        device_number(node, CAPABILITIES).is_some_and(|c| c & (CM_DEVCAP_EJECTSUPPORTED | CM_DEVCAP_REMOVABLE) != 0)
    };
    let device = parent(disk);
    let whole = device.filter(|&d| is_part_of_usb_device(d)).and_then(parent);
    [Some(disk), device, whole].into_iter().flatten().find(can_leave)
}

pub fn info(path: &str) -> DiskInfo {
    let mut info = DiskInfo::default();
    if let Ok(h) = open_device(path, 0, 0) {
        let query =
            STORAGE_PROPERTY_QUERY { PropertyId: StorageDeviceProperty, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };
        let mut buf = [0u64; 128];
        if let Ok(n) = unsafe { control(&h, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query), buf.as_mut_ptr(), 1024) } {
            let d = unsafe { &*buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>() };
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n as usize) };
            let text = |at: u32| {
                let b = bytes.get(at as usize..).filter(|_| at != 0).unwrap_or_default();
                String::from_utf8_lossy(b.split(|&c| c == 0).next().unwrap_or_default()).trim().to_string()
            };
            info.name = format!("{} {}", text(d.VendorIdOffset), text(d.ProductIdOffset)).trim().to_string();
            info.removable_media = d.RemovableMedia != 0;
            info.external = [BusTypeUsb, BusType1394, BusTypeSd, BusTypeMmc].contains(&d.BusType);
        }
    }
    let policy = device_node(path).and_then(|node| device_number(node, REMOVAL_POLICY));
    info.external |= policy.is_some_and(|p| p >= CM_REMOVAL_POLICY_EXPECT_ORDERLY_REMOVAL);
    info
}

/// Whether there is something in the device, for example a card in the reader.
pub fn has_media(path: &str) -> bool {
    open_device(path, FILE_READ_ATTRIBUTES, 0)
        .and_then(|h| unsafe { control::<(), ()>(&h, IOCTL_STORAGE_CHECK_VERIFY2, None, null_mut(), 0) })
        .is_ok()
}

/// Some cards and sticks have a switch against writing.
pub fn is_write_protected(path: &str) -> bool {
    let r = open_device(path, FILE_READ_ATTRIBUTES, 0)
        .and_then(|h| unsafe { control::<(), ()>(&h, IOCTL_DISK_IS_WRITABLE, None, null_mut(), 0) });
    r.is_err_and(|e| e.raw_os_error() == Some(ERROR_WRITE_PROTECT as i32))
}

/// Number of the disk, and where on it a volume of Windows starts and ends.
fn place_of(letter: char) -> Option<(u32, u64, u64)> {
    let h = open_device(&format!("\\\\.\\{letter}:"), 0, 0).ok()?;
    let mut e: VOLUME_DISK_EXTENTS = unsafe { std::mem::zeroed() };
    let size = size_of::<VOLUME_DISK_EXTENTS>();
    // Fails for volumes that consist of several pieces. Mac volumes never do.
    unsafe { control::<(), _>(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, None, &mut e, size) }.ok()?;
    let e = &e.Extents[0];
    Some((e.DiskNumber, e.StartingOffset as u64, (e.StartingOffset + e.ExtentLength) as u64))
}

/// Windows gives some sticks from old Macs a drive letter although it cannot read them, and
/// offers to format them as soon as somebody opens them. Takes such letters away until the
/// stick is plugged in again. `volumes` are the places of the Mac volumes.
pub fn remove_useless_letters(path: &str, volumes: &[(u64, u64)]) -> bool {
    let mut disk = STORAGE_DEVICE_NUMBER { DeviceType: 0, DeviceNumber: 0, PartitionNumber: 0 };
    let size = size_of::<STORAGE_DEVICE_NUMBER>();
    let asked = open_device(path, 0, 0)
        .and_then(|h| unsafe { control::<(), _>(&h, IOCTL_STORAGE_GET_DEVICE_NUMBER, None, &mut disk, size) });
    if asked.is_err() {
        return false;
    }
    let mut removed = false;
    for letter in ('A'..='Z').filter(|&c| unsafe { GetLogicalDrives() } >> (c as u32 - 'A' as u32) & 1 != 0) {
        let name = wide(format!("{letter}:"));
        let mut target = [0u16; 512];
        unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), 512) };
        if !win::text(&target).starts_with("\\Device\\HarddiskVolume") {
            continue;
        }
        let Some((number, start, end)) = place_of(letter) else { continue };
        let contains_one = volumes.iter().any(|&(offset, len)| start <= offset && offset + len <= end);
        if number != disk.DeviceNumber || !contains_one {
            continue;
        }
        unsafe {
            let root = wide(format!("{letter}:\\"));
            let readable = GetVolumeInformationW(
                root.as_ptr(), null_mut(), 0, null_mut(), null_mut(), null_mut(), null_mut(), 0,
            ) != 0;
            if readable || GetLastError() != ERROR_UNRECOGNIZED_VOLUME {
                continue;
            }
            // Only the name goes. Windows itself still knows the volume, so nothing has to be
            // put back later.
            let flags = DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE | DDD_RAW_TARGET_PATH;
            match ok(DefineDosDeviceW(flags, name.as_ptr(), target.as_ptr())) {
                Ok(()) => {
                    crate::log!("removed letter {letter}, Windows cannot read what is behind it");
                    removed = true;
                }
                Err(e) => crate::log!("letter {letter} is of no use, but stays: {e}"),
            }
        }
    }
    removed
}

/// Asks Windows to switch off the device, so that it can be unplugged. Fails if one of its
/// other partitions is still in use.
pub fn request_eject(path: &str) -> io::Result<()> {
    unsafe {
        let node = device_node(path).ok_or(io::ErrorKind::NotFound)?;
        let device = device_to_eject(node).ok_or_else(|| io::Error::other("it cannot be switched off"))?;
        let (mut veto, mut name) = (0, [0u16; 260]);
        let r = CM_Request_Device_EjectW(device, &mut veto, name.as_mut_ptr(), 260, 0);
        if r == CR_SUCCESS && veto == PNP_VetoTypeUnknown {
            return Ok(());
        }
        Err(io::Error::other(format!("Windows refused (result {r}, reason {veto}, {})", who(&win::text(&name)))))
    }
}

/// Who has refused something, for the log. The last part of a device name is its serial number,
/// and a path can contain the name of the user.
fn who(name: &str) -> &str {
    match name.rsplit_once('\\') {
        Some((_, file)) if name.contains(":\\") => file,
        Some((device, _)) => device,
        None => name,
    }
}

/// An open disk. Requests from several threads run at the same time.
pub struct RawDisk {
    handle: Owned,
    size: u64,
    sector: u32,
}

pub fn open(path: &str, write: bool) -> io::Result<AlignedDevice<RawDisk>> {
    let access = if write { GENERIC_READ | GENERIC_WRITE } else { GENERIC_READ };
    // Questions about the disk are easier to ask without overlapped I/O.
    let h = open_device(path, access, 0)?;
    let mut length = GET_LENGTH_INFORMATION { Length: 0 };
    let mut geometry: DISK_GEOMETRY = unsafe { std::mem::zeroed() };
    unsafe {
        control::<(), _>(&h, IOCTL_DISK_GET_LENGTH_INFO, None, &mut length, 8)?;
        control::<(), _>(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY, None, &mut geometry, size_of::<DISK_GEOMETRY>())?;
    }
    drop(h);
    let sector = geometry.BytesPerSector;
    if !sector.is_power_of_two() || !(512..=65536).contains(&sector) {
        return Err(io::Error::other(format!("unusual sector size {sector}")));
    }
    let handle = open_device(path, access, FILE_FLAG_OVERLAPPED)?;
    Ok(AlignedDevice::new(RawDisk { handle, size: length.Length as u64, sector }))
}

impl RawDisk {
    fn transfer(&self, offset: u64, len: usize, start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL) -> io::Result<()> {
        thread_local! {
            static DONE: io::Result<Owned> = unsafe { Owned::check(CreateEventW(null(), 1, 0, null())) };
        }
        DONE.with(|done| {
            let done = done.as_ref().map_err(|e| io::Error::from(e.kind()))?;
            let mut n = 0;
            unsafe {
                let mut o: OVERLAPPED = std::mem::zeroed();
                o.Anonymous.Anonymous.Offset = offset as u32;
                o.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
                o.hEvent = done.0;
                if start(self.handle.0, &mut o) == 0 && GetLastError() != ERROR_IO_PENDING {
                    return Err(io::Error::last_os_error());
                }
                ok(GetOverlappedResult(self.handle.0, &o, &mut n, 1))?;
            }
            if n as usize == len { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
        })
    }
}

impl SectorIo for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        self.sector
    }
    fn read_sectors(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let (p, len) = (buf.as_mut_ptr(), buf.len());
        self.transfer(offset, len, |h, o| unsafe { ReadFile(h, p, len as u32, null_mut(), o) })
    }
    fn write_sectors(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.transfer(offset, buf.len(), |h, o| unsafe {
            WriteFile(h, buf.as_ptr(), buf.len() as u32, null_mut(), o)
        })
    }
    fn flush(&self) -> io::Result<()> {
        match ok(unsafe { FlushFileBuffers(self.handle.0) }) {
            // Devices without a cache of their own do not know this request.
            Err(e) if e.raw_os_error() == Some(ERROR_INVALID_FUNCTION as i32) => Ok(()),
            r => r,
        }
    }
    fn time_asleep(&self) -> (Duration, Duration) {
        win::time_asleep()
    }
}

/// What Windows reports about disks.
#[derive(Debug, PartialEq)]
pub enum Change {
    Arrived(String),
    Gone(String),
    /// The user wants to remove the disk safely. The answer decides whether that is possible.
    /// All handles must be closed before saying yes.
    WantsToLeave,
    /// It stays after all.
    Stays,
}

type Listener = Box<dyn Fn(Change) -> bool + Send + Sync>;

/// Reports changes until it is dropped. Must not be dropped inside the listener.
pub struct Watch {
    registration: HCMNOTIFICATION,
    listener: *mut Listener,
}

unsafe impl Send for Watch {}

unsafe extern "system" fn on_change(
    _: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    _: u32,
) -> u32 {
    let listener = unsafe { &*context.cast::<Listener>() };
    let name = || unsafe { clean(&String::from_utf16_lossy(win::chars((&raw const (*data).u.DeviceInterface.SymbolicLink).cast()))) };
    let change = match action {
        CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL => Change::Arrived(name()),
        CM_NOTIFY_ACTION_DEVICEINTERFACEREMOVAL => Change::Gone(name()),
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE => Change::WantsToLeave,
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED => Change::Stays,
        _ => return ERROR_SUCCESS,
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(change))) {
        Ok(true) => ERROR_SUCCESS,
        _ => ERROR_BUSY,
    }
}

impl Watch {
    fn new(mut filter: CM_NOTIFY_FILTER, listener: Listener) -> io::Result<Watch> {
        filter.cbSize = size_of::<CM_NOTIFY_FILTER>() as u32;
        let listener = Box::into_raw(Box::new(listener));
        let mut registration = null_mut();
        let r = unsafe { CM_Register_Notification(&filter, listener.cast(), Some(on_change), &mut registration) };
        if r != CR_SUCCESS {
            drop(unsafe { Box::from_raw(listener) });
            return Err(io::Error::other(format!("Windows does not report device changes (result {r})")));
        }
        Ok(Watch { registration, listener })
    }

    /// Reports disks that are plugged in or pulled out.
    pub fn all_disks(listener: impl Fn(Change) -> bool + Send + Sync + 'static) -> io::Result<Watch> {
        let mut f: CM_NOTIFY_FILTER = unsafe { std::mem::zeroed() };
        f.FilterType = CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE;
        f.u.DeviceInterface.ClassGuid = GUID_DEVINTERFACE_DISK;
        Watch::new(f, Box::new(listener))
    }

    /// Reports when Windows wants to remove one disk.
    pub fn removal(path: &str, listener: impl Fn(Change) -> bool + Send + Sync + 'static) -> io::Result<Watch> {
        let h = open_device(path, FILE_READ_ATTRIBUTES, 0)?;
        let mut f: CM_NOTIFY_FILTER = unsafe { std::mem::zeroed() };
        f.FilterType = CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE;
        f.u.DeviceHandle.hTarget = h.0;
        // Windows only needs the handle to find the device.
        Watch::new(f, Box::new(listener))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            CM_Unregister_Notification(self.registration);
            drop(Box::from_raw(self.listener));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::who;

    #[test]
    fn serial_numbers_stay_out_of_the_log() {
        assert_eq!(who("USBSTOR\\Disk&Ven_Samsung&Prod_Flash_Drive\\0123456789ABCDEF&0"), "USBSTOR\\Disk&Ven_Samsung&Prod_Flash_Drive");
        assert_eq!(who("C:\\Users\\Erika Muster\\Programme\\Editor.exe"), "Editor.exe");
        assert_eq!(who("HfsDrive"), "HfsDrive");
        assert_eq!(who(""), "");
    }
}
