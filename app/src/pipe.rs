//! The connection between the background service and the programs of the users.

use crate::health::Health;
use crate::manager::Manager;
use crate::protocol::{
    CheckEnd, CheckLines, CheckNews, DiskEntry, LONGEST_REQUEST, Reply, Request, Setup, SetupEnd, SetupNews, Snapshot, encode_lines,
};
use crate::win::{self, Owned, wide};
use std::collections::BTreeMap;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use zeroize::{Zeroize, Zeroizing};

/// People who sit in front of the computer may read and write, but not offer a pipe with the
/// same name themselves. Nobody has access over the network.
const SECURITY: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)(A;;0x12008b;;;IU)";
const CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_WRITE_DATA;
const MOST_CONNECTIONS: usize = 100;
/// A sign of life for programs that wait for changes. It also shows whether they still exist.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Time for all disks to describe themselves. One with bad spots can be slow.
const PATIENCE: Duration = Duration::from_secs(15);
/// How long an administrator has time to allow something.
const TIME_TO_ALLOW: Duration = Duration::from_secs(180);

fn offer(name: &str, first: bool) -> io::Result<Owned> {
    unsafe {
        let mut sd = null_mut();
        let text = wide(SECURITY);
        win::ok(ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let pipe = CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 },
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            4096,
            0,
            &attributes,
        );
        let result = Owned::check(pipe);
        LocalFree(sd);
        result
    }
}

/// Answers requests until the program ends.
pub fn serve(manager: Arc<Manager>, name: &str) {
    let is_careful = manager.is_for_everyone();
    serve_with(manager, name, is_careful)
}

/// The same. If it `is_careful`, an administrator has to allow it before a disk is erased.
pub fn serve_with(manager: Arc<Manager>, name: &str, is_careful: bool) {
    static CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
    let mut first = true;
    loop {
        let pipe = match offer(name, first) {
            Ok(p) => p,
            Err(e) => {
                crate::log!("programs cannot connect: {e}");
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        first = false;
        let connected = unsafe { ConnectNamedPipe(pipe.0, null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED };
        if !connected || CONNECTIONS.load(Ordering::Relaxed) >= MOST_CONNECTIONS {
            continue;
        }
        CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        let manager = manager.clone();
        let thread = std::thread::Builder::new().name("connection".into()).spawn(move || {
            // An error only means that the other side is gone.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(&pipe, &manager, is_careful)));
            CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
        });
        if thread.is_err() {
            CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn answer(pipe: &Owned, m: &Manager, is_careful: bool) -> io::Result<()> {
    let mut lines = Lines::default();
    let Some(request) = Request::decode(&lines.next(pipe, LONGEST_REQUEST)?) else { return Ok(()) };
    let reply = match request {
        Request::Watch(letters) => {
            m.letters_of_user(letters);
            let mut seen = u64::MAX;
            loop {
                let (version, snapshot) = m.board().wait(seen, HEARTBEAT);
                seen = version;
                send(pipe, &snapshot.encode())?;
            }
        }
        Request::List => {
            send(pipe, &m.board().snapshot().encode())?;
            return finish(pipe);
        }
        Request::Describe => {
            send(pipe, &encode_lines(&m.describe(PATIENCE)))?;
            return finish(pipe);
        }
        Request::Check { key } => {
            let end = m.check(&key, |done, all| send(pipe, &CheckNews::Progress(done, all).encode()).is_ok());
            send(pipe, &CheckNews::End(end).encode())?;
            return finish(pipe);
        }
        Request::Health { key } => {
            send(pipe, &Health::encode(m.health(&key)))?;
            return finish(pipe);
        }
        Request::Disks => {
            let (all, silent) = m.disks(PATIENCE);
            send(pipe, &DiskEntry::encode_all(&all, silent))?;
            return finish(pipe);
        }
        Request::Setup(setup) => {
            // If it says anything, that means it does not want to go on, but it still wants to know how that ends.
            let mut tell = |done, all| send(pipe, &SetupNews::Progress(done, all).encode()).is_ok() && !wants_something(pipe);
            let is_allowed = !is_careful || is_admin(pipe) || wait_for_permission(pipe, &mut tell)?;
            let end = if is_allowed { m.set_up(setup, tell) } else { SetupEnd::Denied };
            send(pipe, &SetupNews::End(end).encode())?;
            return finish(pipe);
        }
        // Only an administrator who has seen the code can know it.
        Request::Allow { code } => match is_admin(pipe).then(|| waiting().remove(&code)) {
            None => Reply::NeedsAdmin,
            Some(Some(waits)) if waits.send(()).is_ok() => Reply::Done,
            Some(_) => Reply::Unknown,
        },
        Request::Eject { key, force } => m.eject(&key, force),
        Request::Open { key } => m.open(&key),
        Request::Write { key, on, force } => m.set_write(&key, on, force, is_admin(pipe)),
        Request::Unlock { key, password } => m.unlock(&key, password),
    };
    send(pipe, &(reply.encode() + "\n"))?;
    finish(pipe)
}

/// Requests that an administrator has to allow, by their codes.
fn waiting() -> MutexGuard<'static, BTreeMap<String, Sender<()>>> {
    static WAITING: Mutex<BTreeMap<String, Sender<()>>> = Mutex::new(BTreeMap::new());
    WAITING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the other side has sent something else after its request.
fn wants_something(pipe: &Owned) -> bool {
    let mut n = 0;
    let known = unsafe { PeekNamedPipe(pipe.0, null_mut(), 0, null_mut(), &mut n, null_mut()) } != 0;
    !known || n > 0
}

/// Asks for an administrator. Returns whether there was one in time, and ends as soon as nobody waits for the result any more.
fn wait_for_permission(pipe: &Owned, tell: &mut impl FnMut(u64, u64) -> bool) -> io::Result<bool> {
    let code: String = hfsplus::create::new_id().iter().map(|b| format!("{b:02x}")).collect();
    let (allow, allowed) = mpsc::channel();
    waiting().insert(code.clone(), allow);
    struct Forget<'a>(&'a str);
    impl Drop for Forget<'_> {
        fn drop(&mut self) {
            waiting().remove(self.0);
        }
    }
    let _forget = Forget(&code);
    send(pipe, &SetupNews::Permission(code.clone()).encode())?;
    let end = Instant::now() + TIME_TO_ALLOW;
    while Instant::now() < end {
        match allowed.recv_timeout(Duration::from_millis(500)) {
            Ok(()) => return Ok(true),
            Err(RecvTimeoutError::Timeout) if tell(0, 0) => {}
            Err(_) => break,
        }
    }
    Ok(false)
}

/// Waits until the other side has read everything.
fn finish(pipe: &Owned) -> io::Result<()> {
    win::ok(unsafe { FlushFileBuffers(pipe.0) })
}

/// Whether the program on the other side runs with administrator rights.
fn is_admin(pipe: &Owned) -> bool {
    unsafe {
        let mut sid = [0u64; 9];
        let mut size = 72;
        let sid = sid.as_mut_ptr().cast();
        if CreateWellKnownSid(WinBuiltinAdministratorsSid, null_mut(), sid, &mut size) == 0
            || ImpersonateNamedPipeClient(pipe.0) == 0
        {
            return false;
        }
        let mut member = 0;
        let asked = CheckTokenMembership(null_mut(), sid, &mut member);
        if RevertToSelf() == 0 {
            // Never go on with the wrong identity.
            std::process::abort();
        }
        asked != 0 && member != 0
    }
}

fn send(pipe: &Owned, text: &str) -> io::Result<()> {
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        let mut n = 0;
        win::ok(unsafe { WriteFile(pipe.0, rest.as_ptr(), rest.len() as u32, &mut n, null_mut()) })?;
        rest = &rest[n as usize..];
    }
    Ok(())
}

/// Splits what arrives into lines.
#[derive(Default)]
struct Lines {
    /// One of them can be a password.
    received: Zeroizing<Vec<u8>>,
}

impl Lines {
    fn next(&mut self, pipe: &Owned, longest: usize) -> io::Result<Zeroizing<String>> {
        self.received.reserve(LONGEST_REQUEST);
        loop {
            if let Some(end) = self.received.iter().position(|&b| b == b'\n') {
                let line = Zeroizing::new(String::from_utf8_lossy(&self.received[..end]).into_owned());
                self.received.drain(..=end);
                return Ok(line);
            }
            if self.received.len() > longest {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let (mut buf, mut n) = ([0u8; 4096], 0);
            win::ok(unsafe { ReadFile(pipe.0, buf.as_mut_ptr(), 4096, &mut n, null_mut()) })?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.received.extend_from_slice(&buf[..n as usize]);
            buf.zeroize();
        }
    }
}

/// Whether the pipe was made by the system or an administrator. While the service is not running,
/// another program could offer a pipe with the same name to collect passwords.
fn is_the_service(pipe: &Owned) -> bool {
    unsafe {
        let (mut owner, mut sd) = (null_mut(), null_mut());
        let nothing = null_mut();
        let r = GetSecurityInfo(
            pipe.0, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, nothing, null_mut(), null_mut(), &mut sd,
        );
        if r != ERROR_SUCCESS {
            return false;
        }
        let trusted = [WinLocalSystemSid, WinBuiltinAdministratorsSid].iter().any(|&kind| IsWellKnownSid(owner, kind) != 0);
        LocalFree(sd);
        // For tests, the service runs under the account of the user.
        trusted || cfg!(debug_assertions)
    }
}

/// A connection to the background service.
pub struct Client {
    pipe: Owned,
    lines: Lines,
}

impl Client {
    pub fn connect(name: &str, request: &Request) -> io::Result<Client> {
        let end = Instant::now() + Duration::from_secs(3);
        let name = wide(name);
        let pipe = loop {
            // The service may find out who asks, but not act in their name.
            let flags = SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
            let pipe = unsafe {
                Owned::check(CreateFileW(name.as_ptr(), CLIENT_ACCESS, 0, null(), OPEN_EXISTING, flags, null_mut()))
            };
            match pipe {
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < end => unsafe {
                    WaitNamedPipeW(name.as_ptr(), 500);
                },
                other => break other?,
            }
        };
        if matches!(request, Request::Unlock { .. }) && !is_the_service(&pipe) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        send(&pipe, &request.encode())?;
        Ok(Client { pipe, lines: Lines::default() })
    }

    /// Waits for the next list of drives.
    pub fn snapshot(&mut self) -> io::Result<Snapshot> {
        let mut s = Snapshot::default();
        loop {
            let line = self.lines.next(&self.pipe, 1 << 16)?;
            if line.is_empty() {
                return Ok(s);
            }
            s.add_line(&line);
        }
    }

    pub fn reply(&mut self) -> io::Result<Reply> {
        Ok(Reply::decode(&self.lines.next(&self.pipe, 1 << 16)?))
    }
}

pub fn list(name: &str) -> io::Result<Snapshot> {
    Client::connect(name, &Request::List)?.snapshot()
}

/// Facts about all disks, for a report about an error.
pub fn describe(name: &str) -> io::Result<Vec<String>> {
    let mut c = Client::connect(name, &Request::Describe)?;
    let mut out = Vec::new();
    loop {
        let line = c.lines.next(&c.pipe, 1 << 16)?;
        if line.is_empty() {
            return Ok(out);
        }
        out.push(line.to_string());
    }
}

/// Looks for errors on a volume. `tell` hears several times per second how much is done, and how much there is. If it returns
/// false, the check ends.
pub fn check(name: &str, key: &str, mut tell: impl FnMut(u64, u64) -> bool) -> io::Result<CheckEnd> {
    let mut c = Client::connect(name, &Request::Check { key: key.into() })?;
    let mut lines = CheckLines::default();
    loop {
        match lines.add(&c.lines.next(&c.pipe, 1 << 16)?) {
            // The service notices that nobody is there any more.
            Some(CheckNews::Progress(done, all)) if !tell(done, all) => return Ok(CheckEnd::Stopped),
            Some(CheckNews::End(end)) => return Ok(end),
            _ => {}
        }
    }
}

/// What the disk with this volume says about its hardware. Nothing if it does not know that.
pub fn health(name: &str, key: &str) -> io::Result<Option<Health>> {
    let mut c = Client::connect(name, &Request::Health { key: key.into() })?;
    Health::decode(&c.lines.next(&c.pipe, 1 << 16)?).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// All disks that can be erased, and how many others do not answer.
pub fn disks(name: &str) -> io::Result<(Vec<DiskEntry>, usize)> {
    let mut c = Client::connect(name, &Request::Disks)?;
    let mut out = Default::default();
    loop {
        let line = c.lines.next(&c.pipe, 1 << 16)?;
        if line.is_empty() {
            return Ok(out);
        }
        DiskEntry::add_line(&mut out, &line);
    }
}

/// Erases a disk and sets it up for a Mac. If an administrator is needed, `allow` gets the code for [`Request::Allow`] and returns
/// whether it was allowed. `tell` is the same as for [`check`].
pub fn set_up(name: &str, setup: Setup, allow: impl FnOnce(&str) -> bool, mut tell: impl FnMut(u64, u64) -> bool) -> io::Result<SetupEnd> {
    let mut c = Client::connect(name, &Request::Setup(setup))?;
    let (mut allow, mut is_wanted) = (Some(allow), true);
    loop {
        match SetupNews::decode(&c.lines.next(&c.pipe, 1 << 16)?) {
            Some(SetupNews::Permission(code)) => {
                if !allow.take().is_some_and(|f| f(&code)) {
                    return Ok(SetupEnd::Denied);
                }
            }
            Some(SetupNews::Progress(done, all)) => {
                if is_wanted && !tell(done, all) {
                    // The service stops and says how far it was.
                    is_wanted = false;
                    send(&c.pipe, "stop\n")?;
                }
            }
            Some(SetupNews::End(end)) => return Ok(end),
            None => {}
        }
    }
}

/// Sends a command and waits until it was carried out.
pub fn ask(name: &str, request: &Request) -> io::Result<Reply> {
    Client::connect(name, request)?.reply()
}
