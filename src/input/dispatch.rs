//! Hook callbacks only enqueue work. All actions and drag work run on the session UI thread
//! (the hotkey message thread); no worker per event and no idle wake-up is needed.
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_USER};

use super::Action;

pub const WM_INPUT_WORK: u32 = WM_USER + 305;
pub enum Work {
    Action(Action),
    /// A `unified-grid` arrow chord: the two arrow presses were merged into one diagonal
    /// action, so the engine continues from the state the first arrow started on.
    ChordedAction(Action),
    Recent(super::recent::RecentInput),
    Task(Box<dyn FnOnce() + Send>),
}
static THREAD: AtomicU32 = AtomicU32::new(0);
static QUEUE: Mutex<VecDeque<Work>> = Mutex::new(VecDeque::new());
/// When the oldest queued job was queued, in [`now_ms`] units; 0 while the queue is empty.
static WAITING_SINCE_MS: AtomicU64 = AtomicU64::new(0);

/// Milliseconds since the first call, never 0 (0 means "nothing waiting").
fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

fn wake(thread: u32) -> bool {
    unsafe { PostThreadMessageW(thread, WM_INPUT_WORK, WPARAM(0), LPARAM(0)) }.is_ok()
}

pub fn initialize(thread: u32) {
    THREAD.store(thread, Ordering::Release);
}
pub fn shutdown() {
    THREAD.store(0, Ordering::Release);
    QUEUE.lock().clear();
    WAITING_SINCE_MS.store(0, Ordering::Release);
}
fn enqueue(work: Work) -> bool {
    let thread = THREAD.load(Ordering::Acquire);
    if thread == 0 {
        return false;
    }
    let mut queue = QUEUE.lock();
    if queue.is_empty() {
        WAITING_SINCE_MS.store(now_ms(), Ordering::Release);
    }
    queue.push_back(work);
    // Wake the UI thread for every job, not only for the first of a batch.  A modal loop on
    // that thread (the tray menu's `TrackPopupMenu`) eats thread messages: a wake posted only
    // when the queue had been empty could be the last one ever, and every later shortcut would
    // wait forever.  A spare wake finds the queue empty and costs nothing.
    if !wake(thread) {
        queue.clear();
        WAITING_SINCE_MS.store(0, Ordering::Release);
        return false;
    }
    true
}
/// Wake the UI thread again if work is waiting.  Call it when a modal loop on that thread has
/// returned: the loop may have eaten the wake of work queued while it ran.
pub fn rewake() {
    let thread = THREAD.load(Ordering::Acquire);
    if thread != 0 && !QUEUE.lock().is_empty() {
        let _ = wake(thread);
    }
}
/// How long the oldest queued job has waited for the UI thread, when any is waiting.
pub fn waiting_for() -> Option<Duration> {
    match WAITING_SINCE_MS.load(Ordering::Acquire) {
        0 => None,
        since => Some(Duration::from_millis(now_ms().saturating_sub(since))),
    }
}
pub fn is_initialized() -> bool {
    THREAD.load(Ordering::Acquire) != 0
}
pub fn send_recent(input: super::recent::RecentInput) -> bool {
    enqueue(Work::Recent(input))
}
pub fn send(action: Action) -> bool {
    enqueue(Work::Action(action))
}
/// Queue the second half of a `unified-grid` arrow chord.
pub fn send_chorded(action: Action) -> bool {
    enqueue(Work::ChordedAction(action))
}
pub fn send_work(work: Box<dyn FnOnce() + Send>) -> bool {
    enqueue(Work::Task(work))
}
pub fn take() -> VecDeque<Work> {
    let mut queue = QUEUE.lock();
    WAITING_SINCE_MS.store(0, Ordering::Release);
    std::mem::take(&mut *queue)
}

/// Tests that install the dispatcher (a thread id in `THREAD`) or depend on it being absent
/// hold this, so they never see each other's state.
#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_NOREMOVE, PM_REMOVE};

    /// Remove every wake waiting for this thread, the way a modal loop does: a thread message
    /// has no window, so the loop's `DispatchMessage` drops it.
    fn eat_wakes() -> usize {
        let mut msg = MSG::default();
        let mut eaten = 0;
        while unsafe { PeekMessageW(&mut msg, None, WM_INPUT_WORK, WM_INPUT_WORK, PM_REMOVE) }
            .as_bool()
        {
            eaten += 1;
        }
        eaten
    }

    /// The tray menu (`TrackPopupMenu`) runs a modal loop on the UI thread.  A shortcut pressed
    /// while it was open queued work and posted the wake, the menu's loop ate the wake, and
    /// because a wake was only posted when the queue had been empty, no later work ever woke
    /// the UI thread again: every shortcut stayed dead until wiri restarted.
    #[test]
    fn work_queued_after_a_modal_loop_ate_the_wake_still_wakes_the_ui_thread() {
        let _serial = TEST_SERIAL.lock();
        // This test thread plays the UI thread: give it a message queue first.
        let mut msg = MSG::default();
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        eat_wakes();
        initialize(unsafe { GetCurrentThreadId() });
        let first = send_work(Box::new(|| {}));
        let eaten = eat_wakes();
        let second = send_work(Box::new(|| {}));
        let woken = eat_wakes();
        let pending = take().len();
        shutdown();
        assert!(first && second, "both jobs were queued");
        assert_eq!(eaten, 1, "the first job woke the UI thread");
        assert!(
            woken >= 1,
            "the job queued after the lost wake never woke the UI thread"
        );
        assert!(pending >= 2, "both jobs were still waiting to run");
    }

    /// The UI watchdog reads this: how long work has waited for the UI thread to take it.
    #[test]
    fn queued_work_reports_its_wait_until_the_ui_thread_takes_it() {
        let _serial = TEST_SERIAL.lock();
        let mut msg = MSG::default();
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        initialize(unsafe { GetCurrentThreadId() });
        let idle = waiting_for();
        send_work(Box::new(|| {}));
        std::thread::sleep(Duration::from_millis(40));
        send_work(Box::new(|| {}));
        let waited = waiting_for();
        take();
        let after = waiting_for();
        shutdown();
        eat_wakes();
        assert_eq!(idle, None, "nothing was waiting");
        assert!(
            waited.is_some_and(|w| w >= Duration::from_millis(40)),
            "the wait is counted from the oldest job: {waited:?}"
        );
        assert_eq!(after, None, "taking the work ends the wait");
    }
}
