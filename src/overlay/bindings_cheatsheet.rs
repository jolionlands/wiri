//! The shortcut guide on screen: a lazy, monitor-local, non-activating card.
//!
//! The card is painted by [`crate::overlay::guide_paint`] from the grouped
//! [`Guide`] and shown as a per-pixel-alpha layered window, so its corners are
//! smooth and it casts a soft shadow.  No HWND, thread or GDI object survives
//! dismissal.
//!
//! Keys, as in niri: any key press closes it, a modifier too, and that key (with its
//! repeats and its release) is swallowed.  Pressing the guide's own chord again closes it
//! and keeps it closed: its first modifier closes the guide, and the guide does not
//! reopen until that modifier is released.  Auto-repeat of a key held since the guide
//! opened neither closes it nor toggles it.  S, or a click on the footer's "Open Wiri
//! Settings", closes it and opens Settings on its shortcuts page; a click elsewhere on the
//! card closes it; the wheel pages through a long guide.
use crate::overlay::guide_paint::{self, Palette};
use crate::overlay::shortcut_guide::Guide;
use crate::settings::theme::{Appearance, Theme};
use crate::utils::Rect;
use parking_lot::Mutex;
use std::sync::{
    atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Window property: pixels from the window edge to the opaque card (see `Card::opaque_inset`).
const OPAQUE_INSET_PROP: PCWSTR = windows::core::w!("WiriGuideOpaqueInset");

/// Ask the guide's thread to repaint the current page.
const WM_GUIDE_PAGE: u32 = WM_APP + 0x47;
/// A second toggle this soon after opening is the opening chord's key repeat.
const REPEAT_GUARD: Duration = Duration::from_millis(350);

struct Session {
    closed: AtomicBool,
    hwnd: AtomicIsize,
    page: AtomicUsize,
    pages: AtomicUsize,
    guide: Guide,
    palette: Palette,
    work: Rect,
    scale: f64,
    opened: Instant,
    /// The card's "Open Wiri Settings" hint in window pixels, for clicks.
    settings_hint: Mutex<(i32, i32, i32, i32)>,
}

fn inside((l, t, r, b): (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= l && x < r && y >= t && y < b
}

impl Session {
    /// Render the current page and place it centred on the work area.
    unsafe fn present(&self, hwnd: HWND) -> bool {
        let page = self.page.load(Ordering::Relaxed);
        let Some(card) = guide_paint::render_card(
            &self.guide,
            &self.palette,
            self.scale,
            self.work.size.w as i32,
            self.work.size.h as i32,
            page,
        ) else {
            return false;
        };
        self.pages.store(card.pages, Ordering::Relaxed);
        *self.settings_hint.lock() = card.settings_hint;
        let x = self.work.loc.x + (self.work.size.w as i32 - card.width) / 2;
        let y = self.work.loc.y + (self.work.size.h as i32 - card.height) / 2;
        // The live gates compare screenshots of the card only: the soft shadow around it
        // shows whatever is behind the window.
        let _ = SetPropW(
            hwnd,
            OPAQUE_INSET_PROP,
            windows::Win32::Foundation::HANDLE(card.opaque_inset as isize as *mut _),
        );
        guide_paint::present_layered(hwnd, &card, x, y)
    }
}

#[derive(Default)]
pub struct BindingsCheatsheet {
    session: Mutex<Option<Arc<Session>>>,
}

impl BindingsCheatsheet {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_visible(&self) -> bool {
        self.session
            .lock()
            .as_ref()
            .is_some_and(|s| !s.closed.load(Ordering::Acquire))
    }
    pub fn dismiss(&self) {
        if let Some(s) = self.session.lock().take() {
            s.closed.store(true, Ordering::Release);
            let hwnd = s.hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    /// Open the guide, or close it if it is open.
    pub fn toggle(&self, guide: Guide) {
        let opened = self
            .session
            .lock()
            .as_ref()
            .filter(|s| !s.closed.load(Ordering::Acquire))
            .map(|s| s.opened);
        if let Some(opened) = opened {
            if opened.elapsed() >= REPEAT_GUARD {
                self.dismiss();
            }
            return;
        }
        // A modifier closed the guide and is still held: this is the rest of the guide's
        // own chord, so stay closed.  The physical key state is asked, so a release the
        // hook never saw cannot keep the guide shut.
        let blocker = REOPEN_BLOCKED_BY.load(Ordering::Acquire);
        if blocker != 0 {
            if key_is_down(blocker) {
                return;
            }
            REOPEN_BLOCKED_BY.store(0, Ordering::Release);
        }
        let (work, scale) = focused_work_area();
        let session = Arc::new(Session {
            closed: AtomicBool::new(false),
            hwnd: AtomicIsize::new(0),
            page: AtomicUsize::new(0),
            pages: AtomicUsize::new(1),
            guide,
            palette: Palette::card(&Theme::load(Appearance::System)),
            work,
            scale,
            opened: Instant::now(),
            settings_hint: Mutex::new((0, 0, 0, 0)),
        });
        *self.session.lock() = Some(session.clone());
        let failed = session.clone();
        if std::thread::Builder::new()
            .name("wiri-hotkeys".into())
            .spawn(move || unsafe { run(session) })
            .is_err()
        {
            failed.closed.store(true, Ordering::Release);
        }
    }
    /// Page through a guide too tall for one screen.
    pub fn scroll(&self, backwards: bool) {
        let guard = self.session.lock();
        let Some(s) = guard.as_ref().filter(|s| !s.closed.load(Ordering::Acquire)) else {
            return;
        };
        let pages = s.pages.load(Ordering::Relaxed).max(1);
        let page = s.page.load(Ordering::Relaxed);
        let next = if backwards {
            page.saturating_sub(1)
        } else {
            (page + 1).min(pages - 1)
        };
        if next == page {
            return;
        }
        s.page.store(next, Ordering::Relaxed);
        let hwnd = s.hwnd.load(Ordering::Acquire);
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(HWND(hwnd as *mut _), WM_GUIDE_PAGE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for BindingsCheatsheet {
    fn drop(&mut self) {
        self.dismiss();
    }
}

static GLOBAL_CHEATSHEET: Mutex<Option<Arc<BindingsCheatsheet>>> = parking_lot::const_mutex(None);
pub fn set_global_cheatsheet(cs: Arc<BindingsCheatsheet>) {
    *GLOBAL_CHEATSHEET.lock() = Some(cs);
}
pub fn get_global_cheatsheet() -> Option<Arc<BindingsCheatsheet>> {
    GLOBAL_CHEATSHEET.lock().clone()
}

/// The key that closed the guide: its repeats and its release are swallowed too.
static CONSUMED: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
/// Keys currently held, to tell auto-repeat from a new press.
static HELD: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
/// The modifier that closed the guide, until it is released: the rest of the guide's own
/// chord must not open it again.
static REOPEN_BLOCKED_BY: AtomicU32 = AtomicU32::new(0);

fn key_is_down(vk: u32) -> bool {
    // SAFETY: GetAsyncKeyState only reads the key state.
    unsafe {
        windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk as i32) as u16 & 0x8000
            != 0
    }
}

fn is_modifier(vk: u32) -> bool {
    matches!(vk, 0x10..=0x12 | 0xA0..=0xA5 | 0x5B | 0x5C)
}

/// Runs before double-Alt, recent-windows and normal binding dispatch.  Returns true
/// when the key event is swallowed.
pub fn dismiss_on_key(vk: u32, down: bool) -> bool {
    let index = (vk & 255) as usize;
    let repeat = if down {
        HELD[index].swap(true, Ordering::Relaxed)
    } else {
        HELD[index].store(false, Ordering::Relaxed);
        false
    };
    if CONSUMED[index].load(Ordering::Relaxed) {
        if !down {
            CONSUMED[index].store(false, Ordering::Relaxed);
            let _ = REOPEN_BLOCKED_BY.compare_exchange(vk, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
        return true;
    }
    if !down {
        return false;
    }
    let Some(cs) = get_global_cheatsheet().filter(|cs| cs.is_visible()) else {
        return false;
    };
    // A key held since before the guide opened (its own chord) repeats: swallow the
    // repeats so they neither close the guide nor toggle it through the binds.
    if repeat {
        return true;
    }
    cs.dismiss();
    CONSUMED[index].store(true, Ordering::Relaxed);
    if is_modifier(vk) {
        REOPEN_BLOCKED_BY.store(vk, Ordering::Release);
    }
    if vk == VK_S {
        open_settings();
    }
    true
}

/// The key that opens Settings from the guide (the footer's "Open Wiri Settings  S").
const VK_S: u32 = 0x53;

/// Close the guide and open Settings on its shortcuts page (the S key or a click on the
/// footer hint).  The manager's main loop does the opening, with its foreground rights.
fn open_settings() {
    if let Some(cs) = get_global_cheatsheet() {
        cs.dismiss();
    }
    crate::input::dispatch::send(crate::input::Action::OpenSettings(Some(
        crate::settings::launch::PAGE_SHORTCUTS,
    )));
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The DPI the sheet is sized with: the scale of the OUTPUT it is placed on, not the foreground
/// window's own.  A DPI-unaware application reports 96 DPI for itself even when it sits on a 125%
/// output (`GetDpiForWindow`), while niri sizes the sheet with the output's scale; so the monitor's
/// effective DPI wins whenever Windows reports it.  Never below 96 DPI.
fn sheet_dpi(monitor_dpi: u32, window_dpi: u32) -> u32 {
    let reported = if monitor_dpi >= 96 {
        monitor_dpi
    } else {
        window_dpi
    };
    reported.max(96)
}

/// The work area and scale of the monitor with the foreground window.
fn focused_work_area() -> (Rect, f64) {
    unsafe {
        let fg = GetForegroundWindow();
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcWork;
            let mut monitor_dpi: u32 = 0;
            let mut monitor_dpi_y: u32 = 0;
            if GetDpiForMonitor(
                monitor,
                MDT_EFFECTIVE_DPI,
                &mut monitor_dpi,
                &mut monitor_dpi_y,
            )
            .is_err()
            {
                monitor_dpi = 0;
            }
            let dpi = sheet_dpi(monitor_dpi, GetDpiForWindow(fg));
            (
                Rect::new(
                    r.left,
                    r.top,
                    (r.right - r.left).max(1) as u32,
                    (r.bottom - r.top).max(1) as u32,
                ),
                f64::from(dpi) / 96.0,
            )
        } else {
            (Rect::new(0, 0, 1366, 728), 1.0)
        }
    }
}

unsafe fn run(session: Arc<Session>) {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    let Ok(instance) = GetModuleHandleW(None) else {
        session.closed.store(true, Ordering::Release);
        return;
    };
    let class = wide("WiriBindingsCheatsheet");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    RegisterClassExW(&wc); // Class already registered on later sessions.
    let w = session.work;
    let hwnd = CreateWindowExW(
        // Not WS_EX_TRANSPARENT: the card takes clicks ("Open Wiri Settings", or a click
        // anywhere else on it closes it); fully transparent pixels still pass clicks on.
        WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
        PCWSTR(class.as_ptr()),
        // Accessible name and the live gates' identity; the card itself says
        // "Keyboard shortcuts".
        PCWSTR(wide("Important Hotkeys").as_ptr()),
        WS_POPUP,
        w.loc.x,
        w.loc.y,
        1,
        1,
        None,
        None,
        instance,
        Some(Arc::as_ptr(&session) as *const _),
    );
    let Ok(hwnd) = hwnd else {
        session.closed.store(true, Ordering::Release);
        return;
    };
    session.hwnd.store(hwnd.0 as isize, Ordering::Release);
    if session.closed.load(Ordering::Acquire) {
        let _ = DestroyWindow(hwnd);
        return;
    }
    crate::window::block_out::apply_to(
        crate::window::block_out::Overlay::HotkeyList,
        hwnd.0 as isize,
    );
    if !session.present(hwnd) {
        session.closed.store(true, Ordering::Release);
        let _ = DestroyWindow(hwnd);
        return;
    }
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    session.closed.store(true, Ordering::Release);
    session.hwnd.store(0, Ordering::Release);
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(l.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Session;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let s = &*ptr;
    match msg {
        WM_GUIDE_PAGE => {
            if !s.closed.load(Ordering::Acquire) {
                s.present(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            let mut pt = windows::Win32::Foundation::POINT::default();
            let over_link = GetCursorPos(&mut pt).is_ok()
                && windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt).as_bool()
                && inside(*s.settings_hint.lock(), pt.x, pt.y);
            let cursor = if over_link { IDC_HAND } else { IDC_ARROW };
            if let Ok(c) = LoadCursorW(None, cursor) {
                SetCursor(c);
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => LRESULT(0),
        WM_LBUTTONUP => {
            let (x, y) = (
                (l.0 & 0xffff) as u16 as i16 as i32,
                ((l.0 >> 16) & 0xffff) as u16 as i16 as i32,
            );
            if inside(*s.settings_hint.lock(), x, y) {
                open_settings();
            } else if let Some(cs) = get_global_cheatsheet() {
                cs.dismiss();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            s.closed.store(true, Ordering::Release);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = RemovePropW(hwnd, OPAQUE_INSET_PROP);
            s.hwnd.store(0, Ordering::Release);
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, w, l)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unused_overlay_allocates_no_host_and_dismiss_is_idempotent() {
        let cs = BindingsCheatsheet::new();
        assert!(!cs.is_visible());
        cs.dismiss();
        cs.dismiss();
        assert!(cs.session.lock().is_none());
    }

    #[test]
    fn releasing_the_modifier_that_closed_the_guide_lets_its_chord_open_it_again() {
        // Left Ctrl closed the guide: its release is swallowed and clears the block.
        let vk = 0xA2;
        CONSUMED[vk as usize].store(true, Ordering::Relaxed);
        REOPEN_BLOCKED_BY.store(vk, Ordering::Release);
        assert!(dismiss_on_key(vk, false));
        assert_eq!(REOPEN_BLOCKED_BY.load(Ordering::Acquire), 0);
        assert!(!CONSUMED[vk as usize].load(Ordering::Relaxed));
        // The next press of it, with no guide on screen, is not swallowed.
        assert!(!dismiss_on_key(vk, true));
        assert!(!dismiss_on_key(vk, false));
    }

    #[test]
    fn with_no_guide_on_screen_no_key_is_swallowed() {
        for vk in [
            0x10, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C,
        ] {
            assert!(is_modifier(vk), "{vk:#x}");
        }
        for vk in [0x1B, 0x25, 0x41, 0xBF, 0x0D] {
            assert!(!is_modifier(vk), "{vk:#x}");
        }
        // With no guide on screen nothing is swallowed, and a held key's repeat is
        // recognised as a repeat.
        assert!(!dismiss_on_key(0x41, true));
        assert!(HELD[0x41].load(Ordering::Relaxed));
        assert!(!dismiss_on_key(0x41, true));
        assert!(!dismiss_on_key(0x41, false));
        assert!(!HELD[0x41].load(Ordering::Relaxed));
    }

    #[test]
    fn the_sheet_is_sized_by_the_output_scale_not_the_foreground_window() {
        // A DPI-unaware application on a 125% output reports 96 DPI for itself; the sheet must
        // still be sized for the output (niri: the output's scale).
        assert_eq!(sheet_dpi(120, 96), 120);
        assert_eq!(sheet_dpi(144, 96), 144);
        // An output whose DPI Windows does not report falls back to the window's own value.
        assert_eq!(sheet_dpi(0, 144), 144);
        // Never below 96 DPI, and a plain 96 DPI pair stays 1.0.
        assert_eq!(sheet_dpi(0, 0), 96);
        assert_eq!(sheet_dpi(96, 96), 96);
    }
}
