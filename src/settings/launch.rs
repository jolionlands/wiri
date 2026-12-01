//! Opening Wiri Settings from the manager: the tray menu, the shortcut guide's
//! "Open Wiri Settings" hint (click or `S`) and the `open-settings` action.
//!
//! Settings is a separate program with no single-instance lock, so the manager looks for
//! an open Settings window first: it is brought forward (and asked to show the requested
//! page) instead of starting a second copy.

use std::path::PathBuf;

use parking_lot::Mutex;

/// Posted to an open Settings window to show page `wParam` (an index into its pages).
pub const SHOW_PAGE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 33;

/// The Settings main window's class, which the manager also leaves untiled.
pub const WINDOW_CLASS: &str = "WiriSettingsWindow";

/// Page indices, in the order of the Settings navigation.
pub const PAGE_HOME: u8 = 0;
pub const PAGE_LAYOUT: u8 = 1;
pub const PAGE_SHORTCUTS: u8 = 2;
pub const PAGE_APPLICATIONS: u8 = 3;
pub const PAGE_DISPLAYS: u8 = 4;
pub const PAGE_DIAGNOSTICS: u8 = 5;

/// The canonical name of each page, as `open-settings "<name>"` takes it.
const PAGE_NAMES: [&str; 6] = [
    "home",
    "layout",
    "shortcuts",
    "applications",
    "displays",
    "diagnostics",
];

static CONFIG: Mutex<Option<PathBuf>> = parking_lot::const_mutex(None);

/// The config file the manager runs with; Settings opens that file.
pub fn set_config_path(path: PathBuf) {
    *CONFIG.lock() = Some(path);
}

/// The page named `name` (case-insensitive, with a few everyday synonyms).
pub fn page_index(name: &str) -> Option<u8> {
    let name = name.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    Some(match name.as_str() {
        "home" | "status" => PAGE_HOME,
        "layout" | "appearance" | "look" => PAGE_LAYOUT,
        "shortcuts"
        | "keys"
        | "keyboard"
        | "input"
        | "input-and-shortcuts"
        | "bindings"
        | "gestures" => PAGE_SHORTCUTS,
        "applications" | "apps" | "rules" | "window-rules" => PAGE_APPLICATIONS,
        "displays" | "workspaces" | "monitors" | "outputs" | "displays-and-workspaces" => {
            PAGE_DISPLAYS
        }
        "diagnostics" | "logs" | "about" => PAGE_DIAGNOSTICS,
        _ => return None,
    })
}

/// The canonical name of page `index`.
pub fn page_name(index: u8) -> &'static str {
    PAGE_NAMES[usize::from(index).min(PAGE_NAMES.len() - 1)]
}

/// Bring Settings forward on `page` (or on whatever it shows, for `None`), starting it
/// when it is not open.  `activate` gives an existing window the foreground (the
/// manager's foreground-lock escalation).
pub fn open(page: Option<u8>, activate: impl FnOnce(isize)) -> anyhow::Result<()> {
    if let Some(hwnd) = open_window() {
        if let Some(page) = page {
            post_page(hwnd, page);
        }
        activate(hwnd);
        return Ok(());
    }
    start(page)
}

fn open_window() -> Option<isize> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    let class: Vec<u16> = WINDOW_CLASS.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the class name is a NUL-terminated buffer that outlives the call.
    let hwnd = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) }.ok()?;
    (!hwnd.is_invalid()).then_some(hwnd.0 as isize)
}

fn post_page(hwnd: isize, page: u8) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    // SAFETY: posting a plain message to a window handle; a stale handle only fails.
    let _ = unsafe {
        PostMessageW(
            HWND(hwnd as *mut _),
            SHOW_PAGE,
            WPARAM(usize::from(page)),
            LPARAM(0),
        )
    };
}

fn start(page: Option<u8>) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let path = super::controller::companion_path("wiri-settings.exe")?;
    let mut command = std::process::Command::new(path);
    if let Some(config) = CONFIG.lock().clone() {
        command.arg("--config").arg(config);
    }
    if let Some(page) = page {
        command.arg("--page").arg(page.to_string());
    }
    command.creation_flags(CREATE_NO_WINDOW).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_has_a_name_that_reads_back() {
        for index in 0..6u8 {
            assert_eq!(page_index(page_name(index)), Some(index));
        }
        assert_eq!(
            page_index("Input & shortcuts".replace(" & ", " and ").as_str()),
            Some(2)
        );
        assert_eq!(page_index("Window_Rules"), Some(PAGE_APPLICATIONS));
        assert_eq!(page_index("gestures"), Some(PAGE_SHORTCUTS));
        assert_eq!(page_index("nowhere"), None);
        assert_eq!(page_name(200), "diagnostics");
    }
}
