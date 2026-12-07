//! What a starting wiri does about the one already serving its pipe.
//!
//! Starting wiri again is what a person does when it stopped answering, and the UI watchdog
//! (`crate::input::ui_watchdog`) does the same when the UI thread hangs.  A wiri already on
//! the pipe is replaced only when it is provably hung: the pipe's server process is a
//! `wiri.exe` other than this one, Windows reports its UI thread hung, and it does not answer a
//! no-op message for a few seconds.  A wiri that answers is never touched, and the new one
//! exits as before.

use std::time::{Duration, Instant};

use tracing::{info, warn};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};

/// How long a hung-looking wiri gets to answer a no-op message before it is replaced.
const ANSWER_TIMEOUT_MS: u32 = 3000;

/// What the probe found out about the process serving the pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Probe {
    pub server_pid: Option<u32>,
    pub own_pid: u32,
    pub image_is_wiri: bool,
    pub ui_window_found: bool,
    pub ui_hung: bool,
    pub ui_answers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// End this process and take its place.
    Replace(u32),
    /// Leave it running; the reason is logged.
    Keep(&'static str),
}

pub(crate) fn verdict(probe: &Probe) -> Verdict {
    let Some(pid) = probe.server_pid else {
        return Verdict::Keep("could not tell which process serves the pipe");
    };
    if pid == probe.own_pid {
        return Verdict::Keep("the pipe is served by this process");
    }
    if !probe.image_is_wiri {
        return Verdict::Keep("the pipe is served by a program that is not wiri");
    }
    if !probe.ui_window_found {
        return Verdict::Keep("the running wiri has no UI window to check");
    }
    if !probe.ui_hung || probe.ui_answers {
        return Verdict::Keep("the running wiri is responding");
    }
    Verdict::Replace(pid)
}

/// Replace the wiri serving `pipe` when it is hung.  True when it was ended and the pipe is
/// free, so this process may start; false when the running wiri stays.
pub fn replace_if_hung(pipe: &str) -> bool {
    match verdict(&probe(pipe)) {
        Verdict::Keep(why) => {
            info!("Not replacing the running wiri: {why}");
            false
        }
        Verdict::Replace(pid) => {
            warn!(
                "The running wiri (pid {pid}) is hung and does not answer: ending it and \
                 starting in its place"
            );
            if !terminate_wiri(pid) {
                return false;
            }
            let free = wait_until(Duration::from_secs(3), || !super::pipe_has_listener(pipe));
            if !free {
                warn!("The pipe {pipe} is still served after the hung wiri ended");
            }
            free
        }
    }
}

fn probe(pipe: &str) -> Probe {
    let mut probe = Probe {
        server_pid: pipe_server_pid(pipe),
        own_pid: std::process::id(),
        image_is_wiri: false,
        ui_window_found: false,
        ui_hung: false,
        ui_answers: true,
    };
    let Some(pid) = probe.server_pid else {
        return probe;
    };
    probe.image_is_wiri = process_handle(pid, false).is_some_and(|h| h.is_wiri());
    if let Some(hwnd) = ui_window_of(pid) {
        probe.ui_window_found = true;
        probe.ui_hung =
            unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(hwnd).as_bool() };
        // Ask only a window that already looks hung; a healthy one is not disturbed.
        if probe.ui_hung {
            probe.ui_answers = answers(hwnd);
        }
    }
    probe
}

/// The process that serves the pipe, found by connecting to it as a client and closing again.
fn pipe_server_pid(pipe: &str) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    const ERROR_PIPE_BUSY: i32 = 231;
    for _ in 0..3 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe)
        {
            Ok(file) => {
                let mut pid = 0u32;
                let ok =
                    unsafe { GetNamedPipeServerProcessId(HANDLE(file.as_raw_handle()), &mut pid) };
                return (ok.is_ok() && pid != 0).then_some(pid);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => return None,
        }
    }
    None
}

/// The top-level hotkey window (`WiriHotkeyWnd`) of the UI thread of process `pid`.
fn ui_window_of(pid: u32) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    let mut after = HWND::default();
    loop {
        let hwnd =
            unsafe { FindWindowExW(HWND::default(), after, w!("WiriHotkeyWnd"), None) }.ok()?;
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        if owner == pid {
            return Some(hwnd);
        }
        after = hwnd;
    }
}

/// Whether the window's thread answers a no-op message within [`ANSWER_TIMEOUT_MS`].
fn answers(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_NULL,
    };
    let mut result = 0usize;
    let answered = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_BLOCK | SMTO_ABORTIFHUNG,
            ANSWER_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    answered.0 != 0
}

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl Process {
    /// Whether the executable's file name is `wiri.exe`.
    fn is_wiri(&self) -> bool {
        use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_FORMAT};
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(
                self.0,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
        };
        if ok.is_err() {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        std::path::Path::new(&path)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("wiri.exe"))
    }
}

fn process_handle(pid: u32, terminate: bool) -> Option<Process> {
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    let mut access = PROCESS_QUERY_LIMITED_INFORMATION;
    if terminate {
        access |= PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
    }
    unsafe { OpenProcess(access, false, pid) }.ok().map(Process)
}

/// End process `pid` if it is still a `wiri.exe` (checked again on the handle that ends it),
/// and wait for it to be gone.
fn terminate_wiri(pid: u32) -> bool {
    use windows::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
    let Some(process) = process_handle(pid, true) else {
        warn!("Cannot open the hung wiri (pid {pid}) to end it");
        return false;
    };
    if !process.is_wiri() {
        warn!("Process {pid} is no longer wiri; leaving it alone");
        return false;
    }
    if let Err(e) = unsafe { TerminateProcess(process.0, 1) } {
        warn!("Could not end the hung wiri (pid {pid}): {e}");
        return false;
    }
    let gone = unsafe { WaitForSingleObject(process.0, 5000) } == WAIT_OBJECT_0;
    if !gone {
        warn!("The hung wiri (pid {pid}) did not exit within 5 s");
    }
    gone
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hung() -> Probe {
        Probe {
            server_pid: Some(42),
            own_pid: 7,
            image_is_wiri: true,
            ui_window_found: true,
            ui_hung: true,
            ui_answers: false,
        }
    }

    #[test]
    fn a_hung_wiri_that_does_not_answer_is_replaced() {
        assert_eq!(verdict(&hung()), Verdict::Replace(42));
    }

    #[test]
    fn a_wiri_that_answers_or_merely_looks_hung_is_kept() {
        let responding = Probe {
            ui_hung: false,
            ui_answers: true,
            ..hung()
        };
        assert!(matches!(verdict(&responding), Verdict::Keep(_)));
        // IsHungAppWindow said hung, but the window answered the no-op message after all.
        let slow = Probe {
            ui_answers: true,
            ..hung()
        };
        assert!(matches!(verdict(&slow), Verdict::Keep(_)));
    }

    #[test]
    fn only_another_wiri_with_a_ui_window_is_ever_ended() {
        for probe in [
            Probe {
                server_pid: None,
                ..hung()
            },
            Probe {
                server_pid: Some(7),
                ..hung()
            },
            Probe {
                image_is_wiri: false,
                ..hung()
            },
            Probe {
                ui_window_found: false,
                ..hung()
            },
        ] {
            assert!(
                matches!(verdict(&probe), Verdict::Keep(_)),
                "{probe:?} must not be replaced"
            );
        }
    }
}
