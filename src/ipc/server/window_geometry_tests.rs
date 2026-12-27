use super::{IpcEvent, IpcMessage, IpcServer};
use crate::backend::{BackendHandle, WindowInfo};
use crate::utils::Rect;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, SWP_NOMOVE, SWP_NOSIZE, WINDOWPOS, WINDOW_EX_STYLE,
    WM_NCDESTROY, WM_WINDOWPOSCHANGING, WS_POPUP,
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
        crate::backend::forget_shadow_margins(self.id());
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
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
