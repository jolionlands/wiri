//! wiri replaces itself when its UI thread stops running.
//!
//! Every action, the tray and the overlays run on one UI thread.  When that thread hangs, the
//! process stays alive, keeps its pipe and keeps tracking windows, but no shortcut does
//! anything any more, and starting wiri again used to be refused.  The keyboard hook runs on
//! a thread of its own, so it can see this: when a key is pressed while work has waited for
//! the UI thread for [`STALL_LIMIT`], a short-lived thread asks the UI thread's window for a
//! no-op answer.  If none comes within `crate::ipc::instance::ANSWER_TIMEOUT_MS`, wiri starts a
//! new copy of itself.  The new copy finds this one hung (see `crate::ipc::instance`), ends it
//! and takes its place, restoring the hidden windows from the crash record.
//!
//! A modal loop (the tray menu, the quit question) still answers, so it is never mistaken for
//! a hang.  Nothing here polls: the check runs only on a key press, at most once per
//! [`STALL_LIMIT`], and costs one atomic load unless work is already waiting.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tracing::{error, info};

/// How long queued work may wait for the UI thread before a key press checks whether it hung.
pub const STALL_LIMIT: Duration = Duration::from_secs(10);
/// A wiri that hangs right after it started would only be replaced by one that hangs too.
pub const MIN_UPTIME: Duration = Duration::from_secs(60);

static STARTED: OnceLock<Instant> = OnceLock::new();
/// The UI thread's hotkey window, the one asked for an answer.
static UI_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Set while a check runs, and for good once a replacement has been started.
static BUSY: AtomicBool = AtomicBool::new(false);
/// Uptime in milliseconds before which no new check starts.
static NEXT_CHECK_MS: AtomicU64 = AtomicU64::new(0);

/// Note when input handling started (the uptime [`MIN_UPTIME`] is measured from).
pub fn started() {
    STARTED.get_or_init(Instant::now);
}

/// Publish the UI thread's hotkey window (0 when it is gone).
pub fn set_ui_window(hwnd: isize) {
    UI_WINDOW.store(hwnd, Ordering::Release);
}

/// Whether a key press should ask the UI thread for an answer: work has waited at least
/// [`STALL_LIMIT`], wiri has run for [`MIN_UPTIME`], the last check is at least
/// [`STALL_LIMIT`] ago, and no check or replacement is under way.
pub(crate) fn should_check(
    waiting: Option<Duration>,
    uptime: Duration,
    next_check: Duration,
    busy: bool,
) -> bool {
    !busy
        && uptime >= MIN_UPTIME
        && uptime >= next_check
        && waiting.is_some_and(|waited| waited >= STALL_LIMIT)
}

/// Called by the keyboard hook for every fresh key press, before it takes any lock.  Never
/// waits: the check itself runs on a thread of its own.
pub fn on_key_press() {
    let waiting = super::dispatch::waiting_for();
    if !waiting.is_some_and(|waited| waited >= STALL_LIMIT) {
        return;
    }
    let uptime = STARTED.get().map(Instant::elapsed).unwrap_or_default();
    let next_check = Duration::from_millis(NEXT_CHECK_MS.load(Ordering::Acquire));
    if !should_check(waiting, uptime, next_check, BUSY.load(Ordering::Acquire))
        || BUSY.swap(true, Ordering::AcqRel)
    {
        return;
    }
    NEXT_CHECK_MS.store((uptime + STALL_LIMIT).as_millis() as u64, Ordering::Release);
    let spawned = std::thread::Builder::new()
        .name("wiri-watchdog".to_string())
        .spawn(move || check_and_replace(waiting.unwrap_or_default()));
    if spawned.is_err() {
        BUSY.store(false, Ordering::Release);
    }
}

fn check_and_replace(waited: Duration) {
    let hwnd = UI_WINDOW.load(Ordering::Acquire);
    if hwnd == 0 {
        BUSY.store(false, Ordering::Release);
        return;
    }
    let timeout = crate::ipc::instance::ANSWER_TIMEOUT_MS;
    if crate::ipc::instance::window_answers(hwnd, timeout) {
        info!("Work has waited {waited:.0?} for the UI thread, but it answers: not replacing wiri");
        BUSY.store(false, Ordering::Release);
        return;
    }
    error!(
        "The UI thread has not run queued work for {waited:.0?} and did not answer for \
         {timeout} ms: starting a new wiri to replace this one"
    );
    // BUSY stays set: one replacement per process, unless starting it fails.
    start_replacement();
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
            BUSY.store(false, Ordering::Release);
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
            BUSY.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(600);
    const NOW: Duration = Duration::ZERO;

    #[test]
    fn work_waiting_past_the_limit_is_checked() {
        assert!(should_check(Some(STALL_LIMIT), LONG, NOW, false));
    }

    #[test]
    fn nothing_is_checked_without_old_work() {
        assert!(!should_check(None, LONG, NOW, false), "no work waiting");
        assert!(
            !should_check(
                Some(STALL_LIMIT - Duration::from_millis(1)),
                LONG,
                NOW,
                false
            ),
            "work has not waited long enough"
        );
    }

    #[test]
    fn a_fresh_wiri_a_running_check_and_a_recent_check_start_no_new_one() {
        assert!(
            !should_check(Some(LONG), MIN_UPTIME - Duration::from_secs(1), NOW, false),
            "a wiri that hangs at start would only be replaced by one that hangs too"
        );
        assert!(
            !should_check(Some(LONG), LONG, NOW, true),
            "a check or replacement is under way"
        );
        assert!(
            !should_check(Some(LONG), LONG, LONG + Duration::from_secs(1), false),
            "at most one check per stall period"
        );
    }
}
