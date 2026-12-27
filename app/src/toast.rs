//! Messages that wait in the notification center of Windows until the user has time for them.
//!
//! The symbol next to the clock can show messages as well. But once such a message has left the screen,
//! Windows tells nobody about a click on it. The messages here have a link instead that Windows opens
//! by itself, even hours later or if this program is not running any more.

use crate::win::{self, Object, Pointer, check};
use std::fmt::Write;
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::core::{GUID, HRESULT};

/// The setup tells Windows under this name what this program is called and what it looks like.
pub const ID: &str = "HFSDrive.HFSDrive";
/// Links that start like this lead back to this program. The setup takes care of that, too.
pub const SCHEME: &str = "hfs-drive:";
/// The picture next to the text is in the folder of the program.
const PICTURE: &str = "hfsdrive.png";
/// Belongs to all messages of this program.
const GROUP: &str = "HFS Drive";

const DOCUMENT: GUID = GUID::from_u128(0xf7f3a506_1e87_42d6_bcfb_b8c809fa5494);
const DOCUMENT_IO: GUID = GUID::from_u128(0x6cd0e74e_ee65_4489_9ebf_ca43e87ba637);
const MAKER: GUID = GUID::from_u128(0x04124b20_82c6_4229_b109_fd9ed4662b53);
const TAGGED: GUID = GUID::from_u128(0x9dfb9fd1_143a_490e_90bf_b9fba7132de7);
const MANAGER: GUID = GUID::from_u128(0x50ac103f_d235_4598_bbef_98fe4d1a3ad4);
const MANAGER_2: GUID = GUID::from_u128(0x7ab93c52_0e48_4750_ba9d_1a4113981847);

// Places of the functions in the tables of these objects. The first six are the same everywhere.
const LOAD_XML: usize = 6;
const MAKE: usize = 6;
const SET_TAG: usize = 6;
const SET_GROUP: usize = 8;
const NOTIFIER_FOR: usize = 7;
const SHOW: usize = 6;
const HISTORY: usize = 6;
const REMOVE: usize = 8;
const CLEAR: usize = 12;

type Take = unsafe extern "system" fn(Pointer, Pointer) -> HRESULT;
type Give = unsafe extern "system" fn(Pointer, *mut Pointer) -> HRESULT;
type TakeAndGive = unsafe extern "system" fn(Pointer, Pointer, *mut Pointer) -> HRESULT;

// Missing in the Windows library for Rust, but it has everything to find them.
unsafe extern "system" {
    fn RoActivateInstance(class: Pointer, out: *mut Pointer) -> HRESULT;
    fn RoGetActivationFactory(class: Pointer, interface: *const GUID, out: *mut Pointer) -> HRESULT;
    fn WindowsCreateString(text: *const u16, length: u32, out: *mut Pointer) -> HRESULT;
    fn WindowsDeleteString(text: Pointer) -> HRESULT;
}

/// A text the way these parts of Windows expect it.
struct Text(Pointer);

impl Text {
    fn new(text: &str) -> io::Result<Text> {
        let chars: Vec<u16> = text.encode_utf16().collect();
        let mut out = null_mut();
        check(unsafe { WindowsCreateString(chars.as_ptr(), chars.len() as u32, &mut out) })?;
        Ok(Text(out))
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        unsafe { WindowsDeleteString(self.0) };
    }
}

pub struct Message<'a> {
    /// The message takes the place of an older one with the same tag. At most 16 characters.
    pub tag: &'a str,
    pub title: &'a str,
    pub text: &'a str,
    pub warning: bool,
    /// Where a click leads to.
    pub link: Option<&'a str>,
}

impl Message<'_> {
    /// The message in the language that Windows wants to have it in.
    fn xml(&self, picture: &str) -> String {
        let link = self.link.map_or(String::new(), |l| format!(" activationType=\"protocol\" launch=\"{}\"", plain(l)));
        let sign = if self.warning { "\u{26A0}\u{FE0F} " } else { "" };
        let (title, text, picture) = (plain(self.title), plain(self.text), plain(picture));
        format!(
            "<toast{link}><visual><binding template=\"ToastGeneric\"><text>{sign}{title}</text><text>{text}</text>\
             <image placement=\"appLogoOverride\" src=\"{picture}\"/></binding></visual></toast>"
        )
    }
}

/// Drives can have any name, but some characters have a meaning in XML and others cannot be in there at all.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out += "&amp;",
            '<' => out += "&lt;",
            '>' => out += "&gt;",
            '"' => out += "&quot;",
            '\n' => out.push(c),
            '\0'..'\x20' | '\u{FFFE}' | '\u{FFFF}' => out.push('\u{FFFD}'),
            _ => out.push(c),
        }
    }
    out
}

/// The address of a file on this computer.
fn address_of(file: &Path) -> String {
    let mut out = String::from("file:///");
    for b in file.to_string_lossy().bytes() {
        match b {
            b'\\' => out.push('/'),
            b'/' | b':' | b'.' | b'-' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => out.push(b as char),
            _ => write!(out, "%{b:02X}").expect("there is always room in a string"),
        }
    }
    out
}

/// Name, picture and links come from the setup. Without it, a message would look strange and lead nowhere.
fn is_known() -> bool {
    win::registry_text(HKEY_LOCAL_MACHINE, &format!("SOFTWARE\\Classes\\AppUserModelId\\{ID}"), "DisplayName").is_some()
}

fn factory(class: &str, interface: &GUID) -> io::Result<Object> {
    let class = Text::new(class)?;
    let mut out = null_mut();
    check(unsafe { RoGetActivationFactory(class.0, interface, &mut out) })?;
    Ok(Object(out))
}

fn document(xml: &str) -> io::Result<Object> {
    let class = Text::new("Windows.Data.Xml.Dom.XmlDocument")?;
    let xml = Text::new(xml)?;
    let mut out = null_mut();
    unsafe {
        check(RoActivateInstance(class.0, &mut out))?;
        let document = Object(out);
        let reader = document.with(&DOCUMENT_IO)?;
        check(reader.function::<Take>(LOAD_XML)(reader.0, xml.0))?;
        document.with(&DOCUMENT)
    }
}

/// These objects only work in a thread that has said how it wants to use them. Saying it twice does no harm.
fn prepare() {
    unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
}

/// Shows a message. `false` means that this program was not installed by the setup, and nothing is shown.
pub fn show(message: &Message) -> io::Result<bool> {
    if !is_known() {
        return Ok(false);
    }
    prepare();
    let document = document(&message.xml(&address_of(&std::env::current_exe()?.with_file_name(PICTURE))))?;
    let maker = factory("Windows.UI.Notifications.ToastNotification", &MAKER)?;
    let manager = factory("Windows.UI.Notifications.ToastNotificationManager", &MANAGER)?;
    let (id, tag, group) = (Text::new(ID)?, Text::new(message.tag)?, Text::new(GROUP)?);
    unsafe {
        let mut out = null_mut();
        check(maker.function::<TakeAndGive>(MAKE)(maker.0, document.0, &mut out))?;
        let toast = Object(out);
        let tagged = toast.with(&TAGGED)?;
        check(tagged.function::<Take>(SET_TAG)(tagged.0, tag.0))?;
        check(tagged.function::<Take>(SET_GROUP)(tagged.0, group.0))?;
        let mut out = null_mut();
        check(manager.function::<TakeAndGive>(NOTIFIER_FOR)(manager.0, id.0, &mut out))?;
        let notifier = Object(out);
        check(notifier.function::<Take>(SHOW)(notifier.0, toast.0))?;
    }
    Ok(true)
}

fn history() -> io::Result<Object> {
    prepare();
    let manager = factory("Windows.UI.Notifications.ToastNotificationManager", &MANAGER_2)?;
    let mut out = null_mut();
    check(unsafe { manager.function::<Give>(HISTORY)(manager.0, &mut out) })?;
    Ok(Object(out))
}

/// Takes back the message with this tag.
pub fn remove(tag: &str) -> io::Result<()> {
    if !is_known() {
        return Ok(());
    }
    let (history, tag, group, id) = (history()?, Text::new(tag)?, Text::new(GROUP)?, Text::new(ID)?);
    type Remove = unsafe extern "system" fn(Pointer, Pointer, Pointer, Pointer) -> HRESULT;
    check(unsafe { history.function::<Remove>(REMOVE)(history.0, tag.0, group.0, id.0) })
}

/// Takes back all messages.
pub fn clear() -> io::Result<()> {
    if !is_known() {
        return Ok(());
    }
    let (history, id) = (history()?, Text::new(ID)?);
    check(unsafe { history.function::<Take>(CLEAR)(history.0, id.0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIALIZER: GUID = GUID::from_u128(0x5cc5b382_e6dd_4991_abef_06d8d2e7bd0c);
    const GET_XML: usize = 6;
    const INNER_TEXT: usize = 7;

    unsafe extern "system" {
        fn WindowsGetStringRawBuffer(text: Pointer, length: *mut u32) -> *const u16;
    }

    fn read(document: &Object, place: usize) -> String {
        let all = document.with(&SERIALIZER).unwrap();
        let (mut out, mut length) = (null_mut(), 0);
        unsafe {
            check(all.function::<Give>(place)(all.0, &mut out)).unwrap();
            let text = Text(out);
            let chars = WindowsGetStringRawBuffer(text.0, &mut length);
            String::from_utf16(std::slice::from_raw_parts(chars, length as usize)).unwrap()
        }
    }

    #[test]
    fn windows_understands_every_name() {
        prepare();
        let names = [
            "MACHFS (F:)",
            "Tom & Jerry <\"'>]]><!--",
            "&amp; &#0; %1",
            "Größe 日本 \u{1F600}\u{202E}abc",
            "a\0b\x1Fc\u{FFFE}d\u{FFFF}\re",
            "",
        ];
        for title in names {
            for warning in [false, true] {
                let link = Some("https://example.com/?a=1&b=\"2\"<x>");
                let message = Message { tag: "now", title, text: "first line\nsecond line", warning, link };
                let document = document(&message.xml("file:///C:/a.png")).unwrap_or_else(|e| panic!("{title:?}: {e}"));
                let sign = if warning { "\u{26A0}\u{FE0F} " } else { "" };
                let wanted = title.replace(['\0', '\x1F', '\u{FFFE}', '\u{FFFF}', '\r'], "\u{FFFD}");
                assert_eq!(read(&document, INNER_TEXT), format!("{sign}{wanted}first line\nsecond line"));
                assert!(read(&document, GET_XML).contains("activationType=\"protocol\""));
            }
        }
        let silent = Message { tag: "now", title: "a", text: "b", warning: false, link: None };
        assert!(!read(&document(&silent.xml("")).unwrap(), GET_XML).contains("launch"));
    }

    #[test]
    fn addresses_of_files() {
        let address = |path: &str| address_of(Path::new(path));
        assert_eq!(address("C:\\Program Files\\HFS Drive\\hfsdrive.png"), "file:///C:/Program%20Files/HFS%20Drive/hfsdrive.png");
        assert_eq!(address("D:\\Ü #1\\100%.png"), "file:///D:/%C3%9C%20%231/100%25.png");
    }

    /// If the setup used other names, a click would lead nowhere.
    #[test]
    fn the_setup_uses_the_same_names() {
        let setup = include_str!("../../installer/hfsdrive.iss");
        let scheme = SCHEME.trim_end_matches(':');
        for part in [
            format!("\"SOFTWARE\\Classes\\AppUserModelId\\{ID}\"; ValueType: string; ValueName: \"DisplayName\""),
            format!("\"SOFTWARE\\Classes\\AppUserModelId\\{ID}\"; ValueType: string; ValueName: \"IconUri\"; ValueData: \"{{app}}\\{PICTURE}\""),
            format!("\"SOFTWARE\\Classes\\AppUserModelId\\{ID}\"; ValueType: string; ValueName: \"CustomActivator\""),
            format!("\\{PICTURE}\"; DestDir: \"{{app}}\""),
            format!("\\Notifications\\Settings\\{ID}\"; Flags: dontcreatekey uninsdeletekey"),
            format!("\"SOFTWARE\\Classes\\{scheme}\"; ValueType: string; ValueName: \"URL Protocol\""),
            format!("\"SOFTWARE\\Classes\\{scheme}\\shell\\open\\command\""),
        ] {
            assert!(setup.contains(&part), "{part}");
        }
    }
}
