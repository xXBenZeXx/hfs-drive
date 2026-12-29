//! The window in which somebody divides a disk: how many parts there are going to be, and for each of them a name, a format and
//! a size. The last part always gets what is left.

use crate::protocol::{DiskEntry, Part};
use crate::win::{self, wide};
use crate::window::{self, BUTTON, COMBOBOX, EDIT, Look, SS_ICON, SS_NOPREFIX, SS_OWNERDRAW, SS_RIGHT, STATIC, Template, pixels};
use crate::{dialog, setup, t, text};
use hfsplus::create::{self, Kind, MOST_PARTS, SMALLEST_PART};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// What the user has decided.
pub enum Answer {
    Parts(Vec<Part>),
    /// The disk is not going to be divided after all.
    Back,
    Cancel,
}

const GB: f64 = (1u64 << 30) as f64;
const FEWEST: usize = 2;
/// Dividing a smaller disk would be of no use.
const SMALLEST: u64 = 2 << 30;
/// Every part needs so much of the disk, whatever its format is.
const ROOM: u64 = 1 << 28;
/// So much fits into an input field.
const LONGEST: usize = 100;
/// In a text, more parts than this do not get a line of their own.
const MOST_LINES: usize = 6;

const ICON: i32 = 10;
const HEADLINE: i32 = 11;
const TEXT: i32 = 12;
const BAR: i32 = 13;
const MESSAGE: i32 = 14;
const BACK: i32 = 15;
/// The number of parts, the arrows next to it, and which numbers are possible.
const COUNT: i32 = 16;
const ARROWS: i32 = 17;
const RANGE: i32 = 18;
/// What is above the rows.
const HEADS: i32 = 20;
// Fields of the rows. The number of the row is added.
const NUMBER: i32 = 100;
const NAME: i32 = 200;
const FORMAT: i32 = 300;
const SIZE: i32 = 400;
const UNIT: i32 = 500;
const REST: i32 = 600;

const LEFT: i16 = 38;
const WIDTH: i16 = 326;
const FIRST_ROW: i16 = 106;
const ROW: i16 = 18;
/// Behind the last row: something that is wrong, and then the buttons.
const BELOW: i16 = 26;
const BUTTONS: i16 = 26;
/// More rows than this are not on the screen at the same time.
const MOST_SHOWN: usize = 10;

/// The fields of a row: number, kind, place from the start of the row, and style.
const FIELDS: [(i32, u16, [i16; 4], u32); 6] = [
    (NUMBER, STATIC, [8, 3, 24, 9], SS_NOPREFIX | SS_RIGHT),
    (NAME, EDIT, [LEFT, 1, 86, 12], WS_TABSTOP | ES_AUTOHSCROLL as u32),
    (FORMAT, COMBOBOX, [LEFT + 92, 1, 124, 80], WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32),
    (SIZE, EDIT, [LEFT + 222, 1, 36, 12], WS_TABSTOP | (ES_AUTOHSCROLL | ES_RIGHT) as u32),
    (UNIT, STATIC, [LEFT + 260, 3, 12, 9], SS_RIGHT),
    (REST, STATIC, [LEFT + 218, 3, 54, 9], SS_NOPREFIX | SS_RIGHT),
];

/// Somebody is typing a number. It counts after this time without another change.
const TIMER: usize = 1;
const PAUSE: u32 = 600;
/// The window has moved to a screen with another size of text.
const WM_ARRANGE: u32 = WM_APP + 101;

const FORMATS: [Kind; 3] = [Kind::HfsPlus, Kind::Apfs, Kind::ExFat];

/// Whether it makes sense to divide a disk.
pub fn is_possible(d: &DiskEntry) -> bool {
    d.size >= SMALLEST
}

fn format_name(kind: Kind) -> String {
    match kind {
        Kind::HfsPlus => t!("Mac OS Extended (HFS+)", "Mac OS Extended (HFS+)"),
        Kind::Apfs => t!("APFS, macOS 10.13 or later", "APFS, ab macOS 10.13"),
        Kind::ExFat => t!("exFAT, for Windows and Mac", "exFAT, für Windows und Mac"),
    }
}

/// Size and format of a part.
pub fn summary(p: &Part) -> String {
    let format = match p.kind {
        Kind::HfsPlus => "HFS+",
        Kind::Apfs => "APFS",
        Kind::ExFat => "exFAT",
    };
    format!("{}, {format}", text::size(p.size))
}

pub fn describe(p: &Part) -> String {
    format!("{}: {}", p.label, summary(p))
}

/// All parts. As long as there are not too many of them, each one gets its own line.
pub fn list(parts: &[Part]) -> String {
    if parts.len() <= MOST_LINES {
        parts.iter().map(describe).collect::<Vec<_>>().join("\n")
    } else {
        parts.iter().map(|p| format!("{} ({})", p.label, summary(p))).collect::<Vec<_>>().join(", ")
    }
}

/// How many parts are possible on a disk. `letters` are the drive letters in use, and those of the disk itself get free.
fn most_parts(d: &DiskEntry, letters: u32) -> usize {
    let is_free = |l: &char| letters >> (*l as u32 - 'A' as u32) & 1 == 0 || d.volumes.iter().any(|v| v.0 == Some(*l));
    ('D'..='Z').filter(is_free).count().min((d.size / ROOM) as usize).clamp(FEWEST, MOST_PARTS)
}

/// A size as somebody can type it.
fn in_gb(size: u64) -> String {
    let gb = size as f64 / GB;
    let text = if gb < 9.995 { format!("{gb:.2}") } else { format!("{gb:.1}") };
    if text::german() { text.replace('.', ",") } else { text }
}

/// What somebody has typed. Both signs are fine, whatever the language is.
pub fn from_gb(text: &str) -> Option<u64> {
    let number = text.trim().trim_end_matches("GB").trim_end().replace(',', ".");
    let n: f64 = number.parse().ok()?;
    (n.is_finite() && n >= 0.0 && n < 1e9).then_some((n * GB) as u64)
}

/// The places of all parts on the disk.
fn places(disk: u64, parts: &[Part]) -> Option<Vec<Range<u64>>> {
    // Where exactly the table ends makes no difference here.
    create::places(disk, 512, &parts.iter().map(|p| (p.kind, p.size)).collect::<Vec<_>>())
}

/// The same parts with the sizes that they really get, also the last one. Nothing if they do not fit on the disk.
pub fn with_sizes(disk: u64, parts: &[Part]) -> Option<Vec<Part>> {
    let places = places(disk, parts)?;
    Some(parts.iter().zip(places).map(|(p, place)| Part { size: place.end - place.start, ..p.clone() }).collect())
}

/// What somebody has typed into a row. Without a size, it is not a number.
type Row = (Kind, String, Option<u64>);

fn parts_of(disk: u64, rows: &[Row]) -> Option<Vec<Part>> {
    let last = rows.len() - 1;
    let part = |(i, (kind, label, size)): (usize, &Row)| {
        let size = if i == last { 0 } else { (*size)? };
        Some(Part { kind: *kind, label: label.clone(), size })
    };
    with_sizes(disk, &rows.iter().enumerate().map(part).collect::<Option<Vec<_>>>()?)
}

/// Why it is not possible like this.
fn what_is_wrong(disk: u64, rows: &[Row]) -> Option<String> {
    let last = rows.len() - 1;
    for (i, (kind, label, size)) in rows.iter().enumerate() {
        let n = i + 1;
        if i < last && size.is_none() {
            return Some(t!("Part {n}: The size has to be a number, for example 50.", "Teil {n}: Die Größe muss eine Zahl sein, zum Beispiel 50."));
        }
        if let Some(wrong) = setup::what_is_wrong(*kind, label) {
            // Nobody has to hear that a name is missing while it is being typed.
            return Some(if wrong.is_empty() { wrong } else { t!("Part {n}: ", "Teil {n}: ") + &wrong });
        }
    }
    if parts_of(disk, rows).is_some() {
        None
    } else if rows[..last].iter().any(|r| r.2 < Some(1 << 27)) {
        Some(t!("Every part needs at least 0.1 GB.", "Jeder Teil braucht mindestens 0,1 GB."))
    } else {
        Some(t!("That is more than fits on the drive.", "Das ist mehr, als auf das Laufwerk passt."))
    }
}

/// What is left for each part without a size, if all of them are the same. The last one never has a size. Nothing if there is not
/// enough for them.
fn share(disk: u64, parts: &[(Kind, Option<u64>)]) -> Option<u64> {
    let size = |i: usize| if i + 1 == parts.len() { None } else { parts[i].1 };
    // If they are as small as possible, the last one shows how much there is for all of them.
    let least: Vec<_> = parts.iter().enumerate().map(|(i, p)| (p.0, size(i).unwrap_or(SMALLEST_PART))).collect();
    let places = create::places(disk, 512, &least)?;
    let open: Vec<u64> = places.iter().enumerate().filter(|(i, _)| size(*i).is_none()).map(|(_, p)| p.end - p.start).collect();
    Some(open.iter().sum::<u64>() / open.len() as u64)
}

/// What is suggested for a new row: the second one is for everybody, and all others are like the first one.
fn suggestion(i: usize, kinds: &[Kind]) -> (Kind, String) {
    let n = i + 1;
    let kind = if kinds.contains(&Kind::ExFat) { kinds[0] } else { Kind::ExFat };
    (kind, if i == 1 { "Windows".into() } else { t!("Part {n}", "Teil {n}") })
}

struct Form {
    look: Look,
    /// Where others find the window, so that they can put it in front.
    place: &'static AtomicUsize,
    disk: u64,
    /// More parts than this are not possible.
    most: usize,
    icons: [HICON; 2],
    /// The part of the window with the rows.
    pane: Cell<HWND>,
    /// How many rows there are at the moment.
    count: Cell<usize>,
    /// So many of them can be seen at the same time, and this one is the first.
    shown: Cell<usize>,
    top: Cell<usize>,
    /// What is left of a turn of the mouse wheel.
    wheel: Cell<i32>,
    /// So many rows have been there. Whoever wants them back finds what was in them.
    known: Cell<usize>,
    first: (Kind, String),
    /// The size of every row, as long as nobody has typed one. The fields only show the first digits of it.
    sizes: RefCell<Vec<Option<u64>>>,
    /// What the bar shows: formats, names, and shares of the disk.
    bar: RefCell<Vec<(Kind, String, f64)>>,
    /// The window changes its own fields, so nobody has to look at them yet.
    is_busy: Cell<bool>,
    answer: RefCell<Answer>,
}

/// Asks for the parts of a disk. The first one is suggested with this format and this name.
pub fn ask(d: &DiskEntry, kind: Kind, label: &str, place: &'static AtomicUsize) -> Answer {
    let buttons = FIRST_ROW + ROW * FEWEST as i16 + BELOW;
    let mut t = Template::new(text::NAME, [WIDTH, buttons + BUTTONS]);
    let width = WIDTH - LEFT - 10;
    let most = most_parts(d, unsafe { GetLogicalDrives() });
    t.add(STATIC, ICON, [10, 10, 21, 20], SS_ICON, "");
    t.add(STATIC, HEADLINE, [LEFT, 9, width, 14], SS_NOPREFIX, &t!("Divide the drive", "Laufwerk aufteilen"));
    t.add(STATIC, TEXT, [LEFT, 27, width, 18], SS_NOPREFIX, &format!("{}\n{}", setup::name(d), setup::contents_in_short(d)));
    t.add(STATIC, BAR, [LEFT, 51, width, 18], SS_OWNERDRAW, "");
    t.add(STATIC, -1, [LEFT, 78, 26, 9], 0, &t!("&Parts:", "&Teile:"));
    t.add(EDIT, COUNT, [LEFT + 26, 76, 30, 12], WS_TABSTOP | WS_GROUP | ES_NUMBER as u32, "");
    t.add_arrows(ARROWS);
    t.add(STATIC, RANGE, [LEFT + 62, 78, 100, 9], SS_NOPREFIX, &t!("{FEWEST} to {most}", "{FEWEST} bis {most}"));
    let heads = [(NAME, t!("Name", "Name")), (FORMAT, t!("Format", "Format")), (SIZE, t!("Size", "Größe"))];
    for (n, (id, text)) in (0..).zip(heads) {
        let [x, _, w, _] = FIELDS.iter().find(|f| f.0 == id).map_or([0; 4], |f| f.2);
        t.add(STATIC, HEADS + n, [x, 95, w, 9], WS_GROUP, &text);
    }
    t.add(STATIC, MESSAGE, [LEFT, buttons - BELOW + 4, width, 18], SS_NOPREFIX, "");
    let button = |n: i16| [WIDTH - 10 - n * 60, buttons + 6, 54, 14];
    t.add(BUTTON, BACK, [10, buttons + 6, 54, 14], WS_TABSTOP | WS_GROUP | BS_PUSHBUTTON as u32, &t!("&Back", "&Zurück"));
    t.add(BUTTON, IDOK, button(2), WS_TABSTOP | BS_DEFPUSHBUTTON as u32, &t!("&Continue", "&Weiter"));
    t.add(BUTTON, IDCANCEL, button(1), WS_TABSTOP | BS_PUSHBUTTON as u32, &t!("Cancel", "Abbrechen"));
    let form = Form {
        look: Look::new(HEADLINE, MESSAGE, 0, buttons),
        place,
        disk: d.size,
        most,
        icons: [false, true].map(dialog::program_icon),
        pane: Cell::new(null_mut()),
        count: Cell::new(0),
        shown: Cell::new(FEWEST),
        top: Cell::new(0),
        wheel: Cell::new(0),
        known: Cell::new(0),
        first: (kind, label.into()),
        sizes: RefCell::new(vec![Some(0); MOST_PARTS]),
        bar: RefCell::default(),
        is_busy: Cell::new(true),
        answer: RefCell::new(Answer::Cancel),
    };
    t.show(Some(on_event), &raw const form as isize);
    place.store(0, Ordering::Relaxed);
    form.icons.iter().for_each(|i| _ = unsafe { DestroyIcon(*i) });
    form.answer.into_inner()
}

/// The rows are in a window of their own, so that they can be scrolled.
fn rows_template() -> Template {
    let mut t = Template::inside([WIDTH, ROW * FEWEST as i16]);
    for i in 0..MOST_PARTS {
        for (id, class, [x, y, w, h], style) in FIELDS {
            let text = match id {
                NUMBER => (i + 1).to_string(),
                UNIT => "GB".into(),
                _ => String::new(),
            };
            t.add(class, id + i as i32, [x, y + ROW * i as i16, w, h], style, &text);
        }
    }
    t
}

unsafe extern "system" fn on_event(h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
    unsafe { window::about::<Form>(h, event, l).map_or(0, |form| form.on_event(h, event, w, l)) }
}

unsafe extern "system" fn on_row_event(h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
    unsafe { window::about::<Form>(h, event, l).map_or(0, |form| form.on_row_event(h, event, w, l)) }
}

/// A turn of the mouse wheel over a closed list moves the rows. It must not change the format.
unsafe extern "system" fn on_format_event(h: HWND, event: u32, w: WPARAM, l: LPARAM, id: usize, _: usize) -> isize {
    unsafe {
        match event {
            WM_MOUSEWHEEL if SendMessageW(h, CB_GETDROPPEDSTATE, 0, 0) == 0 => return SendMessageW(GetParent(h), event, w, l),
            WM_NCDESTROY => _ = RemoveWindowSubclass(h, Some(on_format_event), id),
            _ => {}
        }
        DefSubclassProc(h, event, w, l)
    }
}

unsafe fn typed(h: HWND, id: i32) -> String {
    let mut b = [0u16; LONGEST + 1];
    unsafe { GetDlgItemTextW(h, id, b.as_mut_ptr(), b.len() as i32) };
    win::text(&b).trim().into()
}

impl Form {
    /// What is in the window at the moment.
    unsafe fn rows(&self) -> Vec<Row> {
        let (pane, sizes) = (self.pane.get(), self.sizes.borrow());
        let row = |i: usize| unsafe {
            let n = i as i32;
            let format = SendDlgItemMessageW(pane, FORMAT + n, CB_GETCURSEL, 0, 0);
            let size = sizes[i].or_else(|| from_gb(&typed(pane, SIZE + n)));
            (FORMATS.get(format as usize).copied().unwrap_or(Kind::HfsPlus), typed(pane, NAME + n), size)
        };
        (0..self.count.get()).map(row).collect()
    }

    /// Whatever nobody has typed a size for shares what is left. Nobody else changes the field in which somebody is typing.
    unsafe fn share_out(&self, typing: Option<usize>) {
        unsafe {
            let own = |i: usize| self.sizes.borrow()[i].is_none();
            let parts: Vec<_> = self.rows().iter().enumerate().map(|(i, r)| (r.0, if own(i) { r.2.or(Some(0)) } else { None })).collect();
            let Some(size) = share(self.disk, &parts) else { return };
            self.is_busy.set(true);
            for i in (0..parts.len()).filter(|&i| !own(i)) {
                self.sizes.borrow_mut()[i] = Some(size);
                if typing != Some(i) {
                    SetDlgItemTextW(self.pane.get(), SIZE + i as i32, wide(in_gb(size)).as_ptr());
                }
            }
            self.is_busy.set(false);
        }
    }

    /// The number of parts that somebody has typed. Nothing if so many are not possible.
    unsafe fn wanted_count(&self, h: HWND) -> Option<usize> {
        unsafe { typed(h, COUNT) }.parse().ok().filter(|n| (FEWEST..=self.most).contains(n))
    }

    unsafe fn what_is_wrong_with_the_count(&self, h: HWND) -> Option<String> {
        if unsafe { self.wanted_count(h) }.is_some() {
            return None;
        }
        let (most, typed) = (self.most, unsafe { typed(h, COUNT) });
        Some(match typed.parse::<u32>() {
            // Nobody has to hear that a number is missing while it is being typed.
            Err(_) => String::new(),
            Ok(n) if n < FEWEST as u32 => t!("There have to be at least {FEWEST} parts.", "Es müssen mindestens {FEWEST} Teile sein."),
            Ok(_) if self.disk / ROOM < most as u64 + 1 => {
                t!("The drive is too small for more than {most} parts.", "Für mehr als {most} Teile ist das Laufwerk zu klein.")
            }
            Ok(_) => t!(
                "No more than {most} parts are possible, because Windows needs a drive letter for each of them.",
                "Mehr als {most} Teile sind nicht möglich, weil Windows für jeden einen Laufwerksbuchstaben braucht.",
            ),
        })
    }

    /// Shows as many rows as somebody has asked for.
    unsafe fn take_count(&self, h: HWND) {
        unsafe {
            KillTimer(h, TIMER);
            if let Some(count) = self.wanted_count(h) {
                self.change_count(h, count);
            }
            self.update(h);
        }
    }

    unsafe fn change_count(&self, h: HWND, count: usize) {
        if count == self.count.get() {
            return;
        }
        unsafe {
            self.is_busy.set(true);
            let pane = self.pane.get();
            let mut kinds: Vec<Kind> = self.rows().iter().map(|r| r.0).collect();
            for i in self.known.get()..count {
                let (kind, label) = if i == 0 { self.first.clone() } else { suggestion(i, &kinds) };
                kinds.push(kind);
                SetDlgItemTextW(pane, NAME + i as i32, wide(label).as_ptr());
                SendDlgItemMessageW(pane, FORMAT + i as i32, CB_SETCURSEL, FORMATS.iter().position(|k| *k == kind).unwrap_or(0), 0);
            }
            self.known.set(self.known.get().max(count));
            self.count.set(count);
            self.share_out(None);
            self.arrange(h);
            self.is_busy.set(false);
        }
    }

    /// Shows the rows, as many as there is room for, and puts everything else below them.
    unsafe fn arrange(&self, h: HWND) {
        let (count, pane) = (self.count.get(), self.pane.get());
        unsafe {
            for i in 0..MOST_PARTS {
                let (is_there, is_last) = (i < count, i + 1 == count);
                for (id, ..) in FIELDS {
                    let is_visible = match id {
                        SIZE | UNIT => is_there && !is_last,
                        REST => is_last,
                        _ => is_there,
                    };
                    ShowWindow(GetDlgItem(pane, id + i as i32), if is_visible { SW_SHOW } else { SW_HIDE });
                }
            }
            let mut screen = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..std::mem::zeroed() };
            let (mut window, mut inside) = (std::mem::zeroed(), std::mem::zeroed());
            GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut screen);
            GetWindowRect(h, &mut window);
            GetClientRect(h, &mut inside);
            let (work, frame, row) = (screen.rcWork, window.bottom - window.top - inside.bottom, pixels(h, 0, ROW)[1]);
            let room = work.bottom - work.top - frame - pixels(h, 0, FIRST_ROW + BELOW + BUTTONS)[1];
            self.shown.set(count.min(((room / row).max(FEWEST as i32) as usize).min(MOST_SHOWN)));
            let quiet = SWP_NOZORDER | SWP_NOACTIVATE;
            let (top, height) = (pixels(h, 0, FIRST_ROW)[1], row * self.shown.get() as i32);
            SetWindowPos(pane, null_mut(), 0, top, inside.right, height, quiet);
            self.scroll_to(self.top.get());
            // In units, everything below is where it would be with rows that all have the same height.
            let below = FIRST_ROW + ROW * self.shown.get() as i16;
            for (id, x, y) in [(MESSAGE, LEFT, 4), (BACK, 10, BELOW + 6), (IDOK, WIDTH - 130, BELOW + 6), (IDCANCEL, WIDTH - 70, BELOW + 6)] {
                let [x, y] = pixels(h, x, below + y);
                SetWindowPos(GetDlgItem(h, id), null_mut(), x, y, 0, 0, quiet | SWP_NOSIZE);
            }
            self.look.buttons.set(below + BELOW);
            let height = frame + pixels(h, 0, below + BELOW + BUTTONS)[1];
            // It grows downwards, but nothing of it may leave the screen.
            let top = window.top.min(work.bottom - height).max(work.top);
            SetWindowPos(h, null_mut(), window.left, top, window.right - window.left, height, quiet);
            InvalidateRect(h, null(), 1);
        }
    }

    /// Moves the rows, so that this one is the first that can be seen, or the last ones if there are no more.
    unsafe fn scroll_to(&self, top: usize) {
        let (pane, count, shown) = (self.pane.get(), self.count.get(), self.shown.get());
        let top = top.min(count - shown);
        self.top.set(top);
        unsafe {
            let row = pixels(pane, 0, ROW)[1];
            let mut all = BeginDeferWindowPos((MOST_PARTS * FIELDS.len()) as i32);
            for i in 0..MOST_PARTS as i32 {
                for (id, _, [x, y, ..], _) in FIELDS {
                    let [x, y] = pixels(pane, x, y);
                    all = DeferWindowPos(all, GetDlgItem(pane, id + i), null_mut(), x, y + row * (i - top as i32), 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
            EndDeferWindowPos(all);
            let place = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMin: 0,
                nMax: count as i32 - 1,
                nPage: shown as u32,
                nPos: top as i32,
                nTrackPos: 0,
            };
            SetScrollInfo(pane, SB_VERT, &place, 1);
        }
    }

    unsafe fn scroll_by(&self, rows: i32) {
        unsafe { self.scroll_to((self.top.get() as i32 + rows).max(0) as usize) };
    }

    /// Looks at everything again after a change.
    unsafe fn update(&self, h: HWND) {
        if self.is_busy.get() {
            return;
        }
        unsafe {
            let rows = self.rows();
            let parts = parts_of(self.disk, &rows);
            let wrong = self.what_is_wrong_with_the_count(h).or_else(|| what_is_wrong(self.disk, &rows));
            self.look.say(h, wrong.as_deref().unwrap_or_default(), true);
            EnableWindow(GetDlgItem(h, IDOK), wrong.is_none().into());
            let rest = parts.as_ref().map_or("?".into(), |p| in_gb(p[p.len() - 1].size) + " GB");
            SetDlgItemTextW(self.pane.get(), REST + rows.len() as i32 - 1, wide(rest).as_ptr());
            if let Some(parts) = parts {
                let all: u64 = parts.iter().map(|p| p.size).sum();
                self.bar.replace(parts.into_iter().map(|p| (p.kind, p.label, p.size as f64 / all as f64)).collect());
                InvalidateRect(GetDlgItem(h, BAR), null(), 0);
            }
        }
    }

    /// Every part gets a piece of the bar, as large as its share of the disk.
    unsafe fn draw(&self, d: &DRAWITEMSTRUCT) {
        let (dc, all) = (d.hDC, d.rcItem);
        unsafe {
            FillRect(dc, &all, GetSysColorBrush(COLOR_WINDOW));
            // People who need other colours have set them in Windows.
            let usual = GetSysColor(COLOR_WINDOW) == 0xFF_FFFF;
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, if usual { 0xFF_FFFF } else { GetSysColor(COLOR_HIGHLIGHTTEXT) });
            let old = SelectObject(dc, SendMessageW(d.hwndItem, WM_GETFONT, 0, 0) as HGDIOBJ);
            let bar = self.bar.borrow();
            let gap = ((all.bottom - all.top) / 12).max(1);
            let width = (all.right - all.left - gap * (bar.len() as i32 - 1)).max(1);
            // Even a very small part can be seen.
            let least = f64::from(gap * 4) / f64::from(width);
            let sum: f64 = bar.iter().map(|b| b.2.max(least)).sum();
            let mut before = 0.0;
            for (i, (kind, label, share)) in bar.iter().enumerate() {
                let x = |share: f64| all.left + gap * i as i32 + (share / sum * f64::from(width)) as i32;
                let after = before + share.max(least);
                let mut place = RECT { left: x(before), right: x(after), ..all };
                before = after;
                let share = place.right - place.left;
                let brush = if usual {
                    CreateSolidBrush(match kind {
                        Kind::HfsPlus => 0xC4_6320,
                        Kind::Apfs => 0xB0_4A6E,
                        Kind::ExFat => 0x51_7B1F,
                    })
                } else {
                    CreateSolidBrush(GetSysColor(COLOR_HIGHLIGHT))
                };
                FillRect(dc, &place, brush);
                DeleteObject(brush);
                // Where the name does not fit, there is still room for the number of the row.
                let (text, edge) = if share > gap * 20 { (label.clone(), gap * 2) } else { ((i + 1).to_string(), 0) };
                (place.left, place.right) = (place.left + edge, place.right - edge);
                if share > gap * 7 {
                    DrawTextW(dc, wide(text).as_ptr(), -1, &mut place, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                }
            }
            SelectObject(dc, old);
        }
    }

    unsafe fn on_event(&self, h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
        unsafe {
            if event == WM_DPICHANGED {
                PostMessageW(h, WM_ARRANGE, 0, 0);
            }
            if let Some(r) = self.look.on_event(h, event, w, l) {
                return r;
            }
            match event {
                WM_INITDIALOG => {
                    self.place.store(h as usize, Ordering::Relaxed);
                    SendMessageW(h, WM_SETICON, ICON_SMALL as usize, self.icons[0] as isize);
                    SendDlgItemMessageW(h, ICON, STM_SETICON, self.icons[1] as usize, 0);
                    self.look.begin(h);
                    let pane = rows_template().put_into(h, Some(on_row_event), &raw const *self as isize);
                    if pane.is_null() {
                        return EndDialog(h, 0) as isize;
                    }
                    // For the tab key, the rows are where people see them.
                    SetWindowPos(pane, GetDlgItem(h, HEADS + 2), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    SendDlgItemMessageW(h, COUNT, EM_LIMITTEXT, 3, 0);
                    SendDlgItemMessageW(h, ARROWS, UDM_SETRANGE32, FEWEST, self.most as isize);
                    SendDlgItemMessageW(h, ARROWS, UDM_SETPOS32, 0, FEWEST as isize);
                    self.change_count(h, FEWEST);
                    self.update(h);
                    SetForegroundWindow(h);
                    SendDlgItemMessageW(h, COUNT, EM_SETSEL, 0, -1);
                    SetFocus(GetDlgItem(h, COUNT));
                    return 0;
                }
                WM_DRAWITEM if w == BAR as usize => self.draw(&*(l as *const DRAWITEMSTRUCT)),
                WM_ARRANGE => self.arrange(h),
                WM_TIMER if w == TIMER => self.take_count(h),
                // Whoever uses the arrows has the right number at once.
                WM_VSCROLL if l == GetDlgItem(h, ARROWS) as isize => self.take_count(h),
                WM_MOUSEWHEEL => _ = SendMessageW(self.pane.get(), event, w, l),
                WM_COMMAND => match ((w & 0xFFFF) as i32, (w >> 16) as u32) {
                    // Nobody has seen the new rows yet.
                    (IDOK, _) if self.wanted_count(h) != Some(self.count.get()) => self.take_count(h),
                    (IDOK, _) => {
                        let rows = self.rows();
                        if let (None, Some(parts)) = (what_is_wrong(self.disk, &rows), parts_of(self.disk, &rows)) {
                            self.answer.replace(Answer::Parts(parts));
                            EndDialog(h, 1);
                        }
                    }
                    (IDCANCEL, _) => _ = EndDialog(h, 0),
                    (BACK, _) => {
                        self.answer.replace(Answer::Back);
                        EndDialog(h, 0);
                    }
                    (COUNT, EN_CHANGE) if !self.is_busy.get() => {
                        SetTimer(h, TIMER, PAUSE, None);
                        self.update(h);
                    }
                    (COUNT, EN_KILLFOCUS) => self.take_count(h),
                    _ => return 0,
                },
                _ => return 0,
            }
            1
        }
    }

    /// Something has happened in the part with the rows.
    unsafe fn on_row_event(&self, pane: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
        unsafe {
            match event {
                WM_CTLCOLORDLG | WM_CTLCOLORSTATIC => return self.look.on_event(pane, event, w, l).unwrap_or(0),
                WM_INITDIALOG => {
                    self.pane.set(pane);
                    for i in 0..MOST_PARTS as i32 {
                        SendDlgItemMessageW(pane, NAME + i, EM_LIMITTEXT, LONGEST, 0);
                        SendDlgItemMessageW(pane, SIZE + i, EM_LIMITTEXT, 12, 0);
                        FORMATS.iter().for_each(|k| _ = SendDlgItemMessageW(pane, FORMAT + i, CB_ADDSTRING, 0, wide(format_name(*k)).as_ptr() as isize));
                        SetWindowSubclass(GetDlgItem(pane, FORMAT + i), Some(on_format_event), 1, 0);
                    }
                    // The focus stays where it is.
                    return 0;
                }
                WM_VSCROLL => match (w & 0xFFFF) as i32 {
                    SB_LINEUP => self.scroll_by(-1),
                    SB_LINEDOWN => self.scroll_by(1),
                    SB_PAGEUP => self.scroll_by(1 - self.shown.get() as i32),
                    SB_PAGEDOWN => self.scroll_by(self.shown.get() as i32 - 1),
                    SB_THUMBTRACK | SB_THUMBPOSITION => self.scroll_to(w >> 16 & 0xFFFF),
                    SB_TOP => self.scroll_to(0),
                    SB_BOTTOM => self.scroll_to(MOST_PARTS),
                    _ => return 0,
                },
                WM_MOUSEWHEEL => {
                    let mut lines = 3u32;
                    SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&raw mut lines).cast(), 0);
                    // Touchpads send many small turns.
                    let turn = self.wheel.get() - i32::from((w >> 16) as i16) * lines.min(self.shown.get() as u32) as i32;
                    self.wheel.set(turn % WHEEL_DELTA as i32);
                    self.scroll_by(turn / WHEEL_DELTA as i32);
                }
                WM_COMMAND => {
                    let (id, what, h) = ((w & 0xFFFF) as i32, (w >> 16) as u32, GetParent(pane));
                    let (field, row) = (id / 100 * 100, (id % 100) as usize);
                    match (field, what) {
                        // Whatever somebody gets to with the tab key has to be on the screen.
                        (NAME | SIZE, EN_SETFOCUS) | (FORMAT, CBN_SETFOCUS) if row < self.top.get() => self.scroll_to(row),
                        (NAME | SIZE, EN_SETFOCUS) | (FORMAT, CBN_SETFOCUS) if row >= self.top.get() + self.shown.get() => {
                            self.scroll_to(row + 1 - self.shown.get());
                        }
                        (NAME, EN_CHANGE) => self.update(h),
                        (SIZE, EN_CHANGE) if !self.is_busy.get() => {
                            // Whoever empties a field leaves the size to the others again.
                            self.sizes.borrow_mut()[row] = typed(pane, id).is_empty().then_some(0);
                            self.share_out(Some(row));
                            self.update(h);
                        }
                        (FORMAT, CBN_SELCHANGE) | (SIZE, EN_KILLFOCUS) => {
                            self.share_out(None);
                            self.update(h);
                        }
                        _ => return 0,
                    }
                }
                _ => return 0,
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Fitness;

    const DISK: u64 = 128_320_801_792;

    #[test]
    fn sizes_as_people_type_them() {
        for (text, gb) in [("50", 50.0), (" 0,5 ", 0.5), ("59.6 GB", 59.6), ("1,5GB", 1.5)] {
            assert_eq!(from_gb(text), Some((gb * GB) as u64), "{text}");
        }
        assert!(["", "a", "-1", "1,000.5", "inf", "NaN", "1e99"].iter().all(|t| from_gb(t).is_none()));
        for size in [60 << 30, 9 << 30, 1 << 40] {
            assert_eq!(from_gb(&in_gb(size)), Some(size));
        }
        // Small sizes need more digits, and nobody has to see that something was rounded up to 10.
        assert_eq!([0.347, 9.93, 9.996, 59.64].map(|n| in_gb((n * GB) as u64).replace(',', ".")), ["0.35", "9.93", "10.0", "59.6"]);
    }

    #[test]
    fn everything_fits_or_somebody_hears_why() {
        let row = |kind, label: &str, size: Option<f64>| (kind, label.to_string(), size.map(|s| (s * GB) as u64));
        let (mac, windows) = (row(Kind::HfsPlus, "Mac", Some(60.0)), row(Kind::ExFat, "Windows", None));
        let parts = parts_of(DISK, &[mac.clone(), windows.clone()]).unwrap();
        assert_eq!((parts[0].size, parts[1].label.as_str()), (60 << 30, "Windows"));
        assert!(parts[1].size > 59 << 30 && describe(&parts[1]).ends_with(" GB, exFAT"));
        assert_eq!(what_is_wrong(DISK, &[mac.clone(), windows.clone()]), None);
        // What counts for the last one is not what somebody has typed there before.
        let before = [mac.clone(), (Kind::ExFat, "Windows".into(), Some(1))];
        assert!(parts_of(DISK, &before).unwrap() == parts && what_is_wrong(DISK, &before).is_none());
        let wrong = [
            vec![row(Kind::HfsPlus, "Mac", None), windows.clone()],
            vec![row(Kind::HfsPlus, "Mac", Some(0.0)), windows.clone()],
            vec![row(Kind::HfsPlus, "Mac", Some(500.0)), windows.clone()],
            vec![mac.clone(), row(Kind::ExFat, "Zwölf Zeichen", None)],
            vec![row(Kind::HfsPlus, "a/b", Some(60.0)), windows.clone()],
            vec![mac.clone(), row(Kind::ExFat, "a?", None)],
        ];
        let all: Vec<String> = wrong.iter().map(|w| what_is_wrong(DISK, w).unwrap()).collect();
        assert!(all.iter().all(|t| t.ends_with(['.', '|']) && t.len() > 20), "{all:?}");
        assert_eq!(all.iter().collect::<std::collections::BTreeSet<_>>().len(), all.len(), "{all:?}");
        // While somebody is still typing, a missing name is no reason to complain. The sizes are known all the same.
        let nameless = [row(Kind::HfsPlus, "", Some(60.0)), windows];
        assert!(what_is_wrong(DISK, &nameless).as_deref() == Some("") && parts_of(DISK, &nameless).is_some());
    }

    fn disk(size: u64, letters: &str) -> DiskEntry {
        let volumes = letters.chars().map(|l| (Some(l), String::new())).collect();
        DiskEntry { number: 1, name: String::new(), size, seen: String::new(), fitness: Fitness::Good, volumes }
    }

    /// What comes out if every part without a size gets the same.
    fn shared(disk: u64, parts: &[(Kind, Option<u64>)]) -> Option<Vec<Part>> {
        let rest = share(disk, parts)?;
        with_sizes(disk, &parts.iter().map(|(kind, size)| Part { kind: *kind, label: "x".into(), size: size.unwrap_or(rest) }).collect::<Vec<_>>())
    }

    fn is_even(parts: &[&Part]) -> bool {
        let sizes = || parts.iter().map(|p| p.size);
        sizes().max().unwrap() - sizes().min().unwrap() <= (parts.len() as u64 + 2) << 20
    }

    #[test]
    fn typed_sizes_stay_and_the_others_share_the_rest() {
        let mut parts = vec![(Kind::HfsPlus, None); 12];
        (parts[4].1, parts[9].1) = (Some(20 << 30), Some(3 << 30));
        let real = shared(DISK, &parts).unwrap();
        let others: Vec<&Part> = real.iter().enumerate().filter(|(i, _)| ![4, 9].contains(i)).map(|(_, p)| p).collect();
        assert!(real[4].size == 20 << 30 && real[9].size == 3 << 30 && is_even(&others) && others[0].size > 9 << 30, "{real:?}");
        // The last one gets the rest, whatever somebody has typed there before.
        parts[11].1 = Some(50 << 30);
        assert_eq!(shared(DISK, &parts).unwrap()[11].size, real[11].size);
        // There is always something for everybody, or it does not fit at all.
        parts[0].1 = Some(90 << 30);
        assert!(shared(DISK, &parts).unwrap().iter().all(|p| p.size >= SMALLEST_PART));
        parts[0].1 = Some(96 << 30);
        assert!(share(DISK, &parts).is_none());
    }

    #[test]
    fn all_parts_are_the_same_at_first() {
        for kind in [Kind::HfsPlus, Kind::Apfs] {
            for size in [SMALLEST, 3 << 30, 8 << 30, DISK, 8 << 40] {
                let most = most_parts(&disk(size, ""), 0);
                for count in FEWEST..=most {
                    let mut kinds = vec![kind];
                    (1..count).for_each(|i| kinds.push(suggestion(i, &kinds).0));
                    let real = shared(size, &kinds.iter().map(|k| (*k, None)).collect::<Vec<_>>()).unwrap();
                    assert!(is_even(&real.iter().collect::<Vec<_>>()), "{count} parts of {size}: {real:?}");
                    // One for everybody is enough.
                    assert!(real[1].kind == Kind::ExFat && real.iter().filter(|p| p.kind == Kind::ExFat).count() == 1);
                }
            }
        }
        // Whatever the format is, so many parts always fit.
        for size in [SMALLEST, 3 << 30, 5 << 30, 7 << 30] {
            assert!(FORMATS.iter().all(|k| share(size, &vec![(*k, None); most_parts(&disk(size, ""), 0)]).is_some()), "{size}");
        }
        assert!(share(1 << 30, &[(Kind::HfsPlus, None); 20]).is_none());
        let labels: Vec<String> = (1..5).map(|i| suggestion(i, &[Kind::HfsPlus]).1).collect();
        assert_eq!(labels.iter().collect::<std::collections::BTreeSet<_>>().len(), 4, "{labels:?}");
    }

    #[test]
    fn as_many_parts_as_there_are_letters() {
        let bits = |letters: &str| letters.chars().fold(0, |m, l| m | 1 << (l as u32 - 'A' as u32));
        assert_eq!(most_parts(&disk(DISK, ""), bits("C")), MOST_PARTS);
        // A and B are not for drives like these, and the letters of the disk itself get free.
        assert_eq!((most_parts(&disk(DISK, ""), bits("CDE")), most_parts(&disk(DISK, "DE"), bits("CDE"))), (21, 23));
        assert_eq!((most_parts(&disk(DISK, ""), u32::MAX), most_parts(&disk(DISK, "XYZ"), u32::MAX)), (2, 3));
        assert_eq!((most_parts(&disk(SMALLEST, ""), bits("C")), most_parts(&disk(4 << 30, ""), bits("C"))), (8, 16));
    }

    #[test]
    fn many_parts_are_shown_in_a_short_way() {
        let parts: Vec<Part> = (1..=8).map(|n| Part { kind: Kind::ExFat, label: format!("Teil {n}"), size: 5 << 30 }).collect();
        assert_eq!((list(&parts[..6]).lines().count(), list(&parts).lines().count()), (6, 1));
        for n in [6, 8] {
            let text = list(&parts[..n]);
            assert!(parts[..n].iter().all(|p| text.contains(&p.label)) && text.matches("GB, exFAT").count() == n, "{text}");
        }
    }
}
