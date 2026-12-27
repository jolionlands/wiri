use super::{IpcEvent, IpcMessage, IpcServer};
use crate::backend::{BackendHandle, WindowInfo};
use crate::utils::Rect;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, SET_WINDOW_POS_FLAGS, SWP_NOMOVE, SWP_NOSIZE, WINDOWPOS,
    WINDOW_EX_STYLE, WM_NCDESTROY, WM_WINDOWPOSCHANGING, WS_POPUP,
};

// Hidden, borderless and owned by the test thread. No input, activation or
// compositor is needed to compare the native frame with IPC and its events.
struct Target {
    hwnd: HWND,
    server: IpcServer,
}

impl Target {
    fn new() -> Self {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                40,
                80,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let mut server = IpcServer::new();
        server.set_backend(BackendHandle::default_for_test());
        Self { hwnd, server }
    }

    fn id(&self) -> isize {
        self.hwnd.0 as isize
    }

    fn bounds(&self) -> Rect {
        crate::window::get_window_bounds(self.hwnd).unwrap()
    }

    // Start at the exact point at which a busy UI thread missed the initial
    // readback. The hidden window's real frame is its eventual, clamped reply.
    fn queue(&self, target: Rect, preserve: SET_WINDOW_POS_FLAGS) {
        let backend = self.server.backend.as_ref().unwrap();
        backend.add_window(self.id(), WindowInfo::new(self.hwnd));
        self.server
            .record_placement(backend, self.id(), target, None, preserve);
        assert_eq!(backend.get_window(self.id()).unwrap().bounds, target);
        assert_eq!(self.server.queued_placements.lock().len(), 1);
    }

    fn request(&self, message: IpcMessage) -> Rect {
        // Simulate an enumeration replacing visible bounds with outer bounds.
        let backend = self.server.backend.as_ref().unwrap();
        let mut info = WindowInfo::new(self.hwnd);
        info.bounds.loc.x -= 7;
        info.bounds.size.w += 14;
        info.bounds.size.h += 7;
        backend.update_window(self.id(), info);
        let reply = self.server.process_message(message);
        assert_eq!(reply["success"], true, "{reply}");
        let actual = self.bounds();
        assert_eq!(backend.get_window(self.id()).unwrap().bounds, actual);
        actual
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if self.hwnd == HWND::default() {
            return;
        }
        crate::backend::forget_shadow_margins(self.id());
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

#[test]
fn late_minimum_size_corrects_the_queued_event_once() {
    let target = Target::new();
    let mut events = target.server.subscribe();
    let actual = target.bounds();
    let requested = Rect::new(actual.loc.x, actual.loc.y, 10, 20);
    target.queue(requested, SWP_NOMOVE);
    assert!(matches!(
        events.try_recv().unwrap(),
        IpcEvent::WindowResized {
            width: 10,
            height: 20,
            ..
        }
    ));

    target.server.confirm_placements(Instant::now());
    let backend = target.server.backend.as_ref().unwrap();
    assert_eq!(backend.get_window(target.id()).unwrap().bounds, actual);
    assert!(matches!(events.try_recv().unwrap(),
        IpcEvent::WindowResized { window_hwnd, width, height }
            if window_hwnd == target.id() && (width, height) == (actual.size.w, actual.size.h)));
    assert!(target.server.queued_placements.lock().is_empty());
    target.server.confirm_placements(Instant::now());
    assert!(events.try_recv().is_err());
}

#[test]
fn pending_placement_keeps_its_native_echo_suppressed() {
    let target = Target::new();
    let id = target.id();
    let server = &target.server;
    let backend = server.backend.as_ref().unwrap();
    target.queue(Rect::new(40, 80, 10, 20), SWP_NOMOVE);
    let mut events = server.subscribe();
    // The thread owning the hidden window waits for this worker without
    // pumping messages. It cannot answer the worker's WM_NULL probe yet.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            server.confirm_placements(Instant::now());
            assert!(backend.is_self_applied_recent(id));
        });
    });
    assert!(server.queued_placements.lock().contains_key(&id));
    assert!(events.try_recv().is_err());
    server.confirm_placements(Instant::now());
    assert!(matches!(
        events.try_recv().unwrap(),
        IpcEvent::WindowResized { .. }
    ));
    assert!(server.queued_placements.lock().is_empty());
}

#[test]
fn late_position_is_corrected_without_subscribers() {
    let target = Target::new();
    let actual = target.bounds();
    target.queue(
        Rect::new(actual.loc.x + 1, actual.loc.y, actual.size.w, actual.size.h),
        SWP_NOSIZE,
    );
    target.server.confirm_placements(Instant::now());
    let backend = target.server.backend.as_ref().unwrap();
    assert_eq!(backend.get_window(target.id()).unwrap().bounds, actual);
    assert!(target.server.queued_placements.lock().is_empty());
}

#[test]
fn newer_placement_cancels_a_pending_correction() {
    let target = Target::new();
    target.queue(Rect::new(40, 80, 10, 20), SWP_NOMOVE);
    let moved = target.request(IpcMessage::WindowMove {
        window_hwnd: target.id(),
        x: 120,
        y: 96,
    });
    assert!(target.server.queued_placements.lock().is_empty());
    let mut events = target.server.subscribe();
    target.server.confirm_placements(Instant::now());
    assert!(events.try_recv().is_err());
    assert_eq!(target.bounds(), moved);
}

#[test]
fn expired_or_already_matched_placements_send_no_correction() {
    let target = Target::new();
    target.queue(target.bounds(), SWP_NOMOVE);
    let mut events = target.server.subscribe();
    target.server.confirm_placements(Instant::now());
    assert!(target.server.queued_placements.lock().is_empty());
    assert!(events.try_recv().is_err());

    target.queue(Rect::new(40, 80, 10, 20), SWP_NOMOVE);
    let _ = events.try_recv().unwrap();
    target
        .server
        .confirm_placements(Instant::now() + Duration::from_secs(6));
    assert!(target.server.queued_placements.lock().is_empty());
    assert!(events.try_recv().is_err());
}

#[test]
fn destroyed_target_is_not_reinserted_by_a_late_readback() {
    let mut target = Target::new();
    target.queue(Rect::new(40, 80, 10, 20), SWP_NOMOVE);
    let id = target.id();
    let backend = target.server.backend.as_ref().unwrap();
    backend.remove_window(id);
    unsafe { DestroyWindow(std::mem::take(&mut target.hwnd)).unwrap() };
    let mut events = target.server.subscribe();
    target.server.confirm_placements(Instant::now());
    assert!(backend.get_window(id).is_none());
    assert!(target.server.queued_placements.lock().is_empty());
    assert!(events.try_recv().is_err());
}

#[test]
fn move_preserves_size_and_resize_preserves_position_after_cache_refresh() {
    let target = Target::new();
    let window_hwnd = target.id();
    let mut events = target.server.subscribe();
    for _ in 0..2 {
        let before = target.bounds();
        let moved = target.request(IpcMessage::WindowMove {
            window_hwnd,
            x: 120,
            y: 96,
        });
        assert_eq!(moved, Rect::new(120, 96, before.size.w, before.size.h));
        assert!(matches!(events.try_recv().unwrap(),
            IpcEvent::WindowMoved { window_hwnd: id, x, y, width, height }
                if id == window_hwnd && Rect::new(x, y, width, height) == moved
        ));
        let resized = target.request(IpcMessage::WindowResize {
            window_hwnd,
            width: 640,
            height: 400,
        });
        assert_eq!(resized, Rect::new(120, 96, 640, 400));
        assert!(matches!(events.try_recv().unwrap(),
            IpcEvent::WindowResized { window_hwnd: id, width: 640, height: 400 } if id == window_hwnd
        ));
    }
}

// Emulate an app enforcing minimum dimensions and snapping its position.
// A move must bypass sizing, even when the original window is smaller than
// the new minimum. A resize must bypass the position adjustment.
unsafe extern "system" fn constrain(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_WINDOWPOSCHANGING {
        let pos = &mut *(lp.0 as *mut WINDOWPOS);
        if pos.flags.0 & SWP_NOSIZE.0 == 0 {
            pos.cx = pos.cx.max(560);
            pos.cy = pos.cy.max(360);
        }
        if pos.flags.0 & SWP_NOMOVE.0 == 0 {
            pos.x += 8;
        }
    } else if msg == WM_NCDESTROY {
        let _ = RemoveWindowSubclass(hwnd, Some(constrain), id);
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

#[test]
fn constrained_window_reports_its_applied_position_and_size() {
    let target = Target::new();
    let window_hwnd = target.id();
    let mut events = target.server.subscribe();
    unsafe {
        SetWindowSubclass(target.hwnd, Some(constrain), 1, 0)
            .ok()
            .unwrap()
    };
    let moved = target.request(IpcMessage::WindowMove {
        window_hwnd,
        x: 120,
        y: 96,
    });
    assert_eq!(moved, Rect::new(128, 96, 480, 320));
    assert!(matches!(
        events.try_recv().unwrap(),
        IpcEvent::WindowMoved {
            x: 128,
            y: 96,
            width: 480,
            height: 320,
            ..
        }
    ));
    let resized = target.request(IpcMessage::WindowResize {
        window_hwnd,
        width: 80,
        height: 40,
    });
    assert_eq!(resized, Rect::new(128, 96, 560, 360));
    assert!(matches!(
        events.try_recv().unwrap(),
        IpcEvent::WindowResized {
            width: 560,
            height: 360,
            ..
        }
    ));
}
