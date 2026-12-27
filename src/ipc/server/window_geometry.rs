use super::{IpcEvent, IpcServer, Rect, WindowId};
use crate::backend::{self, BackendHandle};
use crate::ipc::instance::window_answers;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::{
    SET_WINDOW_POS_FLAGS, SWP_NOMOVE, SWP_NOSIZE, WS_MINIMIZE,
};

pub(super) type QueuedPlacements = Mutex<HashMap<isize, QueuedPlacement>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct QueuedPlacement {
    owner: (u32, u32),
    target: Rect,
    expires: Instant,
}

fn owner(backend: &BackendHandle, hwnd: isize) -> Option<(u32, u32)> {
    let context = backend.native_bounds_context(hwnd)?;
    // A minimized frame can be parked far offscreen. Never remember it as
    // the restored position.
    (context.style & WS_MINIMIZE.0 as isize == 0).then_some((context.process_id, context.thread_id))
}

impl IpcServer {
    pub(super) fn apply_ipc_window_rect(
        &self,
        hwnd: isize,
        before: Rect,
        requested: Rect,
        preserve: SET_WINDOW_POS_FLAGS,
    ) -> Result<(), String> {
        let Some(backend) = &self.backend else {
            return Err("backend not initialized".to_string());
        };
        backend
            .set_window_position(hwnd, requested, backend::default_flags() | preserve)
            .map_err(|e| format!("SetWindowPos failed for {hwnd}: {e}"))?;
        let observed = placed_window_bounds(hwnd, before, requested)?;
        self.record_placement(backend, hwnd, requested, observed, preserve);
        Ok(())
    }

    pub(super) fn record_placement(
        &self,
        backend: &BackendHandle,
        hwnd: isize,
        requested: Rect,
        observed: Option<Rect>,
        preserve: SET_WINDOW_POS_FLAGS,
    ) {
        let rect = observed.unwrap_or(requested);
        let waiting = match observed {
            Some(_) => None,
            None => owner(backend, hwnd),
        };

        // Commit the frame, pending work and event together. A newer command
        // cancels an earlier observation, even when it targets the same HWND.
        let mut engine = self.engine.as_ref().map(|e| e.write());
        let mut pending = self.queued_placements.lock();
        pending.remove(&hwnd);
        if let Some(owner) = waiting {
            pending.insert(
                hwnd,
                QueuedPlacement {
                    owner,
                    target: requested,
                    expires: Instant::now() + Duration::from_secs(5),
                },
            );
        }
        backend.update_cached_bounds(hwnd, rect);
        if let Some(eng) = engine.as_mut() {
            eng.update_window_bounds(WindowId::new(hwnd), rect);
        }
        self.publish_frame(hwnd, rect, preserve);
    }

    /// Only the latest unresolved request for each window needs a readback.
    /// Never repeat a placement. Probe the application outside both locks.
    pub(super) fn confirm_placements(&self, now: Instant) {
        let Some(backend) = &self.backend else { return };
        let waiting = self.queued_placements.lock().clone();
        for (hwnd, request) in waiting {
            let actual = if now >= request.expires
                || owner(backend, hwnd) != Some(request.owner)
                || crate::window::source_placement_bound(hwnd)
            {
                None
            } else if !window_answers(hwnd, 2) {
                // A late LOCATIONCHANGE still belongs to our original placement.
                // Keep the normal WinEvent echo suppression alive until this
                // worker can publish the result, without moving the window again.
                if self.queued_placements.lock().get(&hwnd) == Some(&request) {
                    backend.mark_self_applied(hwnd);
                }
                continue;
            } else {
                backend::visible_window_bounds(hwnd)
            };

            let mut engine = self.engine.as_ref().map(|e| e.write());
            let mut pending = self.queued_placements.lock();
            if pending.get(&hwnd) != Some(&request) {
                continue;
            }
            pending.remove(&hwnd);
            let Some(rect) = actual else { continue };
            if rect == request.target || owner(backend, hwnd) != Some(request.owner) {
                continue;
            }
            if let Some(eng) = engine.as_mut() {
                let id = WindowId::new(hwnd);
                let Some(info) = eng.tiled_windows().get(&id) else {
                    continue;
                };
                if info.process_id != request.owner.0
                    || info.bounds != request.target
                    || eng.is_minimized(id)
                {
                    continue;
                }
                eng.update_window_bounds(id, rect);
            }
            backend.update_cached_bounds(hwnd, rect);
            if rect.size != request.target.size {
                self.publish_frame(hwnd, rect, SWP_NOMOVE);
            }
            if rect.loc != request.target.loc {
                self.publish_frame(hwnd, rect, SWP_NOSIZE);
            }
            crate::ipc::notify_state_changed();
        }
    }

    fn publish_frame(&self, window_hwnd: isize, frame: Rect, preserve: SET_WINDOW_POS_FLAGS) {
        let width = frame.size.w;
        let height = frame.size.h;
        self.broadcast_event(if preserve == SWP_NOSIZE {
            IpcEvent::WindowMoved {
                window_hwnd,
                x: frame.loc.x,
                y: frame.loc.y,
                width,
                height,
            }
        } else {
            IpcEvent::WindowResized {
                window_hwnd,
                width,
                height,
            }
        });
    }
}

/// SetWindowPos may queue work on another UI thread. Allow roughly two
/// frames for DPI rounding and application size limits on the IPC worker.
/// None means the window is still busy. The state task will check again.
fn placed_window_bounds(
    hwnd: isize,
    before: Rect,
    requested: Rect,
) -> Result<Option<Rect>, String> {
    let observe = || {
        backend::visible_window_bounds(hwnd)
            .ok_or_else(|| format!("Window {hwnd} disappeared during placement"))
    };
    let start = Instant::now();
    loop {
        let actual = observe()?;
        if actual == requested || actual != before {
            return Ok(Some(actual));
        }
        if start.elapsed() >= Duration::from_millis(32) {
            // The app may also have clamped back to its original frame.
            return if window_answers(hwnd, 8) {
                observe().map(Some)
            } else {
                Ok(None)
            };
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
