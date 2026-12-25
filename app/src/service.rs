//! Runs in the background as a Windows service, so that drives are there without anybody
//! having to start a program.

use crate::manager::Manager;
use crate::settings::Settings;
use crate::win::{self, wide};
use crate::{log, pipe, protocol};
use std::ffi::c_void;
use std::io;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND};

pub const NAME: &str = "HfsDrive";
/// Windows does not wait much longer before it sleeps.
const TIME_BEFORE_STANDBY: Duration = Duration::from_secs(5);

struct Running {
    manager: Arc<Manager>,
    stop: mpsc::Sender<()>,
}

static RUNNING: OnceLock<Running> = OnceLock::new();
static STATUS: AtomicUsize = AtomicUsize::new(0);
static STATE: AtomicU32 = AtomicU32::new(SERVICE_START_PENDING);

/// Next to the program, where only administrators can write. Anywhere else, somebody could
/// prepare the place so that the service overwrites a different file.
pub fn log_file() -> PathBuf {
    std::env::current_exe().unwrap_or_default().with_file_name("log.txt")
}

fn report(state: u32, patience: Duration) {
    STATE.store(state, Ordering::Relaxed);
    let accepts = SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN | SERVICE_ACCEPT_POWEREVENT;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { accepts } else { 0 },
        dwWin32ExitCode: NO_ERROR,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: patience.as_millis() as u32,
    };
    unsafe { SetServiceStatus(STATUS.load(Ordering::Relaxed) as SERVICE_STATUS_HANDLE, &status) };
}

unsafe extern "system" fn control(code: u32, event: u32, _data: *mut c_void, _context: *mut c_void) -> u32 {
    let Some(r) = RUNNING.get() else { return NO_ERROR };
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
            report(SERVICE_STOP_PENDING, Duration::from_secs(60));
            let _ = r.stop.send(());
        }
        SERVICE_CONTROL_POWEREVENT => match event {
            // Also happens when the computer is shut down with "fast startup", the normal case.
            PBT_APMSUSPEND => {
                let in_time = r.manager.fall_asleep(TIME_BEFORE_STANDBY);
                crate::log!("the computer goes to standby, everything was saved in time: {in_time}");
            }
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                crate::log!("the computer is awake again");
                r.manager.wake_up();
            }
            _ => {}
        },
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    NO_ERROR
}

unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let handle = unsafe { RegisterServiceCtrlHandlerExW(wide(NAME).as_ptr(), Some(control), null_mut()) };
    if handle.is_null() {
        crate::log!("Windows does not accept the service: {}", io::Error::last_os_error());
        return;
    }
    STATUS.store(handle as usize, Ordering::Relaxed);
    report(SERVICE_START_PENDING, Duration::from_secs(30));
    crate::log!("version {} started", env!("CARGO_PKG_VERSION"));

    let manager = Manager::new(Settings::of_this_computer(), true);
    let (stop, stopped) = mpsc::channel();
    let _ = RUNNING.set(Running { manager: manager.clone(), stop });
    if let Err(e) = manager.watch_disks() {
        crate::log!("{e}");
    }
    let server = manager.clone();
    std::thread::spawn(move || pipe::serve(server, protocol::PIPE));
    report(SERVICE_RUNNING, Duration::ZERO);

    let _ = stopped.recv();
    manager.stop();
    crate::log!("stopped");
    report(SERVICE_STOPPED, Duration::ZERO);
}

/// Called by Windows when the service starts. Returns after it was stopped.
pub fn run() -> io::Result<()> {
    log::to_file(log_file());
    log::catch_panics();
    log::catch_crashes();
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    crate::win::ok(unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) })
}

// ---- setting up, used by the installer ----

struct Handle(SC_HANDLE);

impl Handle {
    fn check(h: SC_HANDLE) -> io::Result<Handle> {
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn wait_for(service: &Handle, state: u32) -> io::Result<()> {
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        let mut s: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        win::ok(unsafe { QueryServiceStatus(service.0, &mut s) })?;
        if s.dwCurrentState == state {
            return Ok(());
        }
        if state == SERVICE_RUNNING && s.dwCurrentState == SERVICE_STOPPED || Instant::now() > end {
            return Err(io::Error::other("the service does not start or stop"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Whether the service runs, for a report about an error.
pub fn state() -> io::Result<String> {
    let mut s: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    unsafe {
        let manager = Handle::check(OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT))?;
        let service = Handle::check(OpenServiceW(manager.0, wide(NAME).as_ptr(), SERVICE_QUERY_STATUS))?;
        win::ok(QueryServiceStatus(service.0, &mut s))?;
    }
    Ok(match s.dwCurrentState {
        SERVICE_RUNNING => "runs".into(),
        other => format!("does not run (state {other}, exit code {})", s.dwWin32ExitCode),
    })
}

/// Registers this program as a service, or updates an older registration, and starts it.
pub fn install() -> io::Result<()> {
    let command = wide(format!("\"{}\" service", std::env::current_exe()?.display()));
    let (name, title) = (wide(NAME), wide("HFS Drive"));
    unsafe {
        let manager = Handle::check(OpenSCManagerW(null(), null(), SC_MANAGER_ALL_ACCESS))?;
        let (kind, start, errors) = (SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL);
        let created = Handle::check(CreateServiceW(
            manager.0, name.as_ptr(), title.as_ptr(), SERVICE_ALL_ACCESS, kind, start, errors, command.as_ptr(),
            null(), null_mut(), null(), null(), null(),
        ));
        let service = match created {
            Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_EXISTS as i32) => {
                let s = Handle::check(OpenServiceW(manager.0, name.as_ptr(), SERVICE_ALL_ACCESS))?;
                win::ok(ChangeServiceConfigW(
                    s.0, kind, start, errors, command.as_ptr(), null(), null_mut(), null(), null(), null(), title.as_ptr(),
                ))?;
                s
            }
            other => other?,
        };
        let mut text = wide("Shows drives with the formats Mac OS Extended (HFS+) and APFS in the Explorer.");
        let description = SERVICE_DESCRIPTIONW { lpDescription: text.as_mut_ptr() };
        win::ok(ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, (&raw const description).cast()))?;
        // After a crash, Windows starts it again.
        let mut actions = [2_000, 10_000, 60_000].map(|ms| SC_ACTION { Type: SC_ACTION_RESTART, Delay: ms });
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            lpRebootMsg: null_mut(),
            lpCommand: null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        win::ok(ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const failure).cast()))?;
        match win::ok(StartServiceW(service.0, 0, null())) {
            Err(e) if e.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING as i32) => return Err(e),
            _ => {}
        }
        wait_for(&service, SERVICE_RUNNING)
    }
}

/// Ejects all drives and ends the service. With `delete`, its registration goes as well.
pub fn stop(delete: bool) -> io::Result<()> {
    unsafe {
        let manager = Handle::check(OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT))?;
        let access = SERVICE_STOP | SERVICE_QUERY_STATUS | if delete { DELETE } else { 0 };
        let service = match Handle::check(OpenServiceW(manager.0, wide(NAME).as_ptr(), access)) {
            Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => return Ok(()),
            other => other?,
        };
        let mut s: SERVICE_STATUS = std::mem::zeroed();
        let stopped = win::ok(ControlService(service.0, SERVICE_CONTROL_STOP, &mut s));
        let result = match stopped {
            Err(e) if e.raw_os_error() != Some(ERROR_SERVICE_NOT_ACTIVE as i32) => Err(e),
            _ => wait_for(&service, SERVICE_STOPPED),
        };
        if delete {
            win::ok(DeleteService(service.0))?;
        }
        result
    }
}
