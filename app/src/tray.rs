//! The symbol next to the clock. It shows which Mac drives are there and carries out what the
//! user wants. The work itself is done by the background service. Only disk images are opened here,
//! because they can be in places that nobody but the user may read.

use crate::dialog::{self, ABOUT, CHOICE, Dialog, OPEN_IMAGE, REPORT, SETUP};
use crate::manager::{Manager, number_of};
use crate::protocol::{Entry, Notice, PIPE, Problem, Reply, Request, Snapshot, State};
use crate::win::{self, Owned, wide};
use crate::update::{self, Memory, Version};
use crate::{check, choose, explorer, password, pipe, report, save, setup, t, text, toast};
use hfsplus::image::is_image;
use hfsplus::volume::ReadOnly;
use std::cell::RefCell;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, QueryDosDeviceW};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "HfsDriveTray";
const WM_TRAY: u32 = WM_APP + 1;
const WM_NEWS: u32 = WM_APP + 2;
const WM_ANSWER: u32 = WM_APP + 3;
const WM_CALL: u32 = WM_APP + 4;
const WM_SAVED: u32 = WM_APP + 5;
const WM_IMAGES: u32 = WM_APP + 6;
const WM_FOUND: u32 = WM_APP + 7;
const WM_VERSION: u32 = WM_APP + 8;
const WM_CLICKED: u32 = WM_APP + 9;
/// Chosen with the keyboard. Missing in the Windows library for Rust.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
/// Time for the user to read a message although no drive is left.
const LINGER: u32 = 20_000;
/// Drives that appear within this time share a message, because Windows only shows the last one.
const TOGETHER: Duration = Duration::from_secs(5);
/// With more drives than this, a menu or a message with all of them would be too long.
const MANY: usize = 4;
/// So many of them are in a window at the same time.
const PAGE: usize = 6;
/// Opening an image is worth a message if it takes longer than this.
const LONG: u32 = 2_000;
/// Looking for a new version of this program has to wait until the message about a new drive is gone.
const SOON: u32 = 30_000;
/// Time until the next try, as long as a drive is there.
const LATER: u32 = 3_600_000;
/// Time for images to describe themselves for a report.
const PATIENCE: Duration = Duration::from_secs(15);

// Numbers of the timers.
const LINGER_TIMER: usize = 1;
const LONG_TIMER: usize = 2;
const UPDATE_TIMER: usize = 3;

/// Tag of the messages about what is there right now. A new one takes the place of the last one, and they
/// disappear together with the symbol.
const NOW: &str = "now";
/// Tag of the message about a new version of this program.
const VERSION: &str = "version";
/// Marks the number of a volume that comes from another copy of this program. A path has no mark.
const CLICKED: usize = 1;

/// What another program, usually the Explorer or the setup, wants from this one.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// Started together with Windows.
    Nothing,
    Show,
    Quit,
    /// Opens a disk image or a backup.
    Open(PathBuf),
    /// Somebody clicked a message about this volume.
    Clicked(String),
    /// The command of the Explorer for the drive with this letter.
    Eject(char),
}

/// What the Explorer puts in front of the drive.
pub const EJECT: &str = "--eject";
/// Numbers of calls to eject a drive. The letters are counted from here.
const EJECT_A: usize = 100;

impl Call {
    pub fn parse(args: &[OsString]) -> Call {
        if let [link] = args && let Some(call) = link.to_str().and_then(Call::from_link) {
            return call;
        }
        match args {
            [a] if a == "--background" => Call::Nothing,
            [a] if a == "--quit" => Call::Quit,
            [a, drive] if a == EJECT => match drive.to_string_lossy().as_bytes() {
                [l, b':'] | [l, b':', b'\\'] if l.is_ascii_alphabetic() => Call::Eject(l.to_ascii_uppercase() as char),
                _ => Call::Show,
            },
            [path] => Call::Open(std::path::absolute(path).unwrap_or(path.into())),
            _ => Call::Show,
        }
    }
    /// Links usually come from messages of this program, but any web page can have one with anything in it.
    fn from_link(link: &str) -> Option<Call> {
        let start = link.get(..toast::SCHEME.len())?;
        if !start.eq_ignore_ascii_case(toast::SCHEME) {
            return None;
        }
        let key = &link[start.len()..];
        let is_key = !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        Some(if is_key { Call::Clicked(key.into()) } else { Call::Show })
    }
    fn number(&self) -> usize {
        match self {
            Call::Nothing | Call::Open(_) | Call::Clicked(_) => 0,
            Call::Show => 1,
            Call::Quit => 2,
            Call::Eject(letter) => EJECT_A + (*letter as usize - 'A' as usize),
        }
    }
    fn from_number(n: usize) -> Call {
        match n {
            1 => Call::Show,
            2 => Call::Quit,
            EJECT_A.. if n < EJECT_A + 26 => Call::Eject((b'A' + (n - EJECT_A) as u8) as char),
            _ => Call::Nothing,
        }
    }
}

/// What a click on a message does.
#[derive(Debug, Default, PartialEq)]
enum Click {
    #[default]
    Nothing,
    /// Leads to these volumes.
    Volumes(Vec<String>),
    /// Opens the page with the new version.
    Download,
}

impl Click {
    /// The same as a link.
    fn link(&self) -> Option<String> {
        match self {
            Click::Nothing => None,
            Click::Volumes(keys) => Some(toast::SCHEME.to_owned() + if let [key] = &keys[..] { key } else { "all" }),
            Click::Download => Some(update::page()),
        }
    }
}

struct App {
    window: HWND,
    /// `None` if the service does not respond.
    snapshot: Option<Snapshot>,
    images: Arc<Manager>,
    /// What [`Self::images`] had to say at the last look.
    opened: Snapshot,
    /// The first answer of the service has arrived.
    started: bool,
    visible: bool,
    lingering: bool,
    last_notice: u64,
    /// Drive letters at the last look.
    letters: u32,
    /// Letters for which the Explorer has the symbol and the command "Eject", as soon as that is certain.
    shown: Option<Vec<char>>,
    /// What a click on the message of the symbol does.
    click: Click,
    /// Volumes that have just appeared.
    announced: Vec<(Instant, String)>,
    /// Volume the window for the password is about.
    asking: Option<String>,
    /// Has to wait until the service has answered.
    waiting: Option<Call>,
    taskbar_created: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Menus and dialogs let other messages through while they are open. So nothing of that kind
/// may happen in here.
fn app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with_borrow_mut(|a| f(a.as_mut().expect("the window exists")))
}

fn entries() -> Vec<Entry> {
    app(|a| a.snapshot.iter().chain([&a.opened]).flat_map(|s| s.entries.clone()).collect())
}

/// The volumes in an image.
fn entries_of(image: u32) -> Vec<Entry> {
    entries().into_iter().filter(|e| number_of(&e.key) == image).collect()
}

fn entry(key: &str) -> Option<Entry> {
    entries().into_iter().find(|e| e.key == key)
}

fn copy_text<const N: usize>(to: &mut [u16; N], text: &str) {
    let mut chars: Vec<u16> = text.encode_utf16().collect();
    if chars.len() >= N {
        chars.truncate(N - 2);
        if chars.last().is_some_and(|c| (0xD800..0xDC00).contains(c)) {
            chars.pop();
        }
        chars.push(0x2026);
    }
    to[..chars.len()].copy_from_slice(&chars);
}

// ---- the symbol ----

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    d.hWnd = window;
    d.uID = 1;
    d
}

/// Shows the symbol if there is something to show, with the drives as its description.
fn update_icon() {
    let list = entries();
    let (window, was_visible, lingering) = app(|a| (a.window, a.visible, a.lingering));
    let visible = !list.is_empty() || lingering;
    let mut d = icon_data(window);
    unsafe {
        if visible {
            let lines: Vec<String> =
                list.iter().map(|e| format!("{}: {}", text::name(e), text::state(e))).collect();
            let tip = if lines.is_empty() { text::NAME.into() } else { lines.join("\n") };
            d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            d.uCallbackMessage = WM_TRAY;
            d.hIcon = dialog::program_icon(false);
            copy_text(&mut d.szTip, &tip);
            if !was_visible || Shell_NotifyIconW(NIM_MODIFY, &d) == 0 {
                Shell_NotifyIconW(NIM_ADD, &d);
                d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &d);
            }
            DestroyIcon(d.hIcon);
        } else if was_visible {
            Shell_NotifyIconW(NIM_DELETE, &d);
            let _ = toast::remove(NOW);
        }
    }
    app(|a| a.visible = visible);
}

/// Windows fetches the picture of a message a little later, and shows nothing at all if it is
/// gone by then. So there is one for the whole time the program runs.
fn message_icon() -> HICON {
    static ICON: OnceLock<usize> = OnceLock::new();
    *ICON.get_or_init(|| dialog::program_icon(true) as usize) as HICON
}

/// Shows a message about these volumes, or about something else that is going on.
fn message(about: &[Entry], title: &str, body: &str, warning: bool) {
    let click = if about.is_empty() { Click::Nothing } else { Click::Volumes(about.iter().map(|e| e.key.clone()).collect()) };
    tell(NOW, click, title, body, warning);
}

fn tell(tag: &str, click: Click, title: &str, body: &str, warning: bool) {
    let window = app(|a| {
        a.lingering = true;
        a.window
    });
    unsafe { SetTimer(window, LINGER_TIMER, LINGER, None) };
    update_icon();
    match toast::show(&toast::Message { tag, title, text: body, warning, link: click.link().as_deref() }) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => crate::log!("Windows did not take a message, so the symbol shows it: {e}"),
    }
    app(|a| a.click = click);
    let mut d = icon_data(window);
    d.uFlags = NIF_INFO;
    copy_text(&mut d.szInfoTitle, title);
    copy_text(&mut d.szInfo, body);
    unsafe {
        if warning {
            d.dwInfoFlags = NIIF_WARNING;
        } else {
            d.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON;
            d.hBalloonIcon = message_icon();
        }
        Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

// ---- news from the service ----

fn announce_all(all: &[Entry]) {
    let n = all.len();
    let line = |e: &Entry| match e.letter {
        Some(_) => text::name(e),
        None => format!("{}: {}", text::name(e), text::state(e)),
    };
    // Windows only shows a few lines.
    let list = all.iter().map(line).collect::<Vec<_>>().join(if n > MANY { ", " } else { "\n" });
    message(all, &t!("{n} Mac drives", "{n} Mac-Laufwerke"), &list, false);
}

fn announce(e: &Entry) {
    if e.state == State::Opening || e.state.is_ejected() {
        return;
    }
    let recent: Vec<String> = app(|a| {
        a.announced.retain(|(when, key)| when.elapsed() < TOGETHER && *key != e.key);
        a.announced.push((Instant::now(), e.key.clone()));
        a.announced.iter().map(|(_, key)| key.clone()).collect()
    });
    let together: Vec<Entry> = entries().into_iter().filter(|e| recent.contains(&e.key)).collect();
    // Something that is wrong is worth a message of its own.
    if together.len() > 1 && !is_bad(e.state) {
        return announce_all(&together);
    }
    let about = std::slice::from_ref(e);
    match e.state {
        State::Ready(Some(reason @ (ReadOnly::OldDamaged | ReadOnly::ListDamaged | ReadOnly::ChangesLost))) => {
            let text = match reason {
                ReadOnly::ChangesLost => t!(
                    "The newest changes cannot be read, so files that were changed last may be missing or old. Click here to save everything that is left.",
                    "Die neuesten Änderungen sind nicht lesbar. Zuletzt geänderte Dateien fehlen vielleicht oder sind älter. Hier klicken, um alles zu sichern, was noch da ist.",
                ),
                _ => t!(
                    "The list of files is damaged, so some files may be missing. Click here to save everything that is left.",
                    "Die Liste der Dateien ist beschädigt. Vielleicht fehlen einzelne Dateien. Hier klicken, um alles zu sichern, was noch da ist.",
                ),
            };
            tell(&tag_of(&e.key), Click::Volumes(vec![e.key.clone()]), &text::name(e), &text, true);
        }
        state if is_bad(state) => {
            tell(&tag_of(&e.key), Click::Volumes(vec![e.key.clone()]), &text::name(e), &text::explanation(e), true);
        }
        State::Ready(None) => message(
            about,
            &text::name(e),
            &t!("Files can be copied and changed. Click here to open the drive.", "Dateien lassen sich kopieren und ändern. Hier klicken, um das Laufwerk zu öffnen."),
            false,
        ),
        State::Ready(Some(ReadOnly::Requested | ReadOnly::Apfs | ReadOnly::ApfsSpecial | ReadOnly::OldFormat)) if !e.write => message(
            about,
            &text::name(e),
            &t!("Files can be copied from this drive. Click here to open it.", "Dateien lassen sich von diesem Laufwerk kopieren. Hier klicken, um es zu öffnen."),
            false,
        ),
        State::Encrypted => message(
            about,
            &text::name(e),
            &t!("This drive is encrypted. Click here to enter the password.", "Dieses Laufwerk ist verschlüsselt. Hier klicken, um das Passwort einzugeben."),
            false,
        ),
        _ => message(about, &text::name(e), &text::explanation(e), !matches!(e.state, State::Ready(_))),
    }
}

/// The drive has turned out to be damaged, or writing has failed.
fn is_bad(s: State) -> bool {
    s.has_gaps() || matches!(s, State::Ready(Some(ReadOnly::WriteFailed | ReadOnly::MarkedDamaged)))
}

/// Tag of the message that something is wrong with a volume. It must not take the place of the one about another volume.
fn tag_of(key: &str) -> String {
    format!("damage {key}")
}

/// Nobody has to hear any more that something is wrong with a volume that is not there.
fn forget_damage(before: &[Entry], after: &[Entry]) {
    let is_there = |key: &str| after.iter().any(|e| e.key == key && matches!(e.state, State::Ready(_)));
    for e in before.iter().filter(|e| is_bad(e.state) && !is_there(&e.key)) {
        let _ = toast::remove(&tag_of(&e.key));
    }
}

/// Whether two entries are about the same drive, as far as the Explorer cares. It would close all of its windows if it
/// had to hear that the drive is a new one, only because some damage turned out.
fn is_same_drive(old: &Entry, new: &Entry) -> bool {
    let is_same_state = old.state == new.state || matches!(old.state, State::Ready(_)) && is_bad(new.state);
    (&old.key, &old.label) == (&new.key, &new.label) && is_same_state
}

fn notify_explorer(letter: char, event: SHCNE_ID) {
    let path = wide(format!("{letter}:\\"));
    unsafe { SHChangeNotify(event as i32, SHCNF_PATHW, path.as_ptr().cast(), null()) };
}

/// The Explorer has the symbol and the command "Eject" for these drives, and for no others.
fn update_explorer(drives: &[Entry]) {
    let mut letters: Vec<char> = drives.iter().filter_map(|e| e.letter).collect();
    letters.sort();
    if app(|a| a.shown.as_ref() == Some(&letters)) {
        return;
    }
    if let Err(e) = explorer::show(explorer::CLASSES, &letters) {
        crate::log!("the Explorer does not get the symbol and the command for Mac drives: {e}");
    }
    let before = app(|a| a.shown.replace(letters.clone())).unwrap_or_default();
    // It keeps the symbol it has seen first, and it may have been faster than this program.
    ('A'..='Z').filter(|l| before.contains(l) != letters.contains(l)).for_each(|l| notify_explorer(l, SHCNE_UPDATEITEM));
}

/// The Explorer does not always notice by itself that a drive has come or gone.
fn tell_explorer(before: &[Entry], after: &[Entry]) {
    update_explorer(&entries());
    let letters = unsafe { GetLogicalDrives() };
    let gone = app(|a| std::mem::replace(&mut a.letters, letters)) & !letters;
    let find = |list: &[Entry], l: char| list.iter().find(|e| e.letter == Some(l)).cloned();
    for l in 'D'..='Z' {
        let (old, new) = (find(before, l), find(after, l));
        // The service takes away letters behind which there is nothing to see.
        let is_gone = gone >> (l as u32 - 'A' as u32) & 1 != 0;
        let is_same = match (&old, &new) {
            (Some(old), Some(new)) => is_same_drive(old, new),
            (old, new) => old.is_none() && new.is_none(),
        };
        if is_same && !is_gone {
            continue;
        }
        if old.is_some() || is_gone {
            notify_explorer(l, SHCNE_DRIVEREMOVED);
        }
        if new.is_some() {
            notify_explorer(l, SHCNE_DRIVEADD);
        }
    }
}

fn on_news(new: Option<Snapshot>) {
    let (old, first) = app(|a| {
        let first = !a.started;
        a.started |= new.is_some();
        (std::mem::replace(&mut a.snapshot, new.clone()), first)
    });
    let old = old.unwrap_or_default();
    let Some(new) = new else {
        tell_explorer(&old.entries, &[]);
        return update_icon();
    };
    tell_explorer(&old.entries, &new.entries);
    update_icon();
    if is_open_again(&old.entries, &new.entries) {
        let _ = toast::remove(NOW);
    }
    forget_damage(&old.entries, &new.entries);
    look_for_version_soon(&old.entries, &new.entries);
    let last = app(|a| std::mem::replace(&mut a.last_notice, new.notices.last().map_or(0, |n| n.0)));
    if first {
        // Everything up to now happened before the user logged in.
        if let Some(call) = app(|a| a.waiting.take()) {
            on_call(call);
        }
        return;
    }
    let before = |key: &str| old.entries.iter().find(|o| o.key == key);
    let damaged: Vec<&Entry> = new.entries.iter().filter(|e| has_new_gaps(before(&e.key), e)).collect();
    damaged.iter().for_each(|e| save::on_damage(e));
    for e in &new.entries {
        let is_new = before(&e.key).is_none_or(|o| o.state == State::Opening);
        let has_failed = has_failed(before(&e.key), e, &damaged) && !check::is_about(&e.key);
        // Somebody who has just set up a drive sees the result anyway.
        let is_new = is_new && !setup::is_about(number_of(&e.key));
        if is_new || damaged.contains(&e) || has_failed {
            announce(e);
        }
    }
    show_notices(&new.notices, last);
}

/// Writing has ended for another reason than a damaged list of files. If that is only the case because of `damaged`, which
/// is next to it in the same container, the message about that one is enough.
fn has_failed(before: Option<&Entry>, now: &Entry, damaged: &[&Entry]) -> bool {
    let container = |e: &Entry| e.key.splitn(3, '.').take(2).map(String::from).collect::<Vec<_>>();
    match (before.map(|o| o.state), now.state) {
        (Some(State::Ready(old)), State::Ready(new @ Some(ReadOnly::WriteFailed))) => old != new,
        (Some(State::Ready(None)), State::Ready(Some(ReadOnly::MarkedDamaged))) => {
            !damaged.iter().any(|d| container(d) == container(now))
        }
        _ => false,
    }
}

/// Damage in the list of files only turns out when somebody opens the folder.
fn has_new_gaps(before: Option<&Entry>, now: &Entry) -> bool {
    now.state.has_gaps() && before.is_some_and(|o| matches!(o.state, State::Ready(_)) && o.state != now.state)
}

/// Messages stay in the list of Windows. "The drive can be unplugged now" must not still be there
/// when the drive is in use again.
fn is_open_again(before: &[Entry], after: &[Entry]) -> bool {
    after.iter().any(|e| !e.state.is_ejected() && before.iter().any(|o| o.key == e.key && o.state.is_ejected()))
}

/// Shows all notices with a higher number than `last`. They wait until the user has seen them.
fn show_notices(all: &[(u64, Notice, String)], last: u64) {
    for (number, kind, label) in all.iter().filter(|n| n.0 > last) {
        if *kind == Notice::Changed {
            save::on_change(label);
        }
        let (title, body) = text::notice(*kind, label);
        tell(&format!("notice {}", number % 1_000_000), Click::Nothing, &title, &body, true);
    }
}

// ---- new versions ----

/// Somebody who uses a new drive or image is there to hear about a new version as well.
fn look_for_version_soon(before: &[Entry], after: &[Entry]) {
    if after.iter().any(|e| before.iter().all(|o| o.key != e.key)) {
        unsafe { SetTimer(app(|a| a.window), UPDATE_TIMER, SOON, None) };
    }
}

fn look_for_version() {
    let window = app(|a| a.window);
    if !entries().is_empty() {
        unsafe { SetTimer(window, UPDATE_TIMER, LATER, None) };
    }
    let memory = Memory::of_user();
    if memory.untold().is_some() {
        tell_about_version();
    } else if memory.is_due(update::today()) {
        let window = window as usize;
        std::thread::spawn(move || {
            // Without a connection to the internet there will be another time.
            if let Ok(newest) = update::newest() {
                unsafe { PostMessageW(window as HWND, WM_VERSION, newest.0 as usize, 0) };
            }
        });
    }
}

fn tell_about_version() {
    let memory = Memory::of_user();
    let Some(newest) = memory.untold() else { return };
    let (window, busy) = app(|a| (a.window, a.lingering));
    if busy {
        // It would take the place of another message.
        unsafe { SetTimer(window, UPDATE_TIMER, SOON, None) };
        return;
    }
    tell(
        VERSION,
        Click::Download,
        &t!("HFS Drive {newest} is available", "HFS Drive {newest} ist verfügbar"),
        &t!("Click here to open the download page.", "Hier klicken, um die Download-Seite zu öffnen."),
        false,
    );
    memory.told(newest);
}

// ---- disk images ----

/// Something about the images is different.
fn on_images() {
    let (old, new, asking) = app(|a| {
        let new = a.images.board().snapshot();
        (std::mem::replace(&mut a.opened, new.clone()), new, a.asking.as_ref().map(|k| number_of(k)))
    });
    if old == new {
        return;
    }
    tell_explorer(&old.entries, &new.entries);
    update_icon();
    forget_damage(&old.entries, &new.entries);
    look_for_version_soon(&old.entries, &new.entries);
    show_notices(&new.notices, old.notices.last().map_or(0, |n| n.0));
    for e in new.entries.iter().filter(|e| has_new_gaps(old.entries.iter().find(|o| o.key == e.key), e)) {
        save::on_damage(e);
        announce(e);
    }
    let mut numbers: Vec<u32> = new.entries.iter().map(|e| number_of(&e.key)).collect();
    numbers.dedup();
    // While the window for a password is open, the answer to it takes care of the rest.
    for number in numbers.into_iter().filter(|n| asking != Some(*n)) {
        let all: Vec<&Entry> = new.entries.iter().filter(|e| number_of(&e.key) == number).collect();
        if all.iter().any(|e| e.state == State::Opening) {
            unsafe { SetTimer(app(|a| a.window), LONG_TIMER, LONG, None) };
            continue;
        }
        let is_new = |e: &&&Entry| {
            let before = old.entries.iter().find(|o| o.key == e.key);
            before.is_none_or(|o| o.state != e.state && matches!(o.state, State::Opening | State::Encrypted))
        };
        on_opened(&all.iter().filter(is_new).map(|e| (*e).clone()).collect::<Vec<_>>());
    }
}

/// The user wants to see what is in an image, and now it is there.
fn on_opened(volumes: &[Entry]) {
    // The Explorer does not say that something is missing.
    volumes.iter().filter(|e| e.state.has_gaps()).for_each(announce);
    match volumes {
        [] => {}
        [e] if matches!(e.state, State::Ready(_)) => run_action(Action::Open, e),
        [e] if dialog::is_open() => message(volumes, &text::name(e), &text::explanation(e), false),
        [e] => show_entry(e),
        all => announce_all(all),
    }
}

/// On a slow network, the user should see that something happens.
fn on_long_wait() {
    if let Some(e) = entries().iter().find(|e| e.image && e.state == State::Opening) {
        message(&[], &text::name(e), &t!("Is being opened. This can take a moment.", "Wird geöffnet. Das kann einen Moment dauern."), false);
    }
}

/// The backups or images in a place that the user has chosen. On a NAS, the folder with a backup is
/// easily taken for the backup itself, and the other way round.
fn find_images(path: &Path) -> Vec<PathBuf> {
    let around = path.parent().filter(|p| is_image(p));
    if let Some(folder) = around {
        return vec![folder.into()];
    }
    if !path.is_dir() || is_image(path) {
        return vec![path.into()];
    }
    match std::fs::read_dir(path) {
        Ok(all) => all.flatten().map(|e| e.path()).filter(|p| is_image(p)).collect(),
        // Opening it leads to the same error, and then the user hears about it.
        Err(_) => vec![path.into()],
    }
}

fn open_image(path: PathBuf) {
    let (window, images) = app(|a| (a.window as usize, a.images.clone()));
    std::thread::spawn(move || {
        images.letters_of_user(own_letters());
        post(window, WM_FOUND, find_images(&path));
    });
}

fn on_found(found: Vec<PathBuf>) {
    if found.len() != 1 && dialog::is_open() {
        return;
    }
    let path = match &found[..] {
        [] => {
            let d = Dialog {
                headline: t!("No backup found", "Kein Backup gefunden"),
                text: t!(
                    "A Time Machine backup on a NAS is a folder whose name ends in .sparsebundle or .backupbundle.",
                    "Ein Time-Machine-Backup auf einem NAS ist ein Ordner, dessen Name auf .sparsebundle oder .backupbundle endet.",
                ),
                warning: true,
                ..Dialog::default()
            };
            d.show();
            return;
        }
        [only] => only,
        all => {
            let name = |p: &PathBuf| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let d = Dialog {
                headline: t!("Which backup should be opened?", "Welches Backup soll geöffnet werden?"),
                choices: (0..).zip(all).map(|(i, p)| (CHOICE + i, name(p), String::new())).collect(),
                ..Dialog::default()
            };
            match all.get((d.show() - CHOICE) as usize) {
                Some(p) => p,
                None => return,
            }
        }
    };
    let number = app(|a| a.images.clone()).open_image(path);
    // It may be open already.
    let known = entries_of(number);
    if known.iter().all(|e| e.state != State::Opening) {
        on_opened(&known);
    }
}

/// Lets the user choose what to open.
fn show_open_image() {
    let d = Dialog {
        headline: t!("Open a disk image or a backup", "Abbild oder Backup öffnen"),
        text: t!("It is only read, so nothing in it can change.", "Es wird nur gelesen. Ändern kann sich darin nichts."),
        choices: vec![
            (CHOICE, t!("Disk image", "Abbild"), t!("A file, usually with the ending .dmg or .sparseimage.", "Eine Datei, meistens mit der Endung .dmg oder .sparseimage.")),
            (
                CHOICE + 1,
                t!("Time Machine backup on a NAS", "Time-Machine-Backup auf einem NAS"),
                t!("A folder with the ending .sparsebundle or .backupbundle.", "Ein Ordner mit der Endung .sparsebundle oder .backupbundle."),
            ),
        ],
        ..Dialog::default()
    };
    let path = match d.show() {
        CHOICE => choose::image(),
        n if n == CHOICE + 1 => choose::folder(),
        _ => None,
    };
    if let Some(path) = path {
        open_image(path);
    }
}

/// Stays connected to the images as long as the program runs.
fn listen_to_images(window: usize, images: &Manager) {
    let (mut seen, mut known) = (0, 0);
    loop {
        seen = images.board().wait(seen, Duration::from_secs(3600)).0;
        unsafe { PostMessageW(window as HWND, WM_IMAGES, 0, 0) };
        // The service must not take the same letters for something else.
        let letters = images.letters();
        if letters != std::mem::replace(&mut known, letters) {
            let _ = pipe::Client::connect(PIPE, &Request::Watch(own_letters() | letters));
        }
    }
}

/// Letters that only this user has, such as network drives. The service cannot see them.
fn own_letters() -> u32 {
    let mask = unsafe { GetLogicalDrives() };
    let mut own = 0;
    for i in 3..26u32 {
        let letter = (b'A' + i as u8) as char;
        let known = mask >> i & 1 != 0 && unsafe {
            const DRIVE_REMOTE: u32 = 4;
            let mut target = [0u16; 512];
            QueryDosDeviceW(wide(format!("{letter}:")).as_ptr(), target.as_mut_ptr(), 512);
            GetDriveTypeW(wide(format!("{letter}:\\")).as_ptr()) == DRIVE_REMOTE
                || win::text(&target).starts_with("\\??\\")
        };
        // Network drives that are not connected at the moment.
        let planned = unsafe {
            let (key, name) = (wide(format!("Network\\{letter}")), wide("RemotePath"));
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), null_mut(), null_mut())
                == ERROR_SUCCESS
        };
        if known || planned {
            own |= 1 << i;
        }
    }
    own
}

fn post<T>(window: usize, message: u32, content: T) {
    let content = Box::into_raw(Box::new(content));
    unsafe {
        if PostMessageW(window as HWND, message, 0, content as LPARAM) == 0 {
            drop(Box::from_raw(content));
        }
    }
}

/// Stays connected to the service as long as the program runs.
fn listen(window: usize, images: &Manager) {
    let own_letters = || own_letters() | images.letters();
    let mut connected = true;
    loop {
        let letters = own_letters();
        if let Ok(mut c) = pipe::Client::connect(PIPE, &Request::Watch(letters)) {
            while let Ok(s) = c.snapshot() {
                connected = true;
                post(window, WM_NEWS, Some(s));
                if own_letters() != letters {
                    break;
                }
            }
        }
        // Being gone for a moment is normal.
        std::thread::sleep(Duration::from_millis(if connected { 500 } else { 3000 }));
        if pipe::list(PIPE).is_err() && std::mem::take(&mut connected) {
            post(window, WM_NEWS, None::<Snapshot>);
        }
    }
}

// ---- commands ----

struct Answer {
    request: Request,
    /// The volume as it was before.
    entry: Entry,
    reply: io::Result<Reply>,
    /// The volume afterwards, if it is still there.
    after: Option<Entry>,
    /// The user was looking at the window for the password until now.
    expected: bool,
}

/// Lets the service do something without blocking the symbol. It never hears about images.
fn perform(request: Request, entry: Entry) {
    let (window, images) = app(|a| (a.window as usize, a.images.clone()));
    std::thread::spawn(move || {
        if entry.image {
            let reply = Ok(perform_with_image(&images, &request));
            return post(window, WM_ANSWER, Answer { request, entry, reply, after: None, expected: false });
        }
        let reply = match pipe::ask(PIPE, &request) {
            Ok(Reply::NeedsAdmin) => ask_as_admin(&request),
            r => r,
        };
        let after = pipe::list(PIPE).ok().and_then(|s| s.entries.into_iter().find(|e| e.key == entry.key));
        post(window, WM_ANSWER, Answer { request, entry, reply, after, expected: false });
    });
}

fn perform_with_image(images: &Manager, request: &Request) -> Reply {
    match request {
        Request::Unlock { key, password } => images.unlock(key, password.clone()),
        Request::Eject { key, force } => {
            let reply = images.eject(key, *force);
            if reply == Reply::Done {
                images.close_image(number_of(key));
            }
            reply
        }
        _ => Reply::Unknown,
    }
}

/// Windows asks the user for permission first.
fn ask_as_admin(request: &Request) -> io::Result<Reply> {
    let Request::Write { key, on: true, force } = request else { return Ok(Reply::NeedsAdmin) };
    as_admin(&format!("write {key} on{}", if *force { " --force" } else { "" }), null_mut())?;
    Ok(Reply::Done)
}

/// Runs the command line of this program with administrator rights. Returns how it ended, 0 if everything went well.
/// The question of Windows belongs to the window `owner`. Without one, it can stay in the taskbar where nobody notices it.
pub(crate) fn as_admin(command: &str, owner: HWND) -> io::Result<u32> {
    let program = std::env::current_exe()?.with_file_name("hfsdrive.exe");
    let (program, verb, args, mut result) = (wide(program), wide("runas"), wide(command), 1);
    unsafe {
        let mut e: SHELLEXECUTEINFOW = std::mem::zeroed();
        e.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        e.fMask = SEE_MASK_NOCLOSEPROCESS;
        e.hwnd = owner;
        e.lpVerb = verb.as_ptr();
        e.lpFile = program.as_ptr();
        e.lpParameters = args.as_ptr();
        e.nShow = SW_HIDE;
        win::ok(ShellExecuteExW(&mut e))?;
        let process = Owned::check(e.hProcess)?;
        WaitForSingleObject(process.0, INFINITE);
        win::ok(GetExitCodeProcess(process.0, &mut result))?;
    }
    Ok(result)
}

fn on_answer(a: Answer) {
    if let Request::Unlock { .. } = a.request {
        if app(|x| x.asking.as_ref() == Some(&a.entry.key)) {
            if let Ok(Reply::WrongPassword) = a.reply {
                return password::rejected();
            }
            // What has happened to an image in the meantime comes at the end.
            on_images();
            // That window has to be gone before another one can appear.
            password::finished();
            let window = app(|x| {
                x.asking = None;
                x.window
            });
            return post(window as usize, WM_ANSWER, Answer { expected: true, ..a });
        }
        if a.entry.image {
            // Without that window, nobody is waiting for it any more.
            return if a.expected { on_opened(&entries_of(number_of(&a.entry.key))) };
        }
        if let (Ok(Reply::Done), Some(now)) = (&a.reply, &a.after) {
            return match now.state {
                State::Ready(_) if a.expected => run_action(Action::Open, now),
                State::Ready(_) => announce(now),
                _ => show_entry(now),
            };
        }
    }
    let name = text::name(&a.entry);
    let label = text::name(&Entry { letter: None, ..a.entry.clone() });
    let failure = |headline: String, text: String| {
        Dialog { headline, text, warning: true, ..Dialog::default() }.show();
    };
    match (&a.request, a.reply) {
        (_, Err(e)) if e.raw_os_error() == Some(ERROR_CANCELLED as i32) => {}
        (_, Err(_)) => failure(t!("That did not work", "Das hat nicht geklappt"), text::no_service()),
        (Request::Eject { .. }, Ok(Reply::Done)) => message(
            &[],
            &t!("{label} was ejected", "{label} wurde ausgeworfen"),
            &if a.entry.image {
                t!("HFS Drive no longer uses the file or folder.", "HFS Drive verwendet die Datei oder den Ordner nicht mehr.")
            } else if a.entry.external {
                t!("The drive can be unplugged now.", "Das Laufwerk kann jetzt abgezogen werden.")
            } else {
                t!("The drive letter is free again.", "Der Laufwerksbuchstabe ist wieder frei.")
            },
            false,
        ),
        (Request::Eject { .. }, Ok(Reply::DoneStillConnected)) => message(
            &[],
            &t!("{label} was ejected", "{label} wurde ausgeworfen"),
            &text::still_connected(),
            false,
        ),
        (Request::Write { on: true, .. }, Ok(Reply::Done)) => {
            let state = a.after.as_ref().map_or(State::Ejected, |e| e.state);
            let now = Entry { state, write: true, ..a.entry.clone() };
            match now.state {
                State::Ready(None) => message(
                    std::slice::from_ref(&now),
                    &name,
                    &t!("Writing is allowed now. Always eject the drive before you unplug it.", "Schreiben ist jetzt erlaubt. Das Laufwerk vor dem Abziehen immer auswerfen."),
                    false,
                ),
                // An administrator was asked, but said no in the end.
                State::Ready(Some(ReadOnly::Requested)) if !now.locked => {}
                _ => show_entry(&now),
            }
        }
        // Encrypted volumes are locked again after ejecting.
        (Request::Open { .. }, Ok(Reply::Done)) => {
            if let Some(now) = a.after.filter(|e| e.state == State::Encrypted) {
                ask_password(&now);
            }
        }
        (request, Ok(Reply::InUse(n))) => {
            let anyway = match request {
                Request::Eject { .. } => t!("Eject anyway", "Trotzdem auswerfen"),
                _ => t!("Continue anyway", "Trotzdem fortfahren"),
            };
            let d = Dialog {
                headline: t!("{name} is in use", "{name} wird noch verwendet"),
                text: text::files_open(n) + " " + &t!("Save and close them first.", "Bitte zuerst speichern und schließen."),
                choices: vec![
                    (CHOICE, t!("Try again", "Noch einmal versuchen"), String::new()),
                    (CHOICE + 1, anyway, t!("Programs lose access to the open files. Unsaved work is lost.", "Programme verlieren den Zugriff auf die geöffneten Dateien. Nicht Gespeichertes geht verloren.")),
                ],
                warning: true,
                ..Dialog::default()
            };
            let forced = match d.show() {
                CHOICE => false,
                n if n == CHOICE + 1 => true,
                _ => return,
            };
            let mut again = a.request.clone();
            if let Request::Eject { force, .. } | Request::Write { force, .. } = &mut again {
                *force = forced;
            }
            perform(again, a.entry);
        }
        (_, Ok(Reply::Unknown)) => {
            failure(t!("{label} is no longer connected", "{label} ist nicht mehr angeschlossen"), String::new())
        }
        (_, Ok(Reply::Failed(_))) => failure(
            t!("Not all changes were written to {label}", "Auf {label} wurden nicht alle Änderungen geschrieben"),
            t!("The drive reported an error. Check the files that were changed last.", "Das Laufwerk hat einen Fehler gemeldet. Bitte die zuletzt geänderten Dateien prüfen."),
        ),
        (_, Ok(_)) => {}
    }
}

/// Everything that can be done with a volume.
#[derive(Clone, Copy, PartialEq)]
enum Action {
    Open,
    Save,
    Write,
    Eject,
    OpenAgain,
    Explain,
    Unlock,
    Check,
}

fn actions(e: &Entry) -> Vec<Action> {
    match e.state {
        State::Ready(_) if e.image => vec![Action::Open, Action::Save, Action::Check, Action::Eject],
        State::Encrypted if e.image => vec![Action::Unlock, Action::Eject],
        s if s.is_only_for_reading() && !e.write => vec![Action::Open, Action::Save, Action::Check, Action::Eject],
        State::Ready(_) => vec![Action::Open, Action::Save, Action::Check, Action::Write, Action::Eject],
        State::Ejected | State::StillConnected => vec![Action::OpenAgain],
        State::Opening => vec![],
        State::Encrypted => vec![Action::Unlock],
        // The hardware can be the reason, and it still answers.
        State::Failed(Problem::Damaged | Problem::Unreadable | Problem::Other) if !e.image => vec![Action::Explain, Action::Check],
        State::Unsupported(_) | State::Failed(_) => vec![Action::Explain],
    }
}

fn run_action(action: Action, e: &Entry) {
    let key = e.key.clone();
    match action {
        Action::Open => {
            if let Some(l) = e.letter {
                dialog::open(&format!("{l}:\\"));
            }
        }
        Action::Save => save::start(e),
        Action::Check => check::start(e, app(|a| a.images.clone())),
        Action::Write if e.write => perform(Request::Write { key, on: false, force: false }, e.clone()),
        Action::Write => {
            let name = text::name(e);
            let can_do = t!(
                "Programs can then change and delete files on this drive. Deleted files do not go to the recycle bin. ",
                "Programme können dann Dateien auf diesem Laufwerk ändern und löschen. Gelöschte Dateien landen nicht im Papierkorb. ",
            );
            let d = Dialog {
                headline: t!("Allow writing to {name}?", "Schreiben auf {name} erlauben?"),
                text: if e.apfs {
                    t!(
                        "This is experimental. The drive uses APFS, the format of newer Macs, and HFS Drive has only learned to write to it recently. A mistake could destroy everything on the drive. Only allow it if there is a copy of all files somewhere else.\n\n",
                        "Das ist experimentell. Das Laufwerk verwendet APFS, das Format neuerer Macs, und HFS Drive kann erst seit Kurzem darauf schreiben. Ein Fehler könnte alles auf dem Laufwerk zerstören. Nur erlauben, wenn es von allen Dateien woanders eine Kopie gibt.\n\n",
                    ) + &can_do
                } else {
                    can_do + &t!("Keep a copy of important files somewhere else.", "Wichtige Dateien sollten zusätzlich woanders gesichert sein.")
                },
                choices: vec![(
                    CHOICE,
                    if e.apfs { t!("Allow writing (experimental)", "Schreiben erlauben (experimentell)") } else { t!("Allow writing", "Schreiben erlauben") },
                    t!("This stays switched on for this drive.", "Das bleibt für dieses Laufwerk eingeschaltet."),
                )],
                warning: e.apfs,
                ..Dialog::default()
            };
            if d.show() == CHOICE {
                perform(Request::Write { key, on: true, force: false }, e.clone());
            }
        }
        Action::Eject => perform(Request::Eject { key, force: false }, e.clone()),
        Action::OpenAgain => perform(Request::Open { key }, e.clone()),
        Action::Explain => show_entry(e),
        Action::Unlock => ask_password(e),
    }
}

fn ask_password(e: &Entry) {
    app(|a| a.asking = Some(e.key.clone()));
    let about = format!("{}\n\n{}", text::summary(e), text::explanation(e));
    password::ask(&text::name(e), &about, &e.hint, &|password| {
        perform(Request::Unlock { key: e.key.clone(), password }, e.clone());
    });
    if app(|a| a.asking.take()).is_some() && e.image {
        // The user does not want to open it after all.
        close_if_unused(e);
    }
}

/// Closes an image from which nothing is open.
fn close_if_unused(e: &Entry) {
    let number = number_of(&e.key);
    if entries_of(number).iter().all(|e| e.letter.is_none()) {
        app(|a| a.images.clone()).close_image(number);
    }
}

// ---- menu and windows ----

fn show_menu(x: i32, y: i32) {
    if dialog::is_open() {
        return;
    }
    let list = entries();
    let window = app(|a| a.window);
    const ABOUT_ITEM: usize = 1;
    const OPEN_ITEM: usize = 2;
    const VERSION_ITEM: usize = 3;
    const SETUP_ITEM: usize = 4;
    let chosen = unsafe {
        let menu = CreatePopupMenu();
        let add_to = |menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            AppendMenuW(menu, MF_STRING | flags, id, wide(text.replace('&', "&&")).as_ptr());
        };
        for (i, e) in list.iter().enumerate() {
            // With many drives, every one of them gets a menu of its own.
            let own = if list.len() > MANY { CreatePopupMenu() } else { menu };
            let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
                add_to(own, flags, id, if own == menu { text } else { text.trim_start() });
            };
            if own == menu {
                add(MF_GRAYED, 0, &text::name(e));
            } else {
                add_to(menu, MF_POPUP, own as usize, &text::name(e));
            }
            if e.state == State::Opening {
                add(MF_GRAYED, 0, &t!("    is being opened …", "    wird geöffnet …"));
            }
            if e.image && e.letter.is_some() || e.state.is_only_for_reading() {
                add(MF_GRAYED, 0, &t!("    Read-only", "    Nur Lesen"));
            }
            for a in actions(e) {
                let id = 16 + i * 8 + a as usize;
                match a {
                    Action::Open => add(0, id, &t!("    Open", "    Öffnen")),
                    Action::Save => add(0, id, &t!("    Copy everything …", "    Alles sichern …")),
                    Action::Check => add(0, id, &t!("    Check drive", "    Laufwerk prüfen")),
                    Action::Write => {
                        let name = if e.apfs { t!("    Allow writing (experimental)", "    Schreiben erlauben (experimentell)") } else { t!("    Allow writing", "    Schreiben erlauben") };
                        add(if e.write { MF_CHECKED } else { 0 }, id, &name)
                    }
                    Action::Eject => add(0, id, &t!("    Eject", "    Auswerfen")),
                    Action::OpenAgain => add(0, id, &t!("    Open again", "    Wieder öffnen")),
                    Action::Explain => add(0, id, &t!("    Why can it not be opened?", "    Warum lässt es sich nicht öffnen?")),
                    Action::Unlock => add(0, id, &t!("    Enter password …", "    Passwort eingeben …")),
                }
            }
            if own == menu || i + 1 == list.len() {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            }
        }
        let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| add_to(menu, flags, id, text);
        add(0, OPEN_ITEM, &t!("Open a disk image or a backup …", "Abbild oder Backup öffnen …"));
        add(0, SETUP_ITEM, &t!("Format a drive for Mac …", "Laufwerk für den Mac formatieren …"));
        if let Some(v) = Memory::of_user().available() {
            add(0, VERSION_ITEM, &t!("Download new version {v}", "Neue Version {v} herunterladen"));
        }
        add(0, ABOUT_ITEM, &t!("About HFS Drive", "Info über HFS Drive"));
        // Otherwise the menu would stay open when the user clicks somewhere else.
        SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        let chosen = TrackPopupMenuEx(menu, flags, x, y, window, null()) as usize;
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen
    };
    match chosen {
        ABOUT_ITEM => show_about(),
        OPEN_ITEM => show_open_image(),
        SETUP_ITEM => setup::start(),
        VERSION_ITEM => dialog::open(&update::page()),
        _ => {
            let Some(e) = chosen.checked_sub(16).and_then(|n| list.get(n / 8)) else { return };
            if let Some(a) = actions(e).into_iter().find(|a| *a as usize == (chosen - 16) % 8) {
                run_action(a, e);
            }
        }
    }
}

fn about_link() -> String {
    t!("<a href=\"about\">About HFS Drive</a>", "<a href=\"about\">Info über HFS Drive</a>")
}

fn all_links() -> String {
    [
        about_link(),
        t!("<a href=\"open\">Open a disk image or a backup</a>", "<a href=\"open\">Abbild oder Backup öffnen</a>"),
        t!("<a href=\"setup\">Format a drive for Mac</a>", "<a href=\"setup\">Laufwerk für den Mac formatieren</a>"),
    ]
    .join("     ")
}

/// Collects the facts for a report without blocking the symbol. An image that could not be opened is
/// closed afterwards.
fn save_report(about: Option<Entry>) {
    let (window, images) = app(|a| (a.window as usize, a.images.clone()));
    let (working, finished) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let file = report::save(&images.describe(PATIENCE));
        if let Some(e) = about {
            images.close_image(number_of(&e.key));
        }
        drop(working);
        post(window, WM_SAVED, Some(file));
    });
    std::thread::spawn(move || {
        if finished.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
            post(window, WM_SAVED, None::<io::Result<PathBuf>>);
        }
    });
}

/// `None` means that it takes longer than usual.
fn on_saved(file: Option<io::Result<PathBuf>>) {
    match file {
        None => message(
            &[],
            &t!("The report is being made", "Der Fehlerbericht wird erstellt"),
            &t!("A disk responds slowly. This can take a moment.", "Ein Datenträger antwortet langsam. Das kann einen Moment dauern."),
            false,
        ),
        Some(Ok(file)) => {
            dialog::show_file(&file);
            message(
                &[],
                &t!("The report was saved", "Der Fehlerbericht ist gespeichert"),
                &t!("The file is selected in the Explorer and can be passed on.", "Die Datei ist im Explorer markiert und kann weitergegeben werden."),
                false,
            );
        }
        Some(Err(e)) => {
            let headline = t!("The report could not be saved", "Der Fehlerbericht ließ sich nicht speichern");
            Dialog { headline, text: e.to_string(), warning: true, ..Dialog::default() }.show();
        }
    }
}

fn show_about() {
    let version = env!("CARGO_PKG_VERSION");
    let (winfsp, link) = (text::WINFSP, text::WINFSP_LINK);
    let memory = Memory::of_user();
    let news = memory.available().map_or(String::new(), |v| {
        let page = update::page();
        t!("<a href=\"{page}\">Version {v} is available</a>\n\n", "<a href=\"{page}\">Version {v} ist verfügbar</a>\n\n")
    });
    let d = Dialog {
        headline: format!("{} {version}", text::NAME),
        text: news + &t!(
            "Shows drives with the Mac formats Mac OS Extended (HFS+) and APFS in the Explorer.\n\nUses {winfsp}\n<a href=\"{link}\">{link}</a>",
            "Zeigt Laufwerke mit den Mac-Formaten Mac OS Extended (HFS+) und APFS im Explorer.\n\nVerwendet {winfsp}\n<a href=\"{link}\">{link}</a>",
        ),
        footer: t!("<a href=\"log\">Open the log file</a>", "<a href=\"log\">Protokolldatei öffnen</a>"),
        look_for_updates: Some(memory.is_on()),
        ..Dialog::default()
    };
    if d.with_report().show() == REPORT {
        save_report(None);
    }
}

/// Everything about one volume.
fn show_entry(e: &Entry) {
    if e.state == State::Encrypted {
        return ask_password(e);
    }
    let mut d = Dialog {
        headline: text::name(e),
        text: format!("{}\n\n{}", text::summary(e), text::explanation(e)),
        warning: matches!(e.state, State::Failed(_)),
        footer: all_links(),
        ..Dialog::default()
    };
    let choices = actions(e);
    for a in choices.iter().filter(|a| **a != Action::Explain) {
        let (name, note) = match a {
            Action::Open => (t!("Open", "Öffnen"), t!("Shows the files in the Explorer.", "Zeigt die Dateien im Explorer.")),
            Action::Save => (
                t!("Copy everything", "Alles sichern"),
                t!("Copies all files to the PC and compares every copy.", "Kopiert alle Dateien auf den PC und vergleicht jede Kopie."),
            ),
            Action::Check => (
                t!("Check drive", "Laufwerk prüfen"),
                if e.image {
                    t!("Looks for errors in the list of files. Nothing is changed.", "Sucht Fehler in der Liste der Dateien. Geändert wird nichts.")
                } else if e.letter.is_none() {
                    t!("Asks the drive whether its hardware has problems.", "Fragt das Laufwerk, ob seine Hardware Probleme hat.")
                } else {
                    t!("Looks for errors in the list of files and in the hardware. Nothing is changed.", "Sucht Fehler in der Liste der Dateien und in der Hardware. Geändert wird nichts.")
                },
            ),
            Action::Write if e.write => {
                (t!("Stop writing", "Schreiben ausschalten"), t!("Protects the drive against changes.", "Schützt das Laufwerk vor Änderungen."))
            }
            Action::Write => (
                if e.apfs { t!("Allow writing (experimental)", "Schreiben erlauben (experimentell)") } else { t!("Allow writing", "Schreiben erlauben") },
                t!("Files can then be changed and copied to the drive.", "Dateien lassen sich dann ändern und auf das Laufwerk kopieren."),
            ),
            Action::Eject if e.image => (t!("Eject", "Auswerfen"), t!("Closes the image or backup.", "Schließt das Abbild oder Backup.")),
            Action::Eject => (t!("Eject", "Auswerfen"), t!("Do this before you unplug the drive.", "Vor dem Abziehen des Laufwerks.")),
            _ => (t!("Open again", "Wieder öffnen"), String::new()),
        };
        d.choices.push((CHOICE + *a as i32, name, note));
    }
    if matches!(e.state, State::Failed(_)) {
        d = d.with_report();
    }
    let chosen = d.show();
    if chosen == REPORT {
        return save_report(Some(e.clone()).filter(|e| e.image));
    }
    if e.image && matches!(e.state, State::Failed(_) | State::Unsupported(_)) {
        close_if_unused(e);
    }
    match chosen {
        ABOUT => show_about(),
        OPEN_IMAGE => show_open_image(),
        SETUP => setup::start(),
        _ => {
            if let Some(a) = choices.into_iter().find(|a| CHOICE + *a as i32 == chosen) {
                run_action(a, e);
            }
        }
    }
}

/// Opened from the start menu.
fn show_all() {
    if dialog::is_open() {
        return;
    }
    let list = entries();
    if app(|a| a.snapshot.is_none()) {
        let d = Dialog { headline: text::NAME.into(), text: text::no_service(), warning: true, footer: about_link(), ..Dialog::default() };
        return match d.with_report().show() {
            ABOUT => show_about(),
            REPORT => save_report(None),
            _ => {}
        };
    }
    if let [only] = &list[..] {
        return show_entry(only);
    }
    if list.len() > MANY {
        return show_many(&list, 0);
    }
    let d = Dialog {
        headline: if list.is_empty() {
            t!("No Mac drive connected", "Kein Mac-Laufwerk angeschlossen")
        } else {
            t!("Mac drives", "Mac-Laufwerke")
        },
        text: if list.is_empty() {
            t!(
                "Connect a drive with the format Mac OS Extended (HFS+) or APFS. It then appears in the Explorer with its own drive letter.",
                "Ein Laufwerk mit dem Format Mac OS Extended (HFS+) oder APFS anschließen. Es erscheint dann mit einem eigenen Laufwerksbuchstaben im Explorer.",
            )
        } else {
            String::new()
        },
        choices: (0..).zip(&list).map(|(i, e)| (CHOICE + i, text::name(e), text::summary(e))).collect(),
        footer: about_link(),
        ..Dialog::default()
    };
    match d.with_open_image().with_setup().show() {
        ABOUT => show_about(),
        OPEN_IMAGE => show_open_image(),
        SETUP => setup::start(),
        n => {
            if let Some(e) = list.get((n - CHOICE) as usize).filter(|_| n >= CHOICE) {
                show_entry(e);
            }
        }
    }
}

/// So many drives that they do not fit on the screen, a few at a time. This one is the first of them.
fn show_many(list: &[Entry], first: usize) {
    let page = &list[first..list.len().min(first + PAGE)];
    let (n, from, to) = (list.len(), first + 1, first + page.len());
    let mut d = Dialog {
        headline: if n > PAGE { t!("Mac drives, {from} to {to} of {n}", "Mac-Laufwerke, {from} bis {to} von {n}") } else { t!("Mac drives", "Mac-Laufwerke") },
        choices: (0..).zip(page).map(|(i, e)| (CHOICE + i, text::name(e), text::summary(e))).collect(),
        footer: all_links(),
        ..Dialog::default()
    };
    if n > PAGE {
        d.choices.push((CHOICE + PAGE as i32, t!("Other drives", "Weitere Laufwerke"), String::new()));
    }
    match d.show() {
        ABOUT => show_about(),
        OPEN_IMAGE => show_open_image(),
        SETUP => setup::start(),
        n if n == CHOICE + PAGE as i32 => show_many(list, if to < list.len() { to } else { 0 }),
        n => {
            if let Some(e) = page.get((n - CHOICE) as usize).filter(|_| n >= CHOICE) {
                show_entry(e);
            }
        }
    }
}

fn on_call(call: Call) {
    match call {
        Call::Nothing => {}
        Call::Show => show_all(),
        Call::Open(path) => open_image(path),
        Call::Clicked(key) => on_click(Click::Volumes(vec![key])),
        // If it is not there any more, the user sees what is.
        Call::Eject(letter) => match entries().iter().find(|e| e.letter == Some(letter)) {
            Some(e) => run_action(Action::Eject, e),
            None => show_all(),
        },
        Call::Quit => {
            // The program is about to be updated or removed. Messages would only be wrong after that.
            let _ = toast::clear();
            unsafe { DestroyWindow(app(|a| a.window)) };
        }
    }
}

/// Carries out a call as soon as it is known which drives are there.
fn on_call_in_time(call: Call) {
    let ready = app(|a| {
        let ready = a.started || call == Call::Quit;
        if !ready {
            a.waiting = Some(call.clone());
        }
        ready
    });
    if ready {
        on_call(call);
    }
}

fn on_click(click: Click) {
    let keys = match click {
        Click::Nothing => return,
        Click::Download => return dialog::open(&update::page()),
        Click::Volumes(keys) => keys,
    };
    let single = if let [key] = &keys[..] { entry(key) } else { None };
    // Several volumes, or the message was older than the drives that are there now.
    let Some(e) = single else {
        return on_call(Call::Show);
    };
    let ready = matches!(e.state, State::Ready(None | Some(ReadOnly::Requested | ReadOnly::Apfs)))
        || e.image && e.letter.is_some() && !e.state.has_gaps();
    if ready {
        run_action(Action::Open, &e);
    } else if !dialog::is_open() {
        show_entry(&e);
    }
}

// ---- the program ----

unsafe extern "system" fn window_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => match l as u32 & 0xFFFF {
            WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT => {
                show_menu(w as u16 as i16 as i32, (w >> 16) as u16 as i16 as i32);
            }
            NIN_BALLOONUSERCLICK => on_click(app(|a| std::mem::take(&mut a.click))),
            _ => {}
        },
        WM_NEWS => on_news(*unsafe { Box::from_raw(l as *mut Option<Snapshot>) }),
        WM_ANSWER => on_answer(*unsafe { Box::from_raw(l as *mut Answer) }),
        WM_SAVED => on_saved(*unsafe { Box::from_raw(l as *mut Option<io::Result<PathBuf>>) }),
        WM_IMAGES => on_images(),
        WM_VERSION => {
            Memory::of_user().remember(Version(w as u32), update::today());
            tell_about_version();
        }
        WM_FOUND => on_found(*unsafe { Box::from_raw(l as *mut Vec<PathBuf>) }),
        WM_CLICKED => on_call_in_time(Call::Clicked(*unsafe { Box::from_raw(l as *mut String) })),
        WM_COPYDATA => {
            // Another copy of this program was started with a file or a link. It waits until this returns.
            let data = unsafe { &*(l as *const COPYDATASTRUCT) };
            if !data.lpData.is_null() {
                let chars = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u16>(), data.cbData as usize / 2) };
                if data.dwData == CLICKED { post(h as usize, WM_CLICKED, win::text(chars)) } else { open_image(win::path(chars)) }
            }
        }
        WM_CALL => on_call_in_time(Call::from_number(w)),
        WM_TIMER if w == LONG_TIMER => {
            unsafe { KillTimer(h, w) };
            on_long_wait();
        }
        WM_TIMER if w == UPDATE_TIMER => {
            unsafe { KillTimer(h, w) };
            look_for_version();
        }
        WM_TIMER => {
            unsafe { KillTimer(h, w) };
            app(|a| a.lingering = false);
            update_icon();
            // Without an answer from the service, the user should at least hear about that.
            if let Some(call) = app(|a| if a.started { None } else { a.waiting.take() }) {
                on_call(call);
            }
        }
        // The installer closes programs this way.
        WM_ENDSESSION if w != 0 => unsafe {
            DestroyWindow(h);
        },
        WM_DESTROY => {
            unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(h)) };
            update_explorer(&[]);
            let _ = toast::remove(NOW);
            unsafe { PostQuitMessage(0) };
        }
        _ if msg != 0 && APP.with_borrow(|a| a.as_ref().is_some_and(|a| a.taskbar_created == msg)) => {
            // The Explorer was restarted and has forgotten all symbols.
            app(|a| a.visible = false);
            update_icon();
        }
        _ => return unsafe { DefWindowProcW(h, msg, w, l) },
    }
    0
}

/// Hands the call over to a copy of this program that is already running.
fn forward(call: &Call) {
    for _ in 0..20 {
        unsafe {
            let h = FindWindowW(wide(CLASS).as_ptr(), null());
            if !h.is_null() {
                let mut process = 0;
                GetWindowThreadProcessId(h, &mut process);
                AllowSetForegroundWindow(process);
                let (mark, text) = match call {
                    Call::Open(path) => (0, wide(path)),
                    Call::Clicked(key) => (CLICKED, wide(key)),
                    _ => {
                        PostMessageW(h, WM_CALL, call.number(), 0);
                        return;
                    }
                };
                let data = COPYDATASTRUCT { dwData: mark, cbData: text.len() as u32 * 2, lpData: text.as_ptr().cast_mut().cast() };
                SendMessageTimeoutW(h, WM_COPYDATA, 0, &raw const data as LPARAM, SMTO_ABORTIFHUNG, 10_000, null_mut());
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn run(call: Call) -> io::Result<()> {
    let mutex = unsafe { Owned::check(CreateMutexW(null(), 0, wide("Local\\HfsDriveTray").as_ptr())) };
    if mutex.is_err() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        forward(&call);
        return Ok(());
    }
    if call == Call::Quit {
        return Ok(());
    }
    let images = Manager::for_images();
    // Images do not have to wait for the service.
    let (path, call) = match call {
        Call::Open(path) => (Some(path), Call::Nothing),
        other => (None, other),
    };
    unsafe {
        let class = wide(CLASS);
        let instance = GetModuleHandleW(null());
        let mut c: WNDCLASSW = std::mem::zeroed();
        c.lpfnWndProc = Some(window_proc);
        c.hInstance = instance;
        c.lpszClassName = class.as_ptr();
        if RegisterClassW(&c) == 0 {
            return Err(io::Error::last_os_error());
        }
        // Never visible, but it has to be a real window to hear about a new taskbar.
        let name = wide(text::NAME);
        let window = Owned::check(CreateWindowExW(
            WS_EX_TOOLWINDOW, class.as_ptr(), name.as_ptr(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), instance, null(),
        ));
        let window = std::mem::ManuallyDrop::new(window?).0;
        let created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        APP.set(Some(App {
            window,
            snapshot: None,
            images: images.clone(),
            opened: Snapshot::default(),
            started: false,
            visible: false,
            lingering: false,
            last_notice: 0,
            letters: GetLogicalDrives(),
            shown: None,
            click: Click::Nothing,
            announced: Vec::new(),
            asking: None,
            waiting: Some(call),
            taskbar_created: created,
        }));
        SetTimer(window, LINGER_TIMER, 5000, None);
        let (address, for_service, for_images) = (window as usize, images.clone(), images.clone());
        std::thread::spawn(move || listen(address, &for_service));
        std::thread::spawn(move || listen_to_images(address, &for_images));
        if let Some(path) = path {
            open_image(path);
        }
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    images.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arg: &str) -> Call {
        Call::parse(&[arg.into()])
    }

    #[test]
    fn a_click_leads_back_to_the_volume() {
        let link = |keys: &[&str]| Click::Volumes(keys.iter().map(|k| k.to_string()).collect()).link().unwrap();
        assert_eq!(parse(&link(&["1.2"])), Call::Clicked("1.2".into()));
        assert_eq!(parse(&link(&["1000001.1"])), Call::Clicked("1000001.1".into()));
        assert_eq!(parse(&link(&["1.2", "1.3"])), Call::Show);
        assert_eq!(Click::Download.link(), Some(update::page()));
        assert_eq!(Click::Nothing.link(), None);
    }

    /// Any web page can have a link like that. It may show what is there, but nothing else.
    #[test]
    fn strange_links_do_no_harm() {
        for rest in ["", "//", "--quit", "1.2 --quit", "1.2\" \"--quit", "1.2/..", "\\\\server\\share\\a.dmg", "%31", "ä", "\u{661}"] {
            assert_eq!(parse(&format!("hfs-drive:{rest}")), Call::Show, "{rest}");
            assert_eq!(parse(&format!("HFS-Drive:{rest}")), Call::Show, "{rest}");
        }
    }

    fn e(key: &str, state: State) -> Entry {
        Entry {
            key: key.into(), letter: None, label: String::new(), size: 0, image: false, external: true,
            locked: false, write: false, apfs: false, state, hint: String::new(),
        }
    }

    const LIST: State = State::Ready(Some(ReadOnly::ListDamaged));
    const FAILED: State = State::Ready(Some(ReadOnly::WriteFailed));
    const STOPPED: State = State::Ready(Some(ReadOnly::MarkedDamaged));
    const OLDER: State = State::Ready(Some(ReadOnly::ChangesLost));
    const READ: State = State::Ready(Some(ReadOnly::Requested));

    /// The menu has room for eight commands per volume, because their numbers are made of both.
    #[test]
    fn every_open_volume_can_be_checked() {
        let old = State::Ready(Some(ReadOnly::OldFormat));
        for state in [READ, State::Ready(None), old, LIST, FAILED, STOPPED, OLDER] {
            for image in [false, true] {
                let all = actions(&Entry { image, ..e("1.1", state) });
                assert!(all.contains(&Action::Check) && all.iter().all(|a| (*a as usize) < 8), "{state:?}");
            }
        }
        assert!([State::Opening, State::Encrypted, State::Ejected, State::StillConnected].into_iter().all(|s| !actions(&e("1.1", s)).contains(&Action::Check)));
    }

    #[test]
    fn windows_of_a_damaged_drive_stay_open() {
        for before in [READ, State::Ready(None), State::Ready(Some(ReadOnly::Apfs))] {
            for now in [LIST, FAILED, STOPPED, OLDER, before] {
                assert!(is_same_drive(&e("1.1", before), &e("1.1", now)), "{before:?} {now:?}");
            }
        }
        // It was opened again, or it is another one.
        assert!(!is_same_drive(&e("1.1", READ), &e("1.1", State::Ready(None))));
        assert!(!is_same_drive(&e("1.1", State::Ready(None)), &e("1.2", LIST)));
        assert!(!is_same_drive(&e("1.1", State::Ready(None)), &Entry { label: "x".into(), ..e("1.1", LIST) }));
    }

    #[test]
    fn one_message_for_one_damage() {
        let (writable, damaged) = (e("1.2.0", State::Ready(None)), e("1.2.0", LIST));
        let fails = |before: State, now: State, damaged: &[&Entry]| has_failed(Some(&e("1.2.1", before)), &e("1.2.1", now), damaged);
        assert!(has_new_gaps(Some(&writable), &damaged) && !has_failed(Some(&writable), &damaged, &[&damaged]));
        // The volume next to it can only be read from now on, and that needs no message of its own.
        assert!(!fails(State::Ready(None), STOPPED, &[&damaged]));
        assert!(fails(State::Ready(None), STOPPED, &[]) && fails(State::Ready(None), STOPPED, &[&e("1.3.0", LIST)]));
        // But it is worse if something could not be written, also if the damage is already known.
        assert!(fails(State::Ready(None), FAILED, &[&damaged]) && fails(LIST, FAILED, &[]) && fails(STOPPED, FAILED, &[]));
        assert!(!fails(FAILED, FAILED, &[]) && !fails(LIST, LIST, &[]) && !fails(State::Opening, FAILED, &[]));
        assert_ne!(tag_of("1.2.0"), tag_of("1.2.1"));
        assert!([LIST, FAILED, STOPPED, OLDER].into_iter().all(is_bad) && !is_bad(READ) && !is_bad(State::Opening));
        // If the last changes are lost, the list of files can still turn out to be damaged as well.
        let older = e("1.2.0", OLDER);
        assert!(has_new_gaps(Some(&older), &damaged) && !has_new_gaps(Some(&older), &older) && !has_new_gaps(Some(&damaged), &damaged));
    }

    #[test]
    fn a_drive_that_is_open_again_cannot_be_unplugged() {
        let (a, b) = (e("1.1", State::Ejected), e("1.2", State::Ejected));
        assert!(is_open_again(&[a.clone(), b.clone()], &[a.clone(), e("1.2", State::Ready(None))]));
        assert!(is_open_again(std::slice::from_ref(&a), &[e("1.1", State::Encrypted)]));
        // Still ejected, unplugged, ejected just now, and another drive.
        assert!(!is_open_again(std::slice::from_ref(&a), std::slice::from_ref(&a)));
        assert!(!is_open_again(std::slice::from_ref(&a), &[]));
        assert!(!is_open_again(&[e("1.1", State::Ready(None))], std::slice::from_ref(&a)));
        assert!(!is_open_again(std::slice::from_ref(&a), &[a.clone(), e("2.1", State::Ready(None))]));
    }

    #[test]
    fn the_explorer_wants_to_eject_a_drive() {
        let parse = |drive: &str| Call::parse(&[EJECT.into(), drive.into()]);
        for (drive, letter) in [("E:\\", 'E'), ("e:", 'E'), ("Z:\\", 'Z')] {
            assert_eq!(parse(drive), Call::Eject(letter));
            // Another copy of this program only passes on a number.
            assert_eq!(Call::from_number(Call::Eject(letter).number()), Call::Eject(letter));
        }
        for drive in ["", "E", "E:\\a", "1:\\", "ä:\\", "\\\\nas\\E:", "E:\""] {
            assert_eq!(parse(drive), Call::Show, "{drive}");
        }
        assert_eq!(Call::parse(&[EJECT.into(), "E:\\".into(), "F:\\".into()]), Call::Show);
        // Neither can a web page do it, nor a number that belongs to no letter.
        assert_eq!(super::tests::parse("hfs-drive:--eject E:"), Call::Show);
        assert_eq!([99, 126, usize::MAX].map(Call::from_number), [Call::Nothing, Call::Nothing, Call::Nothing]);
    }

    #[test]
    fn everything_else_stays_as_it_was() {
        assert_eq!(parse("--background"), Call::Nothing);
        assert_eq!(parse("--quit"), Call::Quit);
        for path in ["C:\\hfs-drive\\a.dmg", "C:\\a", "\\\\nas\\hfs-drive\\b.sparsebundle"] {
            assert_eq!(parse(path), Call::Open(path.into()));
        }
        assert_eq!(Call::parse(&[]), Call::Show);
        assert_eq!(Call::parse(&["hfs-drive:1.2".into(), "--quit".into()]), Call::Show);
    }
}
