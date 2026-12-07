//! Low-level mouse hook for interactive move/resize grabs.
//!
//! Uses `SetWindowsHookExW(WH_MOUSE_LL, ...)` to intercept all mouse input
//! globally. When a grab is active (user is dragging a window), the hook
//! consumes mouse events and dispatches them to the grab handler.
//!
//! WH_KEYBOARD_LL is the primary bind engine on the existing hotkey thread.
//! Only bound non-modifier keys are consumed, with RegisterHotKey as a fallback.

use parking_lot::Mutex;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED,
    MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_USER,
};

use crate::backend::BackendHandle;
use crate::input::grab::{ColumnReorderGrab, MoveGrab, ResizeGrab, COLUMN_REORDER_HIT_ZONE_PX};
use crate::layout::snap::{build_candidates, find_snap, SnapTarget};
use crate::layout::TilingEngine;
use crate::utils::{Point, Rect, WindowId};

// WM_ mouse messages
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MOUSEWHEEL: u32 = 0x020A;
/// A thread timer (`SetTimer` with a NULL window) is delivered as this message.
const WM_TIMER: u32 = 0x0113;

// WM_ keyboard messages used by the primary bind hook
const WM_KEYDOWN: u32 = 0x0100;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYUP: u32 = 0x0105;

const VK_ESCAPE: u32 = 0x1B;

// Key auto-repeat tracking for binds with `repeat=false`.  The keyboard hook sees every key
// down and up before the system turns a registered chord into WM_HOTKEY, so by the time
// the hotkey arrives these say whether this press was the key repeating.
const KEY_FLAG_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static KEY_IS_DOWN: [std::sync::atomic::AtomicBool; 256] = [KEY_FLAG_OFF; 256];
static KEY_PRESS_WAS_REPEAT: [std::sync::atomic::AtomicBool; 256] = [KEY_FLAG_OFF; 256];

/// Input that reaches an application ends a running window animation at once, so that no
/// invisible window lags behind it or catches input at an old place (see
/// `cancel_composited_transitions`).  A key release and the auto-repeat of a held key reach
/// nothing new (a held shortcut repeats into wiri): they used to end the animation too, so
/// letting go of Mod+2 a moment into the workspace slide made it jump to its end.
fn key_ends_animations(pressed: bool, was_down: bool) -> bool {
    pressed && !was_down
}

/// The pointer counterpart of [`key_ends_animations`]: buttons and the wheel end a running
/// animation, and so does a move while a button is held (a drag hovers drop targets and edge
/// zones, and a window an animation still holds would not follow the strip).  A bare move (a
/// nudge of the mouse during a slide) does not.
fn pointer_ends_animations(msg: u32, button_held: bool) -> bool {
    msg != WM_MOUSEMOVE || button_held
}

/// Any mouse button is down (left, right, middle, X1, X2).
fn any_mouse_button_held() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    [0x01, 0x02, 0x04, 0x05, 0x06]
        .iter()
        .any(|vk| unsafe { GetAsyncKeyState(*vk) } as u16 & 0x8000 != 0)
}

/// True when the last press of the key `vk` was auto-repeat: the key was already down.
/// False when the keyboard hook is not running (every press then counts as a first press).
pub fn last_press_was_repeat(vk: u32) -> bool {
    KEY_PRESS_WAS_REPEAT[(vk & 0xFF) as usize].load(std::sync::atomic::Ordering::Relaxed)
}

/// Global grab state — what kind of interactive operation is active
#[derive(Debug, Clone)]
pub enum GrabState {
    /// No grab active
    None,
    /// Moving a window by dragging
    Move(MoveGrab),
    /// Resizing a window by dragging an edge
    Resize(ResizeGrab),
    /// Dragging a column to reorder it (Ctrl+Alt+Left-click on the top strip
    /// of a tiled window).  On mouse-up the source and destination columns are
    /// swapped via `TilingEngine::swap_columns`.
    ColumnReorder(ColumnReorderGrab),
}

impl Default for GrabState {
    fn default() -> Self {
        Self::None
    }
}

impl GrabState {
    fn window_id(&self) -> Option<WindowId> {
        match self {
            Self::Move(g) => Some(g.window_id),
            Self::Resize(g) => Some(g.window_id),
            Self::ColumnReorder(g) => Some(g.window_id),
            Self::None => None,
        }
    }
}

/// Wrapper to make HHOOK Send-safe (it's just a pointer we pass to Win32 API)
#[derive(Clone, Copy)]
struct SendHook(HHOOK);
unsafe impl Send for SendHook {}

#[derive(Clone, Copy)]
struct HookThread {
    hook: SendHook,
    thread_id: u32,
}
unsafe impl Send for HookThread {}

const WM_STOP_HOOK_LOOP: u32 = WM_USER + 301;

/// Shared state accessible from the mouse hook callback
struct HookState {
    grab: GrabState,
    accepting_grabs: bool,
    /// Keep the token reachable through queued release/cancellation cleanup. A
    /// lifecycle event must still invalidate it after the button has gone up.
    pending_move: Option<MoveGrab>,
    engine: Option<Arc<parking_lot::RwLock<TilingEngine>>>,
    backend: Option<BackendHandle>,
}

impl HookState {
    fn can_begin_pointer_gesture(&self) -> bool {
        self.accepting_grabs && matches!(self.grab, GrabState::None) && self.pending_move.is_none()
    }

    fn try_begin_scroll(&self, modal_blocked: bool, begin: impl FnOnce() -> bool) -> bool {
        !modal_blocked && self.can_begin_pointer_gesture() && begin()
    }

    fn try_begin_grab(&mut self, grab: GrabState) -> bool {
        if !self.can_begin_pointer_gesture() {
            return false;
        }
        if let GrabState::Move(g) = &grab {
            if g.is_cancelled() {
                return false;
            }
            self.pending_move = Some(g.clone());
        }
        self.grab = grab;
        true
    }

    fn owns_move(&self, grab: &MoveGrab) -> bool {
        self.pending_move
            .as_ref()
            .is_some_and(|pending| pending.same_gesture(grab))
    }

    fn finish_move(&mut self, grab: &MoveGrab) {
        if self.owns_move(grab) {
            if matches!(&self.grab, GrabState::Move(g) if g.same_gesture(grab)) {
                self.grab = GrabState::None;
            }
            self.pending_move = None;
        }
    }

    fn grab_for_cancel(&self) -> GrabState {
        if matches!(self.grab, GrabState::None) {
            self.pending_move
                .clone()
                .map(GrabState::Move)
                .unwrap_or(GrabState::None)
        } else {
            self.grab.clone()
        }
    }

    fn take_cancelled_grab(&mut self, invalidate_source: bool) -> GrabState {
        let grab = self.grab_for_cancel();
        self.grab = GrabState::None;
        if let GrabState::Move(g) = &grab {
            if invalidate_source {
                g.invalidate_source();
            } else {
                g.cancel();
            }
        }
        grab
    }
}

static HOOK_STATE: LazyLock<Mutex<HookState>> = LazyLock::new(|| {
    Mutex::new(HookState {
        grab: GrabState::None,
        accepting_grabs: false,
        pending_move: None,
        engine: None,
        backend: None,
    })
});

static HOOK_HANDLE: LazyLock<Mutex<Option<HookThread>>> = LazyLock::new(|| Mutex::new(None));

// ---------------------------------------------------------------------------
// Keyboard hook — double-Alt detection
// ---------------------------------------------------------------------------

/// Handle for the installed `WH_KEYBOARD_LL` hook.
static KB_HOOK_HANDLE: LazyLock<Mutex<Option<HookThread>>> = LazyLock::new(|| Mutex::new(None));
static DOUBLE_ALT: Mutex<super::double_alt::DoubleAlt> =
    Mutex::new(super::double_alt::DoubleAlt::new());

/// Register a pick while both hook slots are held so shutdown cannot race the
/// availability check. The closure only installs the pick's small input state.
pub(crate) fn with_pick_hooks<T>(
    register: impl FnOnce(Arc<parking_lot::RwLock<TilingEngine>>) -> T,
) -> Result<T, String> {
    let mouse = HOOK_HANDLE.lock();
    let keyboard = KB_HOOK_HANDLE.lock();
    if mouse.is_none() || keyboard.is_none() {
        return Err("picking requires the mouse and keyboard input hooks".into());
    }
    let engine = HOOK_STATE
        .lock()
        .engine
        .clone()
        .ok_or_else(|| "pick input engine is unavailable".to_string())?;
    Ok(register(engine))
}

fn run_hook_message_loop(name: &str) {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 == 0 || ret.0 == -1 || msg.message == WM_STOP_HOOK_LOOP {
            break;
        }
        // niri `cursor { hide-after-inactive-ms }`: the one one-shot timer this thread owns.
        // `WM_TIMER` for a thread timer arrives with a NULL window; only wiri's own id counts.
        if msg.message == WM_TIMER && crate::input::cursor_hide::timer_fired(msg.wParam.0) {
            crate::input::cursor_hide::on_timer();
            continue;
        }
        // Another thread dropped the option while the timer was armed on this one.
        if msg.message == crate::input::cursor_hide::CANCEL_MESSAGE {
            crate::input::cursor_hide::cancel_timer_message(msg.wParam.0);
            continue;
        }
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe {
            DispatchMessageW(&msg);
        }
    }
    info!("Low-level {} hook message loop exited", name);
}

fn take_hook_for_thread(
    hook_slot: &LazyLock<Mutex<Option<HookThread>>>,
    thread_id: u32,
) -> Option<HookThread> {
    let mut guard = hook_slot.lock();
    if guard.as_ref().map(|h| h.thread_id) == Some(thread_id) {
        crate::ipc::pick::hooks_unavailable();
        // Snapshot cancellation before making the slot available to a restart.
        let cleanup = {
            let mut state = HOOK_STATE.lock();
            state.accepting_grabs = false;
            if matches!(state.grab_for_cancel(), GrabState::None) {
                None
            } else {
                Some(cancelled_grab_cleanup(&mut state, false))
            }
        };
        let hook = guard.take();
        drop(guard);
        if let Some(cleanup) = cleanup {
            cleanup();
        }
        hook
    } else {
        None
    }
}

/// Start the low-level mouse hook on a dedicated thread with a message pump.
/// Guard against double-install: if the hook is already active, logs a warning and returns.
pub fn start_mouse_hook(
    engine: Arc<parking_lot::RwLock<TilingEngine>>,
    backend: BackendHandle,
) -> Result<(), String> {
    // Double-install guard: prevent leaking the previous HHOOK (e.g. on config reload).
    if HOOK_HANDLE.lock().is_some() {
        warn!("mouse hook already installed; skipping duplicate SetWindowsHookExW");
        return Ok(());
    }

    {
        let mut state = HOOK_STATE.lock();
        state.engine = Some(engine);
        state.backend = Some(backend);
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("wiri-mouse-hook".to_string())
        .spawn(move || {
            let thread_id = unsafe { GetCurrentThreadId() };
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_MOUSE_LL,
                    Some(mouse_hook_callback),
                    windows::Win32::Foundation::HMODULE::default(),
                    0,
                )
            };

            match hook {
                Ok(h) => {
                    *HOOK_HANDLE.lock() = Some(HookThread {
                        hook: SendHook(h),
                        thread_id,
                    });
                    HOOK_STATE.lock().accepting_grabs = true;
                    info!("Low-level mouse hook installed");
                    let _ = ready_tx.send(Ok(()));
                    run_hook_message_loop("mouse");
                    if let Some(hook_thread) = take_hook_for_thread(&HOOK_HANDLE, thread_id) {
                        unsafe {
                            let _ = UnhookWindowsHookEx(hook_thread.hook.0);
                        }
                        info!("Low-level mouse hook removed");
                    }
                }
                Err(e) => {
                    let err = std::io::Error::last_os_error();
                    let _ = ready_tx.send(Err(format!(
                        "SetWindowsHookExW(WH_MOUSE_LL) failed: {:?} os_err={}",
                        e, err
                    )));
                }
            }
        })
        .map_err(|e| format!("failed to spawn mouse hook thread: {}", e))?;

    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|e| format!("mouse hook did not start: {}", e))?
}

/// Stop the low-level mouse hook
pub fn stop_mouse_hook() {
    super::scroll_emulation::cancel();
    HOOK_STATE.lock().accepting_grabs = false;
    cancel_grab_on_shutdown();
    if let Some(hook_thread) = HOOK_HANDLE.lock().take() {
        crate::ipc::pick::hooks_unavailable();
        unsafe {
            let _ = UnhookWindowsHookEx(hook_thread.hook.0);
            let _ = PostThreadMessageW(
                hook_thread.thread_id,
                WM_STOP_HOOK_LOOP,
                WPARAM(0),
                LPARAM(0),
            );
        }
        info!("Low-level mouse hook removed");
    }
}

// ---------------------------------------------------------------------------
// Keyboard hook — double-Alt detection
// ---------------------------------------------------------------------------

/// Install WH_KEYBOARD_LL on a thread of its own ("wiri-keys") that does nothing but pump
/// messages for it.  Windows calls a low-level hook only while the thread that installed it
/// pumps, holds every key typed anywhere until the hook answers, and passes the key on (or
/// removes the hook for good) when that takes too long.  On the UI thread, every action,
/// animation frame and tray menu held up the keyboard; here the callback only decides and
/// posts work to the UI thread (see `crate::input::dispatch`).
pub fn start_keyboard_hook() -> Result<(), String> {
    if KB_HOOK_HANDLE.lock().is_some() {
        return Ok(());
    }
    super::ui_watchdog::started();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("wiri-keys".to_string())
        .spawn(move || {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
            };
            let thread_id = unsafe { GetCurrentThreadId() };
            // It sleeps between keys; when a key comes it must answer before anything else.
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(keyboard_hook_callback),
                    windows::Win32::Foundation::HMODULE::default(),
                    0,
                )
            };
            match hook {
                Ok(h) => {
                    *KB_HOOK_HANDLE.lock() = Some(HookThread {
                        hook: SendHook(h),
                        thread_id,
                    });
                    info!("Low-level keyboard bind hook installed on its own thread");
                    let _ = ready_tx.send(Ok(()));
                    run_hook_message_loop("keyboard");
                    // The loop ended without `stop_keyboard_hook` (which takes the slot first).
                    let mut slot = KB_HOOK_HANDLE.lock();
                    if slot.as_ref().map(|h| h.thread_id) == Some(thread_id) {
                        let hook = slot.take();
                        drop(slot);
                        crate::ipc::pick::hooks_unavailable();
                        if let Some(hook) = hook {
                            let _ = unsafe { UnhookWindowsHookEx(hook.hook.0) };
                        }
                        info!("Low-level keyboard hook removed");
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(format!(
                        "SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"
                    )));
                }
            }
        })
        .map_err(|e| format!("failed to spawn keyboard hook thread: {e}"))?;
    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|e| format!("keyboard hook did not start: {e}"))?
}

pub fn stop_keyboard_hook() {
    cancel_grab_on_shutdown();
    if let Some(h) = KB_HOOK_HANDLE.lock().take() {
        crate::ipc::pick::hooks_unavailable();
        unsafe {
            let _ = UnhookWindowsHookEx(h.hook.0);
            let _ = PostThreadMessageW(h.thread_id, WM_STOP_HOOK_LOOP, WPARAM(0), LPARAM(0));
        }
        info!("Low-level keyboard hook removed");
    }
}

// A tagged, unassigned virtual key makes the shell see a chord rather than a lone
// Win/Alt tap, without faking a modifier up (which would break a physically held key).
const MENU_MASK_TAG: usize = 0x57495249;
fn mask_shell_menu() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };
    let event = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0xE8),
                dwFlags: flags,
                dwExtraInfo: MENU_MASK_TAG,
                ..Default::default()
            },
        },
    };
    let events = [event(Default::default()), event(KEYEVENTF_KEYUP)];
    unsafe {
        let _ = SendInput(&events, std::mem::size_of::<INPUT>() as i32);
    }
}

unsafe extern "system" fn keyboard_hook_callback(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let kb = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
    let event = KeyEvent {
        vk: kb.vkCode,
        msg: w_param.0 as u32,
        injected: kb.flags.0 & LLKHF_INJECTED.0 != 0,
        time: kb.time,
        extra: kb.dwExtraInfo,
    };
    handle_key_event(event, || CallNextHookEx(None, n_code, w_param, l_param))
}

/// One low-level key event as the keyboard hook received it.
#[derive(Debug, Clone, Copy)]
struct KeyEvent {
    vk: u32,
    /// `WM_KEYDOWN`, `WM_SYSKEYDOWN`, `WM_KEYUP` or `WM_SYSKEYUP`; anything else passes on.
    msg: u32,
    injected: bool,
    /// `KBDLLHOOKSTRUCT::time`.
    time: u32,
    /// `KBDLLHOOKSTRUCT::dwExtraInfo`: wiri tags its own synthetic input.
    extra: usize,
}

/// What the keyboard hook does with one key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyVerdict {
    /// Swallow the key (`LRESULT(1)`).
    Consume,
    /// Hand the key on to the next hook (`CallNextHookEx`).
    Pass,
}

impl KeyVerdict {
    fn consume_if(consume: bool) -> Self {
        if consume {
            Self::Consume
        } else {
            Self::Pass
        }
    }
}

/// Route one key event; `pass_on` hands it to the next hook (`CallNextHookEx`).
///
/// `pass_on` runs only after [`decide_key_event`] has returned, so no lock is held while the
/// rest of the hook chain runs.  While this thread waits in `CallNextHookEx` for a slow hook
/// of another program, Windows can call this hook again, on this same thread, with the next
/// key; that nested call takes the same locks.  On 2026-12-06 the recent-windows branch
/// still held the `keyboard::ENGINE` guard across `CallNextHookEx`, the nested call waited
/// for it forever, and the UI thread (every hotkey, the tray, the overlays) hung.
fn handle_key_event(event: KeyEvent, pass_on: impl FnOnce() -> LRESULT) -> LRESULT {
    match decide_key_event(event) {
        KeyVerdict::Consume => LRESULT(1),
        KeyVerdict::Pass => pass_on(),
    }
}

/// Decide what to do with a key.  Every guard taken here is dropped by the time it returns:
/// keep it that way, and never call `CallNextHookEx` (or anything else that waits on another
/// thread) from inside it.
fn decide_key_event(event: KeyEvent) -> KeyVerdict {
    if event.extra == MENU_MASK_TAG || event.extra == crate::backend::ACTIVATION_INPUT_TAG {
        return KeyVerdict::Pass;
    }
    let pressed = match event.msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return KeyVerdict::Pass,
    };
    let vk = event.vk;
    {
        use std::sync::atomic::Ordering;
        let slot = (vk & 255) as usize;
        let old = KEY_IS_DOWN[slot].swap(pressed, Ordering::Relaxed);
        KEY_PRESS_WAS_REPEAT[slot].store(pressed && old, Ordering::Relaxed);
        if key_ends_animations(pressed, old) {
            crate::overlay::compositor::input_activity();
        }
        // Before any lock: a UI thread stuck while holding one must not stop this check.
        if pressed && !old {
            super::ui_watchdog::on_key_press();
        }
    }
    cancel_move_on_key(vk, pressed);
    if crate::ipc::pick::keyboard_event(vk, pressed, event.injected) {
        return KeyVerdict::Consume;
    }
    let now = Instant::now();
    let modal_modifiers = crate::input::keyboard::ENGINE.lock().modifiers();
    if let Some(consumed) =
        crate::overlay::screenshot_ui::key_event(vk, pressed, event.injected, modal_modifiers)
    {
        crate::input::recent::consumed_key_event(vk, pressed, !pressed);
        let mut keyboard = crate::input::keyboard::ENGINE.lock();
        let captured = keyboard.modal_event(vk, pressed);
        DOUBLE_ALT
            .lock()
            .event(vk, pressed, keyboard.modifiers(), now, false);
        return KeyVerdict::consume_if(consumed || captured);
    }
    if crate::overlay::bindings_cheatsheet::dismiss_on_key(vk, pressed) {
        crate::input::recent::consumed_key_event(vk, pressed, !pressed);
        let mut keyboard = crate::input::keyboard::ENGINE.lock();
        keyboard.modal_event(vk, pressed);
        DOUBLE_ALT
            .lock()
            .event(vk, pressed, keyboard.modifiers(), now, false);
        return KeyVerdict::Consume;
    }
    let settings = crate::window::foreground_is_settings();
    let recent_was_active = crate::input::recent::is_active();
    let recent_consumed = if settings && !recent_was_active {
        crate::input::recent::consumed_key_event(vk, pressed, !pressed)
    } else {
        // SAFETY: GetForegroundWindow only reads the current foreground handle.
        let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        crate::input::recent::key_event(vk, pressed, !pressed, foreground.0 as isize)
    };
    if recent_was_active || crate::input::recent::is_active() || recent_consumed {
        let mut keyboard = crate::input::keyboard::ENGINE.lock();
        let captured = keyboard.modal_event(vk, pressed);
        DOUBLE_ALT
            .lock()
            .event(vk, pressed, keyboard.modifiers(), now, false);
        return KeyVerdict::consume_if(recent_consumed || captured);
    }
    let mut decision = crate::input::keyboard::ENGINE
        .lock()
        .event_for_surface(vk, pressed, now, event.time, settings);
    let mods = crate::input::keyboard::ENGINE.lock().modifiers();
    let double_alt =
        DOUBLE_ALT
            .lock()
            .event(vk, pressed, mods, now, !settings && !decision.consume);
    if !settings && double_alt.consume {
        decision = double_alt;
    }
    if decision.mask_menu {
        mask_shell_menu();
    }
    if let Some(action) = decision.action {
        if decision.chorded {
            crate::input::dispatch::send_chorded(action);
        } else {
            crate::input::dispatch::send(action);
        }
    }
    // Escape remains available to applications, but also exits the manager's modes.
    if !settings && pressed && vk == VK_ESCAPE && !decision.consume {
        crate::input::dispatch::send(crate::input::Action::OverviewExit);
    }
    KeyVerdict::consume_if(decision.consume)
}

/// Start a move grab (called when Mod+LButton is pressed on a tiled or floating window).
pub fn begin_move_grab(mut grab: MoveGrab) {
    grab = grab.with_modifiers(crate::input::pointer::ENGINE.lock().mod_key);
    let mut state = HOOK_STATE.lock();
    if !state.try_begin_grab(GrabState::Move(grab.clone())) {
        return;
    }
    info!("Starting move grab for window {:?}", grab.window_id);
    if let Some(engine) = state.engine.clone() {
        queue_move_start(grab, engine);
    }
}

fn queue_move_start(grab: MoveGrab, engine: Arc<parking_lot::RwLock<TilingEngine>>) {
    crate::input::dispatch::send_work(Box::new(move || {
        let mut eng = engine.write();
        if !validate_move(&grab, &mut eng) {
            return;
        }
        // Tiled clicks remain in their slot until the pull-out threshold. Floating
        // moves have no such threshold, matching niri's Starting transition.
        if eng.is_floating(grab.window_id) && !grab.is_cancelled() {
            eng.native_move_resize_start(grab.window_id);
        }
    }));
}

/// Start a resize grab (called when Alt+RButton is pressed on a window edge)
pub fn begin_resize_grab(grab: ResizeGrab) {
    let mut state = HOOK_STATE.lock();
    if state.try_begin_grab(GrabState::Resize(grab.clone())) {
        info!("Starting resize grab for window {:?}", grab.window_id);
        if let Some(engine) = state.engine.clone() {
            crate::input::dispatch::send_work(Box::new(move || {
                engine.write().native_move_resize_start(grab.window_id);
            }));
        }
    }
}

/// Start a column-reorder grab (called when Ctrl+Alt+LButton is pressed on
/// the top strip of a tiled window).
pub fn begin_column_reorder_grab(grab: ColumnReorderGrab) {
    let mut state = HOOK_STATE.lock();
    if state.try_begin_grab(GrabState::ColumnReorder(grab.clone())) {
        info!(
            "Starting column-reorder grab for window {:?} (source col {})",
            grab.window_id, grab.source_col
        );
    }
}

/// Cancel any active or queued-release grab. Move previews leave their source layout intact.
pub fn cancel_grab() {
    let mut state = HOOK_STATE.lock();
    if !matches!(state.grab_for_cancel(), GrabState::None) {
        let cleanup = cancelled_grab_cleanup(&mut state, false);
        crate::input::dispatch::send_work(cleanup);
    }
}

/// Invalidate a window before minimize/removal while holding the engine lock.
/// This never takes that lock or repositions the HWND in the lifecycle caller.
/// A queued cancellation must not restore a destroyed/reused handle either.
pub fn cancel_window_grab(window: WindowId) {
    let mut state = HOOK_STATE.lock();
    if state.grab_for_cancel().window_id() == Some(window) {
        let cleanup = cancelled_grab_cleanup(&mut state, true);
        crate::input::dispatch::send_work(cleanup);
    }
}

fn cancel_grab_if(should_cancel: impl FnOnce(&GrabState) -> bool) {
    let mut state = HOOK_STATE.lock();
    // Mod/Escape only cancel a held gesture, not a valid button-up awaiting dispatch.
    if should_cancel(&state.grab) {
        let cleanup = cancelled_grab_cleanup(&mut state, false);
        crate::input::dispatch::send_work(cleanup);
    }
}

fn cancelled_grab_cleanup(
    state: &mut HookState,
    invalidate_source: bool,
) -> Box<dyn FnOnce() + Send> {
    info!("Cancelling active or pending grab");
    let grab = state.take_cancelled_grab(invalidate_source);
    let engine = state.engine.clone();
    let backend = state.backend.clone();
    Box::new(move || match grab {
        GrabState::Move(g) => {
            if let Some(engine) = engine {
                let mut eng = engine.write();
                if !HOOK_STATE.lock().owns_move(&g) {
                    return;
                }
                clear_move_guides();
                if !g.can_restore_source() {
                    // Lifecycle owns synchronous source cleanup. Do not clear a
                    // new window's native-move/cache state if this HWND was reused.
                    eng.update_window_insert_hint(g.window_id, None);
                } else if eng.tiled_windows().contains_key(&g.window_id)
                    && !eng.is_minimized(g.window_id)
                {
                    if let Some(backend) = backend {
                        eng.cancel_window_insert(g.window_id, &backend);
                        if eng.is_floating(g.window_id) {
                            eng.place_float_from_pointer(
                                g.window_id,
                                Rect::new(
                                    g.initial_window_pos.x,
                                    g.initial_window_pos.y,
                                    g.initial_size.w,
                                    g.initial_size.h,
                                ),
                                &backend,
                            );
                        }
                    } else {
                        eng.clear_window_insert(g.window_id);
                    }
                } else {
                    eng.clear_window_insert(g.window_id);
                }
            } else {
                clear_move_guides();
            }
            HOOK_STATE.lock().finish_move(&g);
        }
        GrabState::Resize(g) => {
            if let Some(engine) = engine {
                let mut eng = engine.write();
                if invalidate_source {
                    eng.clear_window_insert(g.window_id);
                } else if let Some(backend) = backend {
                    eng.pointer_resize_end(g.window_id, g.initial_rect, &backend);
                }
            }
        }
        _ => {
            if let Some(engine) = engine {
                engine.read().update_insert_hint(None);
            }
        }
    })
}

/// Hook teardown cannot depend on a dispatch queue that may be shutting down.
/// Unlike the LL callbacks, these callers may wait for layout/backend cleanup;
/// stop_mouse_hook/stop_keyboard_hook must be called without an engine guard.
fn cancel_grab_on_shutdown() {
    let cleanup = {
        let mut state = HOOK_STATE.lock();
        if matches!(state.grab_for_cancel(), GrabState::None) {
            return;
        }
        cancelled_grab_cleanup(&mut state, false)
    };
    cleanup();
}

/// Observe only Move ownership here; resize and Ctrl+Alt column swap keep their
/// existing input semantics. Called before modal key handlers can consume Escape/up.
fn cancel_move_on_key(vk: u32, pressed: bool) {
    let escape = pressed && vk == VK_ESCAPE;
    if !escape && (pressed || crate::input::keyboard::modifier(vk) == 0) {
        return;
    }
    let modifiers = KEY_IS_DOWN.iter().enumerate().fold(0, |mods, (vk, down)| {
        if down.load(std::sync::atomic::Ordering::Relaxed) {
            mods | crate::input::keyboard::modifier(vk as u32)
        } else {
            mods
        }
    });
    cancel_grab_if(
        |grab| matches!(grab, GrabState::Move(g) if escape || g.modifiers_released(modifiers)),
    );
}

/// Check if a grab is currently active
pub fn is_grab_active() -> bool {
    let state = HOOK_STATE.lock();
    !matches!(state.grab, GrabState::None)
        || crate::input::gestures::is_active()
        || crate::input::touchpen::is_active()
}

/// Get a copy of the current grab state
pub fn current_grab() -> GrabState {
    HOOK_STATE.lock().grab.clone()
}

/// Read modifiers from the OS as well when the keyboard hook is unavailable.
fn pointer_modifiers() -> u32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let flags = [(0x12, 1), (0x11, 2), (0x10, 4), (0x5B, 8), (0x5C, 8)]
        .iter()
        .fold(0, |mods, (vk, flag)| {
            if unsafe { GetAsyncKeyState(*vk) } as u16 & 0x8000 != 0 {
                mods | flag
            } else {
                mods
            }
        });
    super::keynames::normalize_observed_modifiers(
        flags,
        unsafe { GetAsyncKeyState(0xA5) } as u16 & 0x8000 != 0,
    )
}

/// Some(false): observe motion without stopping the system cursor; Some(true):
/// consume our paired release. Other messages continue through normal binding.
fn grab_message(grab: &GrabState, message: u32) -> Option<bool> {
    match (grab, message) {
        (GrabState::None, _) => None,
        (_, WM_MOUSEMOVE) => Some(false),
        (GrabState::Move(_) | GrabState::ColumnReorder(_), WM_LBUTTONUP)
        | (GrabState::Resize(_), WM_RBUTTONUP) => Some(true),
        _ => None,
    }
}

unsafe extern "system" fn mouse_hook_callback(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code < 0 {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let msg = w_param.0 as u32;
    let event = &*(l_param.0 as *const MSLLHOOKSTRUCT);
    if pointer_ends_animations(msg, msg == WM_MOUSEMOVE && any_mouse_button_held()) {
        crate::overlay::compositor::input_activity();
    }
    // niri `cursor { hide-after-inactive-ms }`: any pointer event shows the pointer again and
    // re-arms the one timer.  `pointer_activity` is a single atomic load when the option is
    // not configured.
    crate::input::cursor_hide::pointer_activity();
    // Our replacement wheel must bypass binds as well as scaling. Other injected
    // input (automation/accessibility) keeps its normal path.
    if event.dwExtraInfo == super::rule_scroll::REINJECTED {
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let button_edge = mouse_button_edge(msg, event.mouseData);
    let scroll_modal_blocked = crate::ipc::pick::is_active()
        || crate::overlay::screenshot_ui::is_active()
        || crate::overlay::bindings_cheatsheet::get_global_cheatsheet()
            .is_some_and(|cs| cs.is_visible());
    if scroll_modal_blocked {
        super::scroll_emulation::cancel();
    }
    if let Some((button, down)) = button_edge {
        if super::scroll_emulation::captured_button(button, down, event.pt) {
            if !down {
                // Retire PointerEngine's paired gesture/down state too. Its
                // gesture marker prevents any reloaded release bind firing.
                crate::input::pointer::ENGINE.lock().button(
                    pointer_modifiers(),
                    button,
                    false,
                    Instant::now(),
                );
            }
            return LRESULT(1);
        }
    }
    if msg != WM_MOUSEMOVE {
        if let Some(cs) = crate::overlay::bindings_cheatsheet::get_global_cheatsheet()
            .filter(|cs| cs.is_visible())
        {
            super::scroll_emulation::cancel();
            if msg == WM_MOUSEWHEEL {
                cs.scroll((event.mouseData >> 16) as i16 > 0);
                return LRESULT(1);
            }
            let button = match msg {
                0x201 => Some(0),
                0x204 => Some(1),
                0x207 => Some(2),
                0x20B => Some(if event.mouseData >> 16 == 1 { 3 } else { 4 }),
                _ => None,
            };
            if let Some(button) = button {
                cs.dismiss();
                crate::input::pointer::ENGINE.lock().capture_gesture(button);
                return LRESULT(1);
            }
        }
    }
    let cursor = Point::new(event.pt.x, event.pt.y);
    if msg == WM_MOUSEMOVE {
        // Publish even during modal/grab handling; only the existing message
        // thread checks hot-corner suppression and owns its transient dwell.
        crate::input::hot_corner::on_mouse_move(cursor);
    }
    if crate::ipc::pick::mouse_event(msg, cursor, event.flags & LLMHF_INJECTED != 0) {
        super::scroll_emulation::cancel();
        return LRESULT(1);
    }
    // A screenshot session owns pointer interactions, including Mod+drag. Let
    // Windows deliver them to its host, never the ordinary bind/grab dispatcher.
    if crate::overlay::screenshot_ui::is_active() {
        super::scroll_emulation::cancel();
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    if let Some(consume) = crate::input::gestures::captured_event(msg, cursor) {
        super::scroll_emulation::cancel();
        return if consume {
            LRESULT(1)
        } else {
            CallNextHookEx(None, n_code, w_param, l_param)
        };
    }
    if let Some(consume) =
        crate::input::touchpen::handle(msg, cursor, event.dwExtraInfo, pointer_modifiers())
    {
        super::scroll_emulation::cancel();
        if consume && msg == WM_LBUTTONDOWN {
            mask_shell_menu();
        }
        return if consume {
            LRESULT(1)
        } else {
            CallNextHookEx(None, n_code, w_param, l_param)
        };
    }
    if msg == WM_MOUSEMOVE {
        if is_grab_active() {
            super::scroll_emulation::cancel();
        } else if super::scroll_emulation::motion(event.pt) {
            return LRESULT(1);
        }
        crate::input::focus::on_mouse_move(cursor);
    }
    // This mutex protects only a snapshot; no layout work holds it. Do not let
    // contention leak the release of a button whose down was consumed.
    if matches!(msg, WM_MOUSEMOVE | WM_LBUTTONUP) {
        // Event-driven fallback when a keyboard hook could not observe Mod-up.
        let modifiers = pointer_modifiers();
        cancel_grab_if(
            |grab| matches!(grab, GrabState::Move(g) if g.modifiers_released(modifiers)),
        );
    }
    let (grab, disposition, engine, backend) = {
        let mut state = HOOK_STATE.lock();
        let grab = state.grab.clone();
        let disposition = grab_message(&grab, msg);
        if disposition.is_some() && msg != WM_MOUSEMOVE {
            state.grab = GrabState::None;
        }
        (
            grab,
            disposition,
            state.engine.clone(),
            state.backend.clone(),
        )
    };
    crate::input::dnd::observe(msg, cursor, !matches!(grab, GrabState::None));
    if !matches!(grab, GrabState::None) {
        if let GrabState::Move(g) = &grab {
            if msg == 0x204 {
                let s = HOOK_STATE.lock();
                if let (Some(engine), Some(backend)) = (s.engine.clone(), s.backend.clone()) {
                    let grab = g.clone();
                    crate::input::dispatch::send_work(Box::new(move || {
                        let mut eng = engine.write();
                        if validate_move(&grab, &mut eng) {
                            eng.toggle_floating_for(grab.window_id, &backend);
                        }
                    }));
                    crate::input::pointer::ENGINE.lock().capture_gesture(1);
                    return LRESULT(1);
                }
            }
        }
        if let Some(consume) = disposition {
            if msg != WM_MOUSEMOVE {
                crate::input::pointer::ENGINE.lock().button(
                    0,
                    if msg == WM_LBUTTONUP { 0 } else { 1 },
                    false,
                    Instant::now(),
                );
            }
            if let (Some(engine), Some(backend)) = (engine, backend) {
                crate::input::dispatch::send_work(Box::new(move || {
                    process_grab(grab, msg, cursor, &engine, &backend)
                }));
            }
            // LL motion runs before Windows updates the cursor. Consuming it
            // freezes the real pointer and makes button-up report the drag's
            // starting point, undoing the preview. Only capture button edges.
            return if consume {
                LRESULT(1)
            } else {
                CallNextHookEx(None, n_code, w_param, l_param)
            };
        }
    }
    if msg == WM_MOUSEMOVE {
        // Focus motion was published above, even during grabs so a dwell is cancelled.
        return CallNextHookEx(None, n_code, w_param, l_param);
    }
    let mods = pointer_modifiers();
    let button = button_edge;
    let (consume, actions) = if let Some((b, down)) = button {
        let stylus = crate::input::touchpen::stylus_button(msg, event.dwExtraInfo);
        crate::input::pointer::ENGINE.lock().button_with_stylus(
            mods,
            b,
            stylus,
            down,
            Instant::now(),
        )
    } else if msg == WM_MOUSEWHEEL || msg == 0x20E {
        crate::input::pointer::ENGINE.lock().wheel(
            mods,
            msg == 0x20E,
            (event.mouseData >> 16) as i16 as i32,
            Instant::now(),
        )
    } else {
        return CallNextHookEx(None, n_code, w_param, l_param);
    };
    if consume {
        super::scroll_emulation::cancel();
        for a in actions {
            crate::input::dispatch::send(a);
        }
        if mods & (1 | 8) != 0 {
            mask_shell_menu();
        }
        return LRESULT(1);
    }
    // Native left-edge clicks and Mod+right edge clicks share double-click semantics.
    if button == Some((0, true)) && mods == 0
        || button == Some((1, true)) && mods == crate::input::pointer::ENGINE.lock().mod_key
    {
        let child = windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(POINT {
            x: cursor.x,
            y: cursor.y,
        });
        let root = windows::Win32::UI::WindowsAndMessaging::GetAncestor(
            child,
            windows::Win32::UI::WindowsAndMessaging::GA_ROOT,
        );
        let s = HOOK_STATE.lock();
        if let (Some(engine), Some(backend)) = (&s.engine, &s.backend) {
            let b = button.unwrap().0;
            if crate::input::interactive::edge_click(
                engine,
                backend,
                WindowId::new(root.0 as isize),
                cursor,
                b,
            ) {
                super::scroll_emulation::cancel();
                crate::input::pointer::ENGINE.lock().capture_gesture(b);
                if mods & (1 | 8) != 0 {
                    mask_shell_menu();
                }
                return LRESULT(1);
            }
        }
    }
    // Explicit button/wheel binds always win; middle gestures use the same Mod.
    if button == Some((2, true))
        && mods == crate::input::pointer::ENGINE.lock().mod_key
        && crate::input::gestures::begin_middle(cursor)
    {
        super::scroll_emulation::cancel();
        crate::input::pointer::ENGINE.lock().capture_gesture(2);
        if mods & (1 | 8) != 0 {
            mask_shell_menu();
        }
        return LRESULT(1);
    }
    if (msg == WM_MOUSEWHEEL || msg == 0x20E)
        && super::rule_scroll::wheel(
            event.pt,
            msg == 0x20E,
            (event.mouseData >> 16) as i16 as i32,
        )
    {
        return LRESULT(1);
    }
    // An explicit click bind wins over the corresponding built-in gesture.
    if matches!(button, Some((0 | 1, true))) {
        let mod_key = crate::input::pointer::ENGINE.lock().mod_key;
        let reorder = mods == mod_key | 2 && mod_key & 2 == 0;
        if mods == mod_key || reorder {
            let child = windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(POINT {
                x: cursor.x,
                y: cursor.y,
            });
            let root = windows::Win32::UI::WindowsAndMessaging::GetAncestor(
                child,
                windows::Win32::UI::WindowsAndMessaging::GA_ROOT,
            );
            let wid = WindowId::new(root.0 as isize);
            let (engine, backend) = {
                let s = HOOK_STATE.lock();
                (s.engine.clone(), s.backend.clone())
            };
            if let (Some(engine), Some(backend)) = (engine, backend) {
                if let Some(eng) = engine.try_read() {
                    if let Some(info) = eng.tiled_windows().get(&wid) {
                        if eng.is_fullscreen(wid) || eng.is_minimized(wid) {
                            return CallNextHookEx(None, n_code, w_param, l_param);
                        }
                        let bounds = backend
                            .get_window(wid.as_isize())
                            .and_then(|w| w.get_dwm_bounds())
                            .unwrap_or(info.bounds);
                        let col = eng
                            .monitors()
                            .values()
                            .find_map(|m| m.workspace().and_then(|w| w.find_window_column(wid)))
                            .unwrap_or(0);
                        let next = if msg == WM_LBUTTONDOWN {
                            if reorder
                                && !eng.is_floating(wid)
                                && cursor.y - bounds.loc.y <= COLUMN_REORDER_HIT_ZONE_PX
                            {
                                GrabState::ColumnReorder(ColumnReorderGrab::new(wid, col, cursor))
                            } else {
                                GrabState::Move(
                                    MoveGrab::new(wid, cursor, bounds.loc, bounds.size, col)
                                        .with_modifiers(mod_key),
                                )
                            }
                        } else if let Some(edge) = crate::input::grab::resize_edge_or_quadrant(
                            cursor,
                            bounds,
                            eng.config().border_width,
                        ) {
                            GrabState::Resize(ResizeGrab::new(wid, edge, cursor, bounds))
                        } else {
                            return CallNextHookEx(None, n_code, w_param, l_param);
                        };
                        drop(eng);
                        let hint = matches!(&next, GrabState::ColumnReorder(_));
                        let resize_start = matches!(&next, GrabState::Resize(_));
                        let move_hint = match &next {
                            GrabState::Move(g) => Some(g.clone()),
                            _ => None,
                        };
                        {
                            let mut state = HOOK_STATE.lock();
                            if !state.try_begin_grab(next) {
                                return CallNextHookEx(None, n_code, w_param, l_param);
                            }
                            if let Some(g) = move_hint {
                                queue_move_start(g, engine.clone());
                            }
                            if resize_start {
                                let engine = engine.clone();
                                crate::input::dispatch::send_work(Box::new(move || {
                                    engine.write().native_move_resize_start(wid);
                                }));
                            }
                            if hint {
                                let engine = engine.clone();
                                crate::input::dispatch::send_work(Box::new(move || {
                                    engine.read().update_insert_hint(Some(cursor.x))
                                }));
                            }
                        }
                        crate::input::pointer::ENGINE
                            .lock()
                            .capture_gesture(if msg == WM_LBUTTONDOWN { 0 } else { 1 });
                        super::scroll_emulation::cancel();
                        if mods & (1 | 8) != 0 {
                            mask_shell_menu();
                        }
                        return LRESULT(1);
                    }
                }
            }
        }
    }
    if let Some((button, true)) = button {
        let admitted = HOOK_STATE
            .lock()
            .try_begin_scroll(scroll_modal_blocked, || {
                super::scroll_emulation::begin(button, event.pt)
            });
        if admitted {
            crate::input::pointer::ENGINE.lock().capture_gesture(button);
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, n_code, w_param, l_param)
}

fn mouse_button_edge(message: u32, data: u32) -> Option<(u8, bool)> {
    match message {
        0x201 | 0x202 => Some((0, message == 0x201)),
        0x204 | 0x205 => Some((1, message == 0x204)),
        0x207 | 0x208 => Some((2, message == 0x207)),
        0x20B | 0x20C => match data >> 16 {
            1 => Some((3, message == 0x20B)),
            2 => Some((4, message == 0x20B)),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn preview_rect(wid: WindowId, rect: Rect, backend: &BackendHandle) {
    if let Some(sink) = crate::overlay::decor::global() {
        sink.moved(wid.as_isize());
    }
    let _ = backend.set_window_position(
        wid.as_isize(),
        rect,
        windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
            | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
    );
}

fn clear_move_guides() {
    crate::input::snap_guide::note_snap_x(None);
    crate::input::snap_guide::hide_if_created();
}

/// Engine state and the token must be checked together, after acquiring its lock.
/// In particular, never preview a minimized/untracked HWND, even from an old queue.
fn validate_move(grab: &MoveGrab, engine: &mut TilingEngine) -> bool {
    if grab.can_process(
        engine.tiled_windows().contains_key(&grab.window_id),
        engine.is_minimized(grab.window_id),
    ) {
        return true;
    }
    if !grab.is_cancelled() {
        grab.invalidate_source();
        clear_move_guides();
        engine.clear_window_insert(grab.window_id);
        HOOK_STATE.lock().finish_move(grab);
    }
    false
}

/// Slow layout/backend work never runs inside the global low-level callback.
fn process_grab(
    grab: GrabState,
    msg: u32,
    cursor: Point,
    engine: &Arc<parking_lot::RwLock<TilingEngine>>,
    backend: &BackendHandle,
) {
    match grab {
        GrabState::Move(g) => {
            // Keep lifecycle changes excluded through the backend write, not just
            // through the initial validation of this queued snapshot.
            let mut eng = engine.write();
            if !validate_move(&g, &mut eng) {
                return;
            }
            let floating = eng.is_floating(g.window_id);
            let source_scale = eng
                .monitors()
                .iter()
                .find(|(_, m)| m.bounds.contains_point(g.initial_cursor))
                .map_or(1.0, |(_, m)| m.scale_factor);
            let dragging = floating || g.tiled_drag_started(cursor, source_scale);
            let mut pos = g.new_position(cursor);
            if msg == WM_MOUSEMOVE {
                if !dragging {
                    return;
                }
                eng.native_move_resize_start(g.window_id);
                let hint = (!eng.is_floating(g.window_id)).then_some(cursor);
                eng.update_window_insert_hint(g.window_id, hint);
                let cfg = crate::input::snap_guide::snap_config();
                let mut overlay = None;
                if cfg.enabled {
                    if let Some(m) = eng.focused_output().and_then(|o| eng.monitors().get(&o)) {
                        let mut lefts = vec![];
                        let mut rights = vec![];
                        if let Some(w) = m.workspace() {
                            for col in &w.columns {
                                if col.tiles.iter().any(|t| t.window_id == g.window_id) {
                                    continue;
                                }
                                for t in &col.tiles {
                                    if let Some(i) = eng.tiled_windows().get(&t.window_id) {
                                        lefts.push(i.bounds.loc.x);
                                        rights.push(i.bounds.right());
                                    }
                                }
                            }
                        }
                        let wa = m.work_area;
                        let candidates =
                            build_candidates(&lefts, &rights, wa.loc.x, wa.size.w as i32);
                        if let Some(SnapTarget { x, .. }) =
                            find_snap(pos.x, &candidates, cfg.threshold_px)
                        {
                            pos.x = x;
                            overlay = Some((x, wa.loc.y, wa.size.h as i32));
                        }
                    }
                }
                if g.is_cancelled() {
                    return;
                }
                preview_rect(
                    g.window_id,
                    Rect::new(pos.x, pos.y, g.initial_size.w, g.initial_size.h),
                    backend,
                );
                if crate::input::snap_guide::note_snap_x(overlay.map(|(x, _, _)| x)) {
                    match overlay {
                        Some((x, y, h)) => crate::input::snap_guide::guide().show_at(x, y, h),
                        None => crate::input::snap_guide::guide().hide(),
                    }
                }
            } else {
                if g.is_cancelled() {
                    return;
                }
                // Do not create the guide just to hide it on a drag with no snap.
                clear_move_guides();
                if eng.is_floating(g.window_id) {
                    // Ordinary floating drags (including a click without motion)
                    // remain floating. Only a separate toggle action changes layer.
                    // Clear native_moves first: place_float refuses native-owned HWNDs.
                    eng.clear_window_insert(g.window_id);
                    eng.place_float_from_pointer(
                        g.window_id,
                        Rect::new(pos.x, pos.y, g.initial_size.w, g.initial_size.h),
                        backend,
                    );
                    crate::ipc::notify_state_changed();
                } else if !dragging {
                    eng.cancel_window_insert(g.window_id, backend);
                } else if eng.finish_window_insert(g.window_id, cursor, backend) {
                    crate::ipc::notify_state_changed();
                } else {
                    eng.cancel_window_insert(g.window_id, backend);
                }
                g.cancel();
                HOOK_STATE.lock().finish_move(&g);
            }
        }
        GrabState::Resize(g) => {
            let rect = g.new_rect(cursor, (100, 100));
            if msg == WM_MOUSEMOVE {
                preview_rect(g.window_id, rect, backend);
            } else {
                let mut eng = engine.write();
                eng.pointer_resize_end(g.window_id, rect, backend);
                crate::ipc::notify_state_changed();
            }
        }
        GrabState::ColumnReorder(g) => {
            if msg == WM_MOUSEMOVE {
                engine.read().update_insert_hint(Some(cursor.x));
            } else if msg == WM_LBUTTONUP {
                let mut eng = engine.write();
                eng.update_insert_hint(None);
                if let Some(dst) = eng.column_at_x(cursor.x) {
                    eng.swap_columns(g.source_col, dst, backend);
                }
                crate::ipc::notify_state_changed();
            }
        }
        GrabState::None => {}
    }
}

#[cfg(test)]
mod motion_tests {
    use super::*;

    #[test]
    fn only_a_fresh_press_a_click_or_the_wheel_end_a_window_animation() {
        assert!(key_ends_animations(true, false), "a fresh key press");
        assert!(
            !key_ends_animations(true, true),
            "auto-repeat of a held key"
        );
        assert!(!key_ends_animations(false, true), "a key release");
        assert!(!pointer_ends_animations(WM_MOUSEMOVE, false), "a bare move");
        // A drag: the strip scrolls at the edge, and a window that an open or raise
        // animation still held stayed behind while the others moved (live gates h16, h60
        // and h93 failed intermittently when every move was ignored).
        assert!(
            pointer_ends_animations(WM_MOUSEMOVE, true),
            "a move with a button held"
        );
        for msg in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONUP, WM_MOUSEWHEEL] {
            assert!(pointer_ends_animations(msg, false));
        }
    }

    fn hook_state() -> HookState {
        HookState {
            grab: GrabState::None,
            accepting_grabs: true,
            pending_move: None,
            engine: None,
            backend: None,
        }
    }

    #[test]
    fn parity_button_scroll_admission_never_acquires_during_active_or_pending_grabs() {
        let mut idle = hook_state();
        assert!(
            idle.try_begin_scroll(false, || true),
            "idle hook admits an unbound explicit scroll gesture"
        );
        assert!(
            !idle.try_begin_scroll(false, || false),
            "unsupported button remains unconsumed"
        );
        let called = std::cell::Cell::new(false);
        assert!(!idle.try_begin_scroll(true, || {
            called.set(true);
            true
        }));
        assert!(!called.get(), "modal owner prevents acquisition");
        idle.accepting_grabs = false;
        assert!(!idle.try_begin_scroll(false, || {
            called.set(true);
            true
        }));
        assert!(!called.get(), "stopped hook cannot acquire scrolling");
        let cursor = Point::new(200, 200);
        let rect = Rect::new(100, 100, 400, 300);
        let window = WindowId::new(1);
        let moving = MoveGrab::new(window, cursor, rect.loc, rect.size, 0);
        let grabs = [
            GrabState::Move(moving.clone()),
            GrabState::Resize(ResizeGrab::new(
                window,
                crate::input::grab::ResizeEdge::Right,
                cursor,
                rect,
            )),
            GrabState::ColumnReorder(ColumnReorderGrab::new(window, 0, cursor)),
        ];
        for grab in grabs {
            let mut state = hook_state();
            assert!(state.try_begin_grab(grab));
            let called = std::cell::Cell::new(false);
            assert!(!state.try_begin_scroll(false, || {
                called.set(true);
                true
            }));
            assert!(
                !called.get(),
                "scroll reducer must never acquire a secondary button during a grab"
            );
        }
        let mut pending = hook_state();
        assert!(pending.try_begin_grab(GrabState::Move(moving)));
        pending.grab = GrabState::None; // release cleanup still owns the move
        let called = std::cell::Cell::new(false);
        assert!(!pending.try_begin_scroll(false, || {
            called.set(true);
            true
        }));
        assert!(!called.get());
    }

    #[test]
    fn competing_grabs_cannot_replace_a_move_or_its_queued_release() {
        let cursor = Point::new(200, 200);
        let rect = Rect::new(100, 100, 400, 300);
        let window = WindowId::new(1);
        let grab = MoveGrab::new(window, cursor, rect.loc, rect.size, 0);
        let mut state = hook_state();
        assert!(state.try_begin_grab(GrabState::Move(grab.clone())));
        let competitors = [
            GrabState::Move(MoveGrab::new(window, cursor, rect.loc, rect.size, 0)),
            GrabState::Resize(ResizeGrab::new(
                window,
                crate::input::grab::ResizeEdge::Right,
                cursor,
                rect,
            )),
            GrabState::ColumnReorder(ColumnReorderGrab::new(window, 0, cursor)),
        ];
        for next in competitors {
            assert!(!state.try_begin_grab(next));
            assert!(state.owns_move(&grab));
            assert!(!grab.is_cancelled());
        }
        state.grab = GrabState::None; // Button-up queued, but not processed yet.
        assert!(!state.try_begin_grab(GrabState::Move(grab.clone())));
        state.finish_move(&grab);
        let next = MoveGrab::new(window, cursor, rect.loc, rect.size, 0);
        assert!(state.try_begin_grab(GrabState::Move(next.clone())));
        state.finish_move(&grab);
        assert!(
            state.owns_move(&next),
            "stale cleanup cannot retire the new grab"
        );
    }

    #[test]
    fn stopped_hooks_and_cancelled_tokens_cannot_begin_a_grab() {
        let rect = Rect::new(100, 100, 400, 300);
        let grab = MoveGrab::new(WindowId::new(1), rect.loc, rect.loc, rect.size, 0);
        let mut state = hook_state();
        state.accepting_grabs = false;
        assert!(!state.try_begin_grab(GrabState::Move(grab.clone())));
        state.accepting_grabs = true;
        grab.cancel();
        assert!(!state.try_begin_grab(GrabState::Move(grab)));
        assert!(matches!(state.grab_for_cancel(), GrabState::None));
    }

    #[test]
    fn lifecycle_invalidation_reaches_queued_release_and_escape_cleanup() {
        let cursor = Point::new(200, 200);
        let rect = Rect::new(100, 100, 400, 300);
        for after_escape in [false, true] {
            let grab = MoveGrab::new(WindowId::new(1), cursor, rect.loc, rect.size, 0);
            let queued = grab.clone();
            let mut state = hook_state();
            assert!(state.try_begin_grab(GrabState::Move(grab.clone())));
            if after_escape {
                state.take_cancelled_grab(false);
                assert!(queued.can_restore_source());
            } else {
                state.grab = GrabState::None;
            }
            assert_eq!(state.grab_for_cancel().window_id(), Some(grab.window_id));
            state.take_cancelled_grab(true);
            assert!(queued.is_cancelled());
            assert!(!queued.can_restore_source());
            assert!(state.owns_move(&queued));
            state.finish_move(&queued);
            assert!(matches!(state.grab_for_cancel(), GrabState::None));
        }
    }

    #[test]
    fn grab_motion_never_consumes_the_system_cursor_update() {
        let cursor = Point::new(200, 200);
        let rect = Rect::new(100, 100, 400, 300);
        let window = WindowId::new(1);
        let grabs = [
            GrabState::Move(MoveGrab::new(window, cursor, rect.loc, rect.size, 0)),
            GrabState::Resize(ResizeGrab::new(
                window,
                crate::input::grab::ResizeEdge::Right,
                cursor,
                rect,
            )),
            GrabState::ColumnReorder(ColumnReorderGrab::new(window, 0, cursor)),
        ];
        for grab in grabs {
            assert_eq!(grab_message(&grab, WM_MOUSEMOVE), Some(false));
            assert_eq!(grab_message(&grab, WM_MOUSEWHEEL), None);
        }
        assert_eq!(grab_message(&GrabState::None, WM_MOUSEMOVE), None);
    }

    #[test]
    fn grab_consumes_only_its_paired_button_release() {
        let cursor = Point::new(200, 200);
        let rect = Rect::new(100, 100, 400, 300);
        let window = WindowId::new(1);
        let move_grab = GrabState::Move(MoveGrab::new(window, cursor, rect.loc, rect.size, 0));
        let resize = GrabState::Resize(ResizeGrab::new(
            window,
            crate::input::grab::ResizeEdge::Right,
            cursor,
            rect,
        ));
        let reorder = GrabState::ColumnReorder(ColumnReorderGrab::new(window, 0, cursor));
        assert_eq!(grab_message(&move_grab, WM_LBUTTONUP), Some(true));
        assert_eq!(grab_message(&move_grab, WM_RBUTTONUP), None);
        assert_eq!(grab_message(&resize, WM_RBUTTONUP), Some(true));
        assert_eq!(grab_message(&resize, WM_LBUTTONUP), None);
        assert_eq!(grab_message(&reorder, WM_LBUTTONUP), Some(true));
        assert_eq!(grab_message(&GrabState::None, WM_LBUTTONUP), None);
    }

    /// 2026-12-06: wiri's UI thread (hotkeys, tray, overlays) hung for good while the
    /// recent-windows switcher was open.  The outer hook call was in `CallNextHookEx`,
    /// waiting for a slower hook further down the chain, when Windows called this hook again
    /// on the same thread with the next key; the nested call waited for the
    /// `keyboard::ENGINE` guard the outer call still held.
    #[test]
    fn a_key_that_arrives_while_the_last_one_is_passed_on_does_not_deadlock() {
        const VK_F24: u32 = 0x87;
        // The switcher branch is only reached with no dispatcher installed.
        let _serial = crate::input::dispatch::TEST_SERIAL.lock();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            crate::input::recent::force_active_for_test(true);
            let down = KeyEvent {
                vk: VK_F24,
                msg: WM_KEYDOWN,
                injected: false,
                time: 0,
                extra: 0,
            };
            let up = KeyEvent {
                msg: WM_KEYUP,
                ..down
            };
            let mut nested = None;
            let outer = handle_key_event(down, || {
                nested = Some(handle_key_event(up, || LRESULT(0)));
                LRESULT(0)
            });
            crate::input::recent::force_active_for_test(false);
            let _ = done.send((outer, nested));
        });
        let (outer, nested) = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the nested key event deadlocked on a lock its outer call held");
        assert_eq!(
            outer,
            LRESULT(0),
            "the open switcher passes an unbound key on"
        );
        assert_eq!(nested, Some(LRESULT(0)), "the nested key ran to completion");
    }

    /// Windows calls a low-level hook only while the thread that installed it pumps messages,
    /// and drops the key (or the whole hook) when that takes too long.  On the UI thread every
    /// action, animation frame and tray menu delayed every key typed anywhere on the desktop.
    #[test]
    fn the_keyboard_hook_runs_on_a_thread_of_its_own() {
        let _serial = crate::input::dispatch::TEST_SERIAL.lock();
        let caller = unsafe { GetCurrentThreadId() };
        start_keyboard_hook().expect("the keyboard hook installs");
        let hook_thread = KB_HOOK_HANDLE.lock().map(|h| h.thread_id);
        stop_keyboard_hook();
        assert!(hook_thread.is_some(), "the hook recorded its thread");
        assert_ne!(
            hook_thread,
            Some(caller),
            "the hook must not share the caller's (the UI) thread"
        );
        assert!(
            KB_HOOK_HANDLE.lock().is_none(),
            "stopping releases the hook"
        );
    }
}
