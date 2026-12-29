//! The window in which somebody divides a disk: how many parts there are going to be, and for each of them a name, a format and
//! a size. The last part always gets what is left.

use crate::protocol::{DiskEntry, Part};
use crate::win::{self, wide};
use crate::window::{self, BUTTON, COMBOBOX, EDIT, Look, SS_ICON, SS_NOPREFIX, SS_OWNERDRAW, SS_RIGHT, STATIC, Template};
use crate::{dialog, setup, t, text};
use hfsplus::create::{self, Kind, MOST_PARTS};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::ptr::null;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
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
/// So much fits into an input field.
const LONGEST: usize = 100;

const ICON: i32 = 10;
const HEADLINE: i32 = 11;
const TEXT: i32 = 12;
const BAR: i32 = 13;
const MESSAGE: i32 = 14;
const BACK: i32 = 15;
/// Buttons for the number of parts. The number is added.
const COUNT: i32 = 20;
// Fields of the rows. The number of the row is added.
const NAME: i32 = 30;
const FORMAT: i32 = 40;
const SIZE: i32 = 50;
const UNIT: i32 = 60;
const REST: i32 = 70;

const LEFT: i16 = 38;
const WIDTH: i16 = 326;
const FIRST_ROW: i16 = 107;
const ROW: i16 = 18;
/// Behind the last row: something that is wrong, and then the buttons.
const BELOW: i16 = 26;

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

/// A size as somebody can type it.
fn in_gb(size: u64) -> String {
    let text = format!("{:.1}", size as f64 / GB);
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

/// The parts that are suggested at first: one for the Mac, and one for everybody.
fn suggestion(disk: u64, kind: Kind, label: &str) -> Vec<Part> {
    let mac = Part { kind, label: label.into(), size: disk / 2 };
    let windows = Part { kind: Kind::ExFat, label: "Windows".into(), size: 0 };
    let mut parts = vec![mac, windows];
    // With all that is needed around them, both should be the same.
    if let Some(p) = with_sizes(disk, &parts) {
        parts[0].size = (p[0].size + p[1].size) / 2;
    }
    parts
}

struct Form {
    look: Look,
    /// Where others find the window, so that they can put it in front.
    place: &'static AtomicUsize,
    disk: u64,
    icons: [HICON; 2],
    /// How many rows there are at the moment.
    count: Cell<usize>,
    first: Vec<Part>,
    /// What the bar shows: formats, names, and shares of the disk.
    bar: RefCell<Vec<(Kind, String, f64)>>,
    /// The window changes its own fields, so nobody has to look at them yet.
    is_busy: Cell<bool>,
    answer: RefCell<Answer>,
}

/// Asks for the parts of a disk. The first one is suggested with this format and this name.
pub fn ask(d: &DiskEntry, kind: Kind, label: &str, place: &'static AtomicUsize) -> Answer {
    let buttons = FIRST_ROW + ROW * FEWEST as i16 + BELOW;
    let mut t = Template::new(text::NAME, [WIDTH, buttons + 26]);
    let width = WIDTH - LEFT - 10;
    t.add(STATIC, ICON, [10, 10, 21, 20], SS_ICON, "");
    t.add(STATIC, HEADLINE, [LEFT, 9, width, 14], SS_NOPREFIX, &t!("Divide the drive", "Laufwerk aufteilen"));
    t.add(STATIC, TEXT, [LEFT, 27, width, 18], SS_NOPREFIX, &format!("{}\n{}", setup::name(d), setup::contents(d)));
    t.add(STATIC, BAR, [LEFT, 51, width, 18], SS_OWNERDRAW, "");
    t.add(STATIC, -1, [LEFT, 78, 40, 9], 0, &t!("Parts:", "Teile:"));
    for n in FEWEST..=MOST_PARTS {
        let first = if n == FEWEST { WS_GROUP | WS_TABSTOP } else { 0 };
        t.add(BUTTON, COUNT + n as i32, [LEFT + 28 + 30 * (n - FEWEST) as i16, 77, 26, 11], first | BS_AUTORADIOBUTTON as u32, &format!("&{n}"));
    }
    let [name, format, size] = [(LEFT, 86), (LEFT + 92, 124), (LEFT + 222, 36)];
    let heads = [(name, t!("Name", "Name")), (format, t!("Format", "Format")), (size, t!("Size", "Größe"))];
    for ((x, w), text) in heads {
        t.add(STATIC, -1, [x, 95, w, 9], WS_GROUP, &text);
    }
    for i in 0..MOST_PARTS {
        let (n, y) = (i as i32, FIRST_ROW + ROW * i as i16);
        t.add(EDIT, NAME + n, [name.0, y, name.1, 12], WS_TABSTOP | ES_AUTOHSCROLL as u32, "");
        t.add(COMBOBOX, FORMAT + n, [format.0, y, format.1, 80], WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32, "");
        t.add(EDIT, SIZE + n, [size.0, y, size.1, 12], WS_TABSTOP | (ES_AUTOHSCROLL | ES_RIGHT) as u32, "");
        t.add(STATIC, UNIT + n, [size.0 + size.1 + 2, y + 2, 12, 9], SS_RIGHT, "GB");
        t.add(STATIC, REST + n, [size.0 - 4, y + 2, size.1 + 18, 9], SS_NOPREFIX | SS_RIGHT, "");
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
        icons: [false, true].map(dialog::program_icon),
        count: Cell::new(FEWEST),
        first: suggestion(d.size, kind, label),
        bar: RefCell::default(),
        is_busy: Cell::new(true),
        answer: RefCell::new(Answer::Cancel),
    };
    t.show(Some(on_event), &raw const form as isize);
    place.store(0, Ordering::Relaxed);
    form.icons.iter().for_each(|i| _ = unsafe { DestroyIcon(*i) });
    form.answer.into_inner()
}

unsafe extern "system" fn on_event(h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
    unsafe { window::about::<Form>(h, event, l).map_or(0, |form| form.on_event(h, event, w, l)) }
}

unsafe fn typed(h: HWND, id: i32) -> String {
    let mut b = [0u16; LONGEST + 1];
    unsafe { GetDlgItemTextW(h, id, b.as_mut_ptr(), b.len() as i32) };
    win::text(&b).trim().into()
}

impl Form {
    /// What is in the window at the moment.
    unsafe fn rows(&self, h: HWND) -> Vec<Row> {
        let row = |i: usize| unsafe {
            let i = i as i32;
            let format = SendDlgItemMessageW(h, FORMAT + i, CB_GETCURSEL, 0, 0);
            (FORMATS.get(format as usize).copied().unwrap_or(Kind::HfsPlus), typed(h, NAME + i), from_gb(&typed(h, SIZE + i)))
        };
        (0..self.count.get()).map(row).collect()
    }

    unsafe fn fill(&self, h: HWND, i: usize, p: &Part) {
        let format = FORMATS.iter().position(|k| *k == p.kind).unwrap_or(0);
        unsafe {
            SetDlgItemTextW(h, NAME + i as i32, wide(&p.label).as_ptr());
            SetDlgItemTextW(h, SIZE + i as i32, wide(in_gb(p.size)).as_ptr());
            SendDlgItemMessageW(h, FORMAT + i as i32, CB_SETCURSEL, format, 0);
        }
    }

    /// Shows so many rows, and moves everything below them.
    unsafe fn show_rows(&self, h: HWND, count: usize) {
        let more = count as i32 - self.count.replace(count) as i32;
        let mut row = RECT { left: 0, top: 0, right: 0, bottom: ROW.into() };
        unsafe {
            MapDialogRect(h, &mut row);
            let down = row.bottom * more;
            for i in 0..MOST_PARTS {
                let (n, is_there, is_last) = (i as i32, i < count, i + 1 == count);
                for (id, is_visible) in [(NAME, is_there), (FORMAT, is_there), (SIZE, is_there && !is_last), (UNIT, is_there && !is_last), (REST, is_last)] {
                    ShowWindow(GetDlgItem(h, id + n), if is_visible { SW_SHOW } else { SW_HIDE });
                }
            }
            if down != 0 {
                for id in [MESSAGE, BACK, IDOK, IDCANCEL] {
                    let (c, mut r) = (GetDlgItem(h, id), std::mem::zeroed());
                    GetWindowRect(c, &mut r);
                    MapWindowPoints(HWND_DESKTOP, h, (&raw mut r).cast(), 2);
                    SetWindowPos(c, HWND_TOP, r.left, r.top + down, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                let mut r = std::mem::zeroed();
                GetWindowRect(h, &mut r);
                SetWindowPos(h, HWND_TOP, 0, 0, r.right - r.left, r.bottom - r.top + down, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            self.look.buttons.set(FIRST_ROW + ROW * count as i16 + BELOW);
            InvalidateRect(h, null(), 1);
        }
    }

    /// Another number of parts. What the last one had is divided, or it gets what the others had.
    unsafe fn change_count(&self, h: HWND, count: usize) {
        let before = self.count.get();
        if count == before {
            return;
        }
        unsafe {
            self.is_busy.set(true);
            let rows = self.rows(h);
            if count > before {
                let rest = parts_of(self.disk, &rows).map_or(self.disk / count as u64, |p| p[before - 1].size);
                let share = rest / (count - before + 1) as u64;
                SetDlgItemTextW(h, SIZE + before as i32 - 1, wide(in_gb(share)).as_ptr());
                for i in before..count {
                    let n = i + 1;
                    let kind = if rows.iter().any(|r| r.0 == Kind::ExFat) { rows[0].0 } else { Kind::ExFat };
                    self.fill(h, i, &Part { kind, label: t!("Part {n}", "Teil {n}"), size: share });
                }
            }
            self.show_rows(h, count);
            self.is_busy.set(false);
            self.update(h);
        }
    }

    /// Looks at everything again after a change.
    unsafe fn update(&self, h: HWND) {
        if self.is_busy.get() {
            return;
        }
        unsafe {
            let rows = self.rows(h);
            let (wrong, parts) = (what_is_wrong(self.disk, &rows), parts_of(self.disk, &rows));
            self.look.say(h, wrong.as_deref().unwrap_or_default(), true);
            EnableWindow(GetDlgItem(h, IDOK), wrong.is_none().into());
            let rest = parts.as_ref().map_or("?".into(), |p| in_gb(p[p.len() - 1].size) + " GB");
            SetDlgItemTextW(h, REST + self.count.get() as i32 - 1, wide(rest).as_ptr());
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
            // Even a very small part can be seen.
            let (least, width) = (gap * 4, (all.right - all.left - gap * (bar.len() as i32 - 1)).max(1));
            let shares: Vec<i32> = bar.iter().map(|b| ((b.2 * f64::from(width)) as i32).max(least)).collect();
            let too_much = shares.iter().sum::<i32>() - width;
            let widest = shares.iter().max().copied().unwrap_or(0);
            let mut x = all.left;
            for ((kind, label, _), share) in bar.iter().zip(&shares) {
                let share = if *share == widest { share - too_much } else { *share };
                let mut place = RECT { left: x, right: (x + share).min(all.right), ..all };
                x += share + gap;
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
                (place.left, place.right) = (place.left + gap * 2, place.right - gap * 2);
                if place.right - place.left > gap * 12 {
                    let text = wide(label);
                    DrawTextW(dc, text.as_ptr(), -1, &mut place, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                }
            }
            SelectObject(dc, old);
        }
    }

    unsafe fn on_event(&self, h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
        unsafe {
            if let Some(r) = self.look.on_event(h, event, w, l) {
                return r;
            }
            match event {
                WM_INITDIALOG => {
                    self.place.store(h as usize, Ordering::Relaxed);
                    SendMessageW(h, WM_SETICON, ICON_SMALL as usize, self.icons[0] as isize);
                    SendDlgItemMessageW(h, ICON, STM_SETICON, self.icons[1] as usize, 0);
                    self.look.begin(h);
                    for i in 0..MOST_PARTS as i32 {
                        SendDlgItemMessageW(h, NAME + i, EM_LIMITTEXT, LONGEST, 0);
                        SendDlgItemMessageW(h, SIZE + i, EM_LIMITTEXT, 12, 0);
                        FORMATS.iter().for_each(|k| _ = SendDlgItemMessageW(h, FORMAT + i, CB_ADDSTRING, 0, wide(format_name(*k)).as_ptr() as isize));
                        SendDlgItemMessageW(h, FORMAT + i, CB_SETCURSEL, 0, 0);
                    }
                    CheckRadioButton(h, COUNT + FEWEST as i32, COUNT + MOST_PARTS as i32, COUNT + FEWEST as i32);
                    self.first.iter().enumerate().for_each(|(i, p)| self.fill(h, i, p));
                    self.show_rows(h, FEWEST);
                    self.is_busy.set(false);
                    self.update(h);
                    SetForegroundWindow(h);
                    // The size is what most people come for.
                    SendDlgItemMessageW(h, SIZE, EM_SETSEL, 0, -1);
                    SetFocus(GetDlgItem(h, SIZE));
                    return 0;
                }
                WM_DRAWITEM if w == BAR as usize => self.draw(&*(l as *const DRAWITEMSTRUCT)),
                WM_COMMAND => match ((w & 0xFFFF) as i32, (w >> 16) as u32) {
                    (IDOK, _) => {
                        let rows = self.rows(h);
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
                    (id, BN_CLICKED) if (COUNT + FEWEST as i32..=COUNT + MOST_PARTS as i32).contains(&id) => self.change_count(h, (id - COUNT) as usize),
                    (_, EN_CHANGE) => self.update(h),
                    (id, CBN_SELCHANGE) if (FORMAT..FORMAT + MOST_PARTS as i32).contains(&id) => self.update(h),
                    _ => return 0,
                },
                _ => return 0,
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISK: u64 = 128_320_801_792;

    #[test]
    fn sizes_as_people_type_them() {
        for (text, gb) in [("50", 50.0), (" 0,5 ", 0.5), ("59.6 GB", 59.6), ("1,5GB", 1.5)] {
            assert_eq!(from_gb(text), Some((gb * GB) as u64), "{text}");
        }
        assert!(["", "a", "-1", "1,000.5", "inf", "NaN", "1e99"].iter().all(|t| from_gb(t).is_none()));
        let size = 60 << 30;
        assert_eq!(from_gb(&in_gb(size)), Some(size));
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

    #[test]
    fn both_halves_are_the_same_at_first() {
        for kind in [Kind::HfsPlus, Kind::Apfs] {
            for disk in [SMALLEST, 8 << 30, DISK, 8 << 40] {
                let real = with_sizes(disk, &suggestion(disk, kind, "Mac")).unwrap();
                assert!(real[0].size.abs_diff(real[1].size) <= 4 << 20, "{disk}: {real:?}");
                assert_eq!((real[0].kind, real[1].kind), (kind, Kind::ExFat));
            }
        }
    }
}
