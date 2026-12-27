use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, TranslateMessage, MSG,
    PM_NOREMOVE, WM_USER,
};

use super::{BackendHandle, ForegroundStamp, WindowInfo};
use crate::backend::BackendEvent;

// Event constants for SetWinEventHook
const EVENT_SYSTEM_ALERT: u32 = 0x0002;
const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_MOVESIZESTART: u32 = 0x000A;
const EVENT_SYSTEM_MOVESIZEEND: u32 = 0x000B;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
const EVENT_OBJECT_CREATE: u32 = 0x8000;
const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const EVENT_OBJECT_HIDE: u32 = 0x8003;
const EVENT_OBJECT_REORDER: u32 = 0x8004;
const EVENT_OBJECT_LOCATIONCHANGE: u32 = 0x800B;
const EVENT_OBJECT_NAMECHANGE: u32 = 0x800C;

const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;
const WM_STOP_WINEVENT_LOOP: u32 = WM_USER + 401;
// The one existing foreground hook delivers occurrences in order. Retain that
// order even when several foreground transitions share a native millisecond.
static FOREGROUND_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct WinEventHook {
    #[allow(dead_code)]
    thread_id: u32,
    hook_count: usize,
}

// A single SetWinEventHook call has taken over three minutes on a managed
// machine. Warn at the old deadline, then cap the whole registration sequence.
const SLOW_START: Duration = Duration::from_secs(2);
const STARTUP_LIMIT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug)]
enum Startup {
    Registering(u32, u32),
    Finished { thread_id: u32, hook_count: usize },
}

fn hand_off_hooks(ready: &SyncSender<Startup>, thread_id: u32, hook_count: usize) -> bool {
    ready
        .send(Startup::Finished {
            thread_id,
            hook_count,
        })
        .is_ok()
        && hook_count > 0
}

fn wait_for_hooks(
    mut receive: impl FnMut(Duration) -> Result<Startup, RecvTimeoutError>,
) -> Result<(u32, usize)> {
    let started = Instant::now();
    let mut deadline = SLOW_START;
    let mut pending = String::from("initializing the WinEventHook thread");
    loop {
        match receive(deadline.saturating_sub(started.elapsed())) {
            Ok(Startup::Registering(min, max)) => {
                pending = format!("calling SetWinEventHook for range 0x{min:04X}-0x{max:04X}");
            }
            Ok(Startup::Finished { hook_count: 0, .. }) => {
                bail!("All SetWinEventHook registrations failed");
            }
            Ok(Startup::Finished {
                thread_id,
                hook_count,
            }) => {
                if deadline == STARTUP_LIMIT {
                    info!(
                        "WinEventHook ready after {:.1}s",
                        started.elapsed().as_secs_f32()
                    );
                }
                return Ok((thread_id, hook_count));
            }
            Err(RecvTimeoutError::Timeout) if deadline == SLOW_START => {
                warn!(
                    "WinEventHook startup is slow, still {pending} after {}s ({}s total limit)",
                    SLOW_START.as_secs(),
                    STARTUP_LIMIT.as_secs()
                );
                deadline = STARTUP_LIMIT;
            }
            Err(RecvTimeoutError::Timeout) => {
                bail!(
                    "WinEventHook startup timed out after {}s while {pending}",
                    STARTUP_LIMIT.as_secs()
                );
            }
            Err(RecvTimeoutError::Disconnected) => {
                bail!("WinEventHook thread exited before startup completed while {pending}");
            }
        }
    }
}

impl WinEventHook {
    pub fn new(_backend: BackendHandle) -> Result<Self> {
        // A rendezvous means a late worker cannot start pumping events into a
        // dropped backend. It must hand readiness directly to the constructor.
        let (ready_tx, ready_rx) = sync_channel(0);
        std::thread::Builder::new()
            .name("wiri-winevent-hook".to_string())
            .spawn(move || {
                let thread_id = unsafe { GetCurrentThreadId() };
                // Create the message queue before Drop can post the stop message.
                let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
                let hooks = register_winevent_hooks(&ready_tx);
                let hook_count = hooks.len();
                if hand_off_hooks(&ready_tx, thread_id, hook_count) {
                    run_winevent_message_loop();
                }
                for hook in hooks {
                    unsafe {
                        let _ = windows::Win32::UI::Accessibility::UnhookWinEvent(hook);
                    }
                }
                info!(
                    "WinEventHook thread exited, {} hooks unregistered",
                    hook_count
                );
            })
            .context("Could not start the WinEventHook thread")?;

        let (thread_id, hook_count) = wait_for_hooks(|timeout| ready_rx.recv_timeout(timeout))?;

        Ok(Self {
            thread_id,
            hook_count,
        })
    }

    /// Hook registration and pumping start in `new`; retained for callers that
    /// still invoke `run` after construction.
    pub fn run(&self) {
        info!("WinEventHook running ({} hooks active)", self.hook_count);
    }
}

impl Drop for WinEventHook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_STOP_WINEVENT_LOOP, WPARAM(0), LPARAM(0));
        }
        info!("WinEventHook stop requested");
    }
}

fn register_winevent_hooks(ready: &SyncSender<Startup>) -> Vec<HWINEVENTHOOK> {
    let handle = match unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) } {
        Ok(handle) => handle,
        Err(e) => {
            warn!("GetModuleHandleW failed for WinEventHook: {}", e);
            windows::Win32::Foundation::HMODULE::default()
        }
    };

    let event_ranges: &[(u32, u32)] = &[
        (EVENT_SYSTEM_ALERT, EVENT_SYSTEM_ALERT),
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_CREATE, EVENT_OBJECT_CREATE),
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
        (EVENT_OBJECT_SHOW, EVENT_OBJECT_REORDER),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
        (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
    ];

    let mut hooks = Vec::new();
    for (event_min, event_max) in event_ranges {
        if ready
            .send(Startup::Registering(*event_min, *event_max))
            .is_err()
        {
            break;
        }
        let started = Instant::now();
        let hook = unsafe {
            SetWinEventHook(
                *event_min,
                *event_max,
                handle,
                Some(winevent_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if hook.is_invalid() {
            warn!(
                "SetWinEventHook failed for range 0x{:04X}-0x{:04X} after {}ms",
                event_min,
                event_max,
                started.elapsed().as_millis()
            );
        } else {
            info!(
                "Registered WinEvent hook for range 0x{:04X}-0x{:04X} in {}ms",
                event_min,
                event_max,
                started.elapsed().as_millis()
            );
            hooks.push(hook);
        }
    }
    hooks
}

fn run_winevent_message_loop() {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == 0 || ret.0 == -1 || msg.message == WM_STOP_WINEVENT_LOOP {
            break;
        }
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe {
            DispatchMessageW(&msg);
        }
    }
}

/// USER reports top-level reorders on OBJID_WINDOW or the desktop's OBJID_CLIENT.
/// Other accessibility controls/children must not turn into whole-desktop repairs.
fn window_event_object(event: u32, object: i32, child: i32) -> bool {
    child == 0 && (object == 0 || (event == EVENT_OBJECT_REORDER && object == -4))
}

#[cfg(test)]
mod event_tests {
    use super::*;

    #[test]
    fn a_slow_location_hook_can_finish_after_the_warning() {
        let mut replies = [
            Ok(Startup::Registering(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
            )),
            Err(RecvTimeoutError::Timeout),
            Ok(Startup::Finished {
                thread_id: 42,
                hook_count: 9,
            }),
        ]
        .into_iter();
        let mut timeouts = Vec::new();
        let hooks = wait_for_hooks(|timeout| {
            timeouts.push(timeout);
            replies.next().unwrap()
        })
        .unwrap();
        assert_eq!(hooks, (42, 9));
        assert!(timeouts[0] <= SLOW_START && timeouts[1] <= timeouts[0]);
        assert!(timeouts[2] >= Duration::from_secs(191));
        assert!(timeouts[2] <= STARTUP_LIMIT);
    }

    #[test]
    fn timeout_identifies_the_hook_and_does_not_restart_the_budget() {
        let mut replies = [
            Err(RecvTimeoutError::Timeout),
            Ok(Startup::Registering(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
            )),
            Err(RecvTimeoutError::Timeout),
        ]
        .into_iter();
        let err = wait_for_hooks(|_| replies.next().unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out after 300s"), "{err}");
        assert!(
            err.contains("SetWinEventHook") && err.contains("0x800B"),
            "{err}"
        );
    }

    #[test]
    fn worker_exit_and_zero_hooks_have_distinct_startup_errors() {
        let stopped = wait_for_hooks(|_| Err(RecvTimeoutError::Disconnected)).unwrap_err();
        assert!(stopped.to_string().contains("thread exited"));
        let failed = wait_for_hooks(|_| {
            Ok(Startup::Finished {
                thread_id: 42,
                hook_count: 0,
            })
        })
        .unwrap_err();
        assert!(failed.to_string().contains("registrations failed"));
    }

    #[test]
    fn late_worker_must_not_pump_after_the_constructor_gives_up() {
        let (tx, rx) = sync_channel(0);
        drop(rx);
        assert!(!hand_off_hooks(&tx, 42, 9));
    }

    #[test]
    fn reorder_accepts_desktop_client_but_not_accessibility_children() {
        assert!(window_event_object(EVENT_OBJECT_REORDER, 0, 0));
        assert!(window_event_object(EVENT_OBJECT_REORDER, -4, 0));
        assert!(!window_event_object(EVENT_OBJECT_REORDER, -4, 1));
        assert!(!window_event_object(EVENT_OBJECT_REORDER, -8, 0));
        assert!(!window_event_object(EVENT_OBJECT_LOCATIONCHANGE, -4, 0));
    }

    #[test]
    fn show_hide_and_reorder_use_distinct_native_event_ids() {
        assert_eq!(EVENT_OBJECT_SHOW, 0x8002);
        assert_eq!(EVENT_OBJECT_HIDE, 0x8003);
        assert_eq!(EVENT_OBJECT_REORDER, 0x8004);
    }
}

unsafe extern "system" fn winevent_proc(
    _event_hook: HWINEVENTHOOK,
    event_type: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _id_thread: u32,
    timestamp: u32,
) {
    if !window_event_object(event_type, id_object, id_child) {
        return;
    }

    // Clone handle out of the lock before making any calls to avoid holding
    // the mutex across potentially re-entrant add_window / send_event calls.
    let backend = {
        let guard = BACKEND_STORAGE.lock();
        match guard.as_ref() {
            Some(b) => b.clone(),
            None => return,
        }
    };

    match event_type {
        0x0002 => {
            // EVENT_SYSTEM_ALERT — record window as flashing/urgent.
            let hwnd_isize = hwnd.0 as isize;
            URGENT_WINDOWS.lock().insert(hwnd_isize);
            // Notify the engine so it can update window rules / border colour.
            backend.send_event(BackendEvent::WindowUrgent {
                hwnd: hwnd_isize,
                urgent: true,
            });
        }
        0x0003 => {
            crate::backend::message_loop::settings_foreground_changed();
            // EVENT_SYSTEM_FOREGROUND. Preserve occurrence time before any other
            // work; callback delivery and the backend consumer can both lag.
            let stamp = ForegroundStamp::from_win_event(
                timestamp,
                // SAFETY: GetTickCount64 only reads uptime; it takes no pointers
                // or handles and is valid on the existing WinEvent callback thread.
                unsafe { GetTickCount64() },
                FOREGROUND_SEQUENCE.fetch_add(1, Ordering::Relaxed),
            );
            // Bringing a window to the foreground implicitly clears its urgent state
            // — the user is now looking at it, no need to keep nagging.
            let hwnd_isize = hwnd.0 as isize;
            let was_urgent = URGENT_WINDOWS.lock().remove(&hwnd_isize);
            if was_urgent {
                // Emit the cleared signal so the engine can un-highlight the border.
                backend.send_event(BackendEvent::WindowUrgentCleared { hwnd: hwnd_isize });
            }
            backend.send_event(BackendEvent::ForegroundChanged {
                hwnd: hwnd_isize,
                stamp,
            });
            // The window came to the front: whatever is drawn around it goes directly below it.
            if let Some(decor) = crate::overlay::decor::global() {
                decor.restack(hwnd_isize);
            }
        }
        0x000A => {
            // EVENT_SYSTEM_MOVESIZESTART
            backend.send_event(BackendEvent::WindowMoveResizeStart {
                hwnd: hwnd.0 as isize,
            });
        }
        0x000B => {
            // EVENT_SYSTEM_MOVESIZEEND
            backend.send_event(BackendEvent::WindowMoveResizeEnd {
                hwnd: hwnd.0 as isize,
            });
        }
        0x0016 => {
            // EVENT_SYSTEM_MINIMIZESTART
            backend.send_event(BackendEvent::WindowMinimized {
                hwnd: hwnd.0 as isize,
            });
        }
        0x0017 => {
            // EVENT_SYSTEM_MINIMIZEEND
            backend.send_event(BackendEvent::WindowRestored {
                hwnd: hwnd.0 as isize,
            });
        }
        0x8000 => {
            // EVENT_OBJECT_CREATE
            let info = WindowInfo::new(hwnd);
            track_waiting_for_size(&info);
            backend.send_event(BackendEvent::WindowCreated {
                hwnd: hwnd.0 as isize,
            });
            backend.add_window(hwnd.0 as isize, info);
        }
        0x8001 => {
            // EVENT_OBJECT_DESTROY
            let hwnd_isize = hwnd.0 as isize;
            // Prune LAST_LOCATION entry for closed windows (Bug #6)
            LAST_LOCATION.lock().remove(&hwnd_isize);
            SIZE_CLASS.lock().remove(&hwnd_isize);
            OWN_FRAME.lock().remove(&hwnd_isize);
            WAITING_FOR_SIZE.lock().remove(&hwnd_isize);
            // Also drop urgent flag — destroyed windows can't be flashing.
            URGENT_WINDOWS.lock().remove(&hwnd_isize);
            backend.send_event(BackendEvent::WindowDestroyed { hwnd: hwnd_isize });
            backend.remove_window(hwnd_isize);
        }
        EVENT_OBJECT_SHOW => {
            // EVENT_OBJECT_SHOW
            // A SHOW event is the first reliable point at which a top-level
            // window has its real title / class / styles set. The earlier
            // EVENT_OBJECT_CREATE often fires before WS_VISIBLE and before
            // WM_SETTEXT, so the cached WindowInfo there is half-populated
            // (empty title => filtered out by `should_tile_window`).
            //
            // Refresh from the live HWND on every SHOW so the engine sees the
            // current title/class/bounds. If the window was never seen before
            // (CREATE missed it — e.g. raced with the hook install, or it was
            // created hidden and only now made visible), insert it fresh.
            let hwnd_isize = hwnd.0 as isize;
            let mut info = WindowInfo::new(hwnd);
            track_waiting_for_size(&info);
            info.is_visible = true;
            backend.update_window(hwnd_isize, info);
            backend.send_event(BackendEvent::WindowShown { hwnd: hwnd_isize });
        }
        EVENT_OBJECT_HIDE => {
            // EVENT_OBJECT_HIDE
            WAITING_FOR_SIZE.lock().remove(&(hwnd.0 as isize));
            if let Some(mut info) = backend.get_window(hwnd.0 as isize) {
                info.is_visible = false;
                backend.update_window(hwnd.0 as isize, info.clone());
                backend.send_event(BackendEvent::WindowHidden {
                    hwnd: hwnd.0 as isize,
                });
            }
        }
        EVENT_OBJECT_REORDER => {
            // Top-level z-order changes may name the desktop's client object, not
            // the tile that moved. Re-read the actual stack, never classify this as HIDE.
            backend.send_event(BackendEvent::ZOrderChanged);
        }
        0x800B => {
            // EVENT_OBJECT_LOCATIONCHANGE
            let hwnd_isize = hwnd.0 as isize;
            if crate::window::source_placement_bound(hwnd_isize) {
                // The first park can arrive inside the echo period of our last
                // tile move. Recheck admission/ownership before that guard.
                backend.send_event(BackendEvent::WindowSizeReady { hwnd: hwnd_isize });
                return;
            }

            // Decorations also follow our own moves (interactive grabs and animation frames),
            // before the layout feedback guard. The layer never requests a layout itself.
            if let Some(decor) = crate::overlay::decor::global() {
                decor.moved(hwnd_isize);
            }

            // Fast-path: if wiri itself just moved this window, skip the layout handler.
            // This breaks SetWindowPos → LOCATIONCHANGE → apply_all ping-pong.
            if backend.is_self_applied_recent(hwnd_isize) {
                // An application can still change its size class in the same moment (focus a
                // window and press F11 at once): the echo says so when its class is not the
                // one wiri asked for.
                detect_size_class_change(&backend, hwnd, true);
                return;
            }

            // A window that became maximized or as big as its monitor (or stopped being) on
            // its own is reported at once: the throttle below drops events, and the one that
            // is dropped can be the last of the burst.
            detect_size_class_change(&backend, hwnd, false);

            // A window may be shown at zero size and set its first usable bounds later,
            // without another SHOW or NAMECHANGE. The resize throttle must not drop that edge.
            let size_ready = take_first_usable_size(hwnd);

            // Throttle: skip if we processed a location change for this
            // window in the last 200ms. These fire 100s of times per second
            // during window movement and cause massive lag.
            let should_process = {
                let mut last = LAST_LOCATION.lock();
                let now = std::time::Instant::now();
                let prev = last.get(&hwnd_isize);
                let process = prev.map_or(true, |(t, _)| now.duration_since(*t).as_millis() > 200);
                if process {
                    // We'll update the stored rect after we get the new bounds below;
                    // for now just stamp the time with a placeholder rect that we'll
                    // overwrite immediately after the bounds refresh.
                    let placeholder = prev.map(|(_, r)| *r).unwrap_or(UtilRect::new(0, 0, 0, 0));
                    last.insert(hwnd_isize, (now, placeholder));
                    // Periodic prune: drop stale entries when map grows large (Bug #6)
                    if last.len() > 1024 {
                        let cutoff = now - std::time::Duration::from_secs(60);
                        last.retain(|_, (t, _)| *t > cutoff);
                    }
                }
                process
            };
            if should_process {
                if let Some(mut info) = backend.get_window(hwnd_isize) {
                    // Capture previous rect before refresh so we can compare.
                    let prev_rect = {
                        let last = LAST_LOCATION.lock();
                        last.get(&hwnd_isize).map(|(_, r)| *r)
                    };
                    info.refresh_bounds();
                    let new_rect = info.bounds;
                    // Store the updated rect for future comparisons.
                    {
                        let mut last = LAST_LOCATION.lock();
                        if let Some(entry) = last.get_mut(&hwnd_isize) {
                            entry.1 = new_rect;
                        }
                    }
                    // Determine what changed and emit the right event(s).
                    let size_changed = prev_rect.map_or(true, |pr| {
                        pr.size.w != new_rect.size.w || pr.size.h != new_rect.size.h
                    });
                    let loc_changed = prev_rect.map_or(true, |pr| {
                        pr.loc.x != new_rect.loc.x || pr.loc.y != new_rect.loc.y
                    });
                    if size_changed {
                        // Size change is layout-relevant; emit WindowResized (subsumes move).
                        backend.send_event(BackendEvent::WindowResized {
                            hwnd: hwnd_isize,
                            rect: new_rect,
                        });
                    } else if loc_changed {
                        backend.send_event(BackendEvent::WindowMoved {
                            hwnd: hwnd_isize,
                            rect: new_rect,
                        });
                    }
                    backend.update_window(hwnd_isize, info);
                }
            }
            if size_ready {
                backend.send_event(BackendEvent::WindowSizeReady { hwnd: hwnd_isize });
            }
        }
        0x800C => {
            // EVENT_OBJECT_NAMECHANGE
            // Refresh the cached WindowInfo's title (and class/bounds for
            // good measure — apps occasionally update class via SetClassLongPtr
            // mid-life). Then emit BOTH WindowTitleChanged (for listeners) and
            // WindowShown (to retry classification): a window whose title was
            // empty at CREATE time is rejected by should_tile_window, and
            // NAMECHANGE is the signal that the title is now real.
            let hwnd_isize = hwnd.0 as isize;
            if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(hwnd).as_bool() } {
                let info = WindowInfo::new(hwnd);
                track_waiting_for_size(&info);
                backend.update_window(hwnd_isize, info);
                backend.send_event(BackendEvent::WindowTitleChanged { hwnd: hwnd_isize });
                backend.send_event(BackendEvent::WindowShown { hwnd: hwnd_isize });
            }
        }
        _ => {}
    }
}

use crate::utils::Rect as UtilRect;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// Visible windows last observed before they had a usable native rectangle.
static WAITING_FOR_SIZE: LazyLock<Mutex<HashSet<isize>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn track_waiting_for_size(info: &WindowInfo) {
    let mut waiting = WAITING_FOR_SIZE.lock();
    if info.is_visible && !crate::window::has_tileable_area(info.bounds.size.w, info.bounds.size.h)
    {
        waiting.insert(info.hwnd);
    } else {
        waiting.remove(&info.hwnd);
    }
}

fn take_first_usable_size(hwnd: HWND) -> bool {
    let id = hwnd.0 as isize;
    let mut waiting = WAITING_FOR_SIZE.lock();
    waiting.contains(&id)
        && crate::window::get_window_bounds(hwnd)
            .is_some_and(|bounds| crate::window::has_tileable_area(bounds.size.w, bounds.size.h))
        && waiting.remove(&id)
}

/// Per-window location throttle state: (last_processed_time, last_known_rect)
static LAST_LOCATION: LazyLock<Mutex<HashMap<isize, (std::time::Instant, UtilRect)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// What the size of a window amounts to for the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SizeClass {
    /// The window has the native maximized state (title bar button, double click).
    zoomed: bool,
    /// The window is as big as the monitor it is on (a video player, F11 in a browser).
    covers_monitor: bool,
}

/// The size class last seen of each window the engine tracks.
static SIZE_CLASS: LazyLock<Mutex<HashMap<isize, SizeClass>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The frame wiri last asked each window to take (see `place_window_frame`).  An echo of wiri's
/// own move is told apart by it from an application that changed its size in the same moment.
static OWN_FRAME: LazyLock<Mutex<HashMap<isize, UtilRect>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remember the frame wiri asks `hwnd` to take; called before the move is made.
pub(crate) fn note_own_frame(hwnd: isize, frame: UtilRect) {
    OWN_FRAME.lock().insert(hwnd, frame);
}

/// True when the frame rectangle `frame` (with its invisible borders) reaches every edge of
/// `monitor`: what wiri asks for when it makes a window fullscreen or fills a monitor whose
/// taskbar hides itself.
fn frame_contains_monitor(frame: UtilRect, monitor: UtilRect) -> bool {
    frame.loc.x <= monitor.loc.x + COVER_TOLERANCE_PX
        && frame.loc.y <= monitor.loc.y + COVER_TOLERANCE_PX
        && frame.right() >= monitor.right() - COVER_TOLERANCE_PX
        && frame.bottom() >= monitor.bottom() - COVER_TOLERANCE_PX
}

/// An echo of wiri's own move whose size class is not the one wiri asked for: the application
/// went fullscreen or maximized itself in the same moment.  wiri never maximizes natively.
fn application_changed_size_class(now: SizeClass, own_frame_covers: bool) -> bool {
    now.zoomed || now.covers_monitor != own_frame_covers
}

/// How far (in pixels) the edges of a window may be from the edges of its monitor for the window
/// to count as covering it: the frames of some applications are a pixel off.
const COVER_TOLERANCE_PX: i32 = 3;

/// True when the visible frame `frame` is the size and place of `monitor` (within a few pixels).
/// A window that is bigger than its monitor, or only most of it, does not cover it.
pub fn covers_monitor(frame: UtilRect, monitor: UtilRect) -> bool {
    let near = |a: i32, b: i32| (a - b).abs() <= COVER_TOLERANCE_PX;
    near(frame.loc.x, monitor.loc.x)
        && near(frame.loc.y, monitor.loc.y)
        && near(frame.right(), monitor.right())
        && near(frame.bottom(), monitor.bottom())
}

/// Look at a window the engine tracks after a location change and send
/// `BackendEvent::WindowSizeClassChanged` when its size class differs from the one seen last.
/// A window seen for the first time that is nothing special sends nothing.
///
/// `own_echo`: the change follows a move wiri just made.  The class wiri asked for is then
/// learned without a report (the cache stays true to the window, so a fullscreen wiri made is
/// known as covering its monitor); a class it did not ask for is reported as usual.
fn detect_size_class_change(backend: &BackendHandle, hwnd: HWND, own_echo: bool) {
    let hwnd_isize = hwnd.0 as isize;
    let Some(info) = backend.get_window(hwnd_isize) else {
        return; // not a window wiri tracks
    };
    let zoomed = unsafe { windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd).as_bool() };
    let monitor = backend
        .monitor_for_window(hwnd_isize)
        .and_then(|id| backend.get_monitor(id))
        .map(|monitor| monitor.bounds);
    let covers = match (info.get_dwm_bounds(), monitor) {
        (Some(frame), Some(bounds)) => covers_monitor(frame, bounds),
        _ => false,
    };
    let own_frame_covers = if own_echo {
        match (OWN_FRAME.lock().get(&hwnd_isize).copied(), monitor) {
            (Some(frame), Some(bounds)) => Some(frame_contains_monitor(frame, bounds)),
            // Nothing to compare the echo with: leave it alone, as before.
            _ => return,
        }
    } else {
        None
    };
    let changed = {
        let mut seen = SIZE_CLASS.lock();
        // Windows may temporarily size a tiled app to the entire display while the
        // shell is repositioning windows. Keep the prior coverage through that burst.
        let covers = if backend.display_change_deadline().is_some() {
            seen.get(&hwnd_isize)
                .is_some_and(|prior| prior.covers_monitor)
        } else {
            covers
        };
        let now = SizeClass {
            zoomed,
            covers_monitor: covers,
        };
        if own_frame_covers.is_some_and(|own| !application_changed_size_class(now, own)) {
            seen.insert(hwnd_isize, now);
            return;
        }
        let previous = seen.insert(hwnd_isize, now);
        let changed = match previous {
            Some(previous) => previous != now,
            None => zoomed || covers,
        };
        changed.then_some(now)
    };
    if let Some(now) = changed {
        backend.send_event(BackendEvent::WindowSizeClassChanged {
            hwnd: hwnd_isize,
            zoomed: now.zoomed,
            covers_monitor: now.covers_monitor,
        });
    }
}

/// HWNDs currently in the urgent/flashing state. Populated by the
/// EVENT_SYSTEM_ALERT WinEvent callback, cleared on EVENT_SYSTEM_FOREGROUND
/// and EVENT_OBJECT_DESTROY. Consulted by `urgent_hwnds()` and the
/// `crate::window::is_window_flashing` helper.
static URGENT_WINDOWS: LazyLock<Mutex<HashSet<isize>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// An actual shell flash notification. Kept separate from generic state changes.
pub(crate) fn attention_requested(hwnd: isize) {
    let backend = BACKEND_STORAGE.lock().clone();
    let Some(backend) = backend else {
        return;
    };
    if backend.get_window(hwnd).is_some() && URGENT_WINDOWS.lock().insert(hwnd) {
        backend.send_event(BackendEvent::WindowUrgent { hwnd, urgent: true });
    }
}

/// Return true if `hwnd` is currently in the urgent/flashing state. Cheap to
/// call — just a HashSet lookup behind a Mutex.
pub fn is_urgent_hwnd(hwnd: isize) -> bool {
    URGENT_WINDOWS.lock().contains(&hwnd)
}

/// Resolve a queued attention event against foreground state. A late shell
/// flash can arrive after foreground clearing; rejecting it must also clear the
/// native registry, or the next background flash is deduplicated and lost.
pub(crate) fn resolve_attention(hwnd: isize, foreground: bool) -> bool {
    pending_attention(&mut URGENT_WINDOWS.lock(), hwnd, foreground)
}

fn pending_attention(urgent: &mut HashSet<isize>, hwnd: isize, foreground: bool) -> bool {
    if foreground {
        urgent.remove(&hwnd);
        false
    } else {
        urgent.contains(&hwnd)
    }
}

/// Returns a snapshot of all HWNDs currently flagged as urgent.
pub fn urgent_hwnds() -> Vec<isize> {
    URGENT_WINDOWS.lock().iter().copied().collect()
}

/// Set or reset a window's urgent flag in the same registry used by WinEvents.
/// This only changes bookkeeping; it does not flash or focus the window.
pub fn set_urgent(hwnd: isize, urgent: bool) {
    let mut windows = URGENT_WINDOWS.lock();
    if urgent {
        windows.insert(hwnd);
    } else {
        windows.remove(&hwnd);
    }
}

/// Manually clear the urgent flag for a window (e.g. when the engine
/// programmatically focuses it without a WinEvent firing).
pub fn clear_urgent(hwnd: isize) {
    set_urgent(hwnd, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_echo_of_wiris_own_move_reports_only_a_size_class_wiri_did_not_ask_for() {
        let monitor = UtilRect::new(0, 0, 1024, 768);
        let tile = UtilRect::new(7, 7, 520, 706);
        let plain = SizeClass {
            zoomed: false,
            covers_monitor: false,
        };
        let covering = SizeClass {
            zoomed: false,
            covers_monitor: true,
        };
        // wiri moved a tile and the window is a tile: its own doing.
        assert!(!application_changed_size_class(
            plain,
            frame_contains_monitor(tile, monitor)
        ));
        // wiri moved a tile but the window covers the monitor: the application went
        // fullscreen in the same moment (focus a window, press F11 at once). This echo used
        // to be dropped, and the next layout put the window back on its tile.
        assert!(application_changed_size_class(
            covering,
            frame_contains_monitor(tile, monitor)
        ));
        // wiri made it fullscreen: covering is its own doing.
        assert!(!application_changed_size_class(
            covering,
            frame_contains_monitor(monitor, monitor)
        ));
        // wiri moved a fullscreen window with its slot, half off the monitor.
        let slot = UtilRect::new(-510, 0, 1024, 768);
        assert!(!application_changed_size_class(
            plain,
            frame_contains_monitor(slot, monitor)
        ));
        // A native maximize is never wiri's doing.
        let zoomed = SizeClass {
            zoomed: true,
            covers_monitor: false,
        };
        assert!(application_changed_size_class(zoomed, false));
    }

    #[test]
    fn a_frame_with_its_invisible_borders_still_contains_the_monitor() {
        let monitor = UtilRect::new(0, 0, 1024, 768);
        // Filling a monitor whose taskbar hides itself: the work area is the monitor, and the
        // frame wiri asks for adds the invisible borders.
        assert!(frame_contains_monitor(
            UtilRect::new(-7, 0, 1038, 775),
            monitor
        ));
        assert!(!frame_contains_monitor(
            UtilRect::new(0, 0, 1024, 728),
            monitor
        ));
    }

    #[test]
    fn set_urgent_updates_the_shared_registry() {
        let hwnd = -73_900_001;
        clear_urgent(hwnd);
        assert!(!is_urgent_hwnd(hwnd));
        set_urgent(hwnd, true);
        set_urgent(hwnd, true);
        assert!(is_urgent_hwnd(hwnd));
        assert!(urgent_hwnds().contains(&hwnd));
        set_urgent(hwnd, false);
        assert!(!is_urgent_hwnd(hwnd));
        assert!(!urgent_hwnds().contains(&hwnd));
        set_urgent(hwnd, true);
        clear_urgent(hwnd);
        assert!(!is_urgent_hwnd(hwnd));
    }
}

#[cfg(test)]
mod attention_tests {
    use super::*;

    #[test]
    fn late_foreground_flash_does_not_swallow_the_next_background_request() {
        let mut urgent = HashSet::from([7, 9]);
        assert!(!pending_attention(&mut urgent, 7, true));
        assert!(!urgent.contains(&7));
        assert!(urgent.contains(&9));
        // The next shell flash must produce a fresh insertion / engine event.
        assert!(urgent.insert(7));
        assert!(pending_attention(&mut urgent, 7, false));
        assert!(urgent.contains(&7));
        assert!(!pending_attention(&mut urgent, 8, false));
    }
}

lazy_static::lazy_static! {
    static ref BACKEND_STORAGE: Mutex<Option<BackendHandle>> = Mutex::new(None);
}

pub fn set_backend(backend: BackendHandle) {
    *BACKEND_STORAGE.lock() = Some(backend);
}

pub fn clear_backend() {
    *BACKEND_STORAGE.lock() = None;
}

/// Record the display change before any subsequent window rectangles are interpreted.
pub fn notify_display_change() {
    if let Some(backend) = BACKEND_STORAGE.lock().as_ref() {
        backend.send_event(BackendEvent::DisplaysChanged);
    }
}
