use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::sync::{mpsc, Arc};
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetMessageW, GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, TrackPopupMenu, TranslateMessage, CS_HREDRAW, CS_VREDRAW, MF_SEPARATOR,
    MF_STRING, SM_CXSMICON, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_COMMAND, WM_DESTROY, WM_USER, WNDCLASSW,
};
// NIF_INFO, NIIF_INFO, NIM_MODIFY etc. come from the Shell glob below
use windows::core::PCWSTR;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::*;

const WM_TRAYICON: u32 = WM_USER + 100;
const ID_TRAY_SHOW_HIDE: usize = 1001;
const ID_TRAY_RELOAD_CONFIG: usize = 1002;
const ID_TRAY_QUIT: usize = 1003;
const ID_TRAY_OPEN_CONFIG_DIR: usize = 1004;
const ID_TRAY_ABOUT: usize = 1005;
const ID_TRAY_FOCUS_PREV: usize = 1006;
const ID_TRAY_SCREENSHOT: usize = 1007;
const ID_TRAY_CAPTURE_WINDOW: usize = 1008;
const ID_TRAY_SETTINGS: usize = 1009;
const ID_TRAY_RESTART: usize = 1010;

/// Wakes whoever polls [`TrayIcon::try_recv_action`] (the daemon's main loop): a tray click is
/// the only thing that puts an action in the channel, so the poller sleeps until this fires
/// instead of looking every few milliseconds.
static TRAY_ACTION_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The wake-up for tray actions: it fires once for every action the tray menu or the icon sends.
pub fn tray_action_wake() -> &'static tokio::sync::Notify {
    &TRAY_ACTION_WAKE
}

/// Queue `action` for the main loop and wake it.
fn send_action(tx: &mpsc::Sender<TrayAction>, action: TrayAction) {
    if tx.send(action).is_ok() {
        TRAY_ACTION_WAKE.notify_one();
    }
}

/// Actions that the tray icon can trigger
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    /// Open the matching on-demand settings companion.
    Settings,
    /// Show/hide all wiri-managed windows (toggle).
    ShowHide,
    /// Reload the on-disk configuration file.
    ReloadConfig,
    /// Open the wiri config folder in Explorer.
    OpenConfigDir,
    /// Show the About dialog (balloon notification with version + GitHub URL).
    About,
    /// Bring focus to the most recently focused tile.
    FocusPrevious,
    /// Capture the full virtual desktop to a file under the user's Pictures
    /// folder (Item 3: tray-driven screenshot).
    Screenshot,
    /// Capture the currently focused window (only its bounding rect) to a
    /// BMP file under the user's Pictures folder.  Resolves the focused
    /// HWND via the engine just before dispatch — so the menu always
    /// captures whatever the user was last focused on.
    CaptureWindow,
    /// Hand the layout to a new daemon and shut this one down gracefully.
    Restart,
    /// Quit wiri.
    Quit,
}

pub struct TrayIcon {
    thread_handle: Option<std::thread::JoinHandle<()>>,
    action_tx: mpsc::Sender<TrayAction>,
    action_rx: Option<mpsc::Receiver<TrayAction>>,
    /// Raw HWND value (as isize) of the tray message-only window.
    /// Populated after the tray thread creates its window.
    hwnd_raw: Arc<Mutex<Option<isize>>>,
}

/// Posted to the session UI thread: "create the tray icon on this pump".
pub const WM_TRAY_HOST: u32 = WM_USER + 120;

/// A pending request for the session UI thread to add the tray icon.
struct HostRequest {
    action_tx: mpsc::Sender<TrayAction>,
    hwnd_raw: Arc<Mutex<Option<isize>>>,
    ready: std::sync::mpsc::SyncSender<Result<()>>,
}

/// At most one request is in flight; `setup` installs it before posting the message.
static HOST_REQUEST: Mutex<Option<HostRequest>> = Mutex::new(None);

/// The tray window, so the icon is removed by the pump that added it.
static TRAY_HWND: Mutex<Option<isize>> = Mutex::new(None);

/// Register the tray window class, create the message-only window and add the icon on the
/// calling thread, which must pump messages.  Returns once the icon is registered.
unsafe fn create_icon(
    action_tx: &mpsc::Sender<TrayAction>,
    hwnd_raw: &Arc<Mutex<Option<isize>>>,
) -> Result<()> {
    let hinstance = GetModuleHandleW(None).context("GetModuleHandleW failed")?;

    // Register window class
    let class_name: Vec<u16> = "WiriTrayWnd\0".encode_utf16().collect();
    let wnd_class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(TrayIcon::tray_window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance.into(),
        hIcon: windows::Win32::UI::WindowsAndMessaging::HICON::default(),
        hCursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR::default(),
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
    };
    RegisterClassW(&wnd_class);

    // Create message-only window
    let window_name: Vec<u16> = "WiriTrayWindow\0".encode_utf16().collect();
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        PCWSTR(class_name.as_ptr()),
        PCWSTR(window_name.as_ptr()),
        WINDOW_STYLE(0),
        0,
        0,
        0,
        0,
        None,
        None,
        hinstance,
        None,
    );
    let hwnd = match hwnd {
        Ok(w) => w,
        Err(e) => {
            warn!("Failed to create tray window: {:?}", e);
            return Err(anyhow::anyhow!("CreateWindowExW failed: {:?}", e));
        }
    };

    // Publish the HWND so that destroy()/show_balloon() can reach it
    *hwnd_raw.lock() = Some(hwnd.0 as isize);
    *TRAY_HWND.lock() = Some(hwnd.0 as isize);

    // Store action_tx in window user data for callback access
    let tx_ptr = Box::into_raw(Box::new(action_tx.clone()));
    windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
        hwnd,
        windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
        tx_ptr as isize,
    );

    // Add tray icon
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    let tip: Vec<u16> = "Wiri\0".encode_utf16().collect();
    nid.szTip[..tip.len().min(128)].copy_from_slice(&tip[..tip.len().min(128)]);
    nid.hIcon = crate::utils::icon::app_icon(GetSystemMetrics(SM_CXSMICON));

    if !Shell_NotifyIconW(NIM_ADD, &nid as *const _ as *const _).as_bool() {
        warn!("Shell_NotifyIconW NIM_ADD failed");
    }
    info!("System tray icon added");
    Ok(())
}

/// Remove the icon from the thread that added it (a tray icon whose window is destroyed
/// without `NIM_DELETE` stays in the notification area until it is hovered).
fn remove_icon() {
    let raw = TRAY_HWND.lock().take();
    let Some(raw) = raw else {
        return;
    };
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = HWND(raw as *mut std::ffi::c_void);
        nid.uID = 1;
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid as *const _ as *const _);
    }
}

/// Answer the "host the tray icon here" request.  Called by the session UI thread's pump.
/// Returns false for every other message, so the pump can offer it to the next owner.
pub fn handle_message(message: u32) -> bool {
    if message != WM_TRAY_HOST {
        return false;
    }
    let Some(request) = HOST_REQUEST.lock().take() else {
        return true;
    };
    // SAFETY: the caller is a message pump; the window class and window are created on it.
    let result = unsafe { create_icon(&request.action_tx, &request.hwnd_raw) };
    let _ = request.ready.send(result);
    true
}

/// Remove the tray icon when the session UI thread stops.
pub fn shutdown() {
    remove_icon();
}

impl TrayIcon {
    pub fn new() -> Self {
        let (action_tx, action_rx) = mpsc::channel();
        Self {
            thread_handle: None,
            action_tx,
            action_rx: Some(action_rx),
            hwnd_raw: Arc::new(Mutex::new(None)),
        }
    }

    /// Create the tray icon on the session UI thread — the pump that already owns the hotkey
    /// window, the input hooks and the overlay windows — and fall back to a pump of its own
    /// when that thread is not running.  Windows only asks that whoever adds the icon pumps
    /// messages, so one thread is enough for the whole session UI.
    pub fn setup(&mut self) -> Result<()> {
        let action_tx = self.action_tx.clone();
        let hwnd_raw = self.hwnd_raw.clone();
        // Install the request before posting it: the UI thread may answer immediately.
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        *HOST_REQUEST.lock() = Some(HostRequest {
            action_tx: action_tx.clone(),
            hwnd_raw: hwnd_raw.clone(),
            ready: ready_tx,
        });
        if crate::backend::message_loop::MessageLoop::post_to_ui_thread(WM_TRAY_HOST) {
            match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(Ok(())) => {
                    info!("System tray icon added on the session UI thread");
                    return Ok(());
                }
                Ok(Err(e)) => warn!("System tray icon was refused: {}", e),
                Err(e) => warn!("System tray icon setup did not answer: {}", e),
            }
            *HOST_REQUEST.lock() = None;
        }
        let handle = std::thread::Builder::new()
            .name("wiri-tray".to_string())
            .spawn(move || {
                if let Err(e) = Self::run_tray_loop(action_tx, hwnd_raw) {
                    warn!("Tray icon error: {}", e);
                }
            })?;
        self.thread_handle = Some(handle);
        info!("System tray icon initialized");
        Ok(())
    }

    fn run_tray_loop(
        action_tx: mpsc::Sender<TrayAction>,
        hwnd_raw: Arc<Mutex<Option<isize>>>,
    ) -> Result<()> {
        unsafe {
            create_icon(&action_tx, &hwnd_raw)?;

            // Message loop
            let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        remove_icon();
        Ok(())
    }

    unsafe extern "system" fn tray_window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let event = lparam.0 as u32;
                // WM_RBUTTONUP (0x205): show context menu.
                // WM_LBUTTONUP (0x202): open settings. Focus previous remains
                // available in the context menu.
                if event == 0x205 {
                    Self::show_context_menu(hwnd);
                } else if event == 0x202 {
                    let tx_ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                    ) as *mut mpsc::Sender<TrayAction>;
                    if !tx_ptr.is_null() {
                        let tx = &*tx_ptr;
                        send_action(tx, TrayAction::Settings);
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let cmd_id = (wparam.0 & 0xFFFF) as usize;
                // Get the action_tx from window user data
                let tx_ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                ) as *mut mpsc::Sender<TrayAction>;
                if !tx_ptr.is_null() {
                    let tx = &*tx_ptr;
                    match cmd_id {
                        ID_TRAY_SETTINGS => send_action(tx, TrayAction::Settings),
                        ID_TRAY_SHOW_HIDE => {
                            send_action(tx, TrayAction::ShowHide);
                        }
                        ID_TRAY_RELOAD_CONFIG => {
                            send_action(tx, TrayAction::ReloadConfig);
                        }
                        ID_TRAY_OPEN_CONFIG_DIR => {
                            send_action(tx, TrayAction::OpenConfigDir);
                        }
                        ID_TRAY_ABOUT => {
                            send_action(tx, TrayAction::About);
                        }
                        ID_TRAY_FOCUS_PREV => {
                            send_action(tx, TrayAction::FocusPrevious);
                        }
                        ID_TRAY_SCREENSHOT => {
                            send_action(tx, TrayAction::Screenshot);
                        }
                        ID_TRAY_CAPTURE_WINDOW => {
                            send_action(tx, TrayAction::CaptureWindow);
                        }
                        ID_TRAY_RESTART => send_action(tx, TrayAction::Restart),
                        ID_TRAY_QUIT => {
                            send_action(tx, TrayAction::Quit);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // Clean up the stored Sender pointer
                let tx_ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                ) as *mut mpsc::Sender<TrayAction>;
                if !tx_ptr.is_null() {
                    drop(Box::from_raw(tx_ptr));
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// Let the context menu follow Windows' app theme, so it is dark in dark mode.
    /// Win32 menus only do that when the process opts in through uxtheme's unnamed
    /// exports: 135 SetPreferredAppMode, 133 AllowDarkModeForWindow, 104
    /// RefreshImmersiveColorPolicyState and 136 FlushMenuThemes (Windows 10 1903 and
    /// later).  Where one is missing the lookup fails and the menu stays light.
    unsafe fn follow_app_theme(hwnd: HWND) {
        use windows::core::{w, PCSTR};
        use windows::Win32::Foundation::BOOL;
        use windows::Win32::System::LibraryLoader::{
            GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        let Ok(uxtheme) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        else {
            return;
        };
        let export = |ordinal: usize| GetProcAddress(uxtheme, PCSTR(ordinal as *const u8));
        if let Some(f) = export(135) {
            // 1 = AllowDark: menus follow the "app mode" choice in Windows Settings.
            let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 =
                std::mem::transmute(f);
            set_preferred_app_mode(1);
        }
        if let Some(f) = export(133) {
            let allow_dark_mode_for_window: unsafe extern "system" fn(HWND, BOOL) -> BOOL =
                std::mem::transmute(f);
            let _ = allow_dark_mode_for_window(hwnd, true.into());
        }
        for ordinal in [104, 136] {
            if let Some(f) = export(ordinal) {
                let refresh: unsafe extern "system" fn() = std::mem::transmute(f);
                refresh();
            }
        }
    }

    fn show_context_menu(hwnd: HWND) {
        unsafe {
            let hmenu = match CreatePopupMenu() {
                Ok(m) => m,
                Err(e) => {
                    warn!("CreatePopupMenu failed: {:?}", e);
                    return;
                }
            };

            // Build all menu strings as null-terminated UTF-16. Storing in
            // locals keeps the wide strings alive for the duration of the
            // AppendMenuW calls.
            let focus_prev: Vec<u16> = "Focus previous window\0".encode_utf16().collect();
            let show_hide_text: Vec<u16> = "Show or hide tiled windows\0".encode_utf16().collect();
            let screenshot_text: Vec<u16> = "Take screenshot\0".encode_utf16().collect();
            let capture_window_text: Vec<u16> = "Capture focused window\0".encode_utf16().collect();
            let reload_text: Vec<u16> = "Reload config\0".encode_utf16().collect();
            let open_dir_text: Vec<u16> = "Open config folder\0".encode_utf16().collect();
            let about_text: Vec<u16> = "About Wiri\0".encode_utf16().collect();
            let restart_text: Vec<u16> = "Restart Wiri\0".encode_utf16().collect();
            let quit_text: Vec<u16> = "Quit Wiri\0".encode_utf16().collect();

            let settings_text: Vec<u16> = "Settings\0".encode_utf16().collect();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_SETTINGS,
                PCWSTR(settings_text.as_ptr()),
            )
            .ok();
            AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()).ok();

            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_FOCUS_PREV,
                PCWSTR(focus_prev.as_ptr()),
            )
            .ok();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_SHOW_HIDE,
                PCWSTR(show_hide_text.as_ptr()),
            )
            .ok();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_SCREENSHOT,
                PCWSTR(screenshot_text.as_ptr()),
            )
            .ok();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_CAPTURE_WINDOW,
                PCWSTR(capture_window_text.as_ptr()),
            )
            .ok();
            AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()).ok();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_RELOAD_CONFIG,
                PCWSTR(reload_text.as_ptr()),
            )
            .ok();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_OPEN_CONFIG_DIR,
                PCWSTR(open_dir_text.as_ptr()),
            )
            .ok();
            AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()).ok();
            AppendMenuW(hmenu, MF_STRING, ID_TRAY_ABOUT, PCWSTR(about_text.as_ptr())).ok();
            AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()).ok();
            AppendMenuW(
                hmenu,
                MF_STRING,
                ID_TRAY_RESTART,
                PCWSTR(restart_text.as_ptr()),
            )
            .ok();
            AppendMenuW(hmenu, MF_STRING, ID_TRAY_QUIT, PCWSTR(quit_text.as_ptr())).ok();

            let mut pt = POINT { x: 0, y: 0 };
            let _ = GetCursorPos(&mut pt);
            // Follow the current Windows app theme (dark or light) every time it opens.
            Self::follow_app_theme(hwnd);

            // Set foreground window so the menu dismisses properly
            let _ = SetForegroundWindow(hwnd);
            // The tray window handles the selection through WM_COMMAND.
            let _ = TrackPopupMenu(
                hmenu,
                TPM_LEFTALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                None,
            )
            .ok();
            DestroyMenu(hmenu).ok();
            // The menu's modal loop eats thread messages: run what was queued while it was
            // open (a shortcut pressed with the menu up) now instead of at the next key.
            crate::input::dispatch::rewake();
        }
    }

    /// Open the wiri config folder in Explorer, creating it if missing.
    /// Used by the tray menu's "Open config folder" item.
    pub fn open_config_folder() -> Result<()> {
        let dir = crate::config::default_config_dir()
            .ok_or_else(|| anyhow::anyhow!("APPDATA environment variable not set"))?;
        // This legacy helper uses the same child-only environment as all other
        // launchers. The tray action itself opens the active path in main.
        std::fs::create_dir_all(&dir)?;
        crate::hooks::spawner::spawn_argv(&[
            "explorer.exe".into(),
            dir.to_string_lossy().into_owned(),
        ])?;
        Ok(())
    }

    /// Try to receive a tray action (non-blocking).
    /// Returns None if no action is pending.
    pub fn try_recv_action(&mut self) -> Option<TrayAction> {
        self.action_rx.as_mut()?.try_recv().ok()
    }

    /// Get a clone of the action sender for dispatching tray actions.  A send through this
    /// clone does not fire [`tray_action_wake`]; the poller finds the action on its next wake.
    pub fn action_sender(&self) -> mpsc::Sender<TrayAction> {
        self.action_tx.clone()
    }

    pub async fn run(&self) -> Result<()> {
        tokio::signal::ctrl_c().await.ok();
        Ok(())
    }

    /// Show a balloon notification from the tray icon.
    pub fn show_balloon(&self, title: &str, message: &str) -> Result<()> {
        let _ = self.try_balloon(title, message);
        Ok(())
    }

    /// Show a balloon notification; false when the tray icon is not there (yet) or the shell
    /// refused it.  The title is cut to 63 and the message to 255 UTF-16 units, each ended by a
    /// null as the shell requires.
    pub fn try_balloon(&self, title: &str, message: &str) -> bool {
        let hwnd_raw = *self.hwnd_raw.lock();
        let hwnd_val = match hwnd_raw {
            Some(v) => v,
            None => {
                tracing::debug!("try_balloon: tray window not yet created");
                return false;
            }
        };
        let hwnd = HWND(hwnd_val as *mut std::ffi::c_void);

        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_INFO;
            nid.dwInfoFlags = NIIF_INFO;

            // szInfoTitle (max 64 units including the null)
            let title_wide: Vec<u16> = title.encode_utf16().collect();
            let title_len = title_wide.len().min(nid.szInfoTitle.len() - 1);
            nid.szInfoTitle[..title_len].copy_from_slice(&title_wide[..title_len]);

            // szInfo (max 256 units including the null)
            let msg_wide: Vec<u16> = message.encode_utf16().collect();
            let msg_len = msg_wide.len().min(nid.szInfo.len() - 1);
            nid.szInfo[..msg_len].copy_from_slice(&msg_wide[..msg_len]);

            if !Shell_NotifyIconW(NIM_MODIFY, &nid as *const _ as *const _).as_bool() {
                tracing::debug!("try_balloon: Shell_NotifyIconW NIM_MODIFY failed");
                return false;
            }
        }
        true
    }

    pub fn set_icon(
        &mut self,
        _icon: windows::Win32::UI::WindowsAndMessaging::HICON,
    ) -> Result<()> {
        Ok(())
    }

    pub fn hide(&self) -> Result<()> {
        Ok(())
    }

    pub fn show(&self) -> Result<()> {
        Ok(())
    }

    /// Destroy the tray icon: post WM_DESTROY to the message-only window so
    /// its loop exits (which triggers Shell_NotifyIconW NIM_DELETE inside the
    /// loop), then wait for the thread to finish.
    pub fn destroy(&self) -> Result<()> {
        let hwnd_raw = *self.hwnd_raw.lock();
        if let Some(raw) = hwnd_raw {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            unsafe {
                let _ = PostMessageW(hwnd, WM_DESTROY, WPARAM(0), LPARAM(0));
            }
        }
        Ok(())
    }
}

impl Default for TrayIcon {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        // Ask the message loop to exit and join the thread.
        let _ = self.destroy();
        if let Some(handle) = self.thread_handle.take() {
            // Give the thread a moment to process WM_DESTROY, then join.
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;
    use std::time::Duration;

    fn woken_within(ms: u64) -> bool {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_millis(ms), TRAY_ACTION_WAKE.notified())
                    .await
                    .is_ok()
            })
    }

    // One test: the wake-up is a process-wide static, so parallel tests would take each
    // other's permits.
    #[test]
    fn a_tray_action_is_queued_and_wakes_the_poller_exactly_when_it_arrives() {
        let (tx, rx) = mpsc::channel();
        // Leave no permit from an earlier send behind.
        woken_within(1);
        assert!(!woken_within(30), "no wake-up without an action");

        send_action(&tx, TrayAction::ReloadConfig);
        send_action(&tx, TrayAction::Quit);
        assert!(
            woken_within(2000),
            "the poller must be woken by a tray action"
        );
        assert!(
            !woken_within(30),
            "a stored permit is one wake-up, not one per send"
        );
        assert_eq!(rx.try_recv().unwrap(), TrayAction::ReloadConfig);
        assert_eq!(rx.try_recv().unwrap(), TrayAction::Quit);
        assert!(rx.try_recv().is_err());

        // A send nobody can receive wakes nobody.
        let (tx, rx) = mpsc::channel();
        drop(rx);
        send_action(&tx, TrayAction::About);
        assert!(!woken_within(30));
    }
}
