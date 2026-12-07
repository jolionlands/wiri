//! wiri replaces itself when its UI thread stops running.
//!
//! Every action, the tray and the overlays run on one UI thread.  When that thread hangs, the
//! process stays alive, keeps its pipe and keeps tracking windows, but no shortcut does
//! anything any more, and starting wiri again used to be refused.  The keyboard hook runs on
//! a thread of its own, so it can see this: when a key is pressed while work has waited for
//! the UI thread for [`STALL_LIMIT`] and Windows reports the UI thread hung, wiri starts a new
//! copy of itself.  The new copy finds this one hung (see `crate::ipc::instance`), ends it and
//! takes its place, restoring the hidden windows from the crash record.
//!
//! Nothing here polls: the check runs only on a key press, and costs one atomic load unless
//! work is already waiting.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tracing::{error, info};

/// How long queued work may wait for the UI thread before a key press checks whether it hung.
pub const STALL_LIMIT: Duration = Duration::from_secs(10);
/// A wiri that hangs right after it started would only be replaced by one that hangs too.
pub const MIN_UPTIME: Duration = Duration::from_secs(60);

static STARTED: OnceLock<Instant> = OnceLock::new();
/// The UI thread's hotkey window, the one Windows reports as hung or not.
static UI_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Set once a replacement has been started: one per process.
static REPLACING: AtomicBool = AtomicBool::new(false);

/// Note when input handling started (the uptime [`MIN_UPTIME`] is measured from).
pub fn started() {
    STARTED.get_or_init(Instant::now);
}

/// Publish the UI thread's hotkey window (0 when it is gone).
pub fn set_ui_window(hwnd: isize) {
    UI_WINDOW.store(hwnd, Ordering::Release);
}

/// Whether to start a replacement: work has waited at least [`STALL_LIMIT`], wiri has run for
/// [`MIN_UPTIME`], Windows reports the UI thread hung, and no replacement was started yet.
pub(crate) fn should_replace(
    waiting: Option<Duration>,
    uptime: Duration,
    ui_hung: bool,
    already_replacing: bool,
) -> bool {
    !already_replacing
        && uptime >= MIN_UPTIME
        && waiting.is_some_and(|waited| waited >= STALL_LIMIT)
        && ui_hung
}

/// Called by the keyboard hook for every fresh key press, before it takes any lock.
pub fn on_key_press() {
    let waiting = super::dispatch::waiting_for();
    if !waiting.is_some_and(|waited| waited >= STALL_LIMIT) {
        return;
    }
    let uptime = STARTED.get().map(Instant::elapsed).unwrap_or_default();
    let hwnd = UI_WINDOW.load(Ordering::Acquire);
    // IsHungAppWindow does not wait: it says whether the thread has stopped taking messages
    // for several seconds.  A modal loop (a menu, a message box) still takes them.
    let hung = hwnd != 0 && unsafe { is_hung(hwnd) };
    if !should_replace(waiting, uptime, hung, REPLACING.load(Ordering::Acquire))
        || REPLACING.swap(true, Ordering::AcqRel)
    {
        return;
    }
    error!(
        "The UI thread has not run queued work for {:.0?} and Windows reports it hung: \
         starting a new wiri to replace this one",
        waiting.unwrap_or_default()
    );
    // Off the hook thread: a key must never wait for a process to be created.
    let spawned = std::thread::Builder::new()
        .name("wiri-replace".to_string())
        .spawn(start_replacement);
    if spawned.is_err() {
        REPLACING.store(false, Ordering::Release);
    }
}

unsafe fn is_hung(hwnd: isize) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow;
    IsHungAppWindow(HWND(hwnd as *mut _)).as_bool()
}

/// Start this executable again with the same arguments.  It inherits `WIRI_PIPE` (the IPC
/// server exports the pipe it serves), so it finds this process on its pipe and replaces it.
fn start_replacement() {
    use std::os::windows::process::CommandExt;
    // Not attached to a console this process might have been started from.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            error!("Cannot find wiri's own executable to restart it: {e}");
            REPLACING.store(false, Ordering::Release);
            return;
        }
    };
    match std::process::Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
    {
        Ok(child) => info!("Started replacement wiri (pid {})", child.id()),
        Err(e) => {
            error!("Could not start a replacement wiri: {e}");
            REPLACING.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(600);

    #[test]
    fn a_hung_ui_thread_with_work_waiting_is_replaced() {
        assert!(should_replace(Some(STALL_LIMIT), LONG, true, false));
    }

    #[test]
    fn nothing_is_replaced_while_the_ui_thread_answers_or_has_no_old_work() {
        // A modal loop (the tray menu, the quit question) keeps taking messages.
        assert!(!should_replace(Some(LONG), LONG, false, false));
        assert!(!should_replace(None, LONG, true, false), "no work waiting");
        assert!(
            !should_replace(
                Some(STALL_LIMIT - Duration::from_millis(1)),
                LONG,
                true,
                false
            ),
            "work has not waited long enough"
        );
    }

    #[test]
    fn a_fresh_wiri_and_a_second_attempt_are_never_replaced() {
        assert!(
            !should_replace(Some(LONG), MIN_UPTIME - Duration::from_secs(1), true, false),
            "a wiri that hangs at start would only be replaced by one that hangs too"
        );
        assert!(
            !should_replace(Some(LONG), LONG, true, true),
            "one replacement per process"
        );
    }
}
