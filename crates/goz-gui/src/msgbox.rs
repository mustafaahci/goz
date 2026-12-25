//! goz-gui's message box: what `MessageBoxW` asks and answers, in goz-gui's
//! theme. A dialog made from [`crate::dialog`]'s template, so it is dark or
//! light as the window is (its title bar too), and follows the system's
//! theme while it is open when goz-gui does.
//!
//! As Windows' own: the system's information, warning, question and error
//! icons at the box's DPI, with their sounds; OK, OK and Cancel, or Yes and
//! No (with their access keys), right-aligned in a strip below the message;
//! the default button `MB_DEFBUTTON2` names; Enter, Esc and the close box
//! answering as Windows' do (a Yes / No box has no Esc and no close box);
//! the text word-wrapped to at most about two thirds of the work area;
//! modal to its owner; Ctrl+C copies it. A box asked for from the
//! background (a command posted to the window) shows without taking the
//! foreground (`dialog::Quiet`).
//!
//! [`show`] takes `MessageBoxW`'s arguments and gives its answers; a style
//! it does not draw (other buttons) is left to `MessageBoxW`.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, LRESULT, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_3DFACE, COLOR_WINDOW, COLOR_WINDOWTEXT, DC_BRUSH, DT_CALCRECT, DT_EDITCONTROL,
    DT_EXPANDTABS, DT_NOPREFIX, DT_WORDBREAK, HDC, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::SystemServices::{
    SS_EDITCONTROL, SS_LEFT, SS_NOPREFIX, SS_OWNERDRAW,
};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODT_STATIC};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_INSERT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BS_DEFPUSHBUTTON, BS_PUSHBUTTON, DI_NORMAL, GW_OWNER, IDCANCEL, IDI_ERROR, IDI_INFORMATION,
    IDI_QUESTION, IDI_WARNING, IDNO, IDOK, IDYES, MB_DEFBUTTON2, MB_DEFBUTTON3, MB_DEFBUTTON4,
    MB_DEFMASK, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONMASK, MB_ICONQUESTION, MB_ICONWARNING,
    MB_OK, MB_OKCANCEL, MB_TYPEMASK, MB_YESNO, MB_YESNOCANCEL, SC_CLOSE, SM_CXICON, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOZORDER, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_COMMAND, WM_CTLCOLORBTN,
    WM_CTLCOLORDLG, WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND, WM_INITDIALOG, WM_KEYDOWN,
    WM_SETTINGCHANGE, WS_GROUP, WS_TABSTOP,
};

use crate::clipboard;
use crate::dialog::{self, Class, Look, Quiet, Template, apply_theme, center_on_owner};
use crate::paint::fill;
use crate::placement::Rect;
use crate::theme::Palette;
use crate::win::gdi::{self, Selected, WindowDc};
use crate::win::{self, Msg, dlg, subclass, sys, wz};

/// The icon's and the text's controls (Windows' own box uses these ids).
const ID_ICON: u16 = 20;
const ID_TEXT: u16 = 0xffff;
/// The buttons' subclass (Ctrl+C).
static COPY_SUBCLASS: subclass::Key = subclass::Key::new("message box button: Ctrl+C");
/// Sent by a button for Ctrl+C or Ctrl+Insert: the box copies itself.
const WM_COPY_BOX: u32 = WM_APP + 0x4d;
/// Round the buttons in their strip, in pixels at 96 DPI.
const STRIP_PAD: i32 = 11;

/// The buttons a style asks for: each one's answer and label, the one that
/// is the default, and what Esc and the close box answer (`None`: they do
/// nothing, and the close box is greyed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Buttons {
    set: &'static [(i32, &'static str)],
    default: usize,
    cancel: Option<i32>,
}

/// The buttons of `style`, as `MessageBoxW` has them; `None` for a set
/// goz-gui does not draw.
fn buttons(style: u32) -> Option<Buttons> {
    let set: &'static [(i32, &'static str)] = match style & MB_TYPEMASK {
        MB_OK => &[(IDOK, "OK")],
        MB_OKCANCEL => &[(IDOK, "OK"), (IDCANCEL, "Cancel")],
        MB_YESNO => &[(IDYES, "&Yes"), (IDNO, "&No")],
        // The File List Editor's "Save changes?" (wave 5).
        MB_YESNOCANCEL => &[(IDYES, "&Yes"), (IDNO, "&No"), (IDCANCEL, "Cancel")],
        _ => return None,
    };
    let default = match style & MB_DEFMASK {
        MB_DEFBUTTON2 => 1,
        MB_DEFBUTTON3 => 2,
        MB_DEFBUTTON4 => 3,
        _ => 0,
    };
    // A default past the last button is the first, as in Windows.
    let default = if default < set.len() { default } else { 0 };
    // Esc answers Cancel when there is one, OK when OK is all there is,
    // and nothing in a Yes / No box.
    let cancel = if set.iter().any(|&(id, _)| id == IDCANCEL) {
        Some(IDCANCEL)
    } else if set.len() == 1 {
        Some(set[0].0)
    } else {
        None
    };
    Some(Buttons {
        set,
        default,
        cancel,
    })
}

/// The icon `style` shows: the system icon's resource number, and the
/// sound (`MB_ICON*`) that goes with it.
fn icon_of(style: u32) -> Option<(usize, u32)> {
    let id = match style & MB_ICONMASK {
        MB_ICONERROR => IDI_ERROR,
        MB_ICONQUESTION => IDI_QUESTION,
        MB_ICONWARNING => IDI_WARNING,
        MB_ICONINFORMATION => IDI_INFORMATION,
        _ => return None,
    };
    Some((id as usize, style & MB_ICONMASK))
}

/// What Ctrl+C puts on the clipboard, as Windows' message box writes it.
fn copy_text(title: &str, text: &str, labels: &[&str]) -> String {
    const RULE: &str = "---------------------------\r\n";
    let text = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n");
    let buttons: String = labels
        .iter()
        .map(|l| format!("{}   ", l.replace('&', "")))
        .collect();
    format!("{RULE}{title}\r\n{RULE}{text}\r\n{RULE}{buttons}\r\n{RULE}")
}

/// Sizes in pixels at the box's DPI.
#[derive(Clone, Copy, Debug)]
struct Metrics {
    /// Round the message.
    pad: i32,
    /// The icon's side; 0 without one.
    icon: i32,
    /// Between the icon and the text.
    icon_gap: i32,
    button: (i32, i32),
    button_gap: i32,
    /// Round the buttons in their strip.
    strip_pad: i32,
}

impl Metrics {
    /// Where the text starts.
    fn text_x(&self) -> i32 {
        self.pad
            + if self.icon > 0 {
                self.icon + self.icon_gap
            } else {
                0
            }
    }
}

/// Where everything goes, in client pixels.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    client: (i32, i32),
    icon: Rect,
    text: Rect,
    buttons: Vec<Rect>,
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect { x, y, w, h }
}

/// Lays the box out for a text of `text` pixels and `n` buttons: the icon
/// at the top left, the text beside it (a text shorter than the icon
/// centred on it), the buttons at the right of a strip below.
fn layout(m: &Metrics, text: (i32, i32), n: usize) -> Layout {
    let n = n as i32;
    let x = m.text_x();
    let area = text.1.max(m.icon);
    let (bw, bh) = m.button;
    let row = n * bw + (n - 1).max(0) * m.button_gap;
    let width = (x + text.0 + m.pad).max(row + 2 * m.strip_pad);
    let strip_top = m.pad + area + m.pad;
    let height = strip_top + 2 * m.strip_pad + bh;
    let mut bx = width - m.strip_pad - row;
    let by = strip_top + m.strip_pad;
    let buttons = (0..n)
        .map(|_| {
            let r = rect(bx, by, bw, bh);
            bx += bw + m.button_gap;
            r
        })
        .collect();
    Layout {
        client: (width, height),
        icon: rect(m.pad, m.pad, m.icon, m.icon),
        text: rect(x, m.pad + (area - text.1) / 2, text.0, text.1),
        buttons,
    }
}

/// The box's state, which its procedure has while it is open.
struct MsgBox {
    /// The text, NUL-terminated.
    text: Vec<u16>,
    title: String,
    buttons: Buttons,
    icon: Option<(usize, u32)>,
    look: Cell<Look>,
    /// The box has been active: its default button had the keyboard then.
    activated: Cell<bool>,
}

/// Shows a message box over `owner` as `MessageBoxW(owner, text, title,
/// style)` does, in goz-gui's theme; its answer (`IDOK`, `IDCANCEL`,
/// `IDYES`, `IDNO`).
pub fn show(owner: HWND, text: &str, title: &str, style: u32) -> i32 {
    // The box's words in the interface's language (its text and title are
    // measured below, so they are translated before that).
    let (text, title) = (crate::text::tr(text), crate::text::tr(title));
    let Some(buttons) = buttons(style) else {
        return win::dlg::message_box(owner, text, title, style);
    };
    let state = MsgBox {
        text: wz(text),
        title: title.to_owned(),
        buttons,
        icon: icon_of(style),
        look: Cell::new(dialog::app_look()),
        activated: Cell::new(false),
    };
    let mut t = Template::new(title, 0, 0, 0);
    if state.icon.is_some() {
        t.control(Class::Static, "", ID_ICON, SS_OWNERDRAW, 0, (0, 0, 0, 0));
    }
    t.control(
        Class::Static,
        text,
        ID_TEXT,
        SS_LEFT | SS_NOPREFIX | SS_EDITCONTROL,
        0,
        (0, 0, 0, 0),
    );
    for (i, &(id, label)) in buttons.set.iter().enumerate() {
        let mut style = WS_TABSTOP;
        style |= if i == buttons.default {
            BS_DEFPUSHBUTTON as u32
        } else {
            BS_PUSHBUTTON as u32
        };
        // One group: the arrow keys go from button to button.
        if i == 0 {
            style |= WS_GROUP;
        }
        t.control(
            Class::Button,
            crate::text::tr(label),
            id as u16,
            style,
            0,
            (0, 0, 0, 0),
        );
    }
    // Asked for by a command posted while goz-gui is in the background:
    // shown, but not brought to the front.
    let _quiet = Quiet::begin();
    match t.show(owner, &|m| proc(&state, m)) {
        // The dialog could not be made: Windows' own box, unthemed.
        -1 => win::dlg::message_box(owner, text, title, style),
        // 0 when the owner was not a window (as `MessageBoxW` fails) or
        // the box went with it.
        answer => answer as i32,
    }
}

/// The message area's and the button strip's colours, and the text's: in
/// the light theme the system's, as Windows' box has them.
fn colours(dark: bool) -> (u32, u32, u32) {
    if dark {
        let pal = Palette::new(true);
        (pal.popup_bg, pal.chrome, pal.fg)
    } else {
        (
            gdi::sys_color(COLOR_WINDOW),
            gdi::sys_color(COLOR_3DFACE),
            gdi::sys_color(COLOR_WINDOWTEXT),
        )
    }
}

/// `v` pixels at 96 DPI at `dpi`.
fn scale(v: i32, dpi: u32) -> i32 {
    v * dpi as i32 / 96
}

impl MsgBox {
    /// Sizes and places the box and its controls, for its text in its font
    /// at its DPI, centred on its owner.
    fn init(&self, dlg: HWND) {
        let (m, text, frame) = self.measure(dlg);
        let l = layout(&m, text, self.buttons.set.len());
        let place = |id: u16, r: &Rect| {
            let h = dlg::item(dlg, id);
            if !h.is_null() {
                win::move_window(h, r.x, r.y, r.w, r.h, false);
            }
        };
        place(ID_ICON, &l.icon);
        place(ID_TEXT, &l.text);
        for (&(id, _), r) in self.buttons.set.iter().zip(&l.buttons) {
            place(id as u16, r);
        }
        // Sizes the dialog, which is not shown yet.
        win::set_pos(
            dlg,
            core::ptr::null_mut(),
            (0, 0, l.client.0 + frame.0, l.client.1 + frame.1),
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        apply_theme(dlg, self.look.get().dark);
        center_on_owner(dlg);
        if self.buttons.cancel.is_none() {
            // Greys the close box.
            let menu = win::menu::system_menu(dlg, false);
            win::menu::enable(menu, win::menu::By::Command(SC_CLOSE), false);
        }
        for &(id, _) in self.buttons.set {
            // The subclass goes with the button.
            subclass::set(dlg::item(dlg, id as u16), &COPY_SUBCLASS, button_proc);
        }
        self.focus_default(dlg);
        // The sound of the box's icon (the default sound without one), as
        // Windows' box plays it.
        sys::beep(self.icon.map_or(MB_OK, |(_, sound)| sound));
    }

    /// The box's sizes at its DPI, its text's size wrapped to at most about
    /// two thirds of its owner's work area, and what its frame adds to its
    /// client area.
    fn measure(&self, dlg: HWND) -> (Metrics, (i32, i32), (i32, i32)) {
        let dpi = crate::custom::window_dpi(dlg);
        let du = dlg::map_rect(dlg, rect(0, 0, 50, 14).to_win());
        let mut m = Metrics {
            pad: scale(24, dpi),
            icon: if self.icon.is_some() {
                sys::metric_for_dpi(SM_CXICON, dpi)
            } else {
                0
            },
            icon_gap: scale(12, dpi),
            button: (du.right, du.bottom),
            button_gap: scale(8, dpi),
            strip_pad: scale(STRIP_PAD, dpi),
        };
        let style = win::style(dlg);
        let ex = win::ex_style(dlg);
        let frame = win::adjust_rect_for_dpi(
            RECT::default(),
            style,
            false,
            ex,
            sys::dpi_for_window(dlg).max(96),
        );
        let frame = (frame.right - frame.left, frame.bottom - frame.top);
        let owner = win::related(dlg, GW_OWNER);
        let work = sys::monitor_info(sys::monitor_from_window(
            if owner.is_null() { dlg } else { owner },
            MONITOR_DEFAULTTONEAREST,
        ))
        .map(|mi| mi.rcWork)
        .unwrap_or_default();
        let work = work.right - work.left;
        let most = (work * 2 / 3 - frame.0 - m.text_x() - m.pad).max(scale(160, dpi));
        let font = win::font(dlg);
        // A DC for measuring, released (its font put back first) when
        // these drop.
        let dc = WindowDc::get(dlg);
        let hdc = dc.hdc();
        let _font = Selected::of(hdc, font);
        let mut rc = rect(0, 0, most, 0).to_win();
        gdi::draw_text(
            hdc,
            &self.text[..self.text.len().saturating_sub(1)],
            &mut rc,
            DT_CALCRECT | DT_WORDBREAK | DT_EXPANDTABS | DT_NOPREFIX | DT_EDITCONTROL,
        );
        // Each button wide enough for its label.
        for &(_, label) in self.buttons.set {
            let mut lr = RECT::default();
            gdi::draw_str(
                hdc,
                &crate::text::tr(label).replace('&', ""),
                &mut lr,
                DT_CALCRECT | DT_NOPREFIX,
            );
            m.button.0 = m.button.0.max(lr.right + scale(20, dpi));
        }
        // A pixel wider than measured, so the static wraps as measured.
        (m, (rc.right + 1, rc.bottom.max(1)), frame)
    }

    /// Gives the default button the keyboard (and Enter).
    fn focus_default(&self, dlg: HWND) {
        let (id, _) = self.buttons.set[self.buttons.default];
        dlg::set_def_id(dlg, id as u16);
        dlg::focus_ctl(dlg, dlg::item(dlg, id as u16));
    }

    /// Paints the message area and the button strip below it.
    fn erase(&self, dlg: HWND, hdc: HDC) {
        let (area, strip, _) = colours(self.look.get().dark);
        let rc = win::client_rect(dlg);
        let first = win::window_rect(dlg::item(dlg, self.buttons.set[0].0 as u16));
        let dpi = crate::custom::window_dpi(dlg);
        // The strip's top, from where its buttons are now (they move with
        // the DPI).
        let top = win::screen_to_client(
            dlg,
            POINT {
                x: first.left,
                y: first.top,
            },
        );
        let strip_top = (top.y - scale(STRIP_PAD, dpi)).clamp(0, rc.bottom);
        fill(
            hdc,
            &RECT {
                bottom: strip_top,
                ..rc
            },
            area,
        );
        fill(
            hdc,
            &RECT {
                top: strip_top,
                ..rc
            },
            strip,
        );
    }

    /// Draws the icon in its control, at the control's size.
    fn draw_icon(&self, dis: &DRAWITEMSTRUCT) {
        let (area, _, _) = colours(self.look.get().dark);
        fill(dis.hDC, &dis.rcItem, area);
        let Some((id, _)) = self.icon else { return };
        let r = dis.rcItem;
        let side = (r.right - r.left).min(r.bottom - r.top);
        if side <= 0 {
            return;
        }
        // A system icon at the control's size, drawn on the DC the control
        // gave, then destroyed (it is this call's own copy).
        if let Some(icon) = win::icon::Icon::system(id, side, side) {
            gdi::draw_icon(
                dis.hDC,
                (r.left, r.top, side, side),
                icon.handle(),
                DI_NORMAL,
            );
        }
    }

    /// Ctrl+C: the box as text on the clipboard.
    fn copy(&self, dlg: HWND) {
        let labels: Vec<&str> = self
            .buttons
            .set
            .iter()
            .map(|&(_, l)| crate::text::tr(l))
            .collect();
        let text = String::from_utf16_lossy(&self.text[..self.text.len().saturating_sub(1)]);
        let all: Vec<u16> = copy_text(&self.title, &text, &labels)
            .encode_utf16()
            .collect();
        clipboard::put_text(dlg, &all);
    }
}

/// The colours of the box's controls: the brush for the dialog procedure
/// to answer `msg` with.
fn ctl_colour(msg: u32, hdc: HDC, dark: bool) -> isize {
    let (area, strip, text) = colours(dark);
    let bg = if msg == WM_CTLCOLORSTATIC {
        area
    } else {
        strip
    };
    // The DC the control is about to draw with; the DC brush takes its
    // colour from it.
    gdi::set_text_color(hdc, text);
    gdi::set_bk_color(hdc, bg);
    gdi::set_dc_brush_color(hdc, bg);
    gdi::stock_object(DC_BRUSH) as isize
}

fn proc(s: &MsgBox, m: &Msg) -> isize {
    let dlg = m.hwnd;
    match m.id {
        WM_INITDIALOG => {
            s.init(dlg);
            // The keyboard is on the default button already.
            0
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLORDLG => {
            ctl_colour(m.id, m.w as HDC, s.look.get().dark)
        }
        WM_ERASEBKGND => {
            s.erase(dlg, m.w as HDC);
            dlg::set_result(dlg, 1);
            1
        }
        WM_DRAWITEM => {
            let Some(dis) = m.draw_item() else {
                return 0;
            };
            if dis.CtlType != ODT_STATIC || dis.CtlID != u32::from(ID_ICON) {
                return 0;
            }
            s.draw_icon(&dis);
            1
        }
        // The first activation puts the keyboard on the default button, not
        // the dialog's first: a box shown in the background (`Quiet`) is
        // first active when it is clicked.
        WM_ACTIVATE if u32::from(win::loword(m.w)) != WA_INACTIVE && !s.activated.replace(true) => {
            s.focus_default(dlg);
            1
        }
        WM_SETTINGCHANGE => {
            if let Some(new) = s.look.get().after_setting_change(m) {
                s.look.set(new);
                apply_theme(dlg, new.dark);
            }
            0
        }
        WM_COMMAND => {
            let id = i32::from(win::loword(m.w));
            // Esc and the close box come as IDCANCEL.
            let answer = if id == IDCANCEL {
                s.buttons.cancel
            } else {
                s.buttons.set.iter().find(|b| b.0 == id).map(|b| b.0)
            };
            if let Some(answer) = answer {
                dlg::end(dlg, answer as isize);
            }
            1
        }
        WM_COPY_BOX => {
            s.copy(dlg);
            1
        }
        _ => 0,
    }
}

/// A button's subclass: Ctrl+C (and Ctrl+Insert) copies the box. It goes
/// with the button.
fn button_proc(m: &Msg) -> LRESULT {
    if m.id == WM_KEYDOWN
        && (m.w == usize::from(b'C') || m.w == usize::from(VK_INSERT))
        && sys::key_down(VK_CONTROL)
    {
        win::send_app(win::parent(m.hwnd), WM_COPY_BOX, 0, 0);
        return 0;
    }
    m.def()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buttons_answer_as_windows_box() {
        let ok = buttons(MB_OK | MB_ICONWARNING).unwrap();
        assert_eq!(ok.set, &[(IDOK, "OK")]);
        assert_eq!((ok.default, ok.cancel), (0, Some(IDOK)));
        let oc = buttons(MB_OKCANCEL).unwrap();
        assert_eq!(oc.set.len(), 2);
        assert_eq!((oc.default, oc.cancel), (0, Some(IDCANCEL)));
        // Yes / No: No the default, no Esc.
        let yn = buttons(MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2).unwrap();
        assert_eq!(yn.set, &[(IDYES, "&Yes"), (IDNO, "&No")]);
        assert_eq!((yn.default, yn.cancel), (1, None));
        // A default past the last button is the first.
        assert_eq!(buttons(MB_OK | MB_DEFBUTTON3).unwrap().default, 0);
        // Yes / No / Cancel: Esc is Cancel.
        let ync = buttons(MB_YESNOCANCEL | MB_ICONQUESTION).unwrap();
        assert_eq!(ync.set.len(), 3);
        assert_eq!((ync.default, ync.cancel), (0, Some(IDCANCEL)));
        // Others (Retry / Cancel here) are Windows' own box's.
        assert_eq!(buttons(5), None);
    }

    #[test]
    fn each_icon_is_the_systems_with_its_sound() {
        assert_eq!(icon_of(MB_OK), None);
        assert_eq!(
            icon_of(MB_ICONWARNING | MB_YESNO | MB_DEFBUTTON2),
            Some((IDI_WARNING as usize, MB_ICONWARNING))
        );
        assert_eq!(
            icon_of(MB_ICONQUESTION | MB_YESNO),
            Some((IDI_QUESTION as usize, MB_ICONQUESTION))
        );
        assert_eq!(
            icon_of(MB_ICONINFORMATION),
            Some((IDI_INFORMATION as usize, MB_ICONINFORMATION))
        );
        assert_eq!(
            icon_of(MB_ICONERROR),
            Some((IDI_ERROR as usize, MB_ICONERROR))
        );
    }

    #[test]
    fn ctrl_c_copies_as_windows_box_does() {
        assert_eq!(
            copy_text("goz", "Open 3 items?\nSure.", &["&Yes", "&No"]),
            "---------------------------\r\ngoz\r\n---------------------------\r\n\
             Open 3 items?\r\nSure.\r\n---------------------------\r\nYes   No   \r\n\
             ---------------------------\r\n"
        );
    }

    #[test]
    fn the_layout_puts_the_buttons_right_below_the_message() {
        let m = Metrics {
            pad: 24,
            icon: 32,
            icon_gap: 12,
            button: (88, 26),
            button_gap: 8,
            strip_pad: 11,
        };
        // One line, shorter than the icon: centred on it.
        let l = layout(&m, (200, 15), 2);
        assert_eq!(l.icon, rect(24, 24, 32, 32));
        assert_eq!(l.text, rect(68, 24 + 8, 200, 15));
        let width = 68 + 200 + 24;
        let strip = 24 + 32 + 24;
        assert_eq!(l.client, (width, strip + 22 + 26));
        assert_eq!(l.buttons[1], rect(width - 11 - 88, strip + 11, 88, 26));
        assert_eq!(l.buttons[0].x + 88 + 8, l.buttons[1].x);
        // A short text is no narrower than its buttons; a tall one sets the
        // height.
        let l = layout(&m, (10, 100), 2);
        assert_eq!(l.client.0, 2 * 88 + 8 + 22);
        assert_eq!(l.text.y, 24);
        assert_eq!(l.client.1, 24 + 100 + 24 + 22 + 26);
        // Without an icon the text starts at the margin.
        let l = layout(&Metrics { icon: 0, ..m }, (300, 40), 1);
        assert_eq!(l.text.x, 24);
    }
}
