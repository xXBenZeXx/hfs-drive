//! Finds out whether there is a newer version of this program. It never installs anything by itself.

use crate::{text, win};
use std::ffi::c_void;
use std::fmt;
use std::io;
use std::ptr::{null, null_mut};
use std::time::{SystemTime, UNIX_EPOCH};
use win::wide;
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;

const HOST: &str = "github.com";
/// Leads to the page of the newest version, whose address ends in the version.
const PATH: &str = "/xXBenZeXx/hfs-drive/releases/latest";
/// Milliseconds for each step of the question.
const PATIENCE: i32 = 10_000;

/// Where the user gets the newest version.
pub fn page() -> String {
    format!("https://{HOST}{PATH}")
}

/// A version such as 0.7.1, as the number 7001.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32);

impl Version {
    pub fn parse(text: &str) -> Option<Version> {
        let part = |p: &str| p.parse::<u32>().ok().filter(|n| *n < 1000);
        match text.split('.').map(part).collect::<Option<Vec<u32>>>()?[..] {
            [a, b, c] => Some(Version(a * 1_000_000 + b * 1_000 + c)),
            _ => None,
        }
    }
    /// The version of this program. Special builds never hear about others.
    pub fn own() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version(u32::MAX))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0 / 1_000_000, self.0 / 1_000 % 1_000, self.0 % 1_000)
    }
}

/// What every user's copy of this program remembers about new versions.
pub struct Memory {
    key: String,
    own: Version,
}

impl Memory {
    pub fn of_user() -> Memory {
        Memory { key: "Software\\HFS Drive".into(), own: Version::own() }
    }
    fn get(&self, name: &str) -> Option<u32> {
        win::registry_number(HKEY_CURRENT_USER, &self.key, name)
    }
    fn set(&self, name: &str, value: u32) {
        if let Err(e) = win::set_registry_number(HKEY_CURRENT_USER, &self.key, name, value) {
            crate::log!("a setting could not be saved: {e}");
        }
    }

    pub fn is_on(&self) -> bool {
        self.get("LookForUpdates") != Some(0)
    }
    pub fn switch(&self, on: bool) {
        self.set("LookForUpdates", on as u32);
    }
    /// One question a day is enough.
    pub fn is_due(&self, today: u32) -> bool {
        self.is_on() && self.get("LastLook") != Some(today)
    }
    pub fn remember(&self, newest: Version, today: u32) {
        self.set("LastLook", today);
        self.set("Newest", newest.0);
    }
    /// The newest version, if it is newer than this program.
    pub fn available(&self) -> Option<Version> {
        self.get("Newest").map(Version).filter(|v| self.is_on() && *v > self.own)
    }
    /// The same, until the user has heard about it.
    pub fn untold(&self) -> Option<Version> {
        self.available().filter(|v| Some(v.0) > self.get("Told"))
    }
    pub fn told(&self, version: Version) {
        self.set("Told", version.0);
    }
}

/// Days since 1970.
pub fn today() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| (t.as_secs() / 86_400) as u32)
}

/// Asks GitHub. This can take a while.
pub fn newest() -> io::Result<Version> {
    ask(HOST, 443, WINHTTP_FLAG_SECURE, PATH)
}

struct Web(*mut c_void);

impl Web {
    fn check(h: *mut c_void) -> io::Result<Web> {
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Web(h)) }
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Follows the address to the page of a version. The page itself is not loaded.
fn ask(host: &str, port: u16, flags: WINHTTP_OPEN_REQUEST_FLAGS, path: &str) -> io::Result<Version> {
    let mut address = [0u16; 2048];
    let mut size = size_of_val(&address) as u32;
    unsafe {
        let name = wide(text::NAME);
        let session = Web::check(WinHttpOpen(name.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0))?;
        win::ok(WinHttpSetTimeouts(session.0, PATIENCE, PATIENCE, PATIENCE, PATIENCE))?;
        let server = Web::check(WinHttpConnect(session.0, wide(host).as_ptr(), port, 0))?;
        let (verb, path) = (wide("HEAD"), wide(path));
        let request = WinHttpOpenRequest(server.0, verb.as_ptr(), path.as_ptr(), null(), null(), null(), flags);
        let request = Web::check(request)?;
        win::ok(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        win::ok(WinHttpReceiveResponse(request.0, null_mut()))?;
        win::ok(WinHttpQueryOption(request.0, WINHTTP_OPTION_URL, address.as_mut_ptr().cast(), &mut size))?;
    }
    let address = win::text(&address);
    let version = address.rsplit('/').next().and_then(|v| Version::parse(v.strip_prefix('v')?));
    version.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "this is not the page of a version"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use windows_sys::Win32::System::Registry::RegDeleteTreeW;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions() {
        assert!(v("0.7.1") > v("0.7.0") && v("0.10.0") > v("0.9.9") && v("1.0.0") > v("0.999.999"));
        for t in ["0.7.1", "0.10.0", "12.3.456"] {
            assert_eq!(v(t).to_string(), t);
        }
        for t in ["", "1", "1.2", "1.2.3.4", "1.2.x", "1.2.1000", "1..2", "-1.2.3", "1.2.3-beta", "latest"] {
            assert_eq!(Version::parse(t), None, "{t}");
        }
        assert_eq!(Version::own().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn every_version_is_news_only_once() {
        let m = Memory { key: format!("Software\\HFS Drive Test {} updates", std::process::id()), own: v("0.7.0") };
        let news = |newest, day| {
            m.remember(v(newest), day);
            m.untold()
        };
        assert!(m.is_on() && m.is_due(100) && m.available().is_none());
        assert_eq!(news("0.7.0", 100), None, "this is the version the user has");
        assert!(!m.is_due(100) && m.is_due(101) && m.available().is_none());
        assert_eq!(news("0.7.1", 101), Some(v("0.7.1")));
        assert_eq!(news("0.7.1", 102), Some(v("0.7.1")), "nobody has told the user yet");
        m.told(v("0.7.1"));
        assert_eq!(news("0.7.1", 103), None);
        assert_eq!(m.available(), Some(v("0.7.1")));
        assert_eq!(news("0.8.0", 104), Some(v("0.8.0")));
        m.switch(false);
        assert!(!m.is_on() && !m.is_due(105) && m.available().is_none() && m.untold().is_none());
        m.switch(true);
        assert!(m.is_on() && m.is_due(105));
        // After the update, nothing is left to do.
        assert_eq!(Memory { key: m.key.clone(), own: v("0.8.0") }.available(), None);
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&m.key).as_ptr()) };
    }

    /// Asks a server that sends these answers, one after the other, and returns what it was asked.
    fn asked(answers: &'static [&'static str]) -> (io::Result<Version>, Vec<String>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let requests = std::thread::spawn(move || {
            let mut all = Vec::new();
            for a in answers {
                let mut c = server.accept().unwrap().0;
                let lines = BufReader::new(c.try_clone().unwrap()).lines().map(|l| l.unwrap());
                all.push(lines.take_while(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"));
                write!(c, "HTTP/1.1 {a}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
            all
        });
        (ask("127.0.0.1", port, 0, "/latest"), requests.join().unwrap())
    }

    #[test]
    fn follows_the_address_to_a_version() {
        let (found, requests) = asked(&["302 Found\r\nLocation: /releases/tag/v1.2.3", "200 OK"]);
        assert_eq!(found.unwrap(), v("1.2.3"));
        assert!(requests[0].starts_with("HEAD /latest HTTP/1.1\n"), "{}", requests[0]);
        assert!(requests[1].starts_with("HEAD /releases/tag/v1.2.3 HTTP/1.1\n"), "{}", requests[1]);
        // The server learns the name of the program and nothing else.
        let known = ["Connection:", "User-Agent: HFS Drive", "Host: 127.0.0.1:"];
        for r in &requests {
            assert!(r.lines().skip(1).all(|l| known.iter().any(|k| l.starts_with(k))), "{r}");
        }
        // The project has moved to another address.
        let moved = ["301 Moved Permanently\r\nLocation: /new/latest", "302 Found\r\nLocation: /new/tag/v2.0.0", "200 OK"];
        assert_eq!(asked(Box::leak(Box::new(moved))).0.unwrap(), v("2.0.0"));
    }

    #[test]
    fn other_answers_are_errors() {
        assert!(asked(&["302 Found\r\nLocation: /releases", "200 OK"]).0.is_err());
        assert!(asked(&["503 Service Unavailable"]).0.is_err());
        assert!(asked(&["302 Found\r\nLocation: /tag/v1.2.3-beta", "200 OK"]).0.is_err());
        let nobody = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(ask("127.0.0.1", nobody, 0, "/latest").is_err());
    }
}
