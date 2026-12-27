//! Zoomed workspace overview, rendered with live DWM thumbnails.
//!
//! Source HWNDs are never resized here. All HWND/DWM/GDI operations belong to
//! a session-local message thread, which is destroyed on exit (no idle thread
//! or timer). Engine calls only publish snapshots and post messages: in
//! particular, `exit` never waits while the engine lock is held.
//!
//! The engine supplies workspace backgrounds and its keyboard focus through
//! `set_context`, and keeps using `register`/`update_thumbnail` for tile geometry.
//! Mouse selections are delivered to `set_handler` on the overlay thread. The
//! handler must route them through the engine, not activate source HWNDs directly.

use crate::config::overview_config::OverviewConfig;
use crate::layout::overview_geometry::intersect;
use crate::utils::{Rect, WindowId};
#[path = "overview_appearance.rs"]
mod appearance;
#[cfg(target_os = "windows")]
#[path = "overview_wallpaper.rs"]
mod wallpaper;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// A zoomed workspace background, in screen pixels, including empty workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewWorkspace {
    /// The monitor-local stable workspace key (never its visible position).
    pub id: i32,
    /// The session-stable IPC identity (`Workspace::ipc_id`), the id `windows` reports.
    pub ipc_id: u64,
    /// The workspace's name, else "Workspace N" by its visible position.
    pub label: String,
    pub rect: Rect,
    pub active: bool,
    /// `depth { overview }`: the row's size relative to the overview zoom, in thousandths
    /// (1000: flat), and its opacity (255: flat).
    pub depth_milli: u16,
    pub opacity: u8,
}

/// The opacity of a thumbnail cropped to `clip`: that of the workspace row it belongs to
/// (`depth { overview }` dims rows away from the current one), else fully opaque.
pub(crate) fn row_opacity(workspaces: &[OverviewWorkspace], clip: Option<Rect>) -> u8 {
    clip.and_then(|clip| {
        workspaces
            .iter()
            .find(|ws| ws.rect.loc.y == clip.loc.y && ws.rect.size.h == clip.size.h)
    })
    .map_or(255, |ws| ws.opacity)
}

/// `color` (0x00BBGGRR) shown at `opacity` over `under`: GDI fills have no alpha.
pub(crate) fn blend_colorref(color: u32, under: u32, opacity: u8) -> u32 {
    let t = opacity as u32;
    let ch = |shift: u32| {
        let (a, b) = ((color >> shift) & 0xff, (under >> shift) & 0xff);
        ((a * t + b * (255 - t) + 127) / 255) << shift
    };
    ch(16) | ch(8) | ch(0)
}

#[cfg(test)]
impl OverviewWorkspace {
    /// A workspace background without a name (tests and pure geometry).
    pub fn new(id: i32, rect: Rect, active: bool) -> Self {
        Self {
            id,
            ipc_id: id.max(0) as u64,
            label: format!("Workspace {id}"),
            rect,
            active,
            depth_milli: 1000,
            opacity: 255,
        }
    }
}

impl OverviewWorkspace {
    pub(crate) fn accepts_drop(&self, x: i32, y: i32, clip: bool) -> bool {
        if clip {
            contains(self.rect, x, y)
        } else {
            y >= self.rect.loc.y && y < self.rect.bottom()
        }
    }
}

/// Publish this after computing an overview layout, including after keyboard
/// navigation. Bounds are the focused monitor, not the primary screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewContext {
    pub bounds: Rect,
    pub clip_to_workspace: bool,
    pub workspaces: Vec<OverviewWorkspace>,
    pub focused: Option<WindowId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewCommand {
    /// Focus the window (switching workspace if needed), then exit overview.
    SelectWindow(WindowId),
    /// Activate even an empty workspace, then exit overview.
    SelectWorkspace(i32),
    /// Drag dwell changes the camera without closing it.
    ActivateWorkspace(i32),
    PreviousWorkspace,
    NextWorkspace,
    DropWindow {
        window: WindowId,
        target: crate::overlay::overview_pointer::DropTarget,
    },
    /// A horizontal scroll of the camera, in screen pixels (a right-drag or the
    /// horizontal axis of a two-finger scroll).
    ScrollView(i32),
    Close,
}

pub type OverviewHandler = Arc<dyn Fn(OverviewCommand) + Send + Sync>;

pub trait ThumbnailOverviewSink: Send + Sync {
    fn enter(&self);
    fn register(&self, window_id: WindowId, source_hwnd: isize);
    /// Destination in screen coordinates, not host-client coordinates.
    fn update_thumbnail(&self, window_id: WindowId, dst_rect: Rect);
    /// Same, with the workspace rectangle the tile must be cropped to: niri draws
    /// each workspace's tiles inside that workspace's own rect, so a column that
    /// runs past the edge is cut there rather than painted into the backdrop.
    /// The default keeps existing/test sinks source-compatible.
    fn update_thumbnail_clipped(&self, window_id: WindowId, dst_rect: Rect, _clip: Option<Rect>) {
        self.update_thumbnail(window_id, dst_rect);
    }
    /// Default keeps existing/test sinks source-compatible.
    fn set_context(&self, _context: OverviewContext) {}
    fn set_appearance(&self, _style: OverviewConfig, _zoom: f64) {}
    fn retain_windows(&self, _windows: &[WindowId]) {}
    /// Asynchronous: safe while holding the engine lock.
    fn exit(&self);
    fn registered_count(&self) -> usize;
}

#[derive(Default)]
pub struct MockThumbnailOverview {
    inner: Mutex<MockState>,
}

#[derive(Default)]
struct MockState {
    register_calls: u32,
    unregister_calls: u32,
    enter_calls: u32,
    exit_calls: u32,
    last_dst_rect: HashMap<WindowId, Rect>,
    last_clip: HashMap<WindowId, Rect>,
    registered: HashMap<WindowId, isize>,
    context: Option<OverviewContext>,
}

impl MockThumbnailOverview {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    pub fn register_calls(&self) -> u32 {
        self.inner.lock().register_calls
    }
    pub fn unregister_calls(&self) -> u32 {
        self.inner.lock().unregister_calls
    }
    pub fn enter_calls(&self) -> u32 {
        self.inner.lock().enter_calls
    }
    pub fn exit_calls(&self) -> u32 {
        self.inner.lock().exit_calls
    }
    pub fn last_dst_rect(&self, id: WindowId) -> Option<Rect> {
        self.inner.lock().last_dst_rect.get(&id).copied()
    }
    /// The workspace crop the engine published for this tile, if it published one.
    pub fn last_clip(&self, id: WindowId) -> Option<Rect> {
        self.inner.lock().last_clip.get(&id).copied()
    }
    pub fn last_context(&self) -> Option<OverviewContext> {
        self.inner.lock().context.clone()
    }
    pub fn registered_count(&self) -> usize {
        self.inner.lock().registered.len()
    }
}

impl ThumbnailOverviewSink for MockThumbnailOverview {
    fn enter(&self) {
        let mut s = self.inner.lock();
        s.enter_calls += 1;
        s.unregister_calls += s.registered.len() as u32;
        s.registered.clear();
        s.last_dst_rect.clear();
        s.last_clip.clear();
        s.context = None;
    }
    fn register(&self, id: WindowId, source: isize) {
        let mut s = self.inner.lock();
        if s.registered.insert(id, source).is_none() {
            s.register_calls += 1;
        }
    }
    fn update_thumbnail(&self, id: WindowId, rect: Rect) {
        let mut s = self.inner.lock();
        if s.registered.contains_key(&id) {
            s.last_dst_rect.insert(id, rect);
            s.last_clip.remove(&id);
        }
    }
    fn update_thumbnail_clipped(&self, id: WindowId, rect: Rect, clip: Option<Rect>) {
        let mut s = self.inner.lock();
        if s.registered.contains_key(&id) {
            s.last_dst_rect.insert(id, rect);
            match clip {
                Some(clip) => {
                    s.last_clip.insert(id, clip);
                }
                None => {
                    s.last_clip.remove(&id);
                }
            }
        }
    }
    fn set_context(&self, context: OverviewContext) {
        self.inner.lock().context = Some(context);
    }
    fn exit(&self) {
        let mut s = self.inner.lock();
        s.exit_calls += 1;
        s.unregister_calls += s.registered.len() as u32;
        s.registered.clear();
        s.last_dst_rect.clear();
        s.last_clip.clear();
        s.context = None;
    }
    fn retain_windows(&self, windows: &[WindowId]) {
        let mut s = self.inner.lock();
        let before = s.registered.len();
        s.registered.retain(|id, _| windows.contains(id));
        s.unregister_calls += (before - s.registered.len()) as u32;
        s.last_dst_rect.retain(|id, _| windows.contains(id));
        s.last_clip.retain(|id, _| windows.contains(id));
    }
    fn registered_count(&self) -> usize {
        self.inner.lock().registered.len()
    }
}

// Geometry/hit-testing deliberately contain no Win32 calls.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn contains(rect: Rect, x: i32, y: i32) -> bool {
    let (x, y) = (i64::from(x), i64::from(y));
    x >= i64::from(rect.loc.x)
        && y >= i64::from(rect.loc.y)
        && x < i64::from(rect.loc.x) + i64::from(rect.size.w)
        && y < i64::from(rect.loc.y) + i64::from(rect.size.h)
}

#[cfg(any(target_os = "windows", test))]
fn hit_test(
    context: Option<&OverviewContext>,
    tiles: impl IntoIterator<Item = (WindowId, Rect)>,
    x: i32,
    y: i32,
) -> OverviewCommand {
    if let Some(context) = context {
        if !contains(context.bounds, x, y) {
            return OverviewCommand::Close;
        }
        // Focused tile is visually on top when a layout supplies overlapping rects.
        let tiles: Vec<_> = tiles.into_iter().collect();
        if let Some((id, _)) = tiles
            .iter()
            .find(|(id, r)| Some(*id) == context.focused && contains(*r, x, y))
        {
            return OverviewCommand::SelectWindow(*id);
        }
        if let Some((id, _)) = tiles.iter().find(|(_, r)| contains(*r, x, y)) {
            return OverviewCommand::SelectWindow(*id);
        }
        if let Some(ws) = context.workspaces.iter().find(|w| contains(w.rect, x, y)) {
            return OverviewCommand::SelectWorkspace(ws.id);
        }
    } else if let Some((id, _)) = tiles.into_iter().find(|(_, r)| contains(*r, x, y)) {
        return OverviewCommand::SelectWindow(id);
    }
    OverviewCommand::Close
}

/// Clip to the monitor and convert screen -> host coordinates, cropping the
/// source proportionally. Merely clipping rcDestination would squash previews.
///
/// `clip` is the tile's screen-space viewport within its workspace row.
#[cfg(any(target_os = "windows", test))]
fn thumbnail_geometry(
    dst: Rect,
    bounds: Rect,
    source: (i32, i32),
    clip: Option<Rect>,
) -> Option<(Rect, Rect)> {
    if dst.size.w == 0 || dst.size.h == 0 || source.0 <= 0 || source.1 <= 0 {
        return None;
    }
    let clip_bounds = match clip {
        Some(clip) => intersect(bounds, clip)?,
        None => bounds,
    };
    let x = i64::from(dst.loc.x).max(i64::from(clip_bounds.loc.x));
    let y = i64::from(dst.loc.y).max(i64::from(clip_bounds.loc.y));
    let right = (i64::from(dst.loc.x) + i64::from(dst.size.w))
        .min(i64::from(clip_bounds.loc.x) + i64::from(clip_bounds.size.w));
    let bottom = (i64::from(dst.loc.y) + i64::from(dst.size.h))
        .min(i64::from(clip_bounds.loc.y) + i64::from(clip_bounds.size.h));
    if right <= x || bottom <= y {
        return None;
    }
    let sx =
        |v: i64| ((v - i64::from(dst.loc.x)) * i64::from(source.0) / i64::from(dst.size.w)) as i32;
    let sy =
        |v: i64| ((v - i64::from(dst.loc.y)) * i64::from(source.1) / i64::from(dst.size.h)) as i32;
    let src = Rect::new(
        sx(x),
        sy(y),
        (sx(right) - sx(x)).max(1) as u32,
        (sy(bottom) - sy(y)).max(1) as u32,
    );
    Some((
        Rect::new(
            (x - i64::from(bounds.loc.x)) as i32,
            (y - i64::from(bounds.loc.y)) as i32,
            (right - x) as u32,
            (bottom - y) as u32,
        ),
        src,
    ))
}

/// Place the caption above the card when the whole line fits between cards.
/// DWM draws window previews over anything painted inside the card.
fn workspace_caption(card: Rect, previous_bottom: i32, text_height: u32) -> Rect {
    let above = card.loc.y - 5 - text_height as i32;
    let top = if above >= previous_bottom.max(0) + 4 {
        above
    } else {
        card.loc.y + 5
    };
    Rect::new(
        card.loc.x + 6,
        top,
        card.size.w.saturating_sub(12),
        text_height,
    )
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use crate::overlay::overview_pointer::TOUCH_LONG_PRESS_MS;
    use std::sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        OnceLock,
    };
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        BOOL, COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Dwm::{
        DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail,
        DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY,
        DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, GetTextMetricsW,
        InvalidateRect, SetBkMode, SetTextColor, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, HDC,
        PAINTSTRUCT, TEXTMETRICW, TRANSPARENT,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
    use windows::Win32::UI::WindowsAndMessaging::*;

    const DRAG_DWELL: usize = 1;
    const LONG_PRESS: usize = 2;
    const REFRESH: u32 = WM_APP + 0x219;
    const BACKDROP: u32 = 0x0018_1210;
    const WORKSPACE: u32 = 0x0036_2b24;
    const FOCUS: u32 = 0x00ff_c878;
    const HOVER: u32 = 0x00aa_aaa0;

    #[derive(Clone)]
    struct Tile {
        source: isize,
        rect: Option<Rect>,
        /// The workspace rectangle this tile is cropped to (niri draws each
        /// workspace's windows inside that workspace's own rect).
        clip: Option<Rect>,
    }
    #[derive(Clone, Default)]
    struct Scene {
        context: Option<OverviewContext>,
        tiles: HashMap<WindowId, Tile>,
        appearance: OverviewConfig,
        zoom: f64,
    }
    struct Session {
        scene: Mutex<Scene>,
        hwnd: AtomicIsize,
        queued: AtomicBool,
        closed: AtomicBool,
        handler: Arc<Mutex<Option<OverviewHandler>>>,
    }
    impl Session {
        fn wake(&self) {
            let raw = self.hwnd.load(Ordering::Acquire);
            if raw != 0 && !self.queued.swap(true, Ordering::AcqRel) {
                if unsafe { PostMessageW(HWND(raw as *mut _), REFRESH, WPARAM(0), LPARAM(0)) }
                    .is_err()
                {
                    self.queued.store(false, Ordering::Release);
                }
            }
        }
        fn close(&self) {
            {
                let mut keyboard = crate::input::keyboard::ENGINE.lock();
                if !self.closed.swap(true, Ordering::AcqRel) {
                    keyboard.set_overview_open(false);
                }
            }
            self.wake();
        }
        fn command(&self, command: OverviewCommand) {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            // Do not hold any overlay mutex across a callback into the engine.
            let handler = self.handler.lock().clone();
            if let Some(handler) = handler {
                handler(command);
            }
        }
    }

    pub struct DwmThumbnailOverview {
        session: Mutex<Option<Arc<Session>>>,
        handler: Arc<Mutex<Option<OverviewHandler>>>,
    }
    impl DwmThumbnailOverview {
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                session: Mutex::new(None),
                handler: Arc::new(Mutex::new(None)),
            })
        }
        /// Called once daemon engine/backend handles are available. Use a weak
        /// engine reference to avoid an engine -> sink -> engine reference cycle.
        /// Calls execute on the session thread; enter/update/exit never wait on it.
        pub fn set_handler(&self, handler: OverviewHandler) {
            *self.handler.lock() = Some(handler);
        }
        fn publish(&self, update: impl FnOnce(&mut Scene)) {
            if let Some(session) = self.session.lock().as_ref() {
                update(&mut session.scene.lock());
                session.wake();
            }
        }
    }
    impl ThumbnailOverviewSink for DwmThumbnailOverview {
        fn enter(&self) {
            self.exit();
            let session = Arc::new(Session {
                scene: Mutex::new(Scene::default()),
                hwnd: AtomicIsize::new(0),
                queued: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                handler: self.handler.clone(),
            });
            *self.session.lock() = Some(session.clone());
            let worker = session.clone();
            if std::thread::Builder::new()
                .name("wiri-overview-host".into())
                .spawn(move || unsafe { run(worker) })
                .is_err()
            {
                session.close();
            }
        }
        fn register(&self, id: WindowId, source: isize) {
            self.publish(|s| {
                s.tiles
                    .entry(id)
                    .and_modify(|t| t.source = source)
                    .or_insert(Tile {
                        source,
                        rect: None,
                        clip: None,
                    });
            });
        }
        fn update_thumbnail(&self, id: WindowId, rect: Rect) {
            self.update_thumbnail_clipped(id, rect, None);
        }
        fn update_thumbnail_clipped(&self, id: WindowId, rect: Rect, clip: Option<Rect>) {
            self.publish(|s| {
                if let Some(tile) = s.tiles.get_mut(&id) {
                    tile.rect = Some(rect);
                    tile.clip = clip;
                }
            });
        }
        fn set_context(&self, context: OverviewContext) {
            self.publish(|s| s.context = Some(context));
        }
        fn set_appearance(&self, style: OverviewConfig, zoom: f64) {
            self.publish(|s| {
                s.appearance = style;
                s.zoom = zoom;
            });
        }
        fn retain_windows(&self, windows: &[WindowId]) {
            self.publish(|s| s.tiles.retain(|id, _| windows.contains(id)));
        }
        fn exit(&self) {
            if let Some(session) = self.session.lock().take() {
                session.close();
            }
        }
        fn registered_count(&self) -> usize {
            self.session
                .lock()
                .as_ref()
                .map(|s| s.scene.lock().tiles.len())
                .unwrap_or(0)
        }
    }
    impl Drop for DwmThumbnailOverview {
        fn drop(&mut self) {
            self.exit();
        }
    }

    struct Thumbnail {
        source: isize,
        handle: isize,
    }
    struct Host {
        session: Arc<Session>,
        scene: Scene,
        bounds: Rect,
        thumbnails: HashMap<WindowId, Thumbnail>,
        hovered: Option<WindowId>,
        background: Vec<u32>,
        wallpaper: wallpaper::Cache,
        pointer: crate::overlay::overview_pointer::Pointer,
        dwell_target: Option<i32>,
        /// The one-shot touch long-press timer is armed (only while a touch is held).
        long_press_armed: bool,
    }
    impl Drop for Host {
        fn drop(&mut self) {
            self.session.hwnd.store(0, Ordering::Release);
            for (_, thumbnail) in self.thumbnails.drain() {
                unsafe {
                    let _ = DwmUnregisterThumbnail(thumbnail.handle);
                }
            }
        }
    }
    impl Host {
        fn visible_tile_rect(&self, id: WindowId) -> Option<Rect> {
            if !self.thumbnails.contains_key(&id) {
                return None;
            }
            let tile = self.scene.tiles.get(&id)?;
            let visible = intersect(tile.rect?, self.bounds)?;
            tile.clip
                .map_or(Some(visible), |clip| intersect(visible, clip))
        }

        fn tiles(&self) -> impl Iterator<Item = (WindowId, Rect)> + '_ {
            self.scene
                .tiles
                .keys()
                .filter_map(|&id| self.visible_tile_rect(id).map(|rect| (id, rect)))
        }
        unsafe fn update(&mut self, hwnd: HWND) {
            let scene = self.session.scene.lock().clone();
            let wallpaper_changed = scene.context.as_ref().is_some_and(|context| {
                let session = self.session.clone();
                self.wallpaper
                    .update(context.bounds, scene.appearance, move || session.wake())
            });
            let shadow_geometry_changed = match (&self.scene.context, &scene.context) {
                (Some(old), Some(new)) => {
                    old.bounds != new.bounds
                        || !old
                            .workspaces
                            .iter()
                            .map(|ws| ws.rect)
                            .eq(new.workspaces.iter().map(|ws| ws.rect))
                }
                (None, None) => false,
                _ => true,
            };
            let background_changed = wallpaper_changed
                || self.background.is_empty()
                || shadow_geometry_changed
                || self.scene.appearance != scene.appearance
                || self.scene.zoom != scene.zoom;
            self.scene = scene;
            for (&id, tile) in &mut self.scene.tiles {
                if let Some(rect) = tile.rect {
                    let dragged = self.pointer.dragged_rect(id, rect);
                    if dragged != rect {
                        // A window dragged in the overview follows the pointer across
                        // workspaces, so its workspace crop no longer applies.
                        tile.clip = None;
                        tile.rect = Some(dragged);
                    }
                }
            }
            if let Some(context) = &self.scene.context {
                self.bounds = context.bounds;
            }
            self.thumbnails.retain(|id, thumbnail| {
                let keep = self.scene.tiles.get(id).map(|t| t.source) == Some(thumbnail.source);
                if !keep {
                    let _ = DwmUnregisterThumbnail(thumbnail.handle);
                }
                keep
            });
            let mut visible_count = 0;
            for (&id, tile) in &self.scene.tiles {
                if let std::collections::hash_map::Entry::Vacant(entry) = self.thumbnails.entry(id)
                {
                    if let Ok(handle) = DwmRegisterThumbnail(hwnd, HWND(tile.source as *mut _)) {
                        entry.insert(Thumbnail {
                            source: tile.source,
                            handle,
                        });
                    }
                }
                let Some(thumbnail) = self.thumbnails.get(&id) else {
                    continue;
                };
                let geometry = tile.rect.and_then(|rect| {
                    let size: SIZE = DwmQueryThumbnailSourceSize(thumbnail.handle).ok()?;
                    thumbnail_geometry(rect, self.bounds, (size.cx, size.cy), tile.clip)
                });
                let mut props = DWM_THUMBNAIL_PROPERTIES {
                    dwFlags: DWM_TNP_VISIBLE,
                    fVisible: BOOL(0),
                    ..Default::default()
                };
                if let Some((dst, src)) = geometry {
                    props.dwFlags |= DWM_TNP_RECTDESTINATION
                        | DWM_TNP_RECTSOURCE
                        | DWM_TNP_OPACITY
                        | DWM_TNP_SOURCECLIENTAREAONLY;
                    props.rcDestination = native_rect(dst);
                    props.rcSource = native_rect(src);
                    props.opacity = super::row_opacity(
                        self.scene
                            .context
                            .as_ref()
                            .map_or(&[][..], |c| &c.workspaces[..]),
                        tile.clip,
                    );
                    props.fVisible = BOOL(1);
                    props.fSourceClientAreaOnly = BOOL(0);
                }
                if DwmUpdateThumbnailProperties(thumbnail.handle, &props).is_ok()
                    && geometry.is_some()
                {
                    visible_count += 1;
                }
            }
            // Session-local properties let the live harness assert real DWM
            // registrations and focus geometry, rather than trusting screenshots.
            property(
                hwnd,
                "WiriOverviewThumbnailCount",
                self.thumbnails.len() as isize,
            );
            property(hwnd, "WiriOverviewVisibleThumbnailCount", visible_count);
            let focused = self.scene.context.as_ref().and_then(|c| c.focused);
            property(
                hwnd,
                "WiriOverviewFocusedWindow",
                focused.map(WindowId::as_isize).unwrap_or(0),
            );
            property(
                hwnd,
                "WiriOverviewWorkspaceCount",
                self.scene
                    .context
                    .as_ref()
                    .map(|c| c.workspaces.len())
                    .unwrap_or(0) as isize,
            );
            if let Some(context) = &self.scene.context {
                for (index, ws) in context.workspaces.iter().enumerate() {
                    let prefix = format!("WiriOverviewWorkspace{index}");
                    for (suffix, value) in [
                        ("Id", ws.id),
                        ("X", ws.rect.loc.x),
                        ("Y", ws.rect.loc.y),
                        ("W", ws.rect.size.w as i32),
                        ("H", ws.rect.size.h as i32),
                    ] {
                        property(hwnd, &format!("{prefix}{suffix}"), value as isize);
                    }
                    // The id `wiri-ctl windows` reports for the workspace (stable across
                    // reordering, unlike the monitor-local key above).
                    property(hwnd, &format!("{prefix}IpcId"), ws.ipc_id as isize);
                }
                let active = context.workspaces.iter().find(|ws| ws.active);
                property(
                    hwnd,
                    "WiriOverviewActiveWorkspace",
                    active.map_or(0, |ws| ws.id) as isize,
                );
                property(
                    hwnd,
                    "WiriOverviewActiveWorkspaceIpcId",
                    active.map_or(0, |ws| ws.ipc_id) as isize,
                );
            }
            let rect = focused
                .and_then(|id| self.scene.tiles.get(&id))
                .and_then(|t| t.rect)
                .unwrap_or_default();
            property(hwnd, "WiriOverviewFocusX", rect.loc.x as isize);
            property(hwnd, "WiriOverviewFocusY", rect.loc.y as isize);
            property(hwnd, "WiriOverviewFocusW", rect.size.w as isize);
            property(hwnd, "WiriOverviewFocusH", rect.size.h as isize);
            // Per-tile destination geometry in draw order (top to bottom, then left to
            // right), so the live harness can read where each column of each workspace row
            // actually sits instead of trusting a screenshot. Session-local like the rest.
            let mut tiles: Vec<(WindowId, Rect)> = self
                .scene
                .tiles
                .iter()
                .filter_map(|(id, tile)| tile.rect.map(|rect| (*id, rect)))
                .collect();
            tiles.sort_by_key(|(id, rect)| (rect.loc.y, rect.loc.x, id.as_isize()));
            property(hwnd, "WiriOverviewTileCount", tiles.len() as isize);
            for (index, (id, rect)) in tiles.iter().enumerate() {
                let prefix = format!("WiriOverviewTile{index}");
                property(hwnd, &format!("{prefix}Window"), id.as_isize());
                property(hwnd, &format!("{prefix}X"), rect.loc.x as isize);
                property(hwnd, &format!("{prefix}Y"), rect.loc.y as isize);
                property(hwnd, &format!("{prefix}W"), rect.size.w as isize);
                property(hwnd, &format!("{prefix}H"), rect.size.h as isize);
            }
            if background_changed {
                self.background = appearance::background(
                    self.bounds,
                    self.scene
                        .context
                        .iter()
                        .flat_map(|c| c.workspaces.iter().map(|ws| ws.rect)),
                    self.scene.appearance,
                    self.scene.zoom,
                    self.wallpaper.pixels(),
                );
                property(
                    hwnd,
                    "WiriOverviewWallpaperLoaded",
                    self.wallpaper.pixels().is_some() as isize,
                );
            }
            property(
                hwnd,
                "WiriOverviewZoomMillionths",
                (self.scene.zoom * 1_000_000.0).round() as isize,
            );
            let [r, g, b, _] = self.scene.appearance.backdrop_color;
            property(
                hwnd,
                "WiriOverviewBackdropRgb",
                ((r as u32) << 16 | (g as u32) << 8 | b as u32) as isize,
            );
            let _ = InvalidateRect(hwnd, None, false);
        }
        unsafe fn paint(&self, hwnd: HWND) {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            appearance::paint(dc, self.bounds, &self.background);
            if let Some(context) = &self.scene.context {
                let mut metrics = TEXTMETRICW::default();
                let _ = GetTextMetricsW(dc, &mut metrics);
                let mut previous_bottom = 0;
                let _ = SetBkMode(dc, TRANSPARENT);
                let _ = SetTextColor(dc, COLORREF(0x00df_d8d0));
                for ws in &context.workspaces {
                    let r = local(ws.rect, self.bounds);
                    fill(
                        dc,
                        r,
                        super::blend_colorref(WORKSPACE, BACKDROP, ws.opacity),
                    );
                    ring(dc, r, if ws.active { HOVER } else { BACKDROP }, 1);
                    let caption =
                        workspace_caption(r, previous_bottom, metrics.tmHeight.max(1) as u32);
                    previous_bottom = r.bottom();
                    let mut text: Vec<u16> = ws.label.encode_utf16().collect();
                    let _ = DrawTextW(
                        dc,
                        &mut text,
                        &mut native_rect(caption),
                        DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
                if let Some(id) = self.hovered.filter(|id| Some(*id) != context.focused) {
                    if let Some(rect) = self.visible_tile_rect(id) {
                        ring(dc, local(rect, self.bounds), HOVER, 2);
                    }
                }
                if let Some(rect) = context.focused.and_then(|id| self.visible_tile_rect(id)) {
                    ring(dc, local(rect, self.bounds), FOCUS, 4);
                }
            }
            let _ = EndPaint(hwnd, &ps);
        }
    }

    unsafe fn refresh(ptr: *mut Host, hwnd: HWND) {
        let session = (*ptr).session.clone();
        session.queued.store(false, Ordering::Release);
        if session.closed.load(Ordering::Acquire) {
            let _ = DestroyWindow(hwnd);
            return;
        }
        (*ptr).update(hwnd);
        let bounds = (*ptr).bounds;
        // SetWindowPos/DestroyWindow may re-enter WndProc. No Host borrow is
        // alive across them, and no engine/scene lock is held here.
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            bounds.loc.x,
            bounds.loc.y,
            bounds.size.w.max(1) as i32,
            bounds.size.h.max(1) as i32,
            SWP_NOACTIVATE,
        );
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }
    fn native_rect(r: Rect) -> RECT {
        RECT {
            left: r.loc.x,
            top: r.loc.y,
            right: r.loc.x.saturating_add(r.size.w.min(i32::MAX as u32) as i32),
            bottom: r.loc.y.saturating_add(r.size.h.min(i32::MAX as u32) as i32),
        }
    }
    fn local(r: Rect, bounds: Rect) -> Rect {
        Rect::new(
            r.loc.x.saturating_sub(bounds.loc.x),
            r.loc.y.saturating_sub(bounds.loc.y),
            r.size.w,
            r.size.h,
        )
    }
    unsafe fn fill(dc: HDC, r: Rect, color: u32) {
        let brush = CreateSolidBrush(COLORREF(color));
        let _ = FillRect(dc, &native_rect(r), brush);
        let _ = DeleteObject(brush);
    }
    /// Outside the thumbnail: DWM composites on top of the host's GDI content.
    unsafe fn ring(dc: HDC, r: Rect, color: u32, width: u32) {
        let d = width as i32;
        fill(
            dc,
            Rect::new(r.loc.x - d, r.loc.y - d, r.size.w + width * 2, width),
            color,
        );
        fill(
            dc,
            Rect::new(
                r.loc.x - d,
                r.loc.y + r.size.h as i32,
                r.size.w + width * 2,
                width,
            ),
            color,
        );
        fill(dc, Rect::new(r.loc.x - d, r.loc.y, width, r.size.h), color);
        fill(
            dc,
            Rect::new(r.loc.x + r.size.w as i32, r.loc.y, width, r.size.h),
            color,
        );
    }
    /// Windows tags touch and pen input it promotes to mouse messages in the message's
    /// extra info (`MI_WP_SIGNATURE`); bit 0x80 distinguishes touch from pen.
    fn is_touch_event() -> bool {
        // SAFETY: reads the current message's extra info on the owning thread.
        let extra = unsafe { GetMessageExtraInfo() }.0 as u32;
        extra & 0xFFFF_FF00 == 0xFF51_5700 && extra & 0x80 != 0
    }
    unsafe fn stop_long_press(host: &mut Host, hwnd: HWND) {
        if host.long_press_armed {
            host.long_press_armed = false;
            let _ = KillTimer(hwnd, LONG_PRESS);
        }
    }
    unsafe fn property(hwnd: HWND, name: &str, value: isize) {
        let _ = SetPropW(hwnd, PCWSTR(wide(name).as_ptr()), HANDLE(value as *mut _));
    }
    unsafe fn register_class() {
        static CLASS: OnceLock<()> = OnceLock::new();
        CLASS.get_or_init(|| {
            let Ok(instance) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
                return;
            };
            let name = wide("WiriThumbnailOverviewHost");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        });
    }
    unsafe fn run(session: Arc<Session>) {
        if session.closed.load(Ordering::Acquire) {
            return;
        }
        register_class();
        let Ok(instance) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
            return;
        };
        let bounds = Rect::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        );
        let mut host = Box::new(Host {
            session: session.clone(),
            scene: Scene::default(),
            bounds,
            thumbnails: HashMap::new(),
            hovered: None,
            background: Vec::new(),
            wallpaper: Default::default(),
            pointer: Default::default(),
            dwell_target: None,
            long_press_armed: false,
        });
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            PCWSTR(wide("WiriThumbnailOverviewHost").as_ptr()),
            PCWSTR(wide("").as_ptr()),
            WS_POPUP,
            bounds.loc.x,
            bounds.loc.y,
            bounds.size.w as i32,
            bounds.size.h as i32,
            None,
            None,
            instance,
            Some((&mut *host as *mut Host).cast()),
        ) else {
            return;
        };
        session.hwnd.store(hwnd.0 as isize, Ordering::Release);
        crate::window::block_out::apply_to(
            crate::window::block_out::Overlay::OverviewHost,
            hwnd.0 as isize,
        );
        // Catches enter/exit racing before window creation; no ready-channel wait.
        refresh(&mut *host, hwnd);
        if !session.closed.load(Ordering::Acquire) {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let mut keyboard = crate::input::keyboard::ENGINE.lock();
            if !session.closed.load(Ordering::Acquire) {
                keyboard.set_overview_open(true);
            }
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // DWM handles and the HWND are destroyed by this thread only.
        if IsWindow(hwnd).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
        session.hwnd.store(0, Ordering::Release);
        session.close();
    }
    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_NCCREATE {
            let create = &*(l.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Host;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, w, l);
        }
        // Do not hold a &mut Host across DestroyWindow/SetWindowPos: they can
        // synchronously re-enter this WndProc on the owning thread.
        match msg {
            REFRESH => {
                refresh(ptr, hwnd);
                LRESULT(0)
            }
            WM_PAINT => {
                (*ptr).paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MOUSEMOVE => {
                let x = (l.0 as u16 as i16 as i32) + (*ptr).bounds.loc.x;
                let y = ((l.0 >> 16) as u16 as i16 as i32) + (*ptr).bounds.loc.y;
                let hit = hit_test((*ptr).scene.context.as_ref(), (*ptr).tiles(), x, y);
                let mut command = None;
                match msg {
                    WM_LBUTTONDOWN => {
                        let anchor = match hit {
                            OverviewCommand::SelectWindow(id) => {
                                (*ptr).scene.tiles.get(&id).and_then(|t| t.rect)
                            }
                            _ => None,
                        };
                        if is_touch_event() {
                            // Windows promotes the primary finger to mouse input. It pans;
                            // resting on a window picks that window up after the long press.
                            (*ptr).pointer.press_touch(hit, x, y);
                            (*ptr).long_press_armed =
                                SetTimer(hwnd, LONG_PRESS, TOUCH_LONG_PRESS_MS, None) != 0;
                        } else {
                            (*ptr).pointer.press(hit, x, y);
                        }
                        (*ptr).pointer.set_anchor(anchor);
                        SetCapture(hwnd);
                    }
                    WM_LBUTTONUP => {
                        command = (*ptr).pointer.release((*ptr).scene.context.as_ref(), x, y);
                        (*ptr).dwell_target = None;
                        let _ = KillTimer(hwnd, DRAG_DWELL);
                        stop_long_press(&mut *ptr, hwnd);
                        let _ = ReleaseCapture();
                        (*ptr).update(hwnd);
                    }
                    WM_RBUTTONDOWN => {
                        (*ptr).pointer.right_press(x);
                        SetCapture(hwnd);
                    }
                    WM_RBUTTONUP => {
                        (*ptr).pointer.right_release();
                        let _ = ReleaseCapture();
                    }
                    _ => {
                        command = (*ptr).pointer.motion(x, y);
                        if !(*ptr).pointer.touch_pending() {
                            stop_long_press(&mut *ptr, hwnd);
                        }
                        let hovered = match hit {
                            OverviewCommand::SelectWindow(id) => Some(id),
                            _ => None,
                        };
                        if (*ptr).hovered != hovered {
                            (*ptr).hovered = hovered;
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                        let target = if (*ptr).pointer.dragging_window().is_some() {
                            (*ptr)
                                .scene
                                .context
                                .as_ref()
                                .and_then(|c| {
                                    c.workspaces
                                        .iter()
                                        .find(|ws| !ws.active && contains(ws.rect, x, y))
                                })
                                .map(|ws| ws.id)
                        } else {
                            None
                        };
                        if (*ptr).dwell_target != target {
                            let _ = KillTimer(hwnd, DRAG_DWELL);
                            (*ptr).dwell_target = target;
                            if target.is_some() {
                                SetTimer(hwnd, DRAG_DWELL, 350, None);
                            }
                        }
                        if (*ptr).pointer.dragging_window().is_some() {
                            (*ptr).update(hwnd);
                        }
                    }
                }
                if let Some(command) = command {
                    (*ptr).session.clone().command(command);
                }
                LRESULT(0)
            }
            WM_TIMER if w.0 == LONG_PRESS => {
                stop_long_press(&mut *ptr, hwnd);
                if (*ptr).pointer.long_press() {
                    // The window is now picked up: show the drag image under the finger.
                    (*ptr).update(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER if w.0 == DRAG_DWELL => {
                let _ = KillTimer(hwnd, DRAG_DWELL);
                if let Some(id) = (*ptr)
                    .dwell_target
                    .take()
                    .filter(|_| (*ptr).pointer.dragging_window().is_some())
                {
                    (*ptr)
                        .session
                        .clone()
                        .command(OverviewCommand::ActivateWorkspace(id));
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                (*ptr).pointer.cancel();
                (*ptr).dwell_target = None;
                let _ = KillTimer(hwnd, DRAG_DWELL);
                stop_long_press(&mut *ptr, hwnd);
                LRESULT(0)
            }
            WM_CONTEXTMENU => LRESULT(0),
            WM_MOUSEWHEEL => {
                let delta = ((w.0 >> 16) as u16) as i16 as i32;
                let commands = (*ptr).pointer.wheel(delta);
                let session = (*ptr).session.clone();
                for command in commands {
                    session.command(command);
                }
                LRESULT(0)
            }
            WM_MOUSEHWHEEL => {
                let delta = ((w.0 >> 16) as u16) as i16 as i32;
                (*ptr)
                    .session
                    .clone()
                    .command(OverviewCommand::ScrollView(delta / 4));
                LRESULT(0)
            }
            WM_KEYDOWN if w.0 == 0x1b => {
                (*ptr).session.clone().command(OverviewCommand::Close);
                LRESULT(0)
            }
            WM_CLOSE => {
                (&(*ptr).session).closed.store(true, Ordering::Release);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, w, l)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

#[cfg(target_os = "windows")]
pub use win::DwmThumbnailOverview;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thumbnail_takes_its_rows_depth_opacity() {
        let mut far = OverviewWorkspace::new(1, Rect::new(100, 500, 600, 300), false);
        far.opacity = 200;
        let near = OverviewWorkspace::new(0, Rect::new(80, 100, 640, 360), true);
        let rows = [near, far];
        assert_eq!(row_opacity(&rows, Some(Rect::new(0, 500, 1366, 300))), 200);
        assert_eq!(row_opacity(&rows, Some(Rect::new(0, 100, 1366, 360))), 255);
        assert_eq!(row_opacity(&rows, None), 255);
        assert_eq!(row_opacity(&[], Some(Rect::new(0, 500, 1366, 300))), 255);
        assert_eq!(blend_colorref(0x0036_2b24, 0x0018_1210, 255), 0x0036_2b24);
        assert_eq!(blend_colorref(0x0036_2b24, 0x0018_1210, 0), 0x0018_1210);
        let half = blend_colorref(0x00ff_0000, 0x0000_00ff, 128);
        assert_eq!((half >> 16) & 0xff, 128);
        assert_eq!(half & 0xff, 127);
    }
    fn context() -> OverviewContext {
        OverviewContext {
            bounds: Rect::new(-1920, 0, 1920, 1080),
            clip_to_workspace: false,
            focused: Some(WindowId::new(1)),
            workspaces: vec![OverviewWorkspace::new(
                2,
                Rect::new(-1800, 100, 900, 400),
                true,
            )],
        }
    }
    #[test]
    fn mock_registration_is_idempotent_and_exit_clears_everything() {
        let sink = MockThumbnailOverview::new();
        sink.enter();
        sink.register(WindowId::new(1), 100);
        sink.register(WindowId::new(1), 100);
        sink.update_thumbnail(WindowId::new(1), Rect::new(4, 5, 6, 7));
        sink.set_context(context());
        assert_eq!(sink.register_calls(), 1);
        assert_eq!(
            sink.last_dst_rect(WindowId::new(1)),
            Some(Rect::new(4, 5, 6, 7))
        );
        assert_eq!(sink.last_context(), Some(context()));
        sink.exit();
        assert_eq!(sink.registered_count(), 0);
        assert_eq!(sink.unregister_calls(), 1);
        assert_eq!(sink.last_context(), None);
        assert_eq!(sink.last_dst_rect(WindowId::new(1)), None);
        sink.enter();
        assert_eq!(sink.enter_calls(), 2);
        assert_eq!(sink.exit_calls(), 1);
    }
    #[test]
    fn new_session_drops_stale_focus_and_geometry() {
        let sink = MockThumbnailOverview::new();
        sink.enter();
        sink.register(WindowId::new(1), 100);
        sink.set_context(context());
        sink.enter();
        assert_eq!(sink.registered_count(), 0);
        assert_eq!(sink.last_context(), None);
        sink.update_thumbnail(WindowId::new(7), Rect::new(1, 2, 3, 4));
        assert_eq!(sink.last_dst_rect(WindowId::new(7)), None);
    }
    #[test]
    fn negative_monitor_origin_is_translated_and_source_is_cropped() {
        let bounds = context().bounds;
        let (dst, src) =
            thumbnail_geometry(Rect::new(-2020, -50, 400, 200), bounds, (800, 400), None).unwrap();
        assert_eq!(dst, Rect::new(0, 0, 300, 150));
        assert_eq!(src, Rect::new(200, 100, 600, 300));
        assert_eq!(
            thumbnail_geometry(Rect::new(1, 0, 400, 200), bounds, (800, 400), None),
            None
        );
        assert_eq!(
            thumbnail_geometry(Rect::new(-1800, 0, 0, 200), bounds, (800, 400), None),
            None
        );
        assert_eq!(
            thumbnail_geometry(Rect::new(-1800, 0, 100, 200), bounds, (0, 400), None),
            None
        );
    }
    #[test]
    fn workspace_caption_clears_previews_and_stays_within_card_width() {
        let card = Rect::new(60, 84, 280, 130);
        let label = workspace_caption(card, 50, 16);
        assert!(label.loc.y >= 54 && label.bottom() < card.loc.y);
        assert!(label.loc.x >= card.loc.x && label.right() <= card.right());
        assert_eq!(workspace_caption(card, 80, 16).loc.y, 89);
        assert_eq!(workspace_caption(Rect::new(0, 1, 8, 12), 0, 16).size.w, 0);
    }

    #[test]
    fn entire_thumbnail_has_uncropped_source() {
        assert_eq!(
            thumbnail_geometry(
                Rect::new(-1800, 100, 400, 200),
                context().bounds,
                (800, 400),
                None
            ),
            Some((Rect::new(120, 100, 400, 200), Rect::new(0, 0, 800, 400)))
        );
    }
    /// niri keeps every workspace's windows inside that workspace's own rectangle,
    /// so a column that runs past the edge is cropped there - and the DWM source
    /// rectangle must be cropped proportionally, not squashed.
    #[test]
    fn thumbnail_cropped_at_a_workspace_edge_keeps_a_proportional_source() {
        let bounds = Rect::new(0, 0, 1366, 768);
        // A 400 px wide thumbnail whose last 125 px stay inside the workspace.
        let ws = Rect::new(342, 192, 683, 384);
        let (dst, src) =
            thumbnail_geometry(Rect::new(900, 192, 400, 384), bounds, (800, 768), Some(ws))
                .expect("the overlapping part is visible");
        assert_eq!(dst, Rect::new(900, 192, 125, 384));
        // 125/400 of the source width is kept, from its left edge.
        assert_eq!(src, Rect::new(0, 0, 250, 768));
        // Nothing left inside the workspace: no thumbnail at all.
        assert_eq!(
            thumbnail_geometry(Rect::new(1100, 192, 100, 100), bounds, (800, 768), Some(ws)),
            None
        );
    }
    #[test]
    fn mouse_targets_window_before_workspace_and_supports_empty_workspace() {
        let c = context();
        let tiles = [(WindowId::new(1), Rect::new(-1750, 150, 100, 100))];
        assert_eq!(
            hit_test(Some(&c), tiles, -1700, 200),
            OverviewCommand::SelectWindow(WindowId::new(1))
        );
        assert_eq!(
            hit_test(Some(&c), tiles, -1100, 200),
            OverviewCommand::SelectWorkspace(2)
        );
        assert_eq!(hit_test(Some(&c), tiles, -1900, 20), OverviewCommand::Close);
        // Half-open edges and out-of-monitor coordinates must not select a tile.
        assert_eq!(
            hit_test(Some(&c), tiles, -1650, 250),
            OverviewCommand::SelectWorkspace(2)
        );
        assert_eq!(hit_test(Some(&c), tiles, 0, 200), OverviewCommand::Close);
    }
    #[test]
    fn keyboard_focus_wins_overlapping_hit_targets() {
        let c = context();
        let tiles = [
            (WindowId::new(2), Rect::new(-1750, 150, 100, 100)),
            (WindowId::new(1), Rect::new(-1750, 150, 100, 100)),
        ];
        assert_eq!(
            hit_test(Some(&c), tiles, -1700, 200),
            OverviewCommand::SelectWindow(WindowId::new(1))
        );
    }
}
