//! Real disks: finding them, reading and writing their sectors, and hearing from Windows when
//! one is added or is about to be removed.

use crate::health::{self, BLOCK, Health};
use crate::win::{self, Owned, ok, wide};
use hfsplus::device::{AlignedDevice, BlockDevice, SectorIo};
use std::ffi::c_void;
use std::io;
use std::mem::{offset_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::Properties::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::Storage::IscsiDisc::*;
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::UI::WindowsAndMessaging::{GUID_IO_VOLUME_DISMOUNT, GUID_IO_VOLUME_LOCK};
use windows_sys::core::GUID;

/// What Windows knows about a disk without looking at its contents.
#[derive(Clone, Debug, Default)]
pub struct DiskInfo {
    pub name: String,
    /// It can be unplugged while the computer is running.
    pub external: bool,
    /// Media come and go without the device, as in a card reader.
    pub removable_media: bool,
    /// It is connected in a way that only external drives and cards are. Windows also takes some disks inside of a computer for
    /// external ones, so this is stricter. Nothing else may ever be erased.
    pub erasable: bool,
    /// How it is connected.
    pub bus: STORAGE_BUS_TYPE,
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
            info.bus = d.BusType;
            info.external = [BusTypeUsb, BusType1394, BusTypeSd, BusTypeMmc].contains(&d.BusType);
            // Small computers have memory inside that Windows takes for a card, but nobody can take it out.
            let is_card = [BusTypeSd, BusTypeMmc].contains(&d.BusType);
            info.erasable = info.external && (!is_card || info.removable_media);
        }
    }
    let policy = device_node(path).and_then(|node| device_number(node, REMOVAL_POLICY));
    info.external |= policy.is_some_and(|p| p >= CM_REMOVAL_POLICY_EXPECT_ORDERLY_REMOVAL);
    info
}

/// Asks a disk about the state of its hardware. Nothing if it does not know that.
///
/// Sticks and cards never do, and some of them stop for a moment when they hear a command that is new to them, so they are
/// left alone. All of these commands only read, and none of them switches anything on.
#[allow(non_upper_case_globals)]
pub fn health(path: &str) -> Option<Health> {
    let info = info(path);
    let answer = match info.bus {
        _ if info.removable_media => Ok(None),
        BusTypeNvme => nvme_health(path),
        BusTypeUsb | BusTypeScsi => ata_health(path, ask_through_scsi),
        BusTypeAta | BusTypeSata => ata_health(path, ask_ata),
        // A controller that can combine several disks also passes on questions to a single one.
        BusTypeRAID => nvme_health(path).or_else(|_| ata_health(path, ask_ata)),
        _ => Ok(None),
    };
    answer.unwrap_or_else(|e| {
        crate::log!("a disk says nothing about its hardware: {e}");
        None
    })
}

/// A command for a hard disk or an SSD that is answered with one block. The last three numbers are a place, or a password.
type Question = (u8, u8, [u8; 3]);

fn ata_health(path: &str, ask: impl Fn(&Owned, Question) -> io::Result<[u8; BLOCK]>) -> io::Result<Option<Health>> {
    const ABOUT: Question = (0xEC, 0, [0; 3]);
    const COUNTED: Question = (0xB0, 0xD0, [0, 0x4F, 0xC2]);
    const LIMITS: Question = (0xB0, 0xD1, [0, 0x4F, 0xC2]);
    // Windows only passes on commands from somebody who may also write, whatever they are.
    let h = open_device(path, GENERIC_READ | GENERIC_WRITE, 0)?;
    if !health::is_counting(&ask(&h, ABOUT)?) {
        return Ok(None);
    }
    Ok(health::of_ata(&ask(&h, COUNTED)?, &ask(&h, LIMITS).unwrap_or([0; BLOCK])))
}

/// How long a disk may need for an answer. It may have to start first.
const TIME_TO_ANSWER: u32 = 10;

/// Hard disks in a case for USB understand commands for ATA inside of one for SCSI.
fn ask_through_scsi(h: &Owned, (command, feature, [low, middle, high]): Question) -> io::Result<[u8; BLOCK]> {
    #[repr(C)]
    struct Packet {
        head: SCSI_PASS_THROUGH,
        sense: [u8; 32],
        answer: [u8; BLOCK],
    }
    let mut p: Packet = unsafe { zeroed() };
    p.head = SCSI_PASS_THROUGH {
        Length: size_of::<SCSI_PASS_THROUGH>() as u16,
        CdbLength: 16,
        SenseInfoLength: 32,
        DataIn: SCSI_IOCTL_DATA_IN as u8,
        DataTransferLength: BLOCK as u32,
        TimeOutValue: TIME_TO_ANSWER,
        DataBufferOffset: offset_of!(Packet, answer),
        SenseInfoOffset: offset_of!(Packet, sense) as u32,
        // One block from the disk, in the oldest way there is.
        Cdb: [0x85, 4 << 1, 0b1110, 0, feature, 0, 1, 0, low, 0, middle, 0, high, 0, command, 0],
        ..p.head
    };
    let all = &raw mut p;
    let n = unsafe { control(h, IOCTL_SCSI_PASS_THROUGH, Some(&*all), all, size_of::<Packet>()) }?;
    if p.head.ScsiStatus != 0 || n as usize != size_of::<Packet>() {
        return Err(io::Error::other(format!("it does not know the question {command:x} (answer {})", p.head.ScsiStatus)));
    }
    Ok(p.answer)
}

fn ask_ata(h: &Owned, (command, feature, [low, middle, high]): Question) -> io::Result<[u8; BLOCK]> {
    #[repr(C)]
    struct Packet {
        head: ATA_PASS_THROUGH_EX,
        answer: [u8; BLOCK],
    }
    let mut p: Packet = unsafe { zeroed() };
    p.head = ATA_PASS_THROUGH_EX {
        Length: size_of::<ATA_PASS_THROUGH_EX>() as u16,
        AtaFlags: (ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_DATA_IN) as u16,
        DataTransferLength: BLOCK as u32,
        TimeOutValue: TIME_TO_ANSWER,
        DataBufferOffset: offset_of!(Packet, answer),
        CurrentTaskFile: [feature, 1, low, middle, high, 0xA0, command, 0],
        ..p.head
    };
    let all = &raw mut p;
    unsafe { control(h, IOCTL_ATA_PASS_THROUGH, Some(&*all), all, size_of::<Packet>()) }?;
    // The answer to the command itself.
    let status = p.head.CurrentTaskFile[6];
    if status & 1 != 0 {
        return Err(io::Error::other(format!("it does not know the question {command:x} (answer {status:x})")));
    }
    Ok(p.answer)
}

fn nvme_health(path: &str) -> io::Result<Option<Health>> {
    const HEALTH: u32 = 2;
    /// Windows uses the same place for the question and the answer, and both begin with two numbers.
    #[repr(C)]
    struct Packet {
        property: [u32; 2],
        about: STORAGE_PROTOCOL_SPECIFIC_DATA,
        log: [u8; BLOCK],
    }
    let mut p: Packet = unsafe { zeroed() };
    p.property = [StorageDeviceProtocolSpecificProperty as u32, PropertyStandardQuery as u32];
    p.about.ProtocolType = ProtocolTypeNvme;
    p.about.DataType = NVMeDataTypeLogPage as u32;
    p.about.ProtocolDataRequestValue = HEALTH;
    p.about.ProtocolDataOffset = size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() as u32;
    p.about.ProtocolDataLength = BLOCK as u32;
    let all = &raw mut p;
    unsafe { control(&open_device(path, 0, 0)?, IOCTL_STORAGE_QUERY_PROPERTY, Some(&*all), all, size_of::<Packet>()) }?;
    let is_complete = p.about.ProtocolDataOffset as usize == size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>() && p.about.ProtocolDataLength as usize == BLOCK;
    Ok(if is_complete { health::of_nvme(&p.log) } else { None })
}

/// Whether there is something in the device, for example a card in the reader.
pub fn has_media(path: &str) -> bool {
    open_device(path, FILE_READ_ATTRIBUTES, 0)
        .and_then(|h| unsafe { control::<(), ()>(&h, IOCTL_STORAGE_CHECK_VERIFY2, None, null_mut(), 0) })
        .is_ok()
}

/// How often the medium was changed since the device is connected. 0 if nobody counts it.
pub fn media_changes(path: &str) -> u32 {
    let mut n = 0u32;
    let asked = open_device(path, FILE_READ_ATTRIBUTES, 0).and_then(|h| unsafe { control::<(), _>(&h, IOCTL_STORAGE_CHECK_VERIFY2, None, &mut n, 4) });
    if asked.is_ok() { n } else { 0 }
}

/// Some cards and sticks have a switch against writing.
pub fn is_write_protected(path: &str) -> bool {
    let r = open_device(path, FILE_READ_ATTRIBUTES, 0)
        .and_then(|h| unsafe { control::<(), ()>(&h, IOCTL_DISK_IS_WRITABLE, None, null_mut(), 0) });
    r.is_err_and(|e| e.raw_os_error() == Some(ERROR_WRITE_PROTECT as i32))
}

/// The number that Windows gives a disk for as long as it is connected.
fn number_of(path: &str) -> io::Result<u32> {
    let mut disk = STORAGE_DEVICE_NUMBER { DeviceType: 0, DeviceNumber: 0, PartitionNumber: 0 };
    let h = open_device(path, 0, 0)?;
    unsafe { control::<(), _>(&h, IOCTL_STORAGE_GET_DEVICE_NUMBER, None, &mut disk, size_of::<STORAGE_DEVICE_NUMBER>()) }?;
    // Several disks that belong together have no number.
    if disk.DeviceNumber == u32::MAX { Err(io::ErrorKind::Unsupported.into()) } else { Ok(disk.DeviceNumber) }
}

/// The numbers of all disks that have a part of a volume, and where on them it starts.
fn disks_of(volume: &str) -> io::Result<Vec<(u32, u64)>> {
    // The number of parts, and then 24 bytes for each of them that begin with the number of the disk.
    let mut b = [0u64; 512];
    let h = open_device(volume, 0, 0)?;
    unsafe { control::<(), _>(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, None, b.as_mut_ptr(), size_of_val(&b)) }?;
    Ok((0..b[0] as u32 as usize).map(|i| (b[1 + 3 * i] as u32, b[2 + 3 * i])).collect())
}

/// Something on a disk that Windows can use.
pub struct WindowsVolume {
    path: String,
    /// Somebody can see it, with a letter or in a folder.
    is_shown: bool,
    /// Where on the disk it starts.
    start: u64,
    pub letter: Option<char>,
    pub label: String,
    /// Windows can read what is in it.
    pub is_known: bool,
}

/// Everything on a disk that belongs to Windows. Fails if that is not known for sure.
pub fn volumes(path: &str) -> io::Result<Vec<WindowsVolume>> {
    let disk = number_of(path)?;
    let mut out = Vec::new();
    let mut name = [0u16; 100];
    unsafe {
        let search = FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32);
        if search == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        loop {
            let root = win::text(&name);
            // With the backslash at the end, this would be the top folder.
            let volume = root.trim_end_matches('\\').to_string();
            let place = disks_of(&volume).map(|all| all.into_iter().find(|d| d.0 == disk));
            match place {
                Ok(Some((_, start))) => {
                    let (mut letters, mut label, mut n) = ([0u16; 512], [0u16; 256], 0);
                    GetVolumePathNamesForVolumeNameW(name.as_ptr(), letters.as_mut_ptr(), letters.len() as u32, &mut n);
                    let read = GetVolumeInformationW(name.as_ptr(), label.as_mut_ptr(), 256, null_mut(), null_mut(), null_mut(), null_mut(), 0);
                    // It can also be in a folder of another volume.
                    let mut places = letters.split(|&c| c == 0).filter(|p| p.len() == 3 && p[1..] == [u16::from(b':'), u16::from(b'\\')]);
                    let letter = places.next().and_then(|p| char::from_u32(p[0].into())).filter(|c| c.is_ascii_uppercase());
                    out.push(WindowsVolume { path: volume, is_shown: letters[0] != 0, start, letter, label: win::text(&label), is_known: read != 0 });
                }
                Ok(None) => {}
                Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA as i32) => {
                    FindVolumeClose(search);
                    return Err(e);
                }
                // Drives for discs and empty card readers.
                Err(_) => {}
            }
            if FindNextVolumeW(search, name.as_mut_ptr(), name.len() as u32) == 0 {
                let e = io::Error::last_os_error();
                FindVolumeClose(search);
                return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(out) } else { Err(e) };
            }
        }
    }
}

/// So long nothing happens before nobody waits for another letter any more.
const PATIENCE_FOR_LETTERS: Duration = Duration::from_secs(8);

/// The letters that Windows gives to new volumes at these places of a disk. That takes a moment, and somebody may have told
/// Windows not to do it.
pub fn new_letters(path: &str, starts: &[u64]) -> Vec<Option<char>> {
    let (mut end, mut known) = (Instant::now() + PATIENCE_FOR_LETTERS, 0);
    loop {
        let all = volumes(path).unwrap_or_default();
        let letters: Vec<Option<char>> = starts.iter().map(|&s| all.iter().find(|v| v.start == s)?.letter).collect();
        let now = letters.iter().flatten().count();
        if now == letters.len() || Instant::now() > end {
            return letters;
        }
        // Windows opens one volume after the other, and there can be many of them.
        if now > known {
            (end, known) = (Instant::now() + PATIENCE_FOR_LETTERS, now);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether Windows itself is on a disk, or what it starts with, or this program. If that is not known for sure, it counts as yes.
pub fn is_needed(path: &str) -> bool {
    let is_on = || -> io::Result<bool> {
        let disk = number_of(path)?;
        let mut windows = [0u16; 300];
        if unsafe { GetWindowsDirectoryW(windows.as_mut_ptr(), windows.len() as u32) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let program = std::env::current_exe()?.to_string_lossy().trim_start_matches("\\\\?\\").to_string();
        for place in [win::text(&windows), program] {
            let Some(letter) = place.chars().next().filter(|_| place.get(1..).is_some_and(|p| p.starts_with(':'))) else { return Ok(true) };
            if disks_of(&format!("\\\\.\\{letter}:"))?.iter().any(|d| d.0 == disk) {
                return Ok(true);
            }
        }
        // Without this entry, or if it is about something that is not there any more, the computer starts from the disk with Windows.
        let Some(start) = win::registry_text(HKEY_LOCAL_MACHINE, "SYSTEM\\Setup", "SystemPartition") else { return Ok(false) };
        match disks_of(&format!("\\\\?\\GLOBALROOT{start}")) {
            Ok(disks) => Ok(disks.iter().any(|d| d.0 == disk)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    };
    is_on().unwrap_or(true)
}

/// A disk that is about to be erased. Until this is gone, nobody else can use anything on it.
pub struct Erasing {
    path: String,
    volumes: Vec<Owned>,
    device: AlignedDevice<RawDisk>,
}

/// Some programs do not share what they use.
fn busy(e: io::Error) -> io::Error {
    match e.raw_os_error().map(|c| c as u32) {
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => io::ErrorKind::ResourceBusy.into(),
        _ => e,
    }
}

/// Makes sure that nobody else can use a volume of Windows until the handle is gone. If a program has a file on it open, that fails.
fn lock_volume(v: &WindowsVolume) -> io::Result<Owned> {
    const ATTEMPTS: u32 = 20;
    let h = open_device(&v.path, GENERIC_READ | GENERIC_WRITE, 0).map_err(busy)?;
    let mut attempt = 0;
    // Virus scanners and the Explorer let go of it after a moment.
    while let Err(e) = unsafe { control::<(), ()>(&h, FSCTL_LOCK_VOLUME, None, null_mut(), 0) } {
        attempt += 1;
        if attempt == ATTEMPTS {
            crate::log!("a volume on the disk could not be locked: {e}");
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(h)
}

/// Writes everything that is still waiting. What Windows knows about the volume is of no use after that.
fn dismount(h: &Owned) -> io::Result<()> {
    unsafe { control::<(), ()>(h, FSCTL_DISMOUNT_VOLUME, None, null_mut(), 0) }.map(|_| ())
}

/// Takes a disk away from Windows. If a program still uses something on it, that fails, and nothing has happened.
pub fn begin_erase(path: &str) -> io::Result<Erasing> {
    if is_needed(path) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Windows needs this disk"));
    }
    let locked = volumes(path)?.iter().map(lock_volume).collect::<io::Result<Vec<_>>>()?;
    let device = open(path, true).map_err(busy)?;
    // Only after all of them are locked.
    locked.iter().try_for_each(dismount)?;
    Ok(Erasing { path: path.into(), volumes: locked, device })
}

/// Ejects a stick or a card like the Explorer does: Windows closes everything it has on it, and then the device behaves as if there
/// was no medium in it, until somebody plugs it in again. If there is nothing on it that Windows can read and shows, that is not
/// necessary. Fails if a program still uses something.
pub fn eject_medium(path: &str) -> io::Result<()> {
    let used: Vec<WindowsVolume> = volumes(path)?.into_iter().filter(|v| v.is_shown && v.is_known).collect();
    let locked = used.iter().map(lock_volume).collect::<io::Result<Vec<_>>>()?;
    locked.iter().try_for_each(dismount)?;
    let Some(any) = locked.first() else { return Ok(()) };
    // Something may have locked the drawer while the volume was in use. Most devices do not have one, so this can fail.
    let allow = PREVENT_MEDIA_REMOVAL { PreventMediaRemoval: false.into() };
    let _ = unsafe { control::<_, ()>(any, IOCTL_STORAGE_MEDIA_REMOVAL, Some(&allow), null_mut(), 0) };
    unsafe { control::<(), ()>(any, IOCTL_STORAGE_EJECT_MEDIA, None, null_mut(), 0) }.map(|_| ())
}

/// As long as this exists, Windows does not lock the volumes that it shows on a disk, because something on them is open. So nobody can
/// eject the medium, except by force. Sticks do not know the command that keeps a medium inside.
pub struct InUse(#[expect(dead_code)] Vec<Owned>);

pub fn keep_in_use(path: &str) -> io::Result<InUse> {
    let used = volumes(path)?.into_iter().filter(|v| v.is_shown && v.is_known);
    let top = |v: WindowsVolume| open_device(&format!("{}\\", v.path), FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS);
    Ok(InUse(used.map(top).collect::<io::Result<_>>()?))
}

impl Erasing {
    pub fn device(&self) -> &dyn BlockDevice {
        &self.device
    }
    /// Lets Windows look at the new partition table.
    pub fn finish(self) {
        let Erasing { path, volumes, device } = self;
        drop(device);
        let tell = || {
            let told = open_device(&path, GENERIC_READ | GENERIC_WRITE, 0)
                .and_then(|h| unsafe { control::<(), ()>(&h, IOCTL_DISK_UPDATE_PROPERTIES, None, null_mut(), 0) });
            if let Err(e) = told {
                crate::log!("Windows does not look at the new partitions: {e}");
            }
        };
        tell();
        // Some old volumes only go away after nobody holds on to them any more.
        drop(volumes);
        tell();
    }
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
    /// Somebody wants to have a volume of Windows on the disk alone, or closes it by force, usually to eject all of it. Windows waits
    /// until there is an answer, but the answer makes no difference.
    Locks,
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
        CM_NOTIFY_ACTION_DEVICECUSTOMEVENT if is_lock(unsafe { &(*data).u.DeviceHandle.EventGuid }) => Change::Locks,
        _ => return ERROR_SUCCESS,
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(change))) {
        Ok(true) => ERROR_SUCCESS,
        _ => ERROR_BUSY,
    }
}

fn is_lock(event: &GUID) -> bool {
    let number = |g: &GUID| (g.data1, g.data2, g.data3, g.data4);
    [GUID_IO_VOLUME_LOCK, GUID_IO_VOLUME_DISMOUNT].iter().any(|g| number(g) == number(event))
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
        Watch::device(path, Box::new(listener))
    }

    /// Reports when somebody wants to have one of Windows' own volumes on a disk alone, as far as Windows shows them.
    pub fn locks(path: &str, listener: Arc<dyn Fn(Change) -> bool + Send + Sync>) -> io::Result<Vec<Watch>> {
        let shown = volumes(path)?.into_iter().filter(|v| v.is_shown);
        let watch = |v: WindowsVolume| {
            let listener = listener.clone();
            // The disk itself has another listener for everything else.
            Watch::device(&v.path, Box::new(move |change| change != Change::Locks || listener(change)))
        };
        shown.map(watch).collect()
    }

    fn device(path: &str, listener: Listener) -> io::Result<Watch> {
        let h = open_device(path, FILE_READ_ATTRIBUTES, 0)?;
        let mut f: CM_NOTIFY_FILTER = unsafe { std::mem::zeroed() };
        f.FilterType = CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE;
        f.u.DeviceHandle.hTarget = h.0;
        // Windows only needs the handle to find the device.
        Watch::new(f, listener)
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
    use super::{health, info, is_needed, list, volumes, who};

    /// Only looks at the disks of this computer.
    #[test]
    fn the_disk_with_windows_is_never_erased() {
        let system = std::env::var("SystemDrive").unwrap().chars().next();
        let disks = list();
        for path in &disks {
            let (info, all) = (info(path), volumes(path).unwrap_or_default());
            let shown: Vec<_> = all.iter().map(|v| (v.letter, !v.label.is_empty())).collect();
            println!("{}: erasable {}, needed {}, {shown:?}", info.name, info.erasable, is_needed(path));
            assert!(is_needed(path) || all.iter().all(|v| v.letter != system));
        }
        assert!(disks.iter().any(|d| volumes(d).unwrap().iter().any(|v| v.letter == system) && is_needed(d)));
        // Nobody knows anything about a disk that does not exist, so it must not be erased.
        assert!(is_needed("\\\\?\\nothing") && volumes("\\\\?\\nothing").is_err());
    }

    /// Every computer has other disks, and some of them say nothing. But whatever they say has to make sense.
    #[test]
    fn disks_tell_how_they_are() {
        for path in list() {
            let (info, health) = (info(&path), health(&path));
            println!("{}: bus {}, removable media {}, {health:?}", info.name, info.bus, info.removable_media);
            if let Some(h) = health {
                assert!(h.temperature.is_none_or(|t| t < 100) && h.hours.is_none_or(|h| h < 300_000), "{h:?}");
            }
        }
        assert_eq!(health("\\\\?\\nothing"), None);
    }

    #[test]
    fn serial_numbers_stay_out_of_the_log() {
        assert_eq!(who("USBSTOR\\Disk&Ven_Samsung&Prod_Flash_Drive\\0123456789ABCDEF&0"), "USBSTOR\\Disk&Ven_Samsung&Prod_Flash_Drive");
        assert_eq!(who("C:\\Users\\Erika Muster\\Programme\\Editor.exe"), "Editor.exe");
        assert_eq!(who("HfsDrive"), "HfsDrive");
        assert_eq!(who(""), "");
    }
}
