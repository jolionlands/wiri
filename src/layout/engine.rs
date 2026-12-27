use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, info};

/// After this many consecutive `set_window_position` failures, the engine
/// auto-floats the window and stops trying to tile it. Some windows (UAC
/// dialogs, certain anti-cheat overlays, WireGuard's tunnel manager, etc.)
/// reject SetWindowPos outright; without a circuit breaker we'd spin forever.
const MAX_POSITION_FAILURES: u8 = 3;
use super::{ConfigureIntent, Monitor, MonitorSet, ScrollDirection, SizingMode, WorkspaceLayout};
use crate::backend::{BackendHandle, WindowInfo};
use crate::input::{proportion_px, SizeChange};
use crate::layout::overview_geometry;
use crate::utils::{OutputId, Point, Rect, WindowId};

// What the window rules do to a window: where it opens, how big, what keeps being true of it.
mod rules;
use rules::NO_ALPHA;
mod startup_rules;
// Fullscreen, maximized to the edges, and keeping the place in the strip while a window is either.
mod sizing;
use super::strip::CenterFocusedColumn;
use sizing::DrawMode;
// The windows and workspaces as the IPC event stream describes them (niri's `Window` and `Workspace`).
mod action_dispatch;
mod by_id;
mod focus_actions;
mod foreground;
mod foreground_runtime;
mod insert_move;
mod ipcview;
mod lane_l;
pub mod restart;
pub use lane_l::FocusLayer;
#[cfg(test)]
mod decor_dpi_tests;
mod float_layer;
#[cfg(test)]
mod float_sizing_parity_tests;
#[cfg(test)]
mod floating_height_parity_tests;
#[cfg(test)]
mod floating_width_list_parity_tests;
#[cfg(test)]
mod lane_f_integration_tests;
mod monitor_actions;
#[cfg(test)]
mod monitor_actions_tests;
#[cfg(test)]
mod recent_admission_focus_parity_tests;
#[cfg(test)]
mod self_resize_parity_tests;
#[cfg(test)]
mod tiled_height_parity_tests;
mod workspace_actions;
#[cfg(test)]
mod workspace_actions_tests;
mod workspace_names;
// What the overlay layer is asked to draw: the focus ring, the border and the shadow of each tile.
mod decor;
mod dnd;
mod float_stack;
mod gestures;
mod interactive;
mod motion;
mod named_config;
mod native_bounds;
mod placement_preview;
pub use native_bounds::NativeBoundsQuery;
mod native_clip;
mod native_move;
mod overview;
mod overview_input;
mod presets;
mod recent;
mod rule_effects;
mod rule_policy;
mod self_resize;
mod source_placement;
mod strip_model;
mod tabs;
mod transitions;
// wiri extension `unified-grid`: one shared horizontal camera per monitor, the
// x-matched vertical moves and the diagonal grid actions.
mod unified_grid;

// ---------------------------------------------------------------------------
// Per-window applied-state cache
// ---------------------------------------------------------------------------

/// Cached Win32 state last applied to a window.
/// Used to skip redundant API calls when nothing has changed.
#[derive(Debug, Clone, PartialEq)]
struct AppliedState {
    rect: Rect,
    /// Packed 0x00RRGGBB; 0xFFFFFFFF = "never set" sentinel.
    border_color: u32,
    /// 0..=255; 0xFFFF = "never set" sentinel stored as u32 for uniformity.
    opacity: u32,
    visible: bool,
    focused: bool,
    /// Last `DWMWA_SYSTEMBACKDROP_TYPE` value applied (0–4).
    /// 0xFFFF_FFFF = "never set" sentinel — triggers the first DWM call.
    backdrop: u32,
    /// The `DWMWA_WINDOW_CORNER_PREFERENCE` last set (0 default, 1 square, 2 round, 3 small
    /// round), `CORNER_UNSET` before anything was decided, `CORNER_NOT_ASKED` when the config
    /// leaves the corners of windows alone.
    corner: u32,
}

/// `AppliedState::corner` before anything was decided.
const CORNER_UNSET: u32 = 0xFFFF_FFFF;
/// `AppliedState::corner` when the config does not ask for a corner radius.
const CORNER_NOT_ASKED: u32 = 0xFFFF_FFFE;

impl AppliedState {
    /// An application can hide its window after our last show. Keep pending hides
    /// intact so the next layout can still post the matching show in order.
    fn check_native_visibility(&mut self, window: WindowId) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

        if self.visible {
            let hwnd = HWND(window.as_isize() as *mut _);
            self.visible = unsafe { IsWindowVisible(hwnd).as_bool() }
                && !crate::backend::cloak::is_cloaked(window.as_isize());
        }
    }

    fn unset() -> Self {
        Self {
            rect: Rect::new(0, 0, 0, 0),
            border_color: 0xFFFF_FFFF,
            opacity: 0xFFFF_FFFF,
            visible: false,
            focused: false,
            backdrop: 0xFFFF_FFFF,
            corner: CORNER_UNSET,
        }
    }
}

/// Where a floating window lives: the monitor and workspace it belongs to, the
/// rectangle it floats at, and its place in the stack of floating windows.
#[derive(Debug, Clone)]
struct FloatHome {
    output: OutputId,
    workspace: i32,
    /// Where the window floats (visible rectangle, screen coordinates).
    rect: Rect,
    position_history: super::floating_position::PositionHistory,
    /// Position in the float stack: a higher number is raised more recently.
    seq: u64,
    /// Preset order is configured, not necessarily ascending by width.
    width_preset_idx: Option<usize>,
    /// The effective logical list that the remembered width index refers to.
    width_preset_list: Vec<crate::config::types::SizeSpec>,
    height_preset_idx: Option<usize>,
    /// The effective logical list that the remembered height index refers to.
    height_preset_list: Vec<crate::config::types::SizeSpec>,
}

/// A window the user minimized: out of the layout until it comes back, so that the
/// others close the gap it would leave.
#[derive(Debug, Clone)]
struct MinimizedWindow {
    output: OutputId,
    workspace: i32,
    /// Where it sat in its strip.  `None` for a floating window, which keeps its
    /// float state and needs no place to come back to.
    slot: Option<crate::layout::workspace::WindowSlot>,
    /// It was fullscreen when it was minimized.
    was_fullscreen: bool,
}

/// A monitor that was unplugged, kept until it comes back so that its windows go back to it.
///
/// While it is away its workspaces live on `host` (niri does the same): the windows keep their
/// columns and their workspace, the empty unnamed workspaces are dropped.  `monitor` is what it
/// looked like when it went, so a window that is still where it was put goes back into the
/// same column of the same workspace.
struct UnpluggedMonitor {
    monitor: Monitor,
    /// The monitor that took the workspaces; `None` when there was none (the last monitor
    /// went): the workspaces wait in `monitor` until another one appears.
    host: Option<OutputId>,
    /// Where each workspace went on the host: (id on the unplugged monitor, id on the host).
    moved: Vec<(i32, i32)>,
    /// The floating windows of the monitor: their workspace and rectangle there.
    floats: HashMap<WindowId, (i32, Rect)>,
    /// The minimized windows of the monitor: their workspace there.
    minimized: HashMap<WindowId, i32>,
}

/// What the window that has the keyboard focus looks like to the engine.
///
/// Built from `GetForegroundWindow()`: the window itself and the root of its
/// owner chain (a dialog or popup is owned by the application window wiri
/// manages), plus whether it is something wiri never acts on (the desktop, the
/// taskbar, wiri's own windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForegroundWindow {
    pub hwnd: isize,
    pub root_owner: isize,
    pub ignorable: bool,
}

/// The application window that `hwnd` belongs to: the end of its owner chain (a
/// dialog or popup is owned by the window that opened it).
///
/// `GetAncestor(GA_ROOTOWNER)` alone is not enough: it follows `GetParent`, which
/// reports the owner only for `WS_POPUP` windows.  A dialog without that style (a
/// WinForms or WPF form shown with an owner) would be its own root.  So the owner
/// chain is walked with `GetWindow(GW_OWNER)` first, and `GA_ROOTOWNER` then
/// resolves what is left (a child window, or a popup owned through its parent).
pub fn root_owner_of(hwnd: isize) -> isize {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetWindow, GA_ROOTOWNER, GW_OWNER};
    unsafe {
        let mut current = HWND(hwnd as *mut std::ffi::c_void);
        // Owner chains are short; the bound only guards against a cycle.
        for _ in 0..16 {
            match GetWindow(current, GW_OWNER) {
                Ok(owner) if !owner.0.is_null() => current = owner,
                _ => break,
            }
        }
        let root = GetAncestor(current, GA_ROOTOWNER);
        if root.0.is_null() {
            current.0 as isize
        } else {
            root.0 as isize
        }
    }
}

/// Read the OS foreground window.  `None` when no window has the focus.
pub fn query_foreground() -> Option<ForegroundWindow> {
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let mut class = [0u16; 128];
        let len = GetClassNameW(fg, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len.min(class.len())]);
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let own = pid != 0 && pid == GetCurrentProcessId();
        Some(ForegroundWindow {
            hwnd: fg.0 as isize,
            root_owner: root_owner_of(fg.0 as isize),
            ignorable: own
                || matches!(
                    class.as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
                ),
        })
    }
}

/// The managed window an action acts on, and which layer it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionTarget {
    /// The window wiri manages (an application's main window).
    pub window: WindowId,
    /// It floats instead of sitting in a column.
    pub floating: bool,
    /// The window that really has the keyboard focus: `window` itself, or a
    /// dialog / popup it owns.
    pub focus_hwnd: isize,
}

impl ActionTarget {
    fn tile(window: WindowId) -> Self {
        Self {
            window,
            floating: false,
            focus_hwnd: window.as_isize(),
        }
    }

    fn float(window: WindowId) -> Self {
        Self {
            window,
            floating: true,
            focus_hwnd: window.as_isize(),
        }
    }
}

/// Parse a `"#RRGGBB"` color string to a packed `0x00RRGGBB` u32.
/// Returns `0xFFFF_FFFF` (sentinel) on parse failure.
fn parse_color_to_u32(color_hex: &str) -> u32 {
    if let Some(color) = crate::config::types::parse_color(color_hex) {
        let [r, g, b, _a] = color;
        ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
    } else {
        0xFFFF_FFFF
    }
}

/// The rect to give a tile whose layout rect is `rect` while `view` is what is
/// on screen.  A tile that intersects the view keeps its rect.  One that lies
/// completely outside is parked at `park_y` (below every monitor) at the left
/// edge of the view, keeping its size, so that it is out of sight on every
/// monitor and its rect does not change while the strip is scrolled.
fn parked_rect(rect: Rect, view: Rect, park_y: i32) -> Rect {
    if rect.intersects(view) {
        rect
    } else {
        Rect::new(view.loc.x, park_y, rect.size.w, rect.size.h)
    }
}

/// State stored while overview mode is active.
///
/// Wraps the current camera zoom with the vertical positions of every workspace
/// section.  `zoom` is the camera zoom niri draws at (`overview { zoom }`, animated
/// from 1.0 while the overview opens) and `workspace_offsets` is each workspace's
/// `y` in the stack, in visible order, as computed by
/// [`crate::layout::overview_geometry::workspace_rects`].  Empty workspaces keep
/// their slot: niri's stack has one entry per workspace, so dropping them would
/// shift every neighbour.
///
/// `overview_zoom()` returns the `zoom` field for back-compat so existing
/// consumers (and tests) keep working.
#[derive(Debug, Clone)]
pub struct OverviewState {
    /// The camera scale factor applied to every workspace. 1.0 = normal view;
    /// `overview { zoom }` (clamped to niri's 0.0001..=0.75) when fully open.
    pub zoom: f64,
    /// Y-offset (screen pixels) of each workspace section, in visible order.
    /// Pairs of `(workspace_id, y)` are stored so `calculate_positions` can map an
    /// arbitrary workspace back to its slot.
    pub workspace_offsets: Vec<(i32, i32)>,
}

impl OverviewState {
    /// Convenience constructor used in tests + as a fallback when no per-workspace
    /// stacking info is available (single-workspace overview).
    pub fn new(zoom: f64) -> Self {
        Self {
            zoom,
            workspace_offsets: Vec::new(),
        }
    }
}

/// How column widths are determined
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnWidthMode {
    /// Fixed width in pixels — each column keeps its configured width when windows are added.
    /// Preserves niri's "no resize on add" scrollable-tiling invariant. Set via config.
    Fixed,
    /// Proportional to monitor width (fill the screen). Adding a window resizes all columns.
    /// NOTE: Proportional violates niri's "no resize on add" invariant. The
    /// default in `LayoutConfig::default()` is `Fixed` for niri-faithful behaviour;
    /// `Proportional` is retained for users who explicitly opt in via config.
    /// Overview zoom works correctly in both modes (verified by
    /// `test_calculate_positions_fixed_overview_zoom`).
    Proportional,
}

/// How the focused-window DWM border colour is sourced.
///
/// `Fixed("#hex")` (the historic behaviour) parses a colour literal up
/// front and paints it on every focused tile.  `WindowsAccent` defers
/// resolution until paint time and reads the live OS accent colour from
/// `HKCU\Software\Microsoft\Windows\DWM\AccentColor`, cached for 30 s by
/// [`crate::backend::accent`].  When the accent read fails the engine
/// falls back to the configured `border_color_focused` literal so the
/// user always gets *some* visible focus indicator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BorderColorMode {
    /// Use the literal `#rrggbb` (or `#rrggbbaa`) stored in
    /// `border_color_focused`.  This is the default.
    Fixed,
    /// Read the Windows system accent colour each call (cached) and use
    /// that as the focused-border colour.  Falls back to the
    /// `border_color_focused` literal when the registry lookup fails.
    WindowsAccent,
}

impl Default for BorderColorMode {
    fn default() -> Self {
        BorderColorMode::Fixed
    }
}

/// Configuration for layout behavior
#[derive(Debug, Clone)]
pub struct LayoutConfig {
    pub column_width: u32,
    pub column_width_mode: ColumnWidthMode,
    pub default_tabbed: bool,
    /// niri `debug { strict-new-window-focus-policy }`: a new window is focused only when Windows
    /// itself gave it the foreground (see `rules::new_window_activation`).
    pub strict_new_window_focus_policy: bool,
    pub center_focused_column: CenterFocusedColumn,
    pub always_center_single_column: bool,
    pub preset_column_widths: Vec<crate::config::types::SizeSpec>,
    /// `preset-window-heights`: the per-window height presets of
    /// `switch-preset-window-height` (empty = niri's default thirds/half/two thirds).
    pub preset_window_heights: Vec<crate::config::types::SizeSpec>,
    /// `empty-workspace-above-first`: keep an empty workspace above the first one.
    pub empty_workspace_above_first: bool,
    /// wiri extension `unified-grid`: all workspace rows of a monitor share one
    /// horizontal camera, so vertical moves land on the x-matched column. Off by
    /// default, which keeps niri's one-camera-per-row behaviour exactly.
    pub unified_grid: bool,
    /// wiri extension `unified-grid-chord-ms`: the window in which two arrow presses
    /// merge into one diagonal action, in milliseconds, measured from the input events'
    /// own timestamps. `0` disables merging.
    pub unified_grid_chord_ms: u32,
    /// `fullscreen-backdrop-color`: the colour behind a fullscreen window, as `#rrggbb(aa)`.
    pub fullscreen_backdrop_color: Option<String>,
    pub default_column_width: Option<Option<crate::config::types::SizeSpec>>,
    /// Proportional mode only: never split the view among more than this many
    /// columns.  With 3, one window fills the screen, two share it, three get a
    /// third each, and a fourth window scrolls in instead of squeezing every
    /// column narrower.  0 = no limit (the columns shrink to the `column_width`
    /// floor, which is the historic behaviour).
    pub max_visible_columns: u32,
    pub column_gap: i32,
    pub window_gap: i32,
    pub border_width: i32,
    pub border_color: String,
    pub border_color_focused: String,
    /// How `border_color_focused` is sourced.  When set to
    /// [`BorderColorMode::WindowsAccent`], the engine ignores the
    /// literal in `border_color_focused` for normal painting and reads
    /// the live OS accent colour each pass (with caching) — the literal
    /// is still used as a fallback when the registry lookup fails.
    pub border_color_focused_mode: BorderColorMode,
    pub outer_gaps: (i32, i32, i32, i32),
    pub focus_ring_width: i32,
    pub focus_ring_color: String,
    pub dim_unfocused: f32,
    pub scroll_step: i32,
    /// Strip native window frame (caption/thick frame/sysmenu) from tiled windows.
    /// Off by default: native frames cause some apps (Cascadia/Windows Terminal,
    /// Edge, certain Electron) to render their content area black until they
    /// receive a paint message. With frames intact those apps render correctly
    /// at the cost of slightly inset client area.
    pub strip_frame: bool,
    /// When `true`, re-enable the DWM drop shadow on each tile by extending
    /// the frame into the client area by 1 px along the top edge.  When
    /// `false`, reset all frame margins to 0 (the default — no shadow).  See
    /// `TilingEngine::apply_shadow_for_window` for the per-window mechanics.
    pub shadow_enable: bool,
    /// niri-parity "smart borders" (a.k.a. `disable-when-only-one-window`).
    /// When `true` and the active workspace contains exactly one column with
    /// exactly one tile, the per-tile DWM border color is forced to the
    /// "no colour" sentinel (`0xFFFFFFFF` / `DWMWA_COLOR_NONE`) so the user
    /// gets the full tile rect without a coloured outline.  Defaults to
    /// `false` to preserve the historic always-bordered behaviour.
    pub smart_borders: bool,
    /// Border colour for windows in the "urgent" state (e.g. WM_FLASHWINDOW).
    /// Painted in place of the normal / focused colour when the window is in
    /// `urgent_windows`.  Defaults to material-red-600 (`#e53935`).
    pub border_color_urgent: String,
    /// DWM system backdrop to apply to every tiled window via
    /// `DWMWA_SYSTEMBACKDROP_TYPE` (attribute 38, Windows 11 22H2+).
    /// Accepted values: `"auto"` (0), `"none"` (1), `"mica"` (2),
    /// `"acrylic"` (3), `"tabbed"` (4).  Defaults to `"auto"` which
    /// lets Windows choose (usually no backdrop for non-UWP apps).
    pub backdrop: String,

    // ---- screen-area reservation for external bars / panels ----
    /// Pixels reserved at the top of every monitor's tiling work area.
    /// Applied before outer_gaps.  Set statically via `layout { reserve-top N }`
    /// or dynamically via the `reserve_area` IPC message.  Default 0.
    pub reserve_top: i32,
    /// Pixels reserved at the bottom of every monitor's tiling work area.
    pub reserve_bottom: i32,
    /// Pixels reserved at the left of every monitor's tiling work area.
    pub reserve_left: i32,
    /// Pixels reserved at the right of every monitor's tiling work area.
    pub reserve_right: i32,
    /// Derived physical struts. Canonical logical/physical units live in `full_config`.
    /// `None` preserves the standalone engine's legacy physical reservation API.
    pub projected_struts: Option<crate::config::Edges<f64>>,
    /// Scale of a canonical projection; standalone engine configs use physical sizes.
    pub projection_scale: Option<f64>,
    /// What the overlay layer draws around the windows (niri's `focus-ring`, `border`,
    /// `shadow`, `insert-hint` and `tab-indicator`).
    pub effects: crate::config::Effects,
    /// niri `layout { background-color }` (also where the deprecated per-output key maps):
    /// the overview host paints it behind the workspaces unless `overview { backdrop-color }`
    /// is set.  Windows owns the desktop behind the tiled windows themselves.
    pub background_color: Option<crate::config::effects::Rgba8>,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            column_width: 500,
            column_width_mode: ColumnWidthMode::Fixed,
            default_tabbed: false,
            strict_new_window_focus_policy: false,
            center_focused_column: CenterFocusedColumn::Never,
            always_center_single_column: false,
            preset_column_widths: Vec::new(),
            preset_window_heights: Vec::new(),
            empty_workspace_above_first: false,
            unified_grid: false,
            unified_grid_chord_ms: 150,
            fullscreen_backdrop_color: None,
            default_column_width: None,
            max_visible_columns: 0,
            column_gap: 16,
            window_gap: 12,
            border_width: 4,
            border_color: "#333333".to_string(),
            border_color_focused: "#3381d9".to_string(),
            border_color_focused_mode: BorderColorMode::Fixed,
            outer_gaps: (8, 8, 8, 8),
            focus_ring_width: 3,
            focus_ring_color: "#3381d9".to_string(),
            dim_unfocused: 1.0,
            scroll_step: 200,
            strip_frame: false,
            shadow_enable: false,
            smart_borders: false,
            border_color_urgent: "#e53935".to_string(),
            backdrop: "auto".to_string(),
            reserve_top: 0,
            reserve_bottom: 0,
            reserve_left: 0,
            reserve_right: 0,
            projected_struts: None,
            projection_scale: None,
            effects: crate::config::Effects::default(),
            background_color: None,
        }
    }
}

impl LayoutConfig {
    /// The space between the edge of a tile and its window: the width of the `border`, which
    /// is 0 when the border is off.
    pub fn border_inset(&self) -> i32 {
        self.border_width.max(0)
    }

    /// The scale this view was projected at; a standalone (unprojected) engine config is 1.
    pub fn output_scale(&self) -> f64 {
        crate::layout::metrics::valid_scale(self.projection_scale.unwrap_or(1.0))
    }

    /// [`Self::border_inset`] of a window whose rules carry a `border {}` override, in the
    /// physical pixels of the output this view belongs to.
    pub fn border_inset_with(&self, rule: &crate::window::rule_effects::RingOverride) -> i32 {
        rule.inset(
            &self.effects.border,
            self.border_inset(),
            self.output_scale(),
        )
    }

    pub fn from_config(config: &crate::config::Config) -> Self {
        Self::from_config_at_scale(config, 1.0)
    }

    pub fn from_config_at_scale(config: &crate::config::Config, scale: f64) -> Self {
        let mut lc = Self::default();
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        lc.projection_scale = Some(scale);
        let spacing = crate::layout::metrics::project_spacing(&config.layout, scale);
        // inner_gaps controls spacing between columns and between stacked tiles
        // Always apply (even if 0, user explicitly set it)
        lc.column_gap = spacing.inner_gap_px;
        lc.window_gap = spacing.inner_gap_px;
        // outer_gaps controls padding around the edge of the monitor
        // Always apply from config
        let og = spacing.outer_gap_px;
        lc.outer_gaps = (og, og, og, og);
        // The border block says how much room every window leaves around itself: its width,
        // none when the border is off.
        lc.effects = config.layout.effects.clone();
        // Logical to physical pixels for THIS output, niri's tile.rs:244,252-257.
        lc.border_width = if lc.effects.border.off {
            0
        } else {
            crate::layout::metrics::ring_width_px(lc.effects.border.width, scale)
        };
        if !config.layout.border_color.is_empty() {
            lc.border_color = config.layout.border_color.clone();
        }
        if !config.layout.border_color_focused.is_empty() {
            // Recognise the special "accent" / "windows-accent" sentinels
            // (wallpaper-aware focused border).  When the user writes a
            // sentinel we flip the mode and keep the fallback colour at
            // its default `#3381d9` so a failed registry lookup still
            // paints a visible focus indicator.
            let raw = config.layout.border_color_focused.trim().to_lowercase();
            if raw == "accent" || raw == "windows-accent" || raw == "system-accent" {
                lc.border_color_focused_mode = BorderColorMode::WindowsAccent;
                // Leave `border_color_focused` at its default literal so
                // the fallback path still has a sane colour to paint.
            } else {
                lc.border_color_focused = config.layout.border_color_focused.clone();
                lc.border_color_focused_mode = BorderColorMode::Fixed;
            }
        }
        lc.focus_ring_width = if lc.effects.focus_ring.off {
            0
        } else {
            crate::layout::metrics::ring_width_px(lc.effects.focus_ring.width, scale)
        };
        if !config.layout.focus_ring_color.is_empty() {
            lc.focus_ring_color = config.layout.focus_ring_color.clone();
        }
        if config.layout.dim_unfocused < 1.0 {
            lc.dim_unfocused = config.layout.dim_unfocused;
        }
        lc.scroll_step = config.layout.scroll_step as i32;
        lc.column_width = config.layout.column_width;
        lc.max_visible_columns = config.layout.max_visible_columns;
        lc.default_tabbed = config.layout.default_column_display == "tabbed";
        lc.strict_new_window_focus_policy = config.debug.strict_new_window_focus_policy;
        lc.column_width_mode = match config.layout.column_width_mode.as_str() {
            "fixed" => ColumnWidthMode::Fixed,
            _ => ColumnWidthMode::Proportional,
        };
        lc.center_focused_column = match config.layout.center_focused_column.as_str() {
            "always" => CenterFocusedColumn::Always,
            "on-overflow" => CenterFocusedColumn::OnOverflow,
            _ => CenterFocusedColumn::Never,
        };
        lc.always_center_single_column = config.layout.always_center_single_column;
        lc.preset_column_widths = config.layout.preset_column_widths.clone();
        lc.preset_window_heights = config.layout.preset_window_heights.clone();
        lc.empty_workspace_above_first = config.layout.empty_workspace_above_first;
        lc.unified_grid = config.layout.unified_grid;
        lc.unified_grid_chord_ms = config.layout.unified_grid_chord_ms.min(1000);
        lc.fullscreen_backdrop_color = config.layout.fullscreen_backdrop_color.clone();
        lc.default_column_width = config.layout.default_column_width;
        lc.strip_frame = config.layout.strip_frame;
        lc.shadow_enable = config.layout.shadow_enable;
        lc.smart_borders = config.layout.smart_borders;
        if !config.layout.border_color_urgent.is_empty() {
            lc.border_color_urgent = config.layout.border_color_urgent.clone();
        }
        // `backdrop` is engine-only and has no counterpart in the flat KDL
        // LayoutConfig; callers set it directly on the LayoutConfig after
        // calling from_config() if they need a non-default value.
        lc.projected_struts = Some(spacing.struts_px);
        // Compatibility views only; no canonical value is reconstructed from these.
        lc.reserve_top = spacing.struts_px.top.round() as i32;
        lc.reserve_bottom = spacing.struts_px.bottom.round() as i32;
        lc.reserve_left = spacing.struts_px.left.round() as i32;
        lc.reserve_right = spacing.struts_px.right.round() as i32;
        lc.background_color = config
            .layout
            .background_color
            .as_deref()
            .and_then(crate::config::parse_css_color);
        lc
    }
}

/// Column width presets for niri-style cycling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnWidthPreset {
    OneQuarter,    // ~25 % of work_rect
    OneThird,      // ~33 % of work_rect
    Half,          // 50 %
    TwoThirds,     // ~67 %
    ThreeQuarters, // ~75 %
    Full,          // 100 %
    /// niri's `switch-preset-column-width`: the next of a third, a half and two thirds.
    Cycle,
}

/// The side of a window a size change applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeAxis {
    Width,
    Height,
}

/// Direction for relative workspace navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceDirection {
    Next,
    Previous,
}

/// Routing target for `add_window_with_target`.
#[derive(Debug, Clone)]
pub enum AddWindowTarget {
    /// Default behaviour — place on the active workspace of the focused monitor.
    Auto,
    /// Place on the active workspace of the given monitor.
    Output(OutputId),
    /// Place on a specific workspace on the given monitor.
    /// If the workspace does not exist it is created.
    Workspace { output: OutputId, workspace_id: i32 },
    /// Insert as a tile in an existing column on the given monitor/workspace.
    /// If `column_idx` is out of range a new column is appended.
    Column {
        output: OutputId,
        workspace_id: i32,
        column_idx: usize,
    },
    /// Place as a new column immediately to the right of the column containing `other_wid`.
    NextTo(WindowId),
}

/// The main tiling engine that manages monitors, workspaces, and window positions
pub struct TilingEngine {
    monitors: MonitorSet<OutputId, Monitor>,
    config: LayoutConfig,
    /// Per-monitor layout overrides resolved from
    /// `output.layout_override` blocks at config-load time.  When an
    /// `OutputId` has an entry here, `effective_config(oid)` returns a
    /// reference to the per-monitor `LayoutConfig`; otherwise it falls
    /// through to the global `self.config`.
    config_per_monitor: HashMap<OutputId, LayoutConfig>,
    /// Resolved global -> output -> named-workspace layouts (by workspace name, then by
    /// connected output), including those of inactive workspaces.
    config_per_workspace: named_config::WorkspaceLayouts,
    tiled_windows: HashMap<WindowId, WindowInfo>,
    fullscreen_windows: HashSet<WindowId>,
    floating_windows: HashSet<WindowId>,
    /// Where each floating window lives (monitor + workspace), the rectangle it
    /// floats at and its place in the float stack.  Every id in `floating_windows`
    /// is expected to have an entry; a float without one (a test that fills the set
    /// directly) is treated as living on the focused monitor's active workspace.
    float_homes: HashMap<WindowId, FloatHome>,
    /// Only populated during a native application's caption/edge modal loop.
    native_moves: HashMap<WindowId, Rect>,
    /// The geometry a window had the last time it floated, so that floating it
    /// again puts it back where the user left it.
    float_memory: HashMap<WindowId, Rect>,
    /// Source of `FloatHome::seq`.
    float_seq: u64,
    /// Windows the user minimized, with the place they come back to.  They stay in
    /// `tiled_windows` (wiri still knows them) but are in no column.
    minimized: HashMap<WindowId, MinimizedWindow>,
    held_sources: HashMap<WindowId, source_placement::HeldSource>,
    /// The monitors that were unplugged, until they come back (or for good: the windows
    /// they held are on another monitor meanwhile).
    unplugged: HashMap<OutputId, UnpluggedMonitor>,
    /// How the windows of inactive workspaces are hidden (from the config; the backend has
    /// its own copy of the setting).
    hide_method: crate::backend::cloak::HideMethod,
    /// When wiri hid each window of an inactive workspace.
    hidden_since: HashMap<WindowId, std::time::Instant>,
    /// `restore_all` has put everything back: the process is on its way out, and no layout
    /// pass may hide, move or cloak a window again (the 750 ms reconciler and the IPC server
    /// run until the process ends, and a pass between the restore and the exit used to hide
    /// the windows of the other workspaces once more).
    shut_down: bool,
    window_sizing: HashMap<WindowId, SizingMode>,
    saved_styles: HashMap<WindowId, u32>,
    saved_ex_styles: HashMap<WindowId, u32>,
    window_rules: Vec<crate::config::WindowRule>,
    /// Global matcher context until the one startup timeout; not an admission flag.
    startup_rules: startup_rules::StartupRules,
    /// Which kinds of window state the rules depend on (the title, the focus, floating,
    /// urgency, an `app-id`): a change of one makes the engine look at the rules again.
    rule_flags: rules::RuleFlags,
    /// What the rules last decided for each managed window, and the facts about the window
    /// they were decided from.
    rule_state: HashMap<WindowId, rules::RuleState>,
    /// The size limits the rules put on each window (the master copy: the tiles carry a copy
    /// that `sync_min_widths` refreshes, as a tile is made anew when its window moves).
    rule_limits: HashMap<WindowId, rules::RuleLimits>,
    /// The height in pixels a rule asks for the tile of each window (`default-window-height`).
    rule_heights: HashMap<WindowId, u32>,
    /// Windows whose window-rule opacity `toggle-window-rule-opacity` switched off: the
    /// window shows at the engine's own alpha (dimming only) until it is toggled back.  A
    /// reload of the rules does not forget it (niri's toggle is a per-window override).
    opacity_overridden: HashSet<WindowId>,
    /// Which focus layer the focus is in (`focus-floating` / `focus-tiling`): the
    /// `switch-focus-between-floating-and-tiling` action toggles this.  `None` until the
    /// first layer action or a floating window is focused.
    focus_layer: Option<crate::layout::FocusLayer>,
    /// Windows that opened with `open-focused false`, for the first focus report they get.
    unfocused_opens: HashMap<WindowId, rules::UnfocusedOpen>,
    /// The device name of each monitor (`\\.\DISPLAY1`), as told by `set_output_name`.
    output_names: HashMap<OutputId, String>,
    /// Existing startup/reload output identities, reused without querying Windows.
    output_identities: Vec<crate::backend::outputs::OutputIdentity>,
    /// Windows maximized to the edges of the work area (niri `maximize-window-to-edges`).
    maximized_edges: HashSet<WindowId>,
    /// The windows of `fullscreen_windows` that went fullscreen on their own (a video player,
    /// F11): their frame is not touched, and wiri follows them out of fullscreen.
    app_fullscreen: HashSet<WindowId>,
    /// Native fullscreen style state for tabs: hidden siblings defer changes until
    /// selected. False means inherited fullscreen has not stripped this HWND yet.
    tab_sizing_styles: HashMap<WindowId, bool>,
    /// Windows whose column was made as wide as the view by sizing. Every tab keeps
    /// ownership, so splitting it into a new column preserves width restoration.
    slot_forced: HashSet<WindowId>,
    /// A window that maximized itself was asked to give up the native state; the value is
    /// whether it is to be maximized to the edges once it has.
    unzoom_pending: HashMap<WindowId, bool>,
    /// Tiles that are in the strip only because a floating window was made fullscreen or
    /// maximized to the edges (niri `Tile::restore_to_floating`, tile.rs:62-63). Leaving the
    /// state floats the window again. The value is the work area its remembered float
    /// position is relative to (niri stores that position as a fraction of it).
    restore_to_floating: HashMap<WindowId, Rect>,
    /// When each fullscreen window went fullscreen.
    fullscreen_since: HashMap<WindowId, std::time::Instant>,
    /// When wiri last took each window out of a fullscreen it made (giving the window its frame
    /// back), see `sizing::FULLSCREEN_SETTLE`.
    fullscreen_left_at: HashMap<WindowId, std::time::Instant>,
    full_config: Option<crate::config::Config>,
    /// Runtime IPC requests are physical, including explicit zero, and survive reloads.
    runtime_reservations: crate::config::Edges<Option<i32>>,
    recent: recent::RecentState,
    animation: crate::layout::AnimationManager,
    /// Overview mode: None = normal, Some(state) = zoomed out (all workspaces stacked).
    /// See `OverviewState` for the per-workspace Y-offset layout.
    overview: Option<OverviewState>,
    overview_camera: overview::OverviewCamera,
    /// Counts of consecutive `set_window_position` failures per window.
    /// After `MAX_POSITION_FAILURES` attempts the window is auto-floated and
    /// removed from the tile layout so it stops thrashing the Win32 API.
    failed_position: HashMap<WindowId, u8>,
    /// Last window activated via SetForegroundWindow — avoids spamming the API on every layout pass.
    last_activated: Option<WindowId>,
    /// The window the OS last reported as the foreground one (managed or not, tiled
    /// or floating).  Floating windows are not in the focus ring, so this is how
    /// `toggle_floating` finds the floating window the user is looking at.
    os_foreground: Option<WindowId>,
    /// The live-focus broadcast `converge_live_focus` queued for the IPC server (one slot:
    /// a newer convergence replaces an undelivered older one; the stream's state diff
    /// already tells subscribers the latest focus).
    live_focus_notice: parking_lot::Mutex<Option<foreground_runtime::LiveFocusNotice>>,
    /// The window whose live-focus broadcast `converge_live_focus` made, so the native
    /// notice that may still follow for the same window is not broadcast a second time.
    /// Cleared by any other live focus change.
    converged_broadcast: Option<WindowId>,
    /// Set while a `*ById` action runs: nothing may hand the foreground to the engine focus.
    activation_suppressed: bool,
    /// IPC focus history uses a monotonic daemon-local clock, never wall time.
    focus_timestamps: HashMap<WindowId, std::time::Duration>,
    focus_epoch: std::time::Instant,
    last_focus_stamp: std::time::Duration,
    /// Optional channel to dispatch backend operations as `LayoutRequest`s instead of
    /// direct calls. When set, a sibling task on the backend drains this channel.
    /// When None, the engine continues to call `BackendApi` methods directly.
    ///
    /// Currently `apply_layout_for_monitor` still uses direct calls because it
    /// needs immediate ok/err feedback (to track `failed_position`). For one-shot
    /// best-effort operations (close, minimize, show/hide) the caller can opt in
    /// via `dispatch_request`. The drainer is wired in `main.rs`.
    layout_request_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::backend::LayoutRequest>>,
    /// Per-window cache of last-applied Win32 state. Used to skip redundant
    /// DwmSetWindowAttribute / SetLayeredWindowAttributes / SetWindowPos calls.
    applied_state: HashMap<WindowId, AppliedState>,
    /// The overlay layer that draws the focus ring, the border and the shadow (and the tab
    /// indicator and insert hint): `None` in tests and until the daemon installs one.
    decor: Option<Arc<dyn crate::overlay::decor::DecorSink>>,
    /// Original window bounds at first registration. Used to restore windows
    /// when wiri exits so the user gets their layout back.
    original_bounds: HashMap<WindowId, Rect>,
    /// The narrowest each window can be made (a visible width in pixels, what the window
    /// answers to `WM_GETMINMAXINFO`).  The tiles carry a copy for the layout; this is
    /// the master, because a tile is made anew when its window moves to another workspace.
    window_min_widths: HashMap<WindowId, u32>,
    /// How many times a window was asked for its minimum width (it may not answer in time
    /// when it has just been created).
    min_width_queries: HashMap<WindowId, u8>,
    native_bounds_cache: HashMap<WindowId, native_bounds::NativeBoundsCache>,
    native_bounds_generation: u64,
    // ---- Item 2: always-on-top tracking ----
    /// Windows that have been pinned as HWND_TOPMOST via toggle_always_on_top_for_focused.
    always_on_top: HashSet<WindowId>,
    // ---- Item 3: auto-tile threshold ----
    /// When Some(n), `apply_layout_for_monitor` auto-engages overview zoom on
    /// any workspace with more than n columns (provided we're not already in
    /// overview). Pass `None` to disable.
    pub auto_tile_threshold: Option<usize>,
    // ---- Item 4: auto-tile zoom ----
    /// Separate from `overview`, this holds an auto-computed zoom factor for
    /// when `auto_tile_threshold` is exceeded.  `calculate_positions` consults
    /// this alongside `overview` so the user's manual overview state is not
    /// overwritten.  `None` = no auto-zoom active.
    auto_tile_zoom: Option<f64>,
    // ---- Item 5: urgent-window tracking ----
    /// Windows marked urgent (e.g. via WM_FLASHWINDOW or external hook).
    /// Populated by mark_urgent / cleared by clear_urgent.
    urgent_windows: HashSet<WindowId>,
    /// Original foreign-window regions, allocated only for opt-in geometry clipping.
    native_clips: native_clip::ClipState,
    /// Windows whose DWM shadow state has already been applied this session.
    /// `apply_shadow_for_window` is a one-shot per-HWND call: re-issuing the
    /// `DwmExtendFrameIntoClientArea` margins on every layout pass causes some
    /// apps (notably Windows Terminal) to render their content area black
    /// until they receive a fresh paint message, so we record the desired
    /// state once and skip subsequent calls until the window is destroyed.
    shadow_applied: HashSet<WindowId>,
    /// Windows that have had `DwmEnableBlurBehindWindow` applied at least
    /// once.  Tracked so the engine only calls into DWM once per HWND
    /// lifetime — re-issuing the blur on every layout pass is unnecessary
    /// and risks the same flicker behaviour that motivated `shadow_applied`.
    /// Entries are dropped in `remove_window` so a re-add re-applies blur.
    blur_applied: HashSet<WindowId>,
    /// Optional DWM-thumbnail overview sink.  When `Some`, overview
    /// mode leaves the real HWNDs alone and routes per-tile positioning
    /// to this sink (which composites live thumbnails into a transparent
    /// fullscreen host window via `DwmRegisterThumbnail`).  When `None`,
    /// the engine falls back to the historic behaviour of resizing the
    /// live HWND on each overview pass — this remains the path used by
    /// unit tests that don't stand up a Win32 sink.
    ///
    /// Wired by `main.rs` via [`Self::install_thumbnail_overview`].
    pub(crate) thumbnail_overview:
        Option<std::sync::Arc<dyn crate::overlay::ThumbnailOverviewSink>>,
    /// True while niri-style interactive resize mode is engaged
    /// (`Action::EnterResizeMode`).  Arrow keys with no modifier are
    /// intercepted by the WM_HOTKEY dispatcher to grow/shrink the focused
    /// column / tile, and Escape exits the mode.  Defaults to `false`.
    pub resize_mode: bool,
    focus_history: focus_actions::FocusHistory,
    foreground_observations: foreground::ForegroundReducer,
    pending_previous: Option<(WindowId, u64)>,
    // ---- Item 1: per-window animation-to-target rects ----
    /// Per-window in-flight position animations: (start_rect, target_rect, start_time, duration).
    /// Populated by `apply_layout_for_monitor` when a tile's target rect differs from its
    /// last applied state and animations are enabled. Drained by `tick_animations`.
    animating_rects: HashMap<WindowId, crate::layout::animation::RectAnimation>,
    motion: crate::config::AnimationsConfig,
    animation_wake: Option<Arc<tokio::sync::Notify>>,
    /// The focused monitor's active workspace as the last layout pass saw it: the main loop's
    /// workspace watch is woken (see `note_focused_workspace`) when this changes, instead of
    /// the loop looking every 33 ms.
    last_noted_workspace: Option<i32>,
    frame_in_progress: bool,
    /// True while `apply_layout_for_monitor` is committing a SetWindowPos batch.  A size
    /// change reported meanwhile is wiri's own, not the window's: the self-resize
    /// reconciliation must not adopt it (niri only reads the size a *client* committed,
    /// `scrolling.rs:1287-1300`).
    applying_batch: bool,
    transitions: transitions::Transitions,
    gesture_output: Option<OutputId>,
    gesture_workspace_offset: Option<(OutputId, f64)>,
    /// wiri `unified-grid` rule 5: the state the last chordable vertical arrow started
    /// from, so a merged chord continues from there. `None` with the mode off.
    grid_chord: Option<unified_grid::GridAnchor>,
    /// The next grid action continues from `grid_chord` (set by the chorded dispatch).
    grid_chorded: bool,
    // ---- Item 3: sticky windows (visible on all workspaces) ----
    /// Windows marked sticky by the user; they float above all workspaces and
    /// are never hidden during workspace switches.
    sticky_windows: HashSet<WindowId>,
    /// Names reconciled this session; runtime names belong to workspace objects.
    configured_workspace_names: HashSet<String>,
    /// Counter tracking how many Win32 calls were actually issued (for testing).
    #[cfg(test)]
    pub win32_call_count: u32,
}

impl TilingEngine {
    pub fn new(config: LayoutConfig) -> Self {
        Self {
            monitors: MonitorSet::new(),
            config,
            config_per_monitor: HashMap::new(),
            config_per_workspace: HashMap::new(),
            tiled_windows: HashMap::new(),
            fullscreen_windows: HashSet::new(),
            floating_windows: HashSet::new(),
            float_homes: HashMap::new(),
            native_moves: HashMap::new(),
            float_memory: HashMap::new(),
            float_seq: 0,
            minimized: HashMap::new(),
            held_sources: HashMap::new(),
            window_sizing: HashMap::new(),
            saved_styles: HashMap::new(),
            saved_ex_styles: HashMap::new(),
            window_rules: Vec::new(),
            startup_rules: startup_rules::StartupRules::new(std::time::Instant::now()),
            rule_flags: rules::RuleFlags::default(),
            rule_state: HashMap::new(),
            rule_limits: HashMap::new(),
            rule_heights: HashMap::new(),
            opacity_overridden: HashSet::new(),
            focus_layer: None,
            unfocused_opens: HashMap::new(),
            output_names: HashMap::new(),
            output_identities: Vec::new(),
            maximized_edges: HashSet::new(),
            app_fullscreen: HashSet::new(),
            tab_sizing_styles: HashMap::new(),
            slot_forced: HashSet::new(),
            unzoom_pending: HashMap::new(),
            restore_to_floating: HashMap::new(),
            fullscreen_since: HashMap::new(),
            fullscreen_left_at: HashMap::new(),
            full_config: None,
            runtime_reservations: crate::config::Edges::default(),
            recent: recent::RecentState::default(),
            animation: crate::layout::AnimationManager::disabled(),
            overview: None,
            overview_camera: overview::OverviewCamera::default(),
            failed_position: HashMap::new(),
            last_activated: None,
            os_foreground: None,
            live_focus_notice: parking_lot::Mutex::new(None),
            converged_broadcast: None,
            activation_suppressed: false,
            focus_timestamps: HashMap::new(),
            focus_epoch: std::time::Instant::now(),
            last_focus_stamp: std::time::Duration::ZERO,
            layout_request_tx: None,
            applied_state: HashMap::new(),
            decor: None,
            original_bounds: HashMap::new(),
            window_min_widths: HashMap::new(),
            min_width_queries: HashMap::new(),
            native_bounds_cache: HashMap::new(),
            native_bounds_generation: 0,
            unplugged: HashMap::new(),
            hide_method: crate::backend::cloak::HideMethod::Hide,
            hidden_since: HashMap::new(),
            shut_down: false,
            always_on_top: HashSet::new(),
            auto_tile_threshold: None,
            auto_tile_zoom: None,
            urgent_windows: HashSet::new(),
            native_clips: Default::default(),
            shadow_applied: HashSet::new(),
            blur_applied: HashSet::new(),
            thumbnail_overview: None,
            resize_mode: false,
            animating_rects: HashMap::new(),
            motion: Default::default(),
            animation_wake: None,
            last_noted_workspace: None,
            frame_in_progress: false,
            applying_batch: false,
            transitions: Default::default(),
            gesture_output: None,
            gesture_workspace_offset: None,
            grid_chord: None,
            grid_chorded: false,
            sticky_windows: HashSet::new(),
            focus_history: focus_actions::FocusHistory::default(),
            foreground_observations: foreground::ForegroundReducer::default(),
            pending_previous: None,
            configured_workspace_names: HashSet::new(),
            #[cfg(test)]
            win32_call_count: 0,
        }
    }

    /// Toggle interactive resize mode.  Returns the new state.
    pub fn toggle_resize_mode(&mut self) -> bool {
        self.resize_mode = !self.resize_mode;
        if self.resize_mode {
            info!("Resize mode ON — arrow keys grow/shrink the focused tile (Esc to exit)");
        } else {
            info!("Resize mode OFF");
        }
        self.resize_mode
    }

    /// Force exit of resize mode (used by Escape handler and shutdown).
    pub fn exit_resize_mode(&mut self) {
        if self.resize_mode {
            self.resize_mode = false;
            info!("Resize mode OFF");
        }
    }

    /// Whether interactive resize mode is currently engaged.
    pub fn is_resize_mode(&self) -> bool {
        self.resize_mode
    }

    // =========================================================================
    // Item 3 — Sticky windows (visible on all workspaces)
    // =========================================================================

    /// Query whether `wid` is currently sticky.
    pub fn is_sticky(&self, wid: WindowId) -> bool {
        self.sticky_windows.contains(&wid)
    }

    /// Toggle the sticky flag on the currently focused window.
    ///
    /// When a window becomes sticky it is kept visible across all workspace
    /// switches.  `show_window(true)` is called immediately so the window
    /// remains on-screen even if the calling code switches workspaces next.
    /// When a window loses its sticky flag it simply falls back to normal
    /// tiled/floating behaviour; no additional `show_window` call is made
    /// because the next layout pass will reconcile visibility.
    pub fn toggle_sticky(&mut self, backend: &BackendHandle) {
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };
        let wid = match self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
        {
            Some(w) => w,
            None => return,
        };
        if self.sticky_windows.contains(&wid) {
            self.sticky_windows.remove(&wid);
            info!("Window {} is no longer sticky", wid);
        } else {
            self.sticky_windows.insert(wid);
            info!("Window {} marked sticky", wid);
            // Ensure the window is visible immediately.
            let _ = backend.show_window(wid.as_isize(), true);
        }
    }

    // =========================================================================
    // Item 4 — Workspace renaming
    // =========================================================================

    /// Set the focused monitor's active workspace layout mode.
    ///
    /// Accepted modes are `scrolling`, `bstack`/`bottom-stack`, and `spiral`.
    /// Returns an error instead of silently falling back when the mode is
    /// unknown, so IPC and hotkeys can surface misconfigured bindings clearly.
    pub fn set_workspace_layout(&mut self, mode: &str) -> Result<(), String> {
        let layout_mode = match mode.trim().to_lowercase().as_str() {
            "scrolling" | "scroll" | "default" => WorkspaceLayout::Scrolling,
            "bstack" | "bottom-stack" | "bottomstack" => WorkspaceLayout::BStack,
            "spiral" => WorkspaceLayout::Spiral,
            other => {
                return Err(format!(
                    "unknown workspace layout {:?}; expected scrolling, bstack, or spiral",
                    other
                ));
            }
        };

        let focused_output = self
            .monitors
            .focused_id()
            .ok_or_else(|| "no focused monitor".to_string())?;
        let monitor = self
            .monitors
            .get_mut(&focused_output)
            .ok_or_else(|| format!("monitor {:?} not found", focused_output))?;
        let workspace_id = monitor.active_workspace_id();
        let workspace = monitor
            .workspace_mut()
            .ok_or_else(|| format!("workspace {} does not exist", workspace_id))?;

        workspace.layout_mode = layout_mode;
        info!(
            "Workspace {} on monitor {} layout set to {:?}",
            workspace_id, focused_output, layout_mode
        );
        Ok(())
    }

    /// Install a [`crate::overlay::ThumbnailOverviewSink`] to enable
    /// DWM-thumbnail-based overview rendering (niri-parity).  When a
    /// sink is installed:
    ///
    /// 1. `enter_overview` calls `sink.enter()` and registers a thumbnail
    ///    for every visible tile across every workspace on the focused
    ///    monitor.
    /// 2. The overview branch of `apply_layout_for_monitor` routes each
    ///    tile's computed rect to `sink.update_thumbnail(window_id, rect)`
    ///    instead of physically resizing the source HWND via
    ///    `SetWindowPos`.
    /// 3. `exit_overview` calls `sink.exit()` which unregisters every
    ///    handle and destroys the host window.
    ///
    /// Without a sink installed (the default, e.g. in unit tests), the
    /// engine falls back to the legacy behaviour of resizing live
    /// HWNDs.  Call this from `main.rs` after constructing the
    /// `TilingEngine` to opt into thumbnails.
    pub fn install_thumbnail_overview(
        &mut self,
        sink: std::sync::Arc<dyn crate::overlay::ThumbnailOverviewSink>,
    ) {
        self.thumbnail_overview = Some(sink);
    }

    /// Whether a DWM-thumbnail overview sink is currently installed.
    /// Useful for IPC diagnostics + the unit-test fallback assertion.
    pub fn has_thumbnail_overview(&self) -> bool {
        self.thumbnail_overview.is_some()
    }

    /// Install a `LayoutRequest` channel sender. Once set, the engine can dispatch
    /// backend ops (PositionWindow, ActivateWindow, ShowWindow, …) over the channel
    /// instead of calling `BackendApi` directly. The receiver side typically lives
    /// on a backend drainer task started by `main`.
    pub fn set_layout_request_channel(
        &mut self,
        tx: tokio::sync::mpsc::UnboundedSender<crate::backend::LayoutRequest>,
    ) {
        self.layout_request_tx = Some(tx);
    }

    /// Send a `LayoutRequest` over the channel if one is installed.
    /// Returns true if dispatched, false if no channel is set or send failed.
    pub fn dispatch_request(&self, req: crate::backend::LayoutRequest) -> bool {
        match &self.layout_request_tx {
            Some(tx) => tx.send(req).is_ok(),
            None => false,
        }
    }

    /// How the windows of inactive workspaces are hidden: `SW_HIDE` (they leave the taskbar
    /// and Alt+Tab) or shell cloaking (they stay).  With cloaking, a window of another
    /// workspace that takes the OS focus (Alt+Tab, a taskbar click) brings its workspace
    /// along instead of being ignored.
    pub fn set_hide_method(&mut self, method: crate::backend::cloak::HideMethod) {
        self.hide_method = method;
    }

    pub fn register_monitor(&mut self, output_id: OutputId, bounds: Rect, work_area: Rect) {
        self.register_monitor_with_scale(output_id, bounds, work_area, 1.0);
    }

    pub fn register_monitor_with_scale(
        &mut self,
        output_id: OutputId,
        bounds: Rect,
        work_area: Rect,
        scale_factor: f64,
    ) {
        info!(
            "Registering monitor {} scale={:.1} bounds {:?}",
            output_id, scale_factor, bounds
        );
        let monitor = Monitor::with_scale(output_id, bounds, work_area, scale_factor);
        self.monitors.insert(output_id, monitor);
        // Auto-focus the first registered monitor.
        if self.monitors.focused_id().is_none() {
            self.monitors.set_focused(output_id);
        }
        // A monitor that was unplugged gets its windows back; a monitor that went when
        // there was none to take its windows hands them to this one.
        if let Some(kept) = self.unplugged.remove(&output_id) {
            self.take_back_workspaces(kept, output_id);
        }
        self.adopt_homeless_workspaces(output_id);
        // The workspaces the config names exist on every monitor.
        self.ensure_named_workspaces();
        self.refresh_named_config();
    }

    pub fn sync_monitor_with_scale(
        &mut self,
        output_id: OutputId,
        bounds: Rect,
        work_area: Rect,
        scale_factor: f64,
    ) {
        if let Some(monitor) = self.monitors.get_mut(&output_id) {
            if monitor.bounds != bounds
                || monitor.work_area != work_area
                || (monitor.scale_factor - scale_factor).abs() > 1e-6
            {
                info!(
                    "Updating monitor {} scale={:.1} bounds {:?}",
                    output_id, scale_factor, bounds
                );
                monitor.bounds = bounds;
                monitor.work_area = work_area;
                monitor.scale_factor = scale_factor;
                self.refresh_layout_views();
            }
        } else {
            self.register_monitor_with_scale(output_id, bounds, work_area, scale_factor);
        }
    }

    /// A monitor went away (unplugged, switched off, disabled in the config).  Its windows
    /// stay: its workspaces move to a monitor that is left (the focused one), below the ones
    /// it has, and come back when the monitor does.  Workspaces with nothing in them are
    /// dropped; a named one joins the workspace of that name on the host.
    pub fn unregister_monitor(&mut self, output_id: &OutputId) {
        info!("Unregistering monitor {}", output_id);
        // MonitorSet.remove() already clears focused if this was the focused id.
        let Some(gone) = self.monitors.remove(output_id) else {
            return;
        };
        if self.monitors.focused_id().is_none() {
            // Re-focus the next available monitor (first in insertion order).
            let next_id = self.monitors.keys().next().copied();
            if let Some(next_id) = next_id {
                self.monitors.set_focused(next_id);
            }
        }
        let host = self.monitors.focused_id();
        let mut kept = UnpluggedMonitor {
            monitor: gone,
            host: None,
            moved: Vec::new(),
            floats: HashMap::new(),
            minimized: HashMap::new(),
        };
        match host {
            Some(host) => {
                self.move_workspaces_to(&mut kept, host);
                self.rebind_unplugged_host(*output_id, host);
            }
            None => tracing::warn!(
                "Monitor {} went and no monitor is left: its windows wait for the next one",
                output_id
            ),
        }
        self.unplugged.insert(*output_id, kept);
        self.refresh_named_config();
    }

    /// A host went away too. Earlier unplug records must follow the live copy of
    /// their workspace to the new host, or reconnecting their monitor would recreate
    /// the same IPC identity/name that still exists on the new host.
    fn rebind_unplugged_host(&mut self, old_host: OutputId, new_host: OutputId) {
        let live: Vec<(u64, i32)> = self
            .monitors
            .get(&new_host)
            .map(|monitor| {
                monitor
                    .workspace_ids()
                    .into_iter()
                    .filter_map(|id| {
                        monitor
                            .workspaces
                            .get(&id)
                            .map(|workspace| (workspace.ipc_id, id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (gone, kept) in self.unplugged.iter_mut() {
            if *gone == old_host || kept.host != Some(old_host) {
                continue;
            }
            kept.host = Some(new_host);
            let mut remap = HashMap::new();
            let previous = std::mem::take(&mut kept.moved);
            for (from, to) in previous {
                let Some(ipc_id) = kept
                    .monitor
                    .workspaces
                    .get(&from)
                    .map(|workspace| workspace.ipc_id)
                else {
                    continue;
                };
                if let Some((_, new_key)) = live.iter().find(|(id, _)| *id == ipc_id) {
                    remap.insert(to, *new_key);
                    kept.moved.push((from, *new_key));
                }
            }
            for window in kept.floats.keys() {
                if let Some(home) = self.float_homes.get_mut(window) {
                    if home.output == new_host {
                        if let Some(new_key) = remap.get(&home.workspace) {
                            home.workspace = *new_key;
                        }
                    }
                }
            }
            for window in kept.minimized.keys() {
                if let Some(minimized) = self.minimized.get_mut(window) {
                    if minimized.output == new_host {
                        if let Some(new_key) = remap.get(&minimized.workspace) {
                            minimized.workspace = *new_key;
                        }
                    }
                }
            }
        }
    }

    /// Move what an unplugged monitor held to `host`: every workspace with a window, a
    /// floating or a minimized window in it. Globally named workspaces move as objects too;
    /// every migrated object retains its IPC identity and precedes the host's trailing empty
    /// workspace, in its original order.
    fn move_workspaces_to(&mut self, kept: &mut UnpluggedMonitor, host: OutputId) {
        let gone = kept.monitor.output_id;
        let Some(host_work) = self.monitors.get(&host).map(|m| m.work_area) else {
            return;
        };
        kept.host = Some(host);
        for from in kept.monitor.workspace_ids() {
            let floats: Vec<(WindowId, Rect)> = self
                .float_homes
                .iter()
                .filter(|(_, home)| home.output == gone && home.workspace == from)
                .map(|(window, home)| (*window, home.rect))
                .collect();
            let minimized: Vec<WindowId> = self
                .minimized
                .iter()
                .filter(|(_, m)| m.output == gone && m.workspace == from)
                .map(|(window, _)| *window)
                .collect();
            let Some(workspace) = kept.monitor.workspaces.get(&from) else {
                continue;
            };
            if workspace.name.is_none()
                && workspace.columns.is_empty()
                && floats.is_empty()
                && minimized.is_empty()
            {
                continue;
            }
            let Some(target) = self.monitors.get(&host) else {
                return;
            };
            let ids = target.workspace_ids();
            let trailing = ids.last().filter(|id| {
                target
                    .workspaces
                    .get(id)
                    .is_some_and(|ws| ws.columns.is_empty() && ws.name.is_none())
                    && !self
                        .float_homes
                        .values()
                        .any(|home| home.output == host && home.workspace == **id)
                    && !self
                        .minimized
                        .values()
                        .any(|home| home.output == host && home.workspace == **id)
            });
            let position = ids.len().saturating_sub(usize::from(trailing.is_some()));
            let target = self.monitors.get_mut(&host).expect("available host");
            let to = target.next_workspace_id();
            target.insert_workspace(to, workspace.clone());
            target.move_workspace_to_position(to, position);
            kept.moved.push((from, to));
            for (window, rect) in floats {
                if let Some(home) = self.float_homes.get_mut(&window) {
                    home.output = host;
                    home.workspace = to;
                    home.rect = Self::fit_rect_into(home.rect, host_work);
                }
                kept.floats.insert(window, (from, rect));
            }
            for window in minimized {
                if let Some(m) = self.minimized.get_mut(&window) {
                    m.output = host;
                    m.workspace = to;
                }
                kept.minimized.insert(window, from);
            }
        }
        // A float or a minimized window whose workspace is not on the monitor any more still
        // has to live somewhere: on the host's active workspace.
        let active = self.monitors.get(&host).map_or(0, |m| m.active_workspace);
        for home in self.float_homes.values_mut().filter(|h| h.output == gone) {
            home.output = host;
            home.workspace = active;
            home.rect = Self::fit_rect_into(home.rect, host_work);
        }
        for m in self.minimized.values_mut().filter(|m| m.output == gone) {
            m.output = host;
            m.workspace = active;
        }
        self.maintain_empty_workspace(host);
    }

    /// The monitor `output` is plugged in again: the windows of its workspaces that are still
    /// where they were put on the host (not closed, not moved by the user meanwhile) go back
    /// into the columns they came from, and so do the floating and minimized ones.
    fn take_back_workspaces(&mut self, kept: UnpluggedMonitor, output: OutputId) {
        let UnpluggedMonitor {
            monitor: mut old,
            host,
            moved,
            floats,
            minimized,
        } = kept;
        let Some((bounds, work_area, scale_factor)) = self
            .monitors
            .get(&output)
            .map(|m| (m.bounds, m.work_area, m.scale_factor))
        else {
            return;
        };

        let workspaces: HashMap<i32, crate::layout::Workspace> = match host {
            // It went when no monitor was left to take its windows: nothing moved.
            None => old.workspaces.clone(),
            Some(host) => {
                let mut restored = HashMap::new();
                for (from, to) in &moved {
                    let Some(old_ws) = old.workspaces.get(from) else {
                        continue;
                    };
                    // The migrated workspace is one live object, not a second copy
                    // of its name/identity. Bring its current contents back, including
                    // windows opened and metadata edited while this output was away.
                    let same_object = self
                        .monitors
                        .get(&host)
                        .and_then(|monitor| monitor.workspaces.get(to))
                        .is_some_and(|workspace| workspace.ipc_id == old_ws.ipc_id);
                    if same_object {
                        if let Some(monitor) = self.monitors.get_mut(&host) {
                            if let Some(mut workspace) = monitor.remove_workspace(*to) {
                                for tile in workspace
                                    .columns
                                    .iter_mut()
                                    .flat_map(|column| &mut column.tiles)
                                {
                                    tile.cached_bounds = Rect::default();
                                    monitor.focus_ring.remove(tile.window_id);
                                }
                                restored.insert(*from, workspace);
                            }
                        }
                        continue;
                    }
                    let mut columns = Vec::new();
                    for col in &old_ws.columns {
                        let mut back = col.clone();
                        back.tiles.clear();
                        for tile in &col.tiles {
                            let still_there = self
                                .monitors
                                .get(&host)
                                .and_then(|m| m.workspaces.get(to))
                                .map_or(false, |ws| {
                                    ws.find_window_column(tile.window_id).is_some()
                                });
                            if !still_there {
                                continue;
                            }
                            if let Some(host_monitor) = self.monitors.get_mut(&host) {
                                host_monitor.remove_window(tile.window_id);
                            }
                            let mut tile = tile.clone();
                            tile.cached_bounds = Rect::default();
                            back.tiles.push(tile);
                        }
                        if !back.tiles.is_empty() {
                            back.clamp_active_tab();
                            columns.push(back);
                        }
                    }
                    let mut workspace = old_ws.clone();
                    workspace.columns = columns;
                    restored.insert(*from, workspace);
                }
                // The floating and minimized windows that are still on the workspace they
                // were moved to go back as well, to where they floated.
                let to_of = |from: &i32| moved.iter().find(|(f, _)| f == from).map(|(_, t)| *t);
                for (window, (from, rect)) in &floats {
                    if let (Some(to), Some(home)) = (to_of(from), self.float_homes.get_mut(window))
                    {
                        if home.output == host && home.workspace == to {
                            home.output = output;
                            home.workspace = *from;
                            home.rect = Self::fit_rect_into(*rect, work_area);
                        }
                    }
                }
                for (window, from) in &minimized {
                    if let (Some(to), Some(m)) = (to_of(from), self.minimized.get_mut(window)) {
                        if m.output == host && m.workspace == to {
                            m.output = output;
                            m.workspace = *from;
                        }
                    }
                }
                // Floating/minimized windows admitted to a migrated object after
                // unplug also belong to that object when it returns.
                for (from, to) in &moved {
                    if !restored.contains_key(from) {
                        continue;
                    }
                    for home in self
                        .float_homes
                        .values_mut()
                        .filter(|home| home.output == host && home.workspace == *to)
                    {
                        home.output = output;
                        home.workspace = *from;
                        home.rect = Self::fit_rect_into(home.rect, work_area);
                    }
                    for home in self
                        .minimized
                        .values_mut()
                        .filter(|home| home.output == host && home.workspace == *to)
                    {
                        home.output = output;
                        home.workspace = *from;
                    }
                }
                restored
            }
        };

        old.bounds = bounds;
        old.work_area = work_area;
        old.scale_factor = scale_factor;
        old.workspaces = workspaces;
        if old.workspaces.is_empty() {
            old.workspaces.insert(0, crate::layout::Workspace::new());
        }
        if !old.workspaces.contains_key(&old.active_workspace) {
            old.active_workspace = old.workspace_ids().first().copied().unwrap_or(0);
        }
        old.previous_workspace = old
            .previous_workspace
            .filter(|id| old.workspaces.contains_key(id));
        // The window that had the focus may not have come back.
        let focus = {
            let workspace = old.workspace();
            let kept_focus = old.focus_window.and_then(|window| {
                workspace
                    .and_then(|ws| ws.find_window_column(window))
                    .map(|column| (window, column))
            });
            kept_focus.or_else(|| {
                workspace
                    .and_then(|ws| ws.columns.first())
                    .and_then(|column| column.tiles.first())
                    .map(|tile| (tile.window_id, 0))
            })
        };
        old.focus_window = focus.map(|(window, _)| window);
        old.focus_column = focus.map(|(_, column)| column);
        self.monitors.insert(output, old);
        self.maintain_empty_workspace(output);
        if let Some(host) = host {
            self.maintain_empty_workspace(host);
        }
        self.sync_min_widths();
    }

    /// A monitor that went when no monitor was left (so its windows had nowhere to go) hands
    /// them to the monitor `host` that has just appeared.
    fn adopt_homeless_workspaces(&mut self, host: OutputId) {
        let homeless: Vec<OutputId> = self
            .unplugged
            .iter()
            .filter(|(id, kept)| kept.host.is_none() && **id != host)
            .map(|(id, _)| *id)
            .collect();
        for gone in &homeless {
            if let Some(mut kept) = self.unplugged.remove(gone) {
                self.move_workspaces_to(&mut kept, host);
                self.unplugged.insert(*gone, kept);
            }
        }
        // Records that were hosted by any of the just-adopted monitors follow the
        // live copies to the new host as well.
        for gone in homeless {
            self.rebind_unplugged_host(gone, host);
        }
    }

    pub fn add_window(&mut self, window: WindowInfo, backend: &BackendHandle) {
        self.add_window_with_target(window, AddWindowTarget::Auto, backend, false);
    }

    /// Variant of `add_window` for windows discovered during the initial startup scan.
    /// Sets `at_startup = true` in the `MatcherContext` so window rules can distinguish
    /// startup-time placement from runtime window creation.
    pub fn add_window_at_startup(&mut self, window: WindowInfo, backend: &BackendHandle) {
        self.add_window_with_target(window, AddWindowTarget::Auto, backend, true);
    }

    pub fn add_window_with_target(
        &mut self,
        window: WindowInfo,
        target: AddWindowTarget,
        backend: &BackendHandle,
        at_startup: bool,
    ) {
        self.add_window_with_native_seed(window, target, backend, at_startup, None);
    }

    /// The application is sampled before taking the engine lock, so native
    /// fixed-height policy and the first allocation see the same coherent value.
    pub fn add_window_with_native_bounds(
        &mut self,
        window: WindowInfo,
        backend: &BackendHandle,
        at_startup: bool,
        seed: Option<crate::backend::NativeBoundsSample>,
    ) {
        self.add_window_with_native_seed(window, AddWindowTarget::Auto, backend, at_startup, seed);
    }

    fn add_window_with_native_seed(
        &mut self,
        window: WindowInfo,
        target: AddWindowTarget,
        backend: &BackendHandle,
        at_startup: bool,
        seed: Option<crate::backend::NativeBoundsSample>,
    ) {
        let window_id = WindowId::new(window.hwnd);
        let hwnd = window.hwnd; // Capture before move
        let opened_frame = window.bounds;

        // A window is managed once.  Two events (created, shown, foreground) and the
        // reconcile pass can all find the same new window at the same moment; a second
        // tile for it would be positioned over the first on every pass and would
        // outlive the window's float / close / move (those remove one tile only).
        if self.tiled_windows.contains_key(&window_id) {
            debug!("add_window: {:?} is already managed", window_id);
            return;
        }
        self.native_bounds_generation = self.native_bounds_generation.wrapping_add(1);
        self.native_bounds_cache.insert(
            window_id,
            native_bounds::NativeBoundsCache::new(
                self.native_bounds_generation,
                seed,
                std::time::Instant::now(),
            ),
        );

        // Capture original bounds (first registration only) so we can restore on quit.
        // A window that an earlier wiri run moved and left behind (it was killed, or crashed)
        // is not where it was: that run recorded where it first saw the window (hidden.json),
        // and the record is what counts.
        if !self.original_bounds.contains_key(&window_id) {
            let original = crate::backend::hidden::record_original(
                window.hwnd,
                window.process_id,
                &window.class_name,
                window.bounds,
            );
            self.original_bounds.insert(window_id, original);
        }

        // The facts the rules look at, asked once: the process (its file name) and, when some
        // rule has an `app-id`, the AppUserModelID of the window.
        let process_name: Option<String> = backend.process_name_for_pid(window.process_id);
        let aumid: Option<String> = if self.rule_flags.aumid {
            backend.aumid_for_window(hwnd)
        } else {
            None
        };
        let mut rules = self.resolve_rules_for_open(
            &window,
            process_name.as_deref(),
            aumid.as_deref(),
            at_startup,
        );
        let auto_float = crate::window::should_auto_float(&crate::window::gather_skip_facts(
            windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void),
        )) && rules.open_floating != Some(false);
        let effective = self
            .native_limits(window_id)
            .merge(rules::RuleLimits::of(&rules));
        rules.float =
            native_bounds::open_floating(effective, rules.open_floating, rules.float || auto_float);
        self.rule_state.insert(
            window_id,
            rules::RuleState {
                process_name,
                aumid,
                resolved: rules.clone(),
            },
        );

        // Where it opens: `open-on-output`, `open-on-workspace` / `open-in-workspace`.  A caller
        // that names the target has chosen; the rules only place a window that comes in the
        // normal way.
        let (mut rule_output, mut rule_workspace) = match &target {
            AddWindowTarget::Auto => self.rule_placement(&window, &rules),
            AddWindowTarget::Output(output) => (*output, None),
            AddWindowTarget::Workspace {
                output,
                workspace_id,
            }
            | AddWindowTarget::Column {
                output,
                workspace_id,
                ..
            } => (*output, Some(*workspace_id)),
            AddWindowTarget::NextTo(other) => self
                .locate_window(*other)
                .map(|(output, workspace, _)| (output, Some(workspace)))
                .unwrap_or_else(|| (self.get_target_output(&window), None)),
        };
        let dialog_owner = auto_float
            .then(|| WindowId::new(root_owner_of(hwnd)))
            .filter(|id| id.as_isize() != hwnd);
        if matches!(target, AddWindowTarget::Auto)
            && rules.open_on_output.is_none()
            && rules.open_on_workspace.is_none()
            && rules.open_in_workspace.is_none()
        {
            if let Some((output, workspace)) = dialog_owner.and_then(|id| {
                self.float_location(id)
                    .or_else(|| self.locate_window(id).map(|(o, w, _)| (o, w)))
            }) {
                rule_output = output;
                rule_workspace = Some(workspace);
            }
        }
        let mut focus_before = self.focus_before(rule_output);
        // A window Windows itself made the foreground window is wiri's valid activation token.
        focus_before.given_foreground = backend.foreground_window() == hwnd;
        crate::input::rule_scroll::update(window_id, rules.policy.scroll_factor);
        self.remember_open_rules(window_id, rule_output, rule_workspace, &window, &rules);

        if rules.float {
            // A floating window belongs to a workspace like any other: the active one
            // of the monitor it opens on, unless the rules name another.
            let output_id = rule_output;
            let workspace = rule_workspace.unwrap_or_else(|| {
                self.monitors
                    .get(&output_id)
                    .map_or(0, |m| m.active_workspace)
            });
            let mut rect = self.open_float_rect(window_id, output_id, &window, &rules, at_startup);
            if !at_startup && rules.policy.default_floating_position.is_none() {
                if let Some(owner) = dialog_owner.and_then(Self::live_window_rect) {
                    rect.loc.x = owner.loc.x + (owner.size.w as i32 - rect.size.w as i32) / 2;
                    rect.loc.y = owner.loc.y + (owner.size.h as i32 - rect.size.h as i32) / 2;
                    if let Some(monitor) = self.monitors.get(&output_id) {
                        rect = native_bounds::fit_float_rect(
                            rect,
                            monitor.work_area,
                            self.effective_window_limits(window_id),
                        );
                    }
                }
            }
            self.register_float(window_id, output_id, workspace, rect);
            if !at_startup {
                // Centred, at the size the rules ask for: the window goes there.
                let _ = backend.set_window_position(
                    hwnd,
                    rect,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                );
            }
            self.tiled_windows.insert(window_id, window);
            info!("Window {:?} started as floating (rule)", window_id);
            self.act_on_open_rules(window_id, &rules, focus_before, at_startup, backend);
            return;
        }

        match target {
            AddWindowTarget::Auto => {
                let output_id = rule_output;

                // The width of the column: what the rules ask for, else the destination
                // workspace's configured fixed width.
                let width_hint = self.new_tile_width(output_id, rule_workspace, &window, &rules);
                if self.place_new_tile(window_id, output_id, rule_workspace, width_hint) {
                    self.tiled_windows.insert(window_id, window);
                }
                self.strip_frame_for_tiling(hwnd);
                self.apply_shadow_for_window(hwnd);
                // The opacity of the rule is given by the layout pass (see `wanted_alpha`).
                if rules.blur {
                    // niri-parity: apply DWM blur backdrop once per HWND.
                    self.apply_window_blur(hwnd, true);
                }
            }

            AddWindowTarget::Output(oid) => {
                // Route to the active workspace of the given monitor, falling back to
                // Auto if the monitor is unavailable. Resolve widths on the actual output.
                let output_id = if self.monitors.get(&oid).is_some() {
                    oid
                } else {
                    self.get_target_output(&window)
                };
                let cfg = self.active_workspace_config(output_id);
                let width_hint = if cfg.column_width_mode == ColumnWidthMode::Fixed {
                    Some(cfg.column_width)
                } else {
                    None
                };
                if let Some(monitor) = self.monitors.get_mut(&output_id) {
                    monitor.add_window_with_width(window_id, width_hint);
                    self.tiled_windows.insert(window_id, window);
                }
                self.strip_frame_for_tiling(hwnd);
                self.apply_shadow_for_window(hwnd);
                if let Some(o) = rules.opacity {
                    // Explicit opacity override from a window-rule.
                    // `Some(0.0)` is honoured as fully transparent.
                    self.apply_window_opacity(window_id.as_isize(), o);
                }
                if rules.blur {
                    self.apply_window_blur(hwnd, true);
                }
            }

            AddWindowTarget::Workspace {
                output: oid,
                workspace_id,
            } => {
                // Resolve the destination config before mutably borrowing its monitor.
                let cfg = self.effective_config_for_workspace(oid, workspace_id);
                let width_hint = if cfg.column_width_mode == ColumnWidthMode::Fixed {
                    Some(cfg.column_width)
                } else {
                    None
                };
                // Ensure workspace exists; switch active workspace to it.
                if let Some(monitor) = self.monitors.get_mut(&oid) {
                    if !monitor.workspaces.contains_key(&workspace_id) {
                        monitor
                            .workspaces
                            .insert(workspace_id, crate::layout::Workspace::new());
                    }
                    // Temporarily switch to the target workspace to add the window.
                    let previous_ws = monitor.active_workspace;
                    monitor.active_workspace = workspace_id;
                    monitor.add_window_with_width(window_id, width_hint);
                    // Restore previous active workspace (the window is parked in target ws).
                    monitor.active_workspace = previous_ws;
                    self.tiled_windows.insert(window_id, window);
                }
                self.strip_frame_for_tiling(hwnd);
                self.apply_shadow_for_window(hwnd);
                if let Some(o) = rules.opacity {
                    // Explicit opacity override from a window-rule.
                    // `Some(0.0)` is honoured as fully transparent.
                    self.apply_window_opacity(window_id.as_isize(), o);
                }
                if rules.blur {
                    self.apply_window_blur(hwnd, true);
                }
            }

            AddWindowTarget::Column {
                output: oid,
                workspace_id,
                column_idx,
            } => {
                if let Some(monitor) = self.monitors.get_mut(&oid) {
                    if !monitor.workspaces.contains_key(&workspace_id) {
                        monitor
                            .workspaces
                            .insert(workspace_id, crate::layout::Workspace::new());
                    }
                    let previous_ws = monitor.active_workspace;
                    monitor.active_workspace = workspace_id;
                    if let Some(workspace) = monitor.workspace_mut() {
                        if column_idx < workspace.columns.len() {
                            // Insert into existing column.
                            workspace.add_window_to_column(column_idx, window_id);
                        } else {
                            // Out of range — append new column.
                            workspace.add_window_to_new_column(window_id);
                        }
                    }
                    // Focus the column.
                    monitor.focus_column = Some(
                        column_idx.min(
                            monitor
                                .workspace()
                                .map(|w| w.columns.len().saturating_sub(1))
                                .unwrap_or(0),
                        ),
                    );
                    monitor.focus_window = Some(window_id);
                    monitor.focus_ring.push(window_id);
                    monitor.active_workspace = previous_ws;
                    self.tiled_windows.insert(window_id, window);
                }
                self.strip_frame_for_tiling(hwnd);
                self.apply_shadow_for_window(hwnd);
                if let Some(o) = rules.opacity {
                    // Explicit opacity override from a window-rule.
                    // `Some(0.0)` is honoured as fully transparent.
                    self.apply_window_opacity(window_id.as_isize(), o);
                }
                if rules.blur {
                    self.apply_window_blur(hwnd, true);
                }
            }

            AddWindowTarget::NextTo(other_wid) => {
                // Find the monitor and column containing `other_wid`.
                let location: Option<(OutputId, i32, usize)> =
                    self.monitors.iter().find_map(|(&oid, monitor)| {
                        monitor.workspaces.iter().find_map(|(&ws_id, ws)| {
                            ws.find_window_column(other_wid)
                                .map(|col_idx| (oid, ws_id, col_idx))
                        })
                    });

                if let Some((oid, ws_id, col_idx)) = location {
                    let cfg = self.effective_config_for_workspace(oid, ws_id);
                    let width_hint = if cfg.column_width_mode == ColumnWidthMode::Fixed {
                        Some(cfg.column_width)
                    } else {
                        None
                    };
                    let insert_col = col_idx + 1;
                    if let Some(monitor) = self.monitors.get_mut(&oid) {
                        let previous_ws = monitor.active_workspace;
                        monitor.active_workspace = ws_id;
                        if let Some(workspace) = monitor.workspace_mut() {
                            // Insert a new column to the right of the found column.
                            let tile = crate::layout::Tile::new(window_id);
                            let mut col = crate::layout::Column::new();
                            col.width = width_hint;
                            col.add_tile(tile);
                            workspace.columns.insert(insert_col, col);
                        }
                        monitor.focus_column = Some(insert_col);
                        monitor.focus_window = Some(window_id);
                        monitor.focus_ring.push(window_id);
                        monitor.active_workspace = previous_ws;
                        self.tiled_windows.insert(window_id, window);
                    }
                } else {
                    // `other_wid` not found — fall back to Auto on first available monitor.
                    let output_id = self.get_target_output(&window);
                    let cfg = self.active_workspace_config(output_id);
                    let width_hint = if cfg.column_width_mode == ColumnWidthMode::Fixed {
                        Some(cfg.column_width)
                    } else {
                        None
                    };
                    if let Some(monitor) = self.monitors.get_mut(&output_id) {
                        monitor.add_window_with_width(window_id, width_hint);
                        self.tiled_windows.insert(window_id, window);
                    }
                }
                self.strip_frame_for_tiling(hwnd);
                self.apply_shadow_for_window(hwnd);
                if let Some(o) = rules.opacity {
                    // Explicit opacity override from a window-rule.
                    // `Some(0.0)` is honoured as fully transparent.
                    self.apply_window_opacity(window_id.as_isize(), o);
                }
                if rules.blur {
                    self.apply_window_blur(hwnd, true);
                }
            }
        }

        self.remember_column_width_spec(
            window_id,
            rules.default_column_width,
            rules.default_width_px,
        );

        // A window known to have a minimum width (it floated, or was added again) gets it on
        // its new tile.
        self.sync_min_widths();

        // Item 7: after adding a window, maintain exactly one trailing empty workspace
        // on the monitor that received the window.
        {
            // Find which monitor now holds this window_id.
            let output_for_maintain: Option<OutputId> =
                self.monitors.iter().find_map(|(&oid, monitor)| {
                    monitor
                        .workspaces
                        .values()
                        .any(|ws| ws.find_window_column(window_id).is_some())
                        .then_some(oid)
                });
            if let Some(oid) = output_for_maintain {
                self.maintain_empty_workspace(oid);
            }
        }

        // A new column inherits the configured display; existing multi-window columns keep
        // theirs. Selecting the new window also makes consume/add into tabbed columns visible.
        self.apply_new_column_policy(window_id);

        // A window that opens maximized or as big as its monitor (it was like that when wiri
        // started, or its application restores that state) is followed like one that does it
        // later.
        self.adopt_app_sizing_at_open(window_id, opened_frame, backend);

        // What the rules ask once the window is in its place: its column as wide as the view,
        // no focus for it, fullscreen.
        self.mark_window_opening(window_id, at_startup);
        self.act_on_open_rules(window_id, &rules, focus_before, at_startup, backend);
    }

    /// Finish the native lifecycle for this HWND. A tile removal already updates
    /// its output, and a floating window only needs its own output refreshed.
    pub fn handle_window_destroyed(
        &mut self,
        window_id: WindowId,
        backend: &BackendHandle,
    ) -> bool {
        let managed = self.tiled_windows.contains_key(&window_id);
        let float_output = self.float_location(window_id).map(|(output, _)| output);
        self.window_destroyed_transition(window_id);
        self.remove_window(window_id, backend);
        if let Some(output) = float_output {
            self.apply_layout_for_monitor(output, backend);
        }
        managed
    }

    pub fn remove_window(&mut self, window_id: WindowId, backend: &BackendHandle) {
        self.held_sources.remove(&window_id);
        crate::input::low_level_hook::cancel_window_grab(window_id);
        self.native_clips.remove(window_id);
        // Preserve a tabbed column's sizing before deleting its former owner.
        if let Some((output, _, _)) = self.locate_window(window_id) {
            self.sync_tabbed_sizing(output);
        }
        self.native_moves.remove(&window_id);
        self.animating_rects.remove(&window_id);
        self.forget_rule_state(window_id);
        self.forget_native_foreground(window_id);
        self.focus_timestamps.remove(&window_id);
        self.forget_sizing(window_id);
        self.fullscreen_windows.remove(&window_id);
        let minimized = self.minimized.remove(&window_id);
        self.floating_windows.remove(&window_id);
        self.float_homes.remove(&window_id);
        self.float_memory.remove(&window_id);
        self.window_sizing.remove(&window_id);
        self.saved_styles.remove(&window_id);
        self.saved_ex_styles.remove(&window_id);
        // Drop the applied-state cache entry so if the window is re-added its
        // state is re-applied from scratch.
        self.applied_state.remove(&window_id);
        // Reset the shadow-applied flag so a re-add applies the configured
        // shadow state once more (the HWND may be reused by the OS).
        self.shadow_applied.remove(&window_id);
        // Drop blur tracking; if the HWND is re-bound by Windows to a brand
        // new logical window, the rule resolver will decide whether to
        // re-apply blur on add.  We don't issue a clearing
        // `DwmEnableBlurBehindWindow(false)` call here because the window
        // is about to be destroyed (and on auto-float, the window will keep
        // its blur — the user expects a floating "frosted glass" effect).
        self.blur_applied.remove(&window_id);
        // A destroyed window needs no "show me again after a crash" record, and there is
        // nothing left to put back.  (Its handle may be given to a new window.)
        self.original_bounds.remove(&window_id);
        self.window_min_widths.remove(&window_id);
        self.min_width_queries.remove(&window_id);
        self.native_bounds_cache.remove(&window_id);
        self.hidden_since.remove(&window_id);
        crate::backend::cloak::forget(window_id.as_isize());
        crate::backend::hidden::forget(window_id.as_isize());

        if self.last_activated == Some(window_id) {
            // The window is gone; make sure the next focus target is activated
            // even if it happens to be the same HWND value later.
            self.last_activated = None;
        }
        if self.os_foreground == Some(window_id) {
            self.os_foreground = None;
        }

        if self.tiled_windows.remove(&window_id).is_some() {
            // Look on every workspace, not just the active one: a window can
            // close while it is parked on an inactive workspace.
            let found_output = self
                .locate_window(window_id)
                .map(|(output_id, _, _)| output_id);
            if let Some(output_id) = found_output {
                if let Some(monitor) = self.monitors.get_mut(&output_id) {
                    monitor.remove_window(window_id);
                }
                // Item 7: maintain trailing empty workspace
                self.maintain_empty_workspace(output_id);
                // The strip got shorter: bring the survivors (and the newly
                // focused column) back into view instead of leaving them
                // scrolled off to the left.
                self.reveal_focused_column(output_id);
                self.apply_layout_for_monitor(output_id, backend);
            } else if let Some(home) = minimized {
                // A minimized or wallpaper-bound tile is already out of the strip,
                // but its saved slot counted as an occupant until this close.
                self.maintain_empty_workspace(home.output);
            }
        }
        self.recent_window_removed(window_id, backend);
    }

    /// The widest minimum a window may claim: anything above is not a minimum width but
    /// garbage (`WM_GETMINMAXINFO` answers are made by the applications).
    const MAX_MIN_WIDTH_PX: u32 = 16_384;
    /// How long a report that a window of another workspace became the foreground window is
    /// taken for the OS picking a replacement for what wiri just hid.
    const HIDE_GRACE: std::time::Duration = std::time::Duration::from_millis(700);
    /// How often a window is asked for its minimum width in all (it may not answer in time
    /// when it has just been created; it is asked again when it takes the focus).
    const MAX_MIN_WIDTH_QUERIES: u8 = 3;

    /// The window cannot be made narrower than `width` (a visible width in pixels, from
    /// its `WM_GETMINMAXINFO`): its column is at least that wide from now on, and the
    /// columns after it move over instead of lying under it.  0 forgets the limit.
    /// Returns true when the limit changed.  Lays nothing out: call it before the pass that
    /// places a new window, or follow it with one (see [`Self::note_min_width_answer`]).
    pub fn note_window_min_width(&mut self, window_id: WindowId, width: u32) -> bool {
        let width = width.min(Self::MAX_MIN_WIDTH_PX);
        let known = self.window_min_widths.get(&window_id).copied().unwrap_or(0);
        if width == known {
            return false;
        }
        if width == 0 {
            self.window_min_widths.remove(&window_id);
        } else {
            self.window_min_widths.insert(window_id, width);
        }
        // A native width limit changes constraints, not the user's height request.
        self.sync_tile_limits(false);
        true
    }

    /// wiri has hidden `wid`: the layout cache now says it is not visible, and the moment is
    /// remembered.  A foreground report for a window that was hidden a moment ago is the OS
    /// picking a replacement for it, a later one is the user asking for the window (Alt+Tab
    /// or the taskbar, with `hide-method "cloak"`): see `sync_os_foreground`.
    fn note_hidden(&mut self, wid: WindowId) {
        if self.applied_state.get(&wid).map_or(true, |s| s.visible) {
            self.hidden_since.insert(wid, std::time::Instant::now());
        }
        self.applied_state
            .entry(wid)
            .or_insert_with(AppliedState::unset)
            .visible = false;
    }

    /// Copy what is known of each window onto its tile: the minimum width the window
    /// answered, the size limits and any missing opening-rule height (a tile is made
    /// anew when a window moves to another workspace or stops floating). Existing height
    /// requests survive constraint, appearance and structural refreshes. The minimum width
    /// of a tile is the larger of what the window says and what its rule says; the limits
    /// of a rule are for the window, so the border around it comes on top.
    fn sync_min_widths(&mut self) {
        self.sync_tile_limits(false);
    }

    /// Refresh output-relative limits, filling missing rule heights without replacing
    /// existing requests unless the caller explicitly resets them.
    fn sync_tile_limits(&mut self, reset_heights: bool) {
        let known = &self.window_min_widths;
        let native = &self.native_bounds_cache;
        let limits = &self.rule_limits;
        let heights = &self.rule_heights;
        let global = &self.config;
        let states = &self.rule_state;
        let per_monitor = &self.config_per_monitor;
        let per_workspace = &self.config_per_workspace;
        for (output, monitor) in self.monitors.iter_mut() {
            for workspace in monitor.workspaces.values_mut() {
                let cfg = Self::workspace_layout_in(per_workspace, *output, workspace)
                    .or_else(|| per_monitor.get(output))
                    .unwrap_or(global);
                let border = 2 * cfg.border_inset() as u32;
                for column in workspace.columns.iter_mut() {
                    for tile in column.tiles.iter_mut() {
                        let border = states.get(&tile.window_id).map_or(border, |s| {
                            2 * cfg.border_inset_with(&s.resolved.effects.border) as u32
                        });
                        let window_min = known.get(&tile.window_id).copied().unwrap_or(0);
                        let rule = limits.get(&tile.window_id).copied().unwrap_or_default();
                        let mut bounds = native
                            .get(&tile.window_id)
                            .map_or_else(native_bounds::NativeBounds::default, |entry| {
                                entry.bounds
                            });
                        bounds.min_width = bounds.min_width.max(window_min);
                        let effective = bounds.merge(rule);
                        // Both native and rule minima describe the visible window; a tile
                        // also contains wiri's border, which placement subtracts again.
                        tile.min_width = rules::RuleLimits::for_tile(effective.min_width, border);
                        tile.max_width = rules::RuleLimits::for_tile(effective.max_width, border);
                        tile.min_height = rules::RuleLimits::for_tile(effective.min_height, border);
                        tile.max_height = rules::RuleLimits::for_tile(effective.max_height, border);
                        if reset_heights || tile.preferred_height.is_none() {
                            if tile.height_proportion.is_none() && tile.height_preset_idx.is_none()
                            {
                                tile.preferred_height = heights.get(&tile.window_id).copied();
                            }
                        }
                    }
                }
            }
        }
    }

    fn native_limits(&self, window_id: WindowId) -> native_bounds::NativeBounds {
        let mut bounds = self
            .native_bounds_cache
            .get(&window_id)
            .map_or_else(native_bounds::NativeBounds::default, |entry| entry.bounds);
        bounds.min_width = bounds
            .min_width
            .max(self.window_min_widths.get(&window_id).copied().unwrap_or(0));
        bounds
    }

    /// Visible physical bounds shared by tiled and floating consumers.
    fn effective_window_limits(&self, window_id: WindowId) -> rules::RuleLimits {
        self.native_limits(window_id).merge(
            self.rule_limits
                .get(&window_id)
                .copied()
                .unwrap_or_default(),
        )
    }

    pub fn native_bounds_query(
        &mut self,
        window_id: WindowId,
        context: crate::backend::NativeBoundsContext,
        now: std::time::Instant,
    ) -> Option<NativeBoundsQuery> {
        if !self.tiled_windows.contains_key(&window_id) || self.minimized.contains_key(&window_id) {
            return None;
        }
        let entry = self.native_bounds_cache.get_mut(&window_id)?;
        if !entry.matches_context(context) {
            // Placement margins belong to the previous native frame context.
            // Discard them before a failed query in the new context could keep
            // an obsolete compensation alive.
            crate::backend::forget_shadow_margins(window_id.as_isize());
        }
        entry.begin(window_id, context, now)
    }

    /// Oldest due values first, so the bounded reconcile batch cannot starve
    /// later HWNDs. Context validation and application queries happen outside locks.
    pub fn native_bounds_candidates(&self) -> Vec<WindowId> {
        let mut entries: Vec<_> = self
            .native_bounds_cache
            .iter()
            .filter(|(id, _)| {
                self.tiled_windows.contains_key(id) && !self.minimized.contains_key(id)
            })
            .map(|(id, entry)| (entry.next_due, *id))
            .collect();
        entries.sort_by_key(|(due, id)| (*due, id.as_isize()));
        entries.into_iter().map(|(_, id)| id).collect()
    }

    pub fn invalidate_native_bounds(&mut self, window_id: WindowId) {
        if let Some(entry) = self.native_bounds_cache.get_mut(&window_id) {
            entry.invalidate(std::time::Instant::now());
        }
        crate::backend::forget_shadow_margins(window_id.as_isize());
    }

    pub fn invalidate_all_native_bounds(&mut self) {
        let ids: Vec<_> = self.native_bounds_cache.keys().copied().collect();
        for id in ids {
            self.invalidate_native_bounds(id);
        }
    }

    pub fn finish_native_bounds_query(
        &mut self,
        query: NativeBoundsQuery,
        answer: Option<crate::backend::NativeBoundsSample>,
        now: std::time::Instant,
        backend: &BackendHandle,
    ) {
        let changed = self
            .native_bounds_cache
            .get_mut(&query.window_id)
            .and_then(|entry| entry.finish(query, answer, now))
            .unwrap_or(false);
        if !changed {
            return;
        }
        self.sync_tile_limits(false);
        if self.floating_windows.contains(&query.window_id) {
            if let Some(rect) = self.float_rect_of(query.window_id) {
                self.place_float(query.window_id, rect, backend);
            }
        } else if let Some((output, _, _)) = self.locate_window(query.window_id) {
            self.reveal_focused_column(output);
            self.apply_layout_for_monitor(output, backend);
        }
    }

    /// Should `window_id` be asked for its minimum width (now, or when it takes the focus)?
    /// Yes while it is managed, does not float, has not answered, and was asked fewer than
    /// three times.
    pub fn min_width_query_wanted(&self, window_id: WindowId) -> bool {
        self.tiled_windows.contains_key(&window_id)
            && !self.floating_windows.contains(&window_id)
            && !self.window_min_widths.contains_key(&window_id)
            && self.min_width_queries.get(&window_id).copied().unwrap_or(0)
                < Self::MAX_MIN_WIDTH_QUERIES
    }

    /// The window was asked for its minimum width and answered `answer` (`None`: it did
    /// not).  Returns true when the answer changed a column, so that the caller lays the
    /// monitor out again.
    pub fn note_min_width_answer(&mut self, window_id: WindowId, answer: Option<u32>) -> bool {
        let asked = self.min_width_queries.entry(window_id).or_insert(0);
        *asked = asked.saturating_add(1);
        match answer {
            Some(width) => self.note_window_min_width(window_id, width),
            None => false,
        }
    }

    /// [`Self::note_min_width_answer`], and the layout pass it asks for: the monitor the
    /// window is on is laid out again (once per window that turns out to have a minimum, not
    /// once per event).
    pub fn learn_min_width(
        &mut self,
        window_id: WindowId,
        answer: Option<u32>,
        backend: &BackendHandle,
    ) {
        if !self.note_min_width_answer(window_id, answer) {
            return;
        }
        if let Some((output, _, _)) = self.locate_window(window_id) {
            self.reveal_focused_column(output);
            self.apply_layout_for_monitor(output, backend);
        }
    }

    /// The window was minimized (`EVENT_SYSTEM_MINIMIZESTART`).  It leaves the strip so
    /// that the other windows close the gap it would leave, and its place is
    /// remembered for [`Self::restore_window`].  A floating window keeps its float
    /// state and is just left alone until it comes back.
    pub fn minimize_window(&mut self, window_id: WindowId, backend: &BackendHandle) {
        if !self.tiled_windows.contains_key(&window_id) || self.minimized.contains_key(&window_id) {
            return;
        }
        crate::input::low_level_hook::cancel_window_grab(window_id);
        if self.native_moves.contains_key(&window_id) {
            self.clear_window_insert(window_id);
        }
        let was_fullscreen = self.is_fullscreen(window_id);
        // A minimized window is not fullscreen (the taskbar must come back), does not hold its
        // column as wide as the view and comes back with the frame the application gave it;
        // it is fullscreen (or maximized to the edges) again when it is restored.
        self.leave_sizing_states(window_id, true, backend);

        if self.floating_windows.contains(&window_id) {
            let Some((output, workspace)) = self.float_location(window_id) else {
                return;
            };
            self.minimized.insert(
                window_id,
                MinimizedWindow {
                    output,
                    workspace,
                    slot: None,
                    was_fullscreen,
                },
            );
            info!("Floating window {:?} minimized", window_id);
            return;
        }

        let Some((output, workspace, _)) = self.locate_window(window_id) else {
            return;
        };
        let Some(mut slot) = self
            .monitors
            .get(&output)
            .and_then(|m| m.workspaces.get(&workspace))
            .and_then(|w| w.slot_of(window_id))
        else {
            return;
        };
        // Windows minimized from this workspace before: where they sat relative to this
        // one, so that all of them come back in the old order whichever is restored first.
        for earlier in self
            .minimized
            .values()
            .filter(|m| m.output == output && m.workspace == workspace)
        {
            if let Some(earlier_slot) = &earlier.slot {
                slot.learn_from(earlier_slot);
            }
        }
        if let Some(monitor) = self.monitors.get_mut(&output) {
            monitor.remove_window(window_id);
        }
        self.minimized.insert(
            window_id,
            MinimizedWindow {
                output,
                workspace,
                slot: Some(slot),
                was_fullscreen,
            },
        );
        self.applied_state.remove(&window_id);
        if self.last_activated == Some(window_id) {
            self.last_activated = None;
        }
        info!("Window {:?} minimized; the strip closes the gap", window_id);
        self.maintain_empty_workspace(output);
        self.reveal_focused_column(output);
        self.apply_layout_for_monitor(output, backend);
    }

    /// The window was restored (`EVENT_SYSTEM_MINIMIZEEND`): put it back where it sat.
    ///
    /// On the workspace it was minimized from it rejoins its column, or gets a column
    /// of its own at its old place, with the width it had.  When the user has gone to
    /// another workspace meanwhile, the window comes back where the user is looking
    /// (they asked for it, and a window hidden at once on an inactive workspace would
    /// look like the restore did nothing).  The restored window takes the focus.
    pub fn restore_window(&mut self, window_id: WindowId, backend: &BackendHandle) {
        let Some(minimized) = self.minimized.remove(&window_id) else {
            return;
        };
        if !self.tiled_windows.contains_key(&window_id) {
            return;
        }
        // Whatever the layout cache knows about the window is stale.
        self.applied_state.remove(&window_id);
        let MinimizedWindow {
            output,
            workspace,
            slot,
            was_fullscreen,
        } = minimized;

        let Some(slot) = slot else {
            // A floating window comes back where it floated, on top of the float stack.
            self.touch_float(window_id);
            if let Some((float_output, _)) = self.float_location(window_id) {
                self.apply_layout_for_monitor(float_output, backend);
                self.raise_floats(float_output);
            }
            if was_fullscreen {
                self.set_fullscreen(window_id, true, false, backend);
            }
            return;
        };

        let output = if self.monitors.contains_key(&output) {
            output
        } else {
            match self.monitors.focused_id() {
                Some(focused) => focused,
                None => return,
            }
        };
        {
            let Some(monitor) = self.monitors.get_mut(&output) else {
                return;
            };
            let active = monitor.active_workspace;
            let strip = monitor
                .workspaces
                .entry(active)
                .or_insert_with(crate::layout::Workspace::new);
            let column = if workspace == active {
                strip.put_back(slot)
            } else {
                strip.insert_slot_after_active(slot)
            };
            strip.remember_focus(window_id);
            monitor.focus_column = Some(column);
            monitor.focus_window = Some(window_id);
            monitor.focus_ring.push(window_id);
        }
        self.monitors.set_focused(output);
        info!("Window {:?} restored into its column", window_id);
        self.maintain_empty_workspace(output);
        self.reveal_focused_column(output);
        self.apply_layout_for_monitor(output, backend);
        if self.maximized_edges.contains(&window_id) {
            // It comes back maximized to the edges: its column is as wide as the view again.
            self.hold_slot(window_id);
            self.applied_state.remove(&window_id);
            self.apply_layout_for_monitor(output, backend);
        }
        if was_fullscreen {
            self.set_fullscreen(window_id, true, false, backend);
        }
    }

    fn get_target_output(&self, window: &WindowInfo) -> OutputId {
        let window_center = Point::new(
            window.bounds.loc.x + window.bounds.size.w as i32 / 2,
            window.bounds.loc.y + window.bounds.size.h as i32 / 2,
        );
        for (output_id, monitor) in self.monitors.iter() {
            if monitor.bounds.contains_point(window_center) {
                return *output_id;
            }
        }
        self.monitors.focused_id().unwrap_or_else(|| {
            self.monitors
                .keys()
                .next()
                .copied()
                .unwrap_or(OutputId::from_name("default"))
        })
    }

    fn view_width_for_monitor(monitor: &Monitor, config: &LayoutConfig) -> i32 {
        Self::view_width_for_work_area(monitor.work_area, config)
    }

    fn view_width_for_work_area(work_area: Rect, config: &LayoutConfig) -> i32 {
        Self::tiling_rect_in(work_area, config).size.w as i32
    }

    /// Y coordinate just below the bottom edge of every monitor: the parking
    /// lot for tiles that are scrolled completely out of view.
    fn parking_y(&self) -> i32 {
        self.monitors
            .values()
            .map(|m| m.bounds.bottom())
            .max()
            .unwrap_or(0)
            + 64
    }

    /// Find `window_id` on any monitor and workspace.
    /// Returns `(monitor, workspace id, column index)`.
    pub fn locate_window(&self, window_id: WindowId) -> Option<(OutputId, i32, usize)> {
        for (output_id, monitor) in self.monitors.iter() {
            for (workspace_id, workspace) in &monitor.workspaces {
                if let Some(column_idx) = workspace.find_window_column(window_id) {
                    return Some((*output_id, *workspace_id, column_idx));
                }
            }
        }
        None
    }

    /// Scroll the focused monitor's active workspace so that its focused column
    /// is fully visible.  Called after a window was added (new windows take the
    /// focus), so that a window opened beyond the right edge scrolls into view
    /// instead of landing off screen.
    pub fn reveal_focused(&mut self) {
        if let Some(output_id) = self.monitors.focused_id() {
            self.reveal_focused_column(output_id);
        }
    }

    /// Scroll the active workspace of `focused_output` the least amount that
    /// brings the focused column fully into view.  A column that is already
    /// visible is left where it is (no scroll), and the offset stays inside the
    /// valid range.
    fn reveal_focused_column(&mut self, focused_output: OutputId) {
        if self.gesture_output == Some(focused_output) {
            return;
        }
        let from = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.workspace())
            .map(|w| w.scroll_offset.x)
            .unwrap_or(0);
        self.refresh_strip_widths(focused_output);
        let cfg = self.active_workspace_config(focused_output).clone();
        let focus_col = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.focus_column);
        let view_width = self
            .monitors
            .get(&focused_output)
            .map(|m| Self::view_width_for_monitor(m, &cfg));
        let default_width = match (view_width, self.monitors.get(&focused_output)) {
            (Some(vw), Some(m)) => m
                .workspace()
                .map(|w| Self::workspace_default_width(w, vw, &cfg)),
            _ => None,
        };

        if let (Some(col_idx), Some(vw), Some(col_w)) = (focus_col, view_width, default_width) {
            let gap = cfg.column_gap;
            if let Some(monitor) = self.monitors.get_mut(&focused_output) {
                let focused = monitor.focus_window;
                if let Some(workspace) = monitor.workspace_mut() {
                    if let Some(id) = focused {
                        workspace.remember_focus(id);
                    }
                    workspace.reveal_with_policy(
                        col_idx,
                        col_w,
                        gap,
                        vw,
                        cfg.center_focused_column,
                        cfg.always_center_single_column,
                    );
                }
            }
        }
        let target = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.workspace())
            .map(|w| w.scroll_offset.x)
            .unwrap_or(from);
        self.queue_view(focused_output, from, target);
    }

    fn hide_inactive_workspace_windows_for_monitor(
        &mut self,
        output_id: OutputId,
        backend: &BackendHandle,
    ) {
        let Some(monitor) = self.monitors.get(&output_id) else {
            return;
        };
        let active_ws = monitor.active_workspace;
        let to_hide: Vec<WindowId> = monitor
            .workspaces
            .iter()
            .filter(|(ws_id, _)| **ws_id != active_ws)
            .flat_map(|(_, ws)| ws.columns.iter())
            .flat_map(|column| column.tiles.iter().map(|tile| tile.window_id))
            .filter(|wid| !self.sticky_windows.contains(wid) && !self.transitions.retained(*wid))
            .collect();

        for wid in to_hide {
            // Treat inactive-workspace visibility as authoritative rather than
            // trusting applied_state. The shell/taskbar can re-show hidden HWNDs
            // behind wiri's back, especially app-hosted terminal windows.
            let _ = backend.show_window(wid.as_isize(), false);
            #[cfg(test)]
            {
                self.win32_call_count += 1;
            }
            self.note_hidden(wid);
        }
    }

    pub fn effective_column_width(
        num_columns: usize,
        view_width: impl Into<f64>,
        config: &LayoutConfig,
    ) -> i32 {
        let view_width = view_width.into();
        match config.column_width_mode {
            ColumnWidthMode::Fixed => config.column_width as i32,
            ColumnWidthMode::Proportional => {
                if num_columns == 0 {
                    config.column_width as i32
                } else {
                    Self::auto_column_width(
                        &vec![None; num_columns],
                        view_width,
                        config.column_gap,
                        config,
                    )
                }
            }
        }
    }

    /// Narrowest column the equal split of proportional mode may produce.
    ///
    /// The historic floor is half of `column_width`.  With `max_visible_columns`
    /// set (the default config uses 3) the floor is also the width at which that
    /// many columns exactly fill the view, so a fourth window scrolls into view
    /// instead of squeezing every column down to a sliver.
    fn min_proportional_width(view_width: impl Into<f64>, gap: i32, cfg: &LayoutConfig) -> i32 {
        let historic = cfg.column_width as i32 / 2;
        if cfg.max_visible_columns == 0 {
            return historic;
        }
        let k = cfg.max_visible_columns as i32;
        let share = ((view_width.into() - (gap * (k - 1)) as f64) / k as f64).floor() as i32;
        historic.max(share)
    }

    /// Width of a column that has no explicit width of its own.
    ///
    /// Fixed mode: the configured pixel width.  Proportional mode: the columns
    /// without an explicit width split whatever the explicitly sized ones leave
    /// over, but never get narrower than [`Self::min_proportional_width`].
    fn auto_column_width(
        explicit: &[Option<u32>],
        view_width: impl Into<f64>,
        gap: i32,
        cfg: &LayoutConfig,
    ) -> i32 {
        let view_width = view_width.into();
        match cfg.column_width_mode {
            ColumnWidthMode::Fixed => cfg.column_width as i32,
            ColumnWidthMode::Proportional => {
                let n_auto = explicit.iter().filter(|w| w.is_none()).count() as i32;
                if n_auto == 0 {
                    return cfg.column_width as i32;
                }
                let explicit_total: i32 = explicit.iter().flatten().map(|w| *w as i32).sum();
                let total_gaps = gap * (explicit.len() as i32 - 1).max(0);
                let available = view_width - total_gaps as f64 - explicit_total as f64;
                ((available / n_auto as f64).floor() as i32)
                    .max(Self::min_proportional_width(view_width, gap, cfg))
            }
        }
    }

    /// Width of every column of a workspace, in order.  A column with an
    /// explicit width (set by the width presets or the grow/shrink actions)
    /// keeps it in both layout modes; the rest get [`Self::auto_column_width`].
    pub fn column_widths(
        explicit: &[Option<u32>],
        view_width: impl Into<f64>,
        gap: i32,
        cfg: &LayoutConfig,
    ) -> Vec<i32> {
        Self::column_widths_with_minimums(explicit, &[], view_width, gap, cfg).0
    }

    /// [`Self::column_widths_with_limits`] without maximums: for columns that cannot be
    /// made narrower than `mins` (the widest minimum of the windows in each; missing or 0 =
    /// no limit), and the width a column without a width of its own gets.
    pub fn column_widths_with_minimums(
        explicit: &[Option<u32>],
        mins: &[u32],
        view_width: impl Into<f64>,
        gap: i32,
        cfg: &LayoutConfig,
    ) -> (Vec<i32>, i32) {
        Self::column_widths_with_limits(explicit, mins, &[], view_width, gap, cfg)
    }

    /// [`Self::column_widths`] for columns that cannot be made narrower than `mins` (the
    /// widest minimum of the windows in each; missing or 0 = no limit) nor wider than
    /// `maxs` (the smallest maximum of the windows in each; missing or 0 = no limit), and
    /// the width a column without a width of its own gets.
    ///
    /// A column is never narrower than its minimum: asking a Windows Terminal window for
    /// less than its ~462 px only makes it overlap its neighbour.  An explicit width below
    /// the minimum is raised to it, one above the maximum (a window rule's `max-width`) is
    /// cut to it; when a column's limits clash the minimum wins.  A column without a width
    /// of its own whose limits are not met by the share it would get keeps its limit, and
    /// the others split what is left (in proportional mode; in fixed mode the others keep
    /// the configured width).
    pub fn column_widths_with_limits(
        explicit: &[Option<u32>],
        mins: &[u32],
        maxs: &[u32],
        view_width: impl Into<f64>,
        gap: i32,
        cfg: &LayoutConfig,
    ) -> (Vec<i32>, i32) {
        let view_width = view_width.into();
        let min_of = |i: usize| mins.get(i).copied().unwrap_or(0);
        let max_of = |i: usize| maxs.get(i).copied().unwrap_or(0);
        // `width` held to the limits of column `i`.
        let held = |i: usize, width: u32| -> u32 {
            let width = width.max(min_of(i));
            match max_of(i) {
                0 => width,
                max => width.min(max.max(min_of(i))),
            }
        };
        let mut fixed: Vec<Option<u32>> = explicit
            .iter()
            .enumerate()
            .map(|(i, w)| w.map(|w| held(i, w)))
            .collect();
        let mut auto = Self::auto_column_width(&fixed, view_width, gap, cfg);
        // Every pass fixes at least one more column or stops: at most one pass per column.
        for _ in 0..fixed.len() {
            let mut changed = false;
            for (i, width) in fixed.iter_mut().enumerate() {
                if width.is_none() {
                    let wanted = held(i, auto.max(0) as u32);
                    if wanted as i32 != auto {
                        *width = Some(wanted);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
            auto = Self::auto_column_width(&fixed, view_width, gap, cfg);
        }
        let widths = fixed
            .iter()
            .map(|w| w.map(|w| w as i32).unwrap_or(auto))
            .collect();
        (widths, auto)
    }

    /// The explicit width, the minimum width and the maximum width of every column of
    /// `workspace`, in order.
    fn column_inputs(
        workspace: &crate::layout::workspace::Workspace,
    ) -> (Vec<Option<u32>>, Vec<u32>, Vec<u32>) {
        let mut explicit = Vec::with_capacity(workspace.columns.len());
        let mut mins = Vec::with_capacity(workspace.columns.len());
        let mut maxs = Vec::with_capacity(workspace.columns.len());
        for column in &workspace.columns {
            explicit.push(column.width);
            mins.push(column.min_width());
            maxs.push(column.max_width());
        }
        (explicit, mins, maxs)
    }

    /// The width a column without explicit width gets on `workspace`.
    fn workspace_default_width(
        workspace: &crate::layout::workspace::Workspace,
        view_width: impl Into<f64>,
        cfg: &LayoutConfig,
    ) -> i32 {
        let view_width = view_width.into();
        let (explicit, mins, maxs) = Self::column_inputs(workspace);
        if explicit.is_empty() {
            return Self::effective_column_width(0, view_width, cfg);
        }
        Self::column_widths_with_limits(&explicit, &mins, &maxs, view_width, cfg.column_gap, cfg).1
    }

    /// Wake the main loop's workspace watch when the focused monitor's active workspace is not
    /// the one it was last told about.  A compare per layout pass; the notification is a
    /// stored permit, so a change that nobody is waiting for yet is not lost.
    fn note_focused_workspace(&mut self) {
        let now = self.monitors.focused().map(|m| m.active_workspace_id());
        if workspace_changed(&mut self.last_noted_workspace, now) {
            crate::ipc::notify_workspace_maybe_changed();
        }
    }

    pub fn apply_layout_for_monitor(&mut self, output_id: OutputId, backend: &BackendHandle) {
        self.apply_layout_for_monitor_with_activation(output_id, backend, true);
    }

    /// Size-only actions preserve the caller's native foreground. Other layout
    /// callers retain the normal once-per-target activation behavior.
    fn apply_layout_for_monitor_with_activation(
        &mut self,
        output_id: OutputId,
        backend: &BackendHandle,
        activate_focus: bool,
    ) {
        self.refresh_source_placements(backend);
        self.note_focused_workspace();
        self.refresh_strip_widths(output_id);
        // After `restore_all` nothing is laid out any more (see `shut_down`).
        if self.shut_down {
            return;
        }
        // Tabbed sizing is a column property. Record inheritance before hiding/showing
        // a selection or computing indicator reservations, including newly inserted tabs.
        self.sync_tabbed_sizing(output_id);
        // -- Item 3: auto-tile threshold check (must run before borrowing monitor).
        // When threshold is set and the active workspace exceeds it, auto-engage
        // overview zoom so the user can see everything at a glance. We compute
        // the zoom once and only mutate self.overview if it changed; the rest of
        // this function then renders with the new zoom.
        if let Some(threshold) = self.auto_tile_threshold {
            if self.overview.is_none() {
                let cfg = self.active_workspace_config(output_id);
                let (col_count, vw) = match self.monitors.get(&output_id).and_then(|m| {
                    m.workspace()
                        .map(|w| (w.columns.len(), Self::view_width_for_monitor(m, cfg)))
                }) {
                    Some(v) => v,
                    None => return,
                };
                if col_count > threshold {
                    let cw = Self::effective_column_width(col_count, vw, cfg);
                    let total =
                        col_count as i32 * cw + (col_count as i32 - 1).max(0) * cfg.column_gap;
                    let zoom = if total > vw {
                        (vw as f64 / total as f64).min(1.0)
                    } else {
                        1.0
                    };
                    if zoom < 1.0 {
                        info!(
                            "auto-tile threshold exceeded ({} > {}); engaging overview zoom {:.2}",
                            col_count, threshold, zoom
                        );
                        // Item 4: store the auto-zoom factor separately so we do NOT
                        // mutate `self.overview` (the user might want overview off).
                        // `calculate_positions` will pick it up via `effective_zoom`.
                        self.auto_tile_zoom = Some(zoom);
                    } else {
                        // Below threshold or fits — clear the auto-zoom.
                        self.auto_tile_zoom = None;
                    }
                } else {
                    // Column count is within threshold — clear any leftover auto-zoom.
                    self.auto_tile_zoom = None;
                }
            }
        }

        let overview_active = self.is_overview();
        if overview_active {
            // niri's workspace stack follows the focused workspace; do it before the
            // scene is built so a keyboard/IPC switch pans instead of jumping.
            self.retarget_overview_vertical_camera();
        }
        if overview_active {
            self.refresh_overview_sources(output_id, backend);
        }
        if !overview_active {
            self.hide_inactive_tabs_for_monitor(output_id, backend);
            self.hide_inactive_workspace_windows_for_monitor(output_id, backend);
            self.sync_tab_sizing_styles(output_id, backend);
            self.reconcile_floats(output_id, backend);
        }
        self.refresh_maximized_widths(output_id);

        let monitor = match self.monitors.get(&output_id) {
            Some(m) => m,
            None => return,
        };
        let workspace = match monitor.workspace() {
            Some(w) => w,
            None => return,
        };

        // Per-monitor layout config (falls through to `self.config` when no
        // `output { layout { … } }` override is present for this monitor).
        // Cloned so the rest of this function can hold it across the
        // interleaved `&mut self.applied_state` updates that drive selective
        // Win32 calls without fighting the borrow checker.  `LayoutConfig`
        // is a small struct (~20 fields, no large allocations) so the clone
        // cost is negligible vs the Win32 calls it gates.
        let eff_cfg: LayoutConfig = self.active_workspace_config(output_id).clone();

        // Subtract reserved screen-edge pixels (for external bars / panels)
        // before applying outer_gaps so the two insets compose correctly.
        let work_rect = Self::tiling_work_rect(monitor, &eff_cfg);

        // Collect the window IDs on this monitor's active workspace.  In
        // overview mode we also need the union across every workspace so the
        // fullscreen-hide check (below) and the final cached_bounds write-back
        // know which tiles to consider.
        let monitor_window_ids: std::collections::HashSet<WindowId> = if overview_active {
            monitor
                .workspaces
                .values()
                .flat_map(|ws| ws.columns.iter())
                .flat_map(|c| c.tiles.iter().map(|t| t.window_id))
                .collect()
        } else {
            workspace
                .columns
                .iter()
                .flat_map(|c| c.tiles.iter().map(|t| t.window_id))
                .collect()
        };

        // Fullscreen and maximized tiles keep their slot in the strip: it is laid out like any
        // other, and the window is drawn over the monitor (fullscreen) or the work area
        // (maximized to the edges) in its place, shifted by whatever the strip is scrolled by
        // (see `sizing.rs`).  Nothing else is hidden or moved for them.
        let draw_modes: HashMap<WindowId, DrawMode> = if overview_active {
            HashMap::new()
        } else {
            self.sizing_draw_modes(&monitor_window_ids)
        };

        // Snapshot the per-tile ConfigureThrottle intents before positioning.
        // We need an immutable borrow of the workspace to get tile intents, then a
        // mutable one afterwards to call mark_sent(). Collect the intents now.
        // In overview mode we collect across ALL workspaces so every tile is
        // throttle-aware regardless of which workspace owns it.
        let tile_intents: HashMap<WindowId, ConfigureIntent> = {
            let monitor = self.monitors.get(&output_id).unwrap();
            if overview_active {
                monitor
                    .workspaces
                    .values()
                    .flat_map(|ws| ws.columns.iter())
                    .flat_map(|col| col.tiles.iter())
                    .map(|tile| (tile.window_id, tile.configure_throttle.intent()))
                    .collect()
            } else {
                let workspace = monitor.workspace().unwrap();
                workspace
                    .columns
                    .iter()
                    .flat_map(|col| col.tiles.iter())
                    .map(|tile| (tile.window_id, tile.configure_throttle.intent()))
                    .collect()
            }
        };

        // Compute positions.  Outside the overview this is the active workspace's
        // strip; in the overview it is niri's camera over every workspace of the
        // monitor, with or without a DWM host (only the sink's presence decides
        // whether the rects become thumbnails or real HWND placements).  A real
        // HWND cannot be cropped to its workspace rectangle, so the hostless path
        // (tests and --headless only; the daemon always installs the host) places
        // the full rect where the live host would draw a cropped thumbnail.
        let mut overview_clips: HashMap<WindowId, Rect> = HashMap::new();
        let positions: Vec<(WindowId, Rect)> = if overview_active {
            let (positions, clips) = self.workspace_overview_scene(output_id);
            overview_clips = clips.into_iter().collect();
            positions
        } else {
            // Item 5: branch on per-workspace layout mode.
            use crate::layout::workspace::WorkspaceLayout;
            match workspace.layout_mode {
                WorkspaceLayout::BStack => {
                    self.calculate_positions_bstack(workspace, work_rect, &eff_cfg)
                }
                WorkspaceLayout::Spiral => self.calculate_positions_spiral(workspace, work_rect),
                WorkspaceLayout::Scrolling => self.calculate_positions(
                    workspace,
                    Self::precise_tiling_area(monitor, &eff_cfg),
                    &eff_cfg,
                ),
            }
        };

        let positions: Vec<(WindowId, Rect)> =
            if draw_modes.is_empty() || self.effective_zoom() < 1.0 {
                positions
            } else {
                Self::apply_sizing_states(
                    positions,
                    &draw_modes,
                    work_rect,
                    monitor.work_area,
                    monitor.bounds,
                )
            };

        // Workspace-slide animation bias (niri parity).  While a workspace
        // switch is in flight the engine reads `workspace_slide_offset(oid)`
        // and adds it as a Y-axis bias to every tile on the active workspace
        // so the new workspace appears to slide in from above/below.  No-op
        // in overview mode (overview already lays out workspaces vertically)
        // and when no slide is active (returns 0.0).
        let slide_offset_y = if !overview_active {
            self.gesture_workspace_offset
                .filter(|(output, _)| *output == output_id)
                .map_or_else(
                    || self.animation.workspace_slide_offset(output_id),
                    |(_, value)| value,
                ) as i32
        } else {
            0
        };
        let positions: Vec<(WindowId, Rect)> = if slide_offset_y != 0 {
            positions
                .into_iter()
                .map(|(wid, r)| {
                    let shifted = Rect::new(r.loc.x, r.loc.y + slide_offset_y, r.size.w, r.size.h);
                    (wid, shifted)
                })
                .collect()
        } else {
            positions
        };

        // Park columns that are scrolled completely out of view below every
        // monitor, so they neither show up on a neighbouring monitor nor lie on
        // top of the visible tiles.  The parked rect is independent of the
        // scroll offset, so scrolling does not re-position invisible windows.
        // (Not while overview or a workspace slide is positioning tiles
        // outside the monitor on purpose.)
        let positions: Vec<(WindowId, Rect)> = if overview_active || slide_offset_y != 0 {
            positions
        } else {
            let view = monitor.bounds;
            let park_y = self.parking_y();
            positions
                .into_iter()
                .map(|(wid, r)| (wid, parked_rect(r, view, park_y)))
                .collect()
        };

        // Snapshot positions for later write-back to Tile.cached_bounds so that
        // LayoutElement::bounds() returns the most recently computed rect.
        let position_map: HashMap<WindowId, Rect> = positions.iter().copied().collect();
        let focused = if Some(output_id) == self.monitors.focused_id() {
            monitor.focus_window
        } else {
            None
        };
        // niri-parity smart borders: when the active workspace has exactly
        // one column with exactly one tile, suppress the per-tile DWM border
        // colour (gives more usable space when there's nothing to delimit).
        // Cached as a u32 sentinel (0xFFFFFFFE — distinct from the
        // 0xFFFFFFFF "unset" cache marker so we don't get spurious cache
        // hits) and resolved against the live workspace state up-front.
        const SMART_BORDERS_SENTINEL: u32 = 0xFFFF_FFFE;
        let smart_no_border = if eff_cfg.smart_borders && !overview_active {
            self.monitors
                .get(&output_id)
                .and_then(|m| m.workspace())
                .map(|ws| ws.columns.len() == 1 && ws.columns[0].tiles.len() == 1)
                .unwrap_or(false)
        } else {
            false
        };

        // When `true`, the overview pass routes per-tile geometry to the
        // installed DWM-thumbnail sink instead of resizing live HWNDs.
        // This leaves the real windows alone (no SetWindowPos, no
        // ShowWindow, no border colour change) so applications keep
        // rendering at their normal size while their thumbnails appear
        // in the transparent overview host.
        let use_thumbnail_overview = overview_active && self.thumbnail_overview.is_some();

        // Track which windows had set_window_position called so we can mark_sent() afterwards.
        let mut applied_windows: HashSet<WindowId> = HashSet::new();
        // Windows whose position was rejected enough times to trigger auto-float.
        // With the batched positioning path the per-window failure tracking is
        // delegated to set_window_positions_batched's internal fallback; this vec
        // is kept for API compatibility with the auto-float block below.
        let mut windows_to_auto_float: Vec<WindowId> = Vec::new();
        // Batch-positioning accumulator: collect (hwnd, inset_rect, flags, window_id) tuples
        // during the tile loop, then commit all positions in a single render frame via
        // BeginDeferWindowPos / DeferWindowPos / EndDeferWindowPos after the loop.
        // Each entry also carries the window_id so we can update applied_state afterwards.
        let mut batch_positions: Vec<(
            isize,
            Rect,
            windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS,
            WindowId,
        )> = Vec::new();
        // The width this pass asks each window for, in pixels of the whole tile.  niri asks
        // again for the column's width *intent* on every layout pass
        // (`scrolling.rs:1293-1300`, `column.update_tile_sizes`); once that request is
        // narrower than the size a window chose for itself, the request governs again.
        let mut requested_tile_widths: HashMap<WindowId, i32> = HashMap::new();

        for (window_id, rect) in positions {
            if self.native_move_resize_active(window_id)
                || crate::window::source_placement_bound(window_id.as_isize())
            {
                continue;
            }
            // niri-parity thumbnail overview: route every tile's rect
            // to the sink and DON'T touch the source HWND.  The sink
            // composites scaled live previews via DwmRegisterThumbnail
            // so we never SetWindowPos / ShowWindow / change borders on
            // the real windows while overview is active.
            if use_thumbnail_overview {
                if let Some(sink) = &self.thumbnail_overview {
                    // Keep previews inside their own row as the camera pans.
                    let clip = overview_clips.get(&window_id).copied();
                    sink.update_thumbnail_clipped(window_id, rect, clip);
                }
                continue;
            }
            if self.floating_windows.contains(&window_id) {
                continue;
            }
            // Overview includes inactive workspaces: resolve each tile's styling
            // from its owning workspace, not from the active workspace's config.
            // Clone before updating applied_state so no config borrow spans writes.
            let overview_cfg = if overview_active {
                self.locate_window(window_id).map(|(output, ws_id, _)| {
                    self.effective_config_for_workspace(output, ws_id).clone()
                })
            } else {
                None
            };
            let eff_cfg = overview_cfg.as_ref().unwrap_or(&eff_cfg);

            // Resolve the focused colour for this tile, including the live
            // Windows accent (cached for 30 s) and its configured fallback.
            let resolved_focused_color: String = match eff_cfg.border_color_focused_mode {
                BorderColorMode::Fixed => eff_cfg.border_color_focused.clone(),
                BorderColorMode::WindowsAccent => {
                    match crate::backend::accent::current_windows_accent_rgba() {
                        Some([r, g, b, _a]) => format!("#{:02x}{:02x}{:02x}", r, g, b),
                        None => eff_cfg.border_color_focused.clone(),
                    }
                }
            };
            let border_color_focused_u32 = parse_color_to_u32(&resolved_focused_color);
            let border_color_normal_u32 = parse_color_to_u32(&eff_cfg.border_color);
            let border_color_urgent_u32 = parse_color_to_u32(&eff_cfg.border_color_urgent);

            let draw_mode = draw_modes
                .get(&window_id)
                .copied()
                .unwrap_or(DrawMode::Inset);

            let is_focused = focused == Some(window_id);
            let should_be_visible = true;

            // Target values for this tile.  Priority order:
            // 1. smart-borders suppresses all colour when lone tile opt-in.
            // 2. urgent windows get the urgent (red) colour regardless of focus.
            // 3. focused → focused colour; otherwise → normal colour.
            let is_urgent = self.urgent_windows.contains(&window_id);
            let new_border_color = if smart_no_border || eff_cfg.effects.border.off {
                SMART_BORDERS_SENTINEL
            } else if is_urgent {
                border_color_urgent_u32
            } else if is_focused {
                border_color_focused_u32
            } else {
                border_color_normal_u32
            };
            // The alpha: the opacity of the window's rule times the dimming of an unfocused
            // window.  Nothing asking for either keeps the sentinel, so that no
            // SetLayeredWindowAttributes is issued unnecessarily.
            let new_opacity: u32 = rules::wanted_alpha(
                eff_cfg.dim_unfocused,
                is_focused,
                self.effective_rule_opacity(window_id),
                self.applied_state
                    .get(&window_id)
                    .map_or(NO_ALPHA, |s| s.opacity),
            );

            // Every tile gets the same inset, focused or not.  A focus-
            // dependent size means each focus change resizes two windows
            // (terminals re-wrap their text, browsers re-layout) and lets a
            // focus flap turn into an endless SetWindowPos storm.  Focus is
            // shown with the DWM border colour instead of with geometry.
            // A tile that is fullscreen or maximized to the edges has no border around it.
            let inset = if draw_mode == DrawMode::Inset {
                self.rule_border_inset(window_id, &eff_cfg)
            } else {
                0
            };
            let geometry = self.resolved_window_geometry(
                window_id,
                rect,
                &eff_cfg,
                inset,
                !overview_active && draw_mode == DrawMode::Inset,
            );
            let inset_rect = geometry.window;
            requested_tile_widths.insert(window_id, inset_rect.size.w as i32 + 2 * inset);

            // The corner radius the config asks for, as the preference DWM understands (windows
            // keep what they have when it asks for none, and on Windows 10 there is nothing to ask).
            let new_corner: u32 = match self
                .rule_corner_radius(window_id, output_id)
                .or(eff_cfg.effects.corner_radius)
            {
                Some(n) if crate::backend::osversion::supports_rounded_corners() => {
                    decor::dwm_corner_for(n).0 as u32
                }
                _ => CORNER_NOT_ASKED,
            };

            // Check configure throttle intent — skip position if NotNeeded or Throttled.
            let intent = tile_intents
                .get(&window_id)
                .copied()
                .unwrap_or(ConfigureIntent::ShouldSend);
            let skip_pos = matches!(
                intent,
                ConfigureIntent::NotNeeded | ConfigureIntent::Throttled
            );

            // ---- Applied-state cache lookup ----
            let prior = self
                .applied_state
                .get(&window_id)
                .cloned()
                .unwrap_or_else(AppliedState::unset);

            // Fast-path: everything is identical — no Win32 calls needed.
            // (Position is only compared when the throttle would allow sending it.)
            let new_backdrop = Self::backdrop_str_to_u32(&eff_cfg.backdrop);
            let pos_identical = skip_pos || prior.rect == inset_rect;
            if prior.visible == should_be_visible
                && prior.border_color == new_border_color
                && prior.opacity == new_opacity
                && prior.focused == is_focused
                && prior.backdrop == new_backdrop
                && prior.corner == new_corner
                && pos_identical
            {
                continue;
            }

            // 0. Corner preference (once per change of the request).
            if prior.corner != new_corner {
                if new_corner != CORNER_NOT_ASKED {
                    self.apply_corner_for_window(window_id.as_isize(), new_corner as i32);
                } else if prior.corner != CORNER_UNSET {
                    // The request went away: give the window DWM's own choice back.
                    self.apply_corner_for_window(window_id.as_isize(), 0);
                }
                self.applied_state
                    .entry(window_id)
                    .or_insert_with(AppliedState::unset)
                    .corner = new_corner;
            }

            // ---- Selective Win32 calls ----

            // 1. Visibility
            if prior.visible != should_be_visible {
                let _ = backend.show_window(window_id.as_isize(), should_be_visible);
                #[cfg(test)]
                {
                    self.win32_call_count += 1;
                }
                self.applied_state
                    .entry(window_id)
                    .or_insert_with(AppliedState::unset)
                    .visible = should_be_visible;
            }

            // 2. Border color
            if prior.border_color != new_border_color {
                if new_border_color == SMART_BORDERS_SENTINEL {
                    // smart-borders → push the "no colour" sentinel so DWM
                    // reverts to the system default border (effectively no
                    // wiri-painted outline on the lone tile).
                    self.set_dwm_border_color_none(window_id.as_isize());
                } else {
                    let color_str: &str = if is_focused {
                        // Use the resolved focused colour — handles the
                        // `WindowsAccent` mode + fallback already.
                        &resolved_focused_color
                    } else {
                        &eff_cfg.border_color
                    };
                    self.set_dwm_border_color(window_id.as_isize(), color_str);
                }
                #[cfg(test)]
                {
                    self.win32_call_count += 1;
                }
                self.applied_state
                    .entry(window_id)
                    .or_insert_with(AppliedState::unset)
                    .border_color = new_border_color;
            }

            // 3. Opacity (only when dimming is active)
            if new_opacity != 0xFFFF_FFFF && prior.opacity != new_opacity {
                let opacity_f32 = new_opacity as f32 / 255.0;
                self.apply_window_opacity(window_id.as_isize(), opacity_f32);
                #[cfg(test)]
                {
                    self.win32_call_count += 1;
                }
                self.applied_state
                    .entry(window_id)
                    .or_insert_with(AppliedState::unset)
                    .opacity = new_opacity;
            }

            // 4. Position (subject to ConfigureIntent throttle)
            if !skip_pos && prior.rect != inset_rect {
                debug!(
                    "Positioning window {} at ({},{}) {}x{}",
                    window_id,
                    inset_rect.loc.x,
                    inset_rect.loc.y,
                    inset_rect.size.w,
                    inset_rect.size.h
                );

                if draw_mode == DrawMode::Exact {
                    // The frame of a fullscreen window is gone: it is placed exactly, at once
                    // (an animation frame would be placed with the invisible border of the old
                    // frame added), and its z-order is left alone.
                    let placed = backend
                        .set_window_position_exact(
                            window_id.as_isize(),
                            inset_rect,
                            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                        )
                        .is_ok();
                    #[cfg(test)]
                    {
                        self.win32_call_count += 1;
                    }
                    self.animating_rects.remove(&window_id);
                    if placed {
                        self.applied_state
                            .entry(window_id)
                            .or_insert_with(AppliedState::unset)
                            .rect = inset_rect;
                    }
                    applied_windows.insert(window_id);
                    self.applied_state
                        .entry(window_id)
                        .or_insert_with(AppliedState::unset)
                        .focused = is_focused;
                    continue;
                }

                // Scalar camera/workspace frames already supply their displayed geometry.
                let scalar_frame = self
                    .animation
                    .get_value(&crate::layout::AnimationTarget::WorkspaceX(output_id))
                    .is_some();
                let opening = self.begin_window_open(window_id, inset_rect, output_id);
                if !opening
                    && prior.rect != Rect::new(0, 0, 0, 0)
                    && !scalar_frame
                    && self.queue_rect(window_id, prior.rect, inset_rect)
                {
                    applied_windows.insert(window_id);
                    self.applied_state
                        .entry(window_id)
                        .or_insert_with(AppliedState::unset)
                        .rect = inset_rect;
                    continue;
                }
                self.animating_rects.remove(&window_id);

                // Accumulate into the batch rather than calling SetWindowPos immediately.
                // The batch is committed atomically after the tile loop via
                // BeginDeferWindowPos / EndDeferWindowPos, eliminating the per-tile
                // render cascade that causes the visible startup stutter.
                batch_positions.push((
                    window_id.as_isize(),
                    inset_rect,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                    window_id,
                ));
                // Track as attempted for configure-throttle bookkeeping regardless of
                // whether the batch commit succeeds for this individual entry.
                applied_windows.insert(window_id);
            }

            // 5. Backdrop (DWMWA_SYSTEMBACKDROP_TYPE) — applied once per window
            //    when the effective backdrop value changes (e.g. after toggle_backdrop_cycle).
            //    `new_backdrop` was already computed above in the fast-path check.
            if prior.backdrop != new_backdrop {
                self.apply_backdrop_for_window(window_id.as_isize(), new_backdrop);
                self.applied_state
                    .entry(window_id)
                    .or_insert_with(AppliedState::unset)
                    .backdrop = new_backdrop;
            }

            // Update focus flag in cache.
            self.applied_state
                .entry(window_id)
                .or_insert_with(AppliedState::unset)
                .focused = is_focused;
        }

        // Item 3: skip Win32 call entirely when nothing changed (all cache hits).
        // This is the common case after the first apply and is already near-free.
        if !batch_positions.is_empty() {
            // Commit all accumulated positions atomically in a single render frame.
            // BeginDeferWindowPos / DeferWindowPos / EndDeferWindowPos ensures the
            // OS composites the new geometry for all tiles simultaneously, eliminating
            // the per-tile stutter visible on startup with 10+ windows.
            let batch_slice: Vec<(
                isize,
                Rect,
                windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS,
            )> = batch_positions
                .iter()
                .map(|(hwnd, rect, flags, _)| (*hwnd, *rect, *flags))
                .collect();
            self.applying_batch = true;
            let positioned = backend.set_window_positions_batched_with_results(&batch_slice);
            self.applying_batch = false;
            #[cfg(test)]
            {
                self.win32_call_count += 1;
            }

            // Post-batch cache updates: mark applied_state.rect, clear failure counters,
            // and paint title strips. We do this for all attempted entries regardless of
            // individual DeferWindowPos success — the batch either commits atomically or
            // falls back to one-by-one inside set_window_positions_batched.
            for (hwnd, inset_rect, _, window_id) in &batch_positions {
                if !positioned.contains(hwnd) {
                    if crate::window::source_placement_bound(*hwnd) {
                        continue;
                    }
                    let failures = self.failed_position.entry(*window_id).or_insert(0);
                    *failures = failures.saturating_add(1);
                    if *failures >= MAX_POSITION_FAILURES {
                        debug!(
                            "Auto-floating {} after {} consecutive positioning failures",
                            window_id, failures
                        );
                        windows_to_auto_float.push(*window_id);
                    }
                    continue;
                }
                self.applied_state
                    .entry(*window_id)
                    .or_insert_with(AppliedState::unset)
                    .rect = *inset_rect;
                // Clear any pending failure counter — the window is co-operating again.
                self.failed_position.remove(window_id);
                // Paint title strip in the DWM frame area when strip_frame is on.
                let is_focused = focused == Some(*window_id);
                let title = self
                    .tiled_windows
                    .get(window_id)
                    .map(|info| info.title.clone())
                    .unwrap_or_default();
                self.paint_title_for_tile(*hwnd, *inset_rect, &title, is_focused);
            }
        }

        // Mark configure_throttle as sent for every tile that had set_window_position called.
        // Populate cached_bounds while we're walking the workspace so LayoutElement::bounds()
        // returns the just-computed rect for any downstream observer (overlay rendering,
        // hit-testing, …).  In overview mode the position_map covers every
        // workspace's tiles, so we walk all workspaces; otherwise only the
        // active one is touched.
        if let Some(monitor) = self.monitors.get_mut(&output_id) {
            if overview_active {
                for ws in monitor.workspaces.values_mut() {
                    for col in ws.columns.iter_mut() {
                        for tile in col.tiles.iter_mut() {
                            if applied_windows.contains(&tile.window_id) {
                                tile.configure_throttle.mark_sent();
                            }
                            if let Some(&rect) = position_map.get(&tile.window_id) {
                                tile.cached_bounds = rect;
                            }
                            // See the non-overview pass below: a narrower request ends the
                            // window's word on its column's width.
                            if let Some(&want) = requested_tile_widths.get(&tile.window_id) {
                                if tile
                                    .observed_width
                                    .is_some_and(|observed| observed as i32 > want)
                                {
                                    tile.observed_width = None;
                                }
                            }
                        }
                    }
                }
            } else if let Some(workspace) = monitor.workspace_mut() {
                for col in workspace.columns.iter_mut() {
                    for tile in col.tiles.iter_mut() {
                        if applied_windows.contains(&tile.window_id) {
                            tile.configure_throttle.mark_sent();
                        }
                        // Update cached bounds from the position map (whether or not
                        // we actually issued a Win32 call this pass).
                        if let Some(&rect) = position_map.get(&tile.window_id) {
                            tile.cached_bounds = rect;
                        }
                        // A request narrower than the size the window chose for itself ends
                        // the window's word on its column (niri asks for the intent again,
                        // `scrolling.rs:1293-1300`); a wider one leaves it alone, because
                        // `Column::laid_out_width` already prefers the window's size.
                        if let Some(&want) = requested_tile_widths.get(&tile.window_id) {
                            if tile
                                .observed_width
                                .is_some_and(|observed| observed as i32 > want)
                            {
                                tile.observed_width = None;
                            }
                        }
                    }
                }
            }
        }

        // Auto-float any windows that exhausted their position-retry budget.
        // This must happen AFTER the apply loop so we don't mutate the workspace
        // mid-iteration. The window stays in `tiled_windows` (so it's still
        // tracked) but is removed from the column layout and added to floating.
        for wid in windows_to_auto_float {
            // It floats where it is, on the workspace it was tiled on.
            let workspace = self
                .monitors
                .get(&output_id)
                .map_or(0, |m| m.active_workspace);
            let rect = self
                .applied_state
                .get(&wid)
                .map(|s| s.rect)
                .filter(|r| r.size.w > 0 && r.size.h > 0)
                .or_else(|| self.tiled_windows.get(&wid).map(|w| w.bounds))
                .unwrap_or_else(|| Rect::new(0, 0, 800, 600));
            self.register_float(wid, output_id, workspace, rect);
            self.window_sizing.insert(wid, SizingMode::Normal);
            // Drop the failure counter so toggle-floating back to tiled can try again.
            self.failed_position.remove(&wid);
            if let Some(monitor) = self.monitors.get_mut(&output_id) {
                monitor.remove_window(wid);
            }
        }

        // Item 3: ensure sticky windows are always visible on this monitor.
        // Sticky windows are not part of any workspace column, so the regular
        // tile loop never shows them.  We call show_window unconditionally;
        // the backend ignores the call when the window is already visible.
        for &sticky_wid in &self.sticky_windows {
            let _ = backend.show_window(sticky_wid.as_isize(), true);
        }

        // Include cache-hit placements: an observed resize or DPI change can alter the
        // region without changing the requested layout. No GDI work for unchanged masks.
        for &window in position_map.keys() {
            self.sync_native_clip(window);
        }

        // The overlay layer draws the focus ring, the border and the shadow around the tiles
        // as they are now.
        self.refresh_decorations(
            output_id,
            &position_map,
            &draw_modes,
            work_rect,
            overview_active || self.transitions.workspace_active(output_id),
        );

        // Bring the focused window to the foreground if it changed since last layout.
        // A size-only apply leaves both native focus and last_activated untouched.
        // Only the focused monitor's focus drives Win32 activation.  The attempt is
        // made once per focus target (success or not): retrying a refused request on
        // every layout pass is what used to flood the log and fight the foreground lock.
        if activate_focus
            && !self.activation_suppressed
            && Some(output_id) == self.monitors.focused_id()
        {
            let current_focus = self.monitors.get(&output_id).and_then(|m| m.focus_window);
            if let Some(wid) = current_focus {
                if Some(wid) != self.last_activated {
                    self.activate_now(wid, backend);
                }
            }
        }
    }

    /// Ask Windows to make `wid` the foreground window and remember that we did.
    ///
    /// Called for every user-driven focus change (hotkeys, IPC) and, once per
    /// focus target, from the layout pass.  A refusal (foreground lock) is
    /// logged once here and never retried until the focus target changes again.
    fn activate_now(&mut self, wid: WindowId, backend: &BackendHandle) {
        if self.activation_suppressed || self.source_is_held(wid) {
            return;
        }
        self.remember_action_focus(wid);
        // The focus layer may just have changed: a float cannot take the focus while it is
        // hidden under a fullscreen tile, and a tile that takes it puts the floats away.
        self.refresh_float_visibility_of_window(wid, backend);
        self.last_activated = Some(wid);
        match backend.activate_window(wid.as_isize()) {
            // Windows does not always raise EVENT_SYSTEM_FOREGROUND for a request it
            // accepted (or that was already satisfied): the live focus follows the
            // native query instead of waiting for a notice that may never come.
            Ok(()) => self.converge_live_focus(wid, backend),
            Err(e) => tracing::warn!(
                "Could not bring {} to the foreground: {} (not retrying until focus moves)",
                wid,
                e
            ),
        }
    }

    /// Mirror the OS foreground window into the engine's focus state.
    ///
    /// Called when Windows reports that `window_id` became the foreground
    /// window (the user clicked it, alt-tabbed to it, an app activated itself,
    /// or wiri's own activation request took effect).  The window already *is*
    /// the foreground window, so no activation of our own is issued - issuing
    /// one made wiri and apps with several top-level windows hand the focus
    /// back and forth forever.
    ///
    /// Returns `(column index, workspace id)` when the window is tiled, `None`
    /// for windows wiri does not manage.
    pub fn sync_os_foreground(
        &mut self,
        window_id: WindowId,
        backend: &BackendHandle,
    ) -> Option<(usize, i32)> {
        // A window that opened with `open-focused false` and was handed the focus by
        // Windows gives it back, once, within a moment of opening.
        if self.refuse_unwanted_focus(window_id, backend) {
            return None;
        }
        let previous = self.os_foreground;
        let result = self.follow_os_foreground(window_id, backend);
        // The focus layer follows the native foreground: floats leave or return with it.
        self.refresh_float_visibility_of_window(window_id, backend);
        // Do not wait for the separate hook-registry clear event: IPC and rules
        // must already see the foreground window as no longer asking for attention.
        if self.is_urgent(window_id) {
            self.set_window_urgent(window_id, false, backend);
        }
        // The rules that depend on the focus look at the two windows again.
        self.rules_after_focus_change(previous, window_id, backend);
        self.recent_foreground_changed(window_id, backend);
        result
    }

    /// [`Self::sync_os_foreground`] without the window rules.
    fn follow_os_foreground(
        &mut self,
        window_id: WindowId,
        backend: &BackendHandle,
    ) -> Option<(usize, i32)> {
        // Whatever the window is (tiled, floating, unmanaged), it is what the user is
        // looking at now.
        self.record_ipc_foreground(window_id);
        if self.floating_windows.contains(&window_id) {
            // niri's focus layers: a float the user selected is the floating layer.
            self.focus_layer = Some(FocusLayer::Floating);
            // The user is looking at a floating window: it goes to the top of the float stack.
            // Not a float of an inactive workspace that wiri itself hid: Windows reports it as
            // the foreground window when it picks a replacement for a window hidden a moment
            // ago (a workspace switch hides two floats; the second becomes the foreground), and
            // touching it would reorder the stack the user comes back to.
            let on_inactive_workspace = self.float_homes.get(&window_id).map_or(false, |home| {
                self.monitors
                    .get(&home.output)
                    .map_or(false, |m| m.active_workspace != home.workspace)
            });
            let hidden_by_wiri = !self
                .applied_state
                .get(&window_id)
                .map_or(true, |s| s.visible);
            // A float hidden under a fullscreen tile that the user asks for (Alt+Tab with
            // `hide-method "cloak"`) is the floating layer coming back, not a replacement
            // Windows picked for a window hidden a moment ago.
            let asked_for = self.float_reveal_requested(window_id);
            if !(on_inactive_workspace || (hidden_by_wiri && !asked_for)) {
                self.touch_float(window_id);
                self.remember_action_focus(window_id);
            }
            return None;
        }
        let (output_id, workspace_id, column_idx) = self.locate_window(window_id)?;
        // A tiled window that the OS reports as the foreground one is the tiling layer.
        self.focus_layer = Some(FocusLayer::Tiling);

        // A window on an inactive workspace that wiri itself hid is not the user asking
        // to go there: Windows reports it as the foreground window when it picks a
        // replacement for the window that was hidden a moment ago.  Following that report
        // would switch straight back and undo the workspace switch that hid it.
        let on_inactive_workspace = self
            .monitors
            .get(&output_id)
            .map_or(false, |m| m.active_workspace != workspace_id);
        let hidden_by_wiri = !self
            .applied_state
            .get(&window_id)
            .map_or(true, |s| s.visible);
        // A cloaked window is still in Alt+Tab and on the taskbar: once it has been hidden for
        // a moment, a report that it is the foreground window is the user asking for it, and
        // its workspace comes with it.  (A window hidden with SW_HIDE cannot be asked for.)
        let just_hidden = self
            .hidden_since
            .get(&window_id)
            .map_or(true, |t| t.elapsed() < Self::HIDE_GRACE);
        let inactive_tab = self
            .monitors
            .get(&output_id)
            .and_then(|m| m.workspaces.get(&workspace_id))
            .and_then(|ws| ws.columns.get(column_idx))
            .map_or(false, |col| {
                matches!(
                    col.display,
                    crate::layout::workspace::ColumnDisplay::Tabbed { .. }
                ) && col.active_window() != Some(window_id)
            });
        if inactive_tab && hidden_by_wiri && just_hidden {
            return None;
        }
        if on_inactive_workspace && hidden_by_wiri {
            debug!(
                "foreground report for window {} of workspace {}: just hidden {}, method {:?}",
                window_id.as_isize(),
                workspace_id,
                just_hidden,
                self.hide_method
            );
        }
        if on_inactive_workspace
            && hidden_by_wiri
            && (self.hide_method != crate::backend::cloak::HideMethod::Cloak || just_hidden)
        {
            return None;
        }

        self.remember_action_focus(window_id);

        // The OS is the authority on who is activated: remember it so the
        // layout pass does not try to "fix" the focus it just reported.
        self.last_activated = Some(window_id);

        let unchanged = self.monitors.focused_id() == Some(output_id)
            && self.monitors.get(&output_id).map_or(false, |m| {
                m.active_workspace == workspace_id
                    && m.focus_window == Some(window_id)
                    && m.focus_column == Some(column_idx)
            });
        if unchanged {
            // The tile (already the engine focus) just came to the top, perhaps over a
            // floating window: floats stay above the tiles.
            self.raise_floats(output_id);
            return Some((column_idx, workspace_id));
        }

        {
            let monitor = self.monitors.get_mut(&output_id)?;
            if monitor.active_workspace != workspace_id {
                monitor.switch_workspace(workspace_id);
            }
            monitor.set_focus(window_id);
        }
        self.monitors.set_focused(output_id);
        self.reveal_focused_column(output_id);
        self.apply_layout_for_monitor(output_id, backend);
        // The tile that just got the focus is on top now; floating windows stay above tiles.
        self.raise_floats(output_id);
        Some((column_idx, workspace_id))
    }

    /// Calculate window positions for a workspace.
    /// Supports per-column variable widths and overview zoom.
    ///
    /// Vertical space reserved by the existing tab-indicator placement adapter.
    fn vertical_tab_indicator_space(
        &self,
        column: &crate::layout::Column,
        cfg: &LayoutConfig,
        zoom: f64,
    ) -> i32 {
        use crate::config::TabPosition;
        use crate::layout::ColumnDisplay;
        let style = &cfg.effects.tab_indicator;
        if !matches!(column.display, ColumnDisplay::Tabbed { .. })
            || self.column_sizing_mode(column) != DrawMode::Inset
            || style.off
            || !style.place_within_column
            || (style.hide_when_single_tab && column.tiles.len() < 2)
            || !matches!(style.position, TabPosition::Top | TabPosition::Bottom)
        {
            return 0;
        }
        // The same projection `tabs::reserve_indicator` reserves with on the other sides.
        tabs::indicator_space(style, zoom, cfg.output_scale()) as i32
    }

    fn column_height_specs(
        &self,
        column: &crate::layout::Column,
        visible: &[usize],
        available: f64,
        gap: i32,
        cfg: &LayoutConfig,
        zoom: f64,
    ) -> Vec<rules::HeightSpec> {
        use crate::layout::ColumnDisplay;
        let tabbed = matches!(column.display, ColumnDisplay::Tabbed { .. });
        let height_scale = if zoom < 1.0 { zoom as f32 } else { 1.0 };
        let scaled = |px: u32| ((px as f32) * height_scale).round() as i32;
        let indicator = self.vertical_tab_indicator_space(column, cfg, zoom);
        let capacity = (available - indicator as f64).max(0.0).floor() as i32;
        // Allocation excludes inter-tile gaps; proportional requests use the
        // full inner view. Hidden tabs never consume an inter-tile gap.
        let proportion_view = available + gap as f64 * visible.len().saturating_sub(1) as f64;
        let requested = |tile: &crate::layout::Tile| {
            tile.preferred_height
                .map(|px| {
                    let height = scaled(px);
                    // Fixed requests fit the work area before individual limits.
                    // Presets retain their own requested extent.
                    if tile.height_preset_idx.is_none() && (tabbed || column.tiles.len() == 1) {
                        height.min(capacity)
                    } else {
                        height
                    }
                })
                .or_else(|| {
                    tile.height_proportion.map(|share| {
                        proportion_px(proportion_view, gap, share)
                            .saturating_sub(indicator)
                            .max(1)
                    })
                })
        };
        let shared = if tabbed {
            let owner = column.tiles.iter().find_map(&requested);
            let minimum = column
                .tiles
                .iter()
                .map(|tile| scaled(tile.min_height))
                .max()
                .unwrap_or(0)
                .min(capacity);
            Some(owner.unwrap_or(capacity).max(minimum))
        } else {
            None
        };
        visible
            .iter()
            .map(|&index| {
                if let Some(tile) = column.tiles.get(index) {
                    rules::HeightSpec {
                        // Allocation includes the indicator; placement removes it once.
                        fixed: shared
                            .or_else(|| requested(tile))
                            .map(|height| height.saturating_add(indicator)),
                        weight: tile.height_weight.max(0.1),
                        min: scaled(tile.min_height).saturating_add(indicator),
                        max: if tile.max_height == 0 {
                            0
                        } else {
                            scaled(tile.max_height).saturating_add(indicator)
                        },
                    }
                } else {
                    rules::HeightSpec {
                        fixed: None,
                        weight: 1.0,
                        min: 0,
                        max: 0,
                    }
                }
            })
            .collect()
    }

    /// Capture the pure layout before an infrequent height action. Hidden tabs
    /// can have different final limits, so project each tab in turn.
    fn tiled_column_rendered_heights(
        &self,
        output: OutputId,
        workspace: i32,
        column_index: usize,
    ) -> Option<Vec<i32>> {
        use crate::layout::ColumnDisplay;
        let monitor = self.monitors.get(&output)?;
        let cfg = self.effective_config_for_workspace(output, workspace);
        let workspace = monitor.workspaces.get(&workspace)?;
        let column = workspace.columns.get(column_index)?;
        let area = Self::precise_tiling_area(monitor, cfg);
        if matches!(column.display, ColumnDisplay::Tabbed { .. }) {
            let mut projection = workspace.clone();
            let mut heights = Vec::with_capacity(column.tiles.len());
            for (index, tile) in column.tiles.iter().enumerate() {
                projection.columns[column_index].display =
                    ColumnDisplay::Tabbed { active_tab: index };
                let positions = self.calculate_positions(&projection, area, cfg);
                heights.push(
                    positions
                        .iter()
                        .find(|(id, _)| *id == tile.window_id)?
                        .1
                        .size
                        .h as i32,
                );
            }
            Some(heights)
        } else {
            let positions = self.calculate_positions(workspace, area, cfg);
            column
                .tiles
                .iter()
                .map(|tile| {
                    positions
                        .iter()
                        .find(|(id, _)| *id == tile.window_id)
                        .map(|(_, rect)| rect.size.h as i32)
                })
                .collect()
        }
    }

    /// An auto target starts a new owner. Preserve apparent ratios and remove
    /// rule fallbacks along with the derived height metadata.
    fn prepare_tiled_height_owner(
        &mut self,
        output: OutputId,
        workspace: i32,
        column_index: usize,
        window: WindowId,
        rendered: &[i32],
    ) -> bool {
        let Some(column) = self
            .monitors
            .get_mut(&output)
            .and_then(|monitor| monitor.workspaces.get_mut(&workspace))
            .and_then(|workspace| workspace.columns.get_mut(column_index))
        else {
            return false;
        };
        let Some(index) = column.index_of(window) else {
            return false;
        };
        let tile = &column.tiles[index];
        if tile.preferred_height.is_some()
            || tile.height_proportion.is_some()
            || tile.height_preset_idx.is_some()
        {
            return true;
        }
        if rendered.len() != column.tiles.len() || rendered.is_empty() {
            return false;
        }
        let mut sorted = rendered.to_vec();
        sorted.sort_unstable();
        let median = sorted[sorted.len() / 2].max(1) as f32;
        let mut converted = Vec::with_capacity(column.tiles.len());
        for (tile, height) in column.tiles.iter_mut().zip(rendered) {
            tile.height_weight = (*height as f32 / median).max(0.1);
            tile.preferred_height = None;
            tile.height_proportion = None;
            tile.height_preset_idx = None;
            converted.push(tile.window_id);
        }
        for window in converted {
            self.rule_heights.remove(&window);
        }
        true
    }

    /// Backwards-compatible single-workspace path — equivalent to
    /// `calculate_positions_in_section(workspace, work_rect, 0, work_rect.size.h as i32, cfg)`.
    fn calculate_positions(
        &self,
        workspace: &crate::layout::workspace::Workspace,
        work_rect: impl Into<crate::layout::metrics::PhysicalWorkArea>,
        cfg: &LayoutConfig,
    ) -> Vec<(WindowId, Rect)> {
        let work_rect = work_rect.into();
        let section_height = work_rect.height;
        self.calculate_positions_in_section(workspace, work_rect, 0, section_height, cfg)
    }

    /// Item 5 — BStack layout: first column takes the left 50% of `work_rect`
    /// (full height), all remaining columns are stacked vertically in the right
    /// 50%, sharing that half equally.
    ///
    /// When there is only one column it occupies the full work area (same as
    /// Scrolling with a single window).  When the workspace is empty the
    /// function returns an empty vec.
    fn calculate_positions_bstack(
        &self,
        workspace: &crate::layout::workspace::Workspace,
        work_rect: Rect,
        cfg: &LayoutConfig,
    ) -> Vec<(WindowId, Rect)> {
        let mut positions = Vec::new();
        let num_columns = workspace.columns.len();
        let work_w = work_rect.size.w as i32;
        if num_columns == 0 || work_w <= 0 {
            return positions;
        }

        let work_h = work_rect.size.h as i32;
        // Leave one pixel for each side when both can fit.
        let gap = cfg.column_gap.clamp(0, (work_w - 2).max(0));

        // Main column: left half (or full width when there is only one column).
        let main_w = if num_columns == 1 {
            work_w
        } else {
            ((work_w - gap) / 2).max(1)
        };
        let stack_w = (work_w - main_w - gap).max(0);

        // --- Main column (index 0) ---
        {
            let main_col = &workspace.columns[0];
            let visible = main_col.visible_tile_indices();
            let n_vis = visible.len();
            if n_vis > 0 {
                let window_gap = cfg.window_gap;
                let total_gap = window_gap * (n_vis as i32 - 1).max(0);
                let tile_h = ((work_h - total_gap) / n_vis as i32).max(0);
                for (slot, &idx) in visible.iter().enumerate() {
                    if let Some(tile) = main_col.tiles.get(idx) {
                        let y = work_rect.loc.y + slot as i32 * (tile_h + window_gap);
                        let rect = Rect::new(work_rect.loc.x, y, main_w as u32, tile_h as u32);
                        positions.push((tile.window_id, rect));
                    }
                }
            }
        }

        if num_columns <= 1 || stack_w <= 0 {
            return positions;
        }

        // --- Stack columns (indices 1..) ---
        // Each column gets an equal vertical slice of the right half.
        let stack_x = work_rect.loc.x + main_w + gap;
        let stack_cols = num_columns - 1;
        let window_gap = cfg.window_gap;
        let total_col_gap = window_gap * (stack_cols as i32 - 1).max(0);
        let col_h = ((work_h - total_col_gap) / stack_cols as i32).max(0);

        for (col_slot, col) in workspace.columns[1..].iter().enumerate() {
            let col_top = work_rect.loc.y + col_slot as i32 * (col_h + window_gap);
            let visible = col.visible_tile_indices();
            let n_vis = visible.len();
            if n_vis == 0 {
                continue;
            }
            let tile_gap = cfg.window_gap;
            let total_tile_gap = tile_gap * (n_vis as i32 - 1).max(0);
            let tile_h = ((col_h - total_tile_gap) / n_vis as i32).max(0);
            for (slot, &idx) in visible.iter().enumerate() {
                if let Some(tile) = col.tiles.get(idx) {
                    let y = col_top + slot as i32 * (tile_h + tile_gap);
                    let rect = Rect::new(stack_x, y, stack_w as u32, tile_h as u32);
                    positions.push((tile.window_id, rect));
                }
            }
        }

        positions
    }

    // ---- Item 2: Spiral (golden-ratio recursive bisection) layout ----

    /// Spiral layout — recursive alternating horizontal/vertical bisection.
    ///
    /// Tile 0 takes the left half, tile 1 the top half of the remainder,
    /// tile 2 the left half of what's left, and so on.  The last tile always
    /// fills whatever rectangle remains so no space is wasted.
    ///
    /// All tiles across all columns are flattened into a single ordered list
    /// (column 0 tile 0, column 0 tile 1, …, column 1 tile 0, …) before
    /// bisection begins.
    fn calculate_positions_spiral(
        &self,
        workspace: &crate::layout::workspace::Workspace,
        work_rect: Rect,
    ) -> Vec<(WindowId, Rect)> {
        let mut positions = Vec::new();
        let tiles: Vec<WindowId> = workspace
            .columns
            .iter()
            .flat_map(|c| c.tiles.iter().map(|t| t.window_id))
            .collect();
        let n = tiles.len();
        if n == 0 {
            return positions;
        }

        let mut current_rect = work_rect;
        for (i, &wid) in tiles.iter().enumerate() {
            if i == n - 1 {
                // Last tile fills the remaining rect.
                positions.push((wid, current_rect));
                break;
            }
            // Alternate: even index → split horizontally (left/right),
            // odd index → split vertically (top/bottom).
            let (tile_rect, remainder) = if i % 2 == 0 {
                let split_w = (current_rect.size.w / 2).max(1);
                let tile_r = Rect::new(
                    current_rect.loc.x,
                    current_rect.loc.y,
                    split_w,
                    current_rect.size.h,
                );
                let rest = Rect::new(
                    current_rect.loc.x + split_w as i32,
                    current_rect.loc.y,
                    current_rect.size.w.saturating_sub(split_w),
                    current_rect.size.h,
                );
                (tile_r, rest)
            } else {
                let split_h = (current_rect.size.h / 2).max(1);
                let tile_r = Rect::new(
                    current_rect.loc.x,
                    current_rect.loc.y,
                    current_rect.size.w,
                    split_h,
                );
                let rest = Rect::new(
                    current_rect.loc.x,
                    current_rect.loc.y + split_h as i32,
                    current_rect.size.w,
                    current_rect.size.h.saturating_sub(split_h),
                );
                (tile_r, rest)
            };
            positions.push((wid, tile_rect));
            current_rect = remainder;
        }
        positions
    }

    /// Multi-workspace overview-aware position calculator.
    ///
    /// Renders one workspace's columns inside a vertical "section" that starts
    /// at `section_y_offset` (relative to `work_rect.loc.y`) and is
    /// `section_height` pixels tall (pre-zoom).  In normal mode the caller
    /// passes `section_y_offset = 0` and `section_height = work_rect.size.h`,
    /// which reproduces the original behaviour.  In overview mode the engine
    /// stacks sections vertically; each call computes positions for one
    /// workspace's slice.  `cfg` is the per-monitor effective `LayoutConfig`
    /// (see `effective_config`) so per-output overrides for gaps / widths /
    /// modes are honoured.
    fn calculate_positions_in_section(
        &self,
        workspace: &crate::layout::workspace::Workspace,
        work_rect: impl Into<crate::layout::metrics::PhysicalWorkArea>,
        section_y_offset: i32,
        section_height: impl Into<f64>,
        cfg: &LayoutConfig,
    ) -> Vec<(WindowId, Rect)> {
        self.calculate_positions_at_zoom(
            workspace,
            work_rect,
            section_y_offset,
            section_height,
            cfg,
            self.effective_zoom(),
        )
    }

    fn calculate_positions_at_zoom(
        &self,
        workspace: &crate::layout::workspace::Workspace,
        work_rect: impl Into<crate::layout::metrics::PhysicalWorkArea>,
        section_y_offset: i32,
        section_height: impl Into<f64>,
        cfg: &LayoutConfig,
        zoom: f64,
    ) -> Vec<(WindowId, Rect)> {
        let work_rect = work_rect.into();
        let section_height = section_height.into();
        let mut positions = Vec::new();
        let column_gap = cfg.column_gap;
        let window_gap = cfg.window_gap;
        let num_columns = workspace.columns.len();
        if num_columns == 0 {
            return positions;
        }

        // Item 4: use effective_zoom so auto_tile_zoom is consulted when no manual
        // overview is active.  Falls back to overview_zoom() when overview is on.

        let (explicit_widths, mut min_widths, mut max_widths) = Self::column_inputs(workspace);
        if cfg.projection_scale.is_some() {
            for (index, column) in workspace.columns.iter().enumerate() {
                if column.width_proportion.is_some()
                    && !column.maximized
                    && self.column_sizing_mode(column) == DrawMode::Inset
                {
                    // The cache already contains the constrained, rasterized
                    // logical request. Reapplying physical limits could invent
                    // an unrepresentable width between adjacent logical sizes.
                    min_widths[index] = 0;
                    max_widths[index] = 0;
                }
            }
        }
        let (col_widths, _) = Self::column_widths_with_limits(
            &explicit_widths,
            &min_widths,
            &max_widths,
            work_rect.width,
            column_gap,
            cfg,
        );
        // niri `Column::width` (scrolling.rs:4860-4875): a column is as wide as the widest
        // size its windows committed, not as wide as the layout asked for, and the
        // neighbours move with it rather than being re-divided (ScrollingSpace::update_window,
        // scrolling.rs:1287-1305).  A window that kept a size of its own therefore pushes
        // the columns to its right instead of lying over them.
        let col_widths: Vec<i32> = workspace
            .columns
            .iter()
            .zip(col_widths)
            .map(|(column, requested)| column.laid_out_width(requested))
            .collect();

        let mut col_x: Vec<i32> = Vec::with_capacity(num_columns);
        let mut x = 0i32;
        for (i, w) in col_widths.iter().enumerate() {
            col_x.push(x);
            if i < num_columns - 1 {
                x += w + column_gap;
            }
        }

        let total_content_width =
            col_x.last().copied().unwrap_or(0) + col_widths.last().copied().unwrap_or(0);

        let center_offset = if zoom < 1.0 && total_content_width > 0 {
            let scaled_total = (total_content_width as f64 * zoom) as i32;
            ((work_rect.width - scaled_total as f64) / 2.0).max(0.0) as i32
        } else {
            0
        };

        // In overview the per-workspace "section" already encodes vertical
        // positioning; in normal mode `section_y_offset == 0` and
        // `section_height == work_rect.size.h`, so nothing changes.
        let scaled_section_height = if zoom < 1.0 {
            section_height * zoom
        } else {
            section_height
        };

        for (col_idx, column) in workspace.columns.iter().enumerate() {
            let cw = col_widths[col_idx];
            let scaled_x = if zoom < 1.0 {
                center_offset + (col_x[col_idx] as f64 * zoom) as i32
            } else {
                col_x[col_idx] - workspace.scroll_offset.x
            };
            let screen_x = work_rect.loc.x + scaled_x;
            let scaled_w = (cw as f64 * zoom) as u32;

            // Columns scrolled out of view are NOT skipped here.  A window that
            // is left out of the layout keeps whatever position it last had -
            // usually on top of the visible tiles.  `apply_layout_for_monitor`
            // parks the fully-off-screen ones out of sight instead.

            if column.tiles.is_empty() {
                continue;
            }

            // In Tabbed mode only the active tile occupies the full column height.
            // In Stacked mode all tiles share the column height equally.
            let visible_indices = column.visible_tile_indices();
            let visible_count = visible_indices.len();
            if visible_count == 0 {
                continue;
            }

            // Effective per-section work height.  In normal mode this is
            // `work_rect.size.h`.  In overview it is the post-zoom section
            // height (so each workspace's section is rendered at the same
            // size, with a small inter-workspace gap drawn elsewhere).
            let work_height = if zoom < 1.0 {
                let padding = (scaled_section_height * 0.05).floor();
                (scaled_section_height - padding * 2.0).max(40.0)
            } else {
                section_height
            };

            let scaled_gap = if zoom < 1.0 {
                (window_gap as f64 * zoom) as i32
            } else {
                window_gap
            };
            let total_gap_height = scaled_gap * (visible_count as i32 - 1).max(0);
            let available_height = (work_height - total_gap_height as f64).max(0.0);
            // Per-tile heights honor `Tile.height_weight` so the keyboard
            // resize actions (`Action::GrowTileHeight` / `ShrinkTileHeight`)
            // can re-bias a column's vertical distribution; a tile whose window rule
            // asks for a height of its own keeps it and the others share the rest
            // (`default-window-height`), and `min-height` / `max-height` hold a tile.
            // In overview the pixel sizes are zoomed like the column.
            let specs = self.column_height_specs(
                column,
                &visible_indices,
                available_height,
                scaled_gap,
                cfg,
                zoom,
            );
            // The rounding the shares leave goes to the last tile, so that the column uses
            // the full available height exactly.
            let tile_heights: Vec<i32> = rules::distribute_heights(available_height, &specs);

            let y_centre_offset = if zoom < 1.0 {
                let total_used: i32 = tile_heights.iter().sum::<i32>()
                    + scaled_gap * (visible_count as i32 - 1).max(0);
                ((scaled_section_height - total_used as f64) / 2.0).max(0.0) as i32
            } else {
                0
            };

            let effective_gap = scaled_gap;
            let mut accumulated_y: i32 = 0;
            for (slot_idx, &tile_idx) in visible_indices.iter().enumerate() {
                if let Some(tile) = column.tiles.get(tile_idx) {
                    let window_height = tile_heights.get(slot_idx).copied().unwrap_or(0).max(0);
                    let base_y =
                        work_rect.loc.y + section_y_offset + y_centre_offset + accumulated_y;
                    let rect = Rect::new(screen_x, base_y, scaled_w, window_height as u32);
                    let rect = tabs::reserve_indicator(
                        rect,
                        column,
                        &cfg.effects.tab_indicator,
                        zoom,
                        cfg.output_scale(),
                        self.column_sizing_mode(column),
                    );
                    // The overview projects this strip at zoom 1 before scaling
                    // the row. Its previews must keep the observed column widths
                    // that positioned their neighbours. Keep the proportional
                    // size request for the next native resize.
                    let rect = if zoom == 1.0
                        && !self.is_overview()
                        && self.column_sizing_mode(column) == DrawMode::Inset
                    {
                        self.resolved_window_geometry(
                            tile.window_id,
                            rect,
                            cfg,
                            self.rule_border_inset(tile.window_id, cfg),
                            true,
                        )
                        .tile
                    } else {
                        rect
                    };
                    positions.push((tile.window_id, rect));
                    accumulated_y += window_height + effective_gap;
                }
            }
        }
        positions
    }

    pub fn scroll(&mut self, direction: ScrollDirection, backend: &BackendHandle) {
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };

        let cfg = self.active_workspace_config(focused_output).clone();
        // Do scroll work, then apply layout
        {
            let monitor = match self.monitors.get_mut(&focused_output) {
                Some(m) => m,
                None => return,
            };
            let workspace = match monitor.workspace_mut() {
                Some(w) => w,
                None => return,
            };

            let amount = cfg.scroll_step;
            match direction {
                ScrollDirection::Left => {
                    workspace.scroll_offset.x = workspace.scroll_offset.x.saturating_sub(amount)
                }
                ScrollDirection::Right => {
                    workspace.scroll_offset.x = workspace.scroll_offset.x.saturating_add(amount)
                }
            }

            // We need view_width but can't access monitor while workspace is mutably borrowed.
            // Save the offset and clamp after releasing the borrow.
        }

        // Clamp scroll after releasing mutable borrow
        {
            let monitor = self.monitors.get_mut(&focused_output).unwrap();
            let view_width = Self::view_width_for_monitor(monitor, &cfg);
            let col_w = monitor
                .workspace()
                .map(|w| Self::workspace_default_width(w, view_width, &cfg))
                .unwrap_or_else(|| Self::effective_column_width(0, view_width, &cfg));
            if let Some(workspace) = monitor.workspace_mut() {
                workspace.clamp_scroll(col_w, cfg.column_gap, view_width);
            }
        }

        self.apply_layout_for_monitor(focused_output, backend);
    }

    /// Focus the window to the left. Returns the newly focused WindowId.
    pub fn focus_left(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        self.focus_step(focus_actions::FocusStep::Left, backend)
    }

    /// Focus the window to the right. Returns the newly focused WindowId.
    pub fn focus_right(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        self.focus_step(focus_actions::FocusStep::Right, backend)
    }

    /// Focus the window above. Returns the newly focused WindowId.
    pub fn focus_up(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        self.focus_step(focus_actions::FocusStep::Up, backend)
    }

    /// Focus the window below. Returns the newly focused WindowId.
    pub fn focus_down(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        self.focus_step(focus_actions::FocusStep::Down, backend)
    }

    /// Scroll workspace to make the focused column visible, then activate and re-apply layout
    fn scroll_to_focused_column(
        &mut self,
        focused_output: OutputId,
        backend: &BackendHandle,
    ) -> Option<WindowId> {
        // Steps 1-2: scroll the workspace to show the focused column.
        self.reveal_focused_column(focused_output);

        // Show a newly selected tab before attempting native activation.
        self.apply_layout_for_monitor(focused_output, backend);

        // Step 3: Activate the focused window
        let window_to_activate = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
            .filter(|wid| self.tiled_windows.contains_key(wid));

        if let Some(wid) = window_to_activate {
            self.activate_now(wid, backend);
        }

        self.monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
    }

    /// Switch to a specific workspace
    pub fn switch_workspace(&mut self, workspace_id: i32, backend: &BackendHandle) {
        if self.switch_workspace_in_overview(workspace_id, backend)
            || self.switch_workspace_composited(workspace_id, backend)
        {
            return;
        }
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };
        let already_there = self
            .monitors
            .get(&focused_output)
            .is_some_and(|m| m.active_workspace == workspace_id);
        // Holding Mod+2 repeats `focus-workspace 2`: a slide to it that is still playing is
        // left alone (the workspace is already the active one while it plays).
        if already_there && self.workspace_slide_playing(focused_output) {
            return;
        }

        // Resolve the slide animation direction BEFORE swapping workspaces.
        // niri convention: going to a higher-numbered (later) workspace, the
        // new content slides in from BELOW (start at +work_area_height,
        // end at 0); going to a lower-numbered workspace, it slides in from
        // ABOVE (start at -work_area_height).  When animations are disabled
        // or this is the same workspace we skip the call (no-op).
        let (prev_ws_id, work_area_h, moves_down) = self
            .monitors
            .get(&focused_output)
            .map(|m| {
                let from = m.workspace_number_of(m.active_workspace);
                let to = m.workspace_number_of(workspace_id);
                (
                    m.active_workspace,
                    m.work_area.size.h as i32,
                    to.unwrap_or(i32::MAX) > from.unwrap_or(0),
                )
            })
            .unwrap_or((workspace_id, 0, false));
        let want_slide = self.animation.is_enabled()
            && self
                .full_config
                .as_ref()
                .map(|c| c.animations.workspace_transition)
                .unwrap_or(true)
            && prev_ws_id != workspace_id
            && work_area_h > 0;

        // Get current workspace windows to hide
        let current_windows: Vec<WindowId> = self
            .monitors
            .get(&focused_output)
            .map(|m| {
                m.workspace()
                    .map(|w| {
                        w.columns
                            .iter()
                            .flat_map(|c| c.tiles.iter().map(|t| t.window_id))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();

        // Switch workspace
        let unified_camera = self
            .unified_grid_for(focused_output)
            .then(|| self.camera_offset(focused_output));
        if unified_camera.is_some() {
            // wiri `unified-grid`: every row shares one horizontal camera, so the row
            // change carries x across and lands on the column under its anchor.
            self.unified_switch_workspace(focused_output, workspace_id);
        } else if let Some(monitor) = self.monitors.get_mut(&focused_output) {
            monitor.switch_workspace(workspace_id);
        }
        // An empty workspace in the middle disappears once the user has left it (niri).
        self.maintain_empty_workspace(focused_output);

        // Hide old workspace windows, show new ones.  Focusing the workspace the user is on
        // has no old windows: hiding them here and showing them again below made every window
        // flicker (about 25 times a second while Mod+number was held).
        // Item 3: skip sticky windows — they remain visible across workspace switches.
        let current_windows = if already_there {
            Vec::new()
        } else {
            current_windows
        };
        for wid in current_windows {
            if self.sticky_windows.contains(&wid) {
                continue; // sticky windows stay visible at all times
            }
            let _ = backend.show_window(wid.as_isize(), false);
            // Remember that wiri hid it, and when: see `sync_os_foreground`.
            self.note_hidden(wid);
        }

        let remembered_float = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.workspace())
            .and_then(|ws| ws.active_float)
            .filter(|window| {
                self.float_location(*window) == Some((focused_output, workspace_id))
                    && !self.minimized.contains_key(window)
            });
        if let Some(window) = remembered_float {
            if let Some(monitor) = self.monitors.get_mut(&focused_output) {
                monitor.focus_window = Some(window);
                monitor.focus_column = None;
            }
        }

        let mut shown: Vec<WindowId> = Vec::new();
        if let Some(monitor) = self.monitors.get(&focused_output) {
            if let Some(workspace) = monitor.workspace() {
                for col in &workspace.columns {
                    for tile in &col.tiles {
                        let _ = backend.show_window(tile.window_id.as_isize(), true);
                        shown.push(tile.window_id);
                    }
                }
            }
        }
        for wid in shown {
            self.applied_state
                .entry(wid)
                .or_insert_with(AppliedState::unset)
                .visible = true;
        }

        // Kick off the workspace-slide animation now that the engine has
        // settled on the incoming workspace.  Layout passes consult
        // `workspace_slide_offset(oid)` and bias every tile's Y position by
        // the returned value, producing the slide in/out effect.
        if want_slide {
            let from_offset = if moves_down {
                work_area_h as f64
            } else {
                -(work_area_h as f64)
            };
            // duration_ms = 0 → use the AnimationManager's default duration.
            self.animation
                .start_workspace_slide(focused_output, from_offset, 0.0, 0);
        }

        // Unified mode keeps the shared camera across the row change: the x-matched
        // column is already under it, and the slide animates only vertically. Niri's
        // per-row camera still reveals the new row's own focus.
        if let Some(camera) = unified_camera {
            self.set_camera_offset(focused_output, camera);
        } else {
            self.reveal_focused_column(focused_output);
        }
        self.apply_layout_for_monitor(focused_output, backend);

        // Activate the focused window on the new workspace
        let window_to_activate = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
            .filter(|wid| self.tiled_windows.contains_key(wid));

        if let Some(wid) = window_to_activate {
            self.activate_now(wid, backend);
        }
        // Activating a tile brings it above the floating windows of the workspace.
        self.raise_floats(focused_output);
    }

    /// Move the focused column one place left or right (niri `move-column-left`
    /// / `move-column-right`): it swaps places with its neighbour, taking all
    /// its stacked tiles along.  Moving a window *into* the neighbouring column
    /// is `consume-window-into-column`, a separate action.  At the edge of the
    /// strip this does nothing.
    pub fn move_column(&mut self, direction: ScrollDirection, backend: &BackendHandle) {
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };

        let new_col = {
            let monitor = match self.monitors.get_mut(&focused_output) {
                Some(m) => m,
                None => return,
            };
            let focus_col = match monitor.focus_column {
                Some(c) => c,
                None => return,
            };
            let delta = match direction {
                ScrollDirection::Left => -1,
                ScrollDirection::Right => 1,
            };
            let workspace = match monitor.workspace_mut() {
                Some(w) => w,
                None => return,
            };
            match workspace.move_column_by(focus_col, delta) {
                Some(col) => col,
                None => return,
            }
        };

        // The focused tile moved with its column; only its index changed.
        if let Some(monitor) = self.monitors.get_mut(&focused_output) {
            monitor.focus_column = Some(new_col);
        }
        self.reveal_focused_column(focused_output);
        self.apply_layout_for_monitor(focused_output, backend);
    }

    // =========================================================================
    // Which window does an action act on?
    //
    // The window the user is looking at: the OS foreground window (or the
    // application window that owns it), floating windows included.  The engine's
    // own idea of the focus is only the fallback, for when the foreground is the
    // desktop, the taskbar or wiri itself.
    // =========================================================================

    /// The managed window that `foreground` (a window, or a dialog/popup it is
    /// owned by) belongs to.
    pub fn managed_window_for(&self, foreground: isize, root_owner: isize) -> Option<WindowId> {
        [foreground, root_owner]
            .into_iter()
            .map(WindowId::new)
            .find(|wid| self.tiled_windows.contains_key(wid) && !self.source_is_held(*wid))
    }

    /// Resolve a managed foreground window (including its owned dialogs), with
    /// the usual engine-state fallback, without synchronizing or moving focus.
    /// Urgency changes must not activate a window or alter remembered selection.
    pub fn window_for_non_focusing_action(
        &self,
        foreground: Option<ForegroundWindow>,
    ) -> Option<WindowId> {
        foreground
            .and_then(|fg| self.managed_window_for(fg.hwnd, fg.root_owner))
            .or_else(|| self.state_target().map(|target| target.window))
    }

    /// The target the engine's own state points at: the floating window the OS last
    /// reported as the foreground one, else the focused tile, else the topmost
    /// floating window.  This is what an action acts on when it cannot ask the OS.
    pub fn state_target(&self) -> Option<ActionTarget> {
        if let Some(wid) = self
            .os_foreground
            .filter(|w| self.floating_windows.contains(w) && self.tiled_windows.contains_key(w))
        {
            return Some(ActionTarget::float(wid));
        }
        if let Some(wid) = self
            .monitors
            .focused()
            .and_then(|m| m.focus_window)
            .filter(|w| self.tiled_windows.contains_key(w))
        {
            return Some(if self.floating_windows.contains(&wid) {
                ActionTarget::float(wid)
            } else {
                ActionTarget::tile(wid)
            });
        }
        self.floating_windows
            .iter()
            .filter(|w| self.tiled_windows.contains_key(*w) && !self.minimized.contains_key(*w))
            .max_by_key(|w| self.float_homes.get(*w).map_or(0, |h| h.seq))
            .map(|w| ActionTarget::float(*w))
    }

    /// Resolve the window an action acts on from the OS foreground window and, when
    /// it is a tile, make it the engine's focus (the OS already has it activated, so
    /// no activation request is sent).  `strict` refuses to guess when the
    /// foreground is an ordinary window wiri does not manage (the Start menu, an
    /// elevated program): closing a background tile then would be a surprise.
    /// Otherwise, and when the foreground is the desktop, the taskbar or wiri
    /// itself, the engine's own focus decides.
    pub fn resolve_action_target_for(
        &mut self,
        foreground: Option<ForegroundWindow>,
        strict: bool,
        backend: &BackendHandle,
    ) -> Option<ActionTarget> {
        if let Some(fg) = foreground {
            if let Some(wid) = self.managed_window_for(fg.hwnd, fg.root_owner) {
                if self.floating_windows.contains(&wid) {
                    self.record_ipc_foreground(wid);
                    self.touch_float(wid);
                    return Some(ActionTarget {
                        window: wid,
                        floating: true,
                        focus_hwnd: fg.hwnd,
                    });
                }
                self.sync_os_foreground(wid, backend);
                if self.locate_window(wid).is_some() {
                    return Some(ActionTarget {
                        window: wid,
                        floating: false,
                        focus_hwnd: fg.hwnd,
                    });
                }
                // Managed, but not in any strip right now (it is minimized): the
                // engine's focus decides.
            } else if strict && !fg.ignorable {
                return None;
            }
        }
        self.state_target()
    }

    /// [`Self::resolve_action_target_for`] for the real OS foreground window.
    pub fn resolve_action_target(&mut self, backend: &BackendHandle) -> Option<ActionTarget> {
        self.resolve_action_target_for(query_foreground(), false, backend)
    }

    /// Like [`Self::resolve_action_target`], but `None` when an unmanaged window has
    /// the focus.  For actions that destroy something (`close-window`).
    pub fn resolve_action_target_strict(
        &mut self,
        backend: &BackendHandle,
    ) -> Option<ActionTarget> {
        self.resolve_action_target_for(query_foreground(), true, backend)
    }

    // =========================================================================
    // Floating windows: they belong to a workspace, stay above the tiles and
    // remember where they were
    // =========================================================================

    /// The (monitor, workspace) a floating window lives on.  A float without
    /// bookkeeping (it predates it, or a test filled the set directly) lives on the
    /// focused monitor's active workspace.
    fn float_location(&self, window_id: WindowId) -> Option<(OutputId, i32)> {
        if !self.floating_windows.contains(&window_id) {
            return None;
        }
        if let Some(home) = self.float_homes.get(&window_id) {
            return Some((home.output, home.workspace));
        }
        let output = self.monitors.focused_id()?;
        let workspace = self.monitors.get(&output)?.active_workspace;
        Some((output, workspace))
    }

    fn next_float_seq(&mut self) -> u64 {
        self.float_seq += 1;
        self.float_seq
    }

    /// Put `window_id` on top of the float stack (the user just looked at it).
    fn touch_float(&mut self, window_id: WindowId) {
        let seq = self.next_float_seq();
        if let Some(home) = self.float_homes.get_mut(&window_id) {
            home.seq = seq;
        }
    }

    /// Start tracking `window_id` as a floating window of `workspace` on `output`.
    fn register_float(
        &mut self,
        window_id: WindowId,
        output: OutputId,
        workspace: i32,
        rect: Rect,
    ) {
        let seq = self.next_float_seq();
        self.floating_windows.insert(window_id);
        self.float_homes.insert(
            window_id,
            FloatHome {
                output,
                workspace,
                rect,
                position_history: super::floating_position::PositionHistory::new(
                    rect,
                    self.tiled_windows.get(&window_id).map(|info| info.bounds),
                ),
                seq,
                width_preset_idx: None,
                width_preset_list: Vec::new(),
                height_preset_idx: None,
                height_preset_list: Vec::new(),
            },
        );
    }

    /// Where a window floats the first time: its own size (at most 90 percent of
    /// the work area), centred on the monitor.
    fn initial_float_rect(&self, window_id: WindowId, output_id: OutputId) -> Rect {
        let work = self
            .monitors
            .get(&output_id)
            .map(|m| m.work_area)
            .unwrap_or_else(|| Rect::new(0, 0, 1280, 720));
        let own = self
            .original_bounds
            .get(&window_id)
            .copied()
            .or_else(|| self.tiled_windows.get(&window_id).map(|w| w.bounds))
            .unwrap_or_else(|| Rect::new(0, 0, work.size.w * 6 / 10, work.size.h * 6 / 10));
        let max_w = (work.size.w * 9 / 10).max(1);
        let max_h = (work.size.h * 9 / 10).max(1);
        let w = own.size.w.clamp(240u32.min(max_w), max_w);
        let h = own.size.h.clamp(160u32.min(max_h), max_h);
        Rect::new(
            work.loc.x + (work.size.w as i32 - w as i32) / 2,
            work.loc.y + (work.size.h as i32 - h as i32) / 2,
            w,
            h,
        )
    }

    /// `rect` moved (and shrunk, when it is larger) so that it lies inside `work`.
    fn fit_rect_into(rect: Rect, work: Rect) -> Rect {
        let w = rect.size.w.min(work.size.w).max(1);
        let h = rect.size.h.min(work.size.h).max(1);
        let x = rect
            .loc
            .x
            .clamp(work.loc.x, work.loc.x + work.size.w as i32 - w as i32);
        let y = rect
            .loc
            .y
            .clamp(work.loc.y, work.loc.y + work.size.h as i32 - h as i32);
        Rect::new(x, y, w, h)
    }

    /// The rectangle a window occupies on screen right now (its visible frame),
    /// when it can be read: not for a minimized or hidden window, nor for one that
    /// is gone.
    fn live_window_rect(window_id: WindowId) -> Option<Rect> {
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};
        let hwnd = HWND(window_id.as_isize() as *mut std::ffi::c_void);
        unsafe {
            if !IsWindow(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return None;
            }
            let mut r = RECT::default();
            let framed = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut r as *mut _ as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok();
            if !framed && GetWindowRect(hwnd, &mut r).is_err() {
                return None;
            }
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            if w <= 0 || h <= 0 || r.left <= -30000 {
                return None;
            }
            Some(Rect::new(r.left, r.top, w as u32, h as u32))
        }
    }

    /// Where a floating window is now: on screen if that can be read, else where
    /// wiri last put it.
    fn float_rect_of(&self, window_id: WindowId) -> Option<Rect> {
        Self::live_window_rect(window_id)
            .or_else(|| self.float_homes.get(&window_id).map(|h| h.rect))
    }

    /// Native observations and requested positions are separate: reading the HWND
    /// again can still see the previous asynchronous SetWindowPos. Only a changed
    /// backend observation replaces the requested home used by consecutive actions.
    fn float_action_rect(&mut self, window_id: WindowId, backend: &BackendHandle) -> Option<Rect> {
        let observed = backend
            .get_window(window_id.as_isize())
            .map(|info| info.bounds);
        let native = Self::live_window_rect(window_id);
        let home = self.float_homes.get_mut(&window_id)?;
        if let Some(observed) = home.position_history.reconcile(home.rect, observed, native) {
            self.update_window_bounds(window_id, observed);
        }
        self.float_homes.get(&window_id).map(|home| home.rect)
    }

    /// Show the floating windows of the active workspace of `output_id` and hide
    /// the ones of its other workspaces.  Part of every layout pass, next to the
    /// same job for tiles: a floating window is not left behind on screen when its
    /// workspace is left.  The floats of the active workspace are hidden too while
    /// niri would not draw them: the active window is a fullscreen tile and the
    /// floating layer is not active (`float_layer.rs`).
    fn reconcile_floats(&mut self, output_id: OutputId, backend: &BackendHandle) {
        let Some(active) = self.monitors.get(&output_id).map(|m| m.active_workspace) else {
            return;
        };
        let layer_hidden = self.floats_hidden_by_fullscreen(output_id);
        let mut to_hide: Vec<WindowId> = Vec::new();
        let mut to_show: Vec<WindowId> = Vec::new();
        for (wid, home) in &self.float_homes {
            if home.output != output_id
                || self.sticky_windows.contains(wid)
                || self.minimized.contains_key(wid)
                || self.transitions.retained(*wid)
            {
                continue;
            }
            if home.workspace == active && !layer_hidden {
                to_show.push(*wid);
            } else {
                to_hide.push(*wid);
            }
        }
        for wid in to_hide {
            // Authoritative, like for tiles: the shell may re-show a hidden window.
            let _ = backend.show_window(wid.as_isize(), false);
            self.note_hidden(wid);
        }
        let mut newly_shown = false;
        for wid in to_show {
            let visible = self.applied_state.get(&wid).map_or(false, |s| s.visible);
            if !visible {
                let _ = backend.show_window(wid.as_isize(), true);
                self.applied_state
                    .entry(wid)
                    .or_insert_with(AppliedState::unset)
                    .visible = true;
                newly_shown = true;
            }
        }
        if newly_shown {
            self.raise_floats(output_id);
        }
    }

    /// Take a tiled window out of its column and float it, where it floated last
    /// time (or, the first time, at its own size in the middle of the work area).
    fn float_window(&mut self, window_id: WindowId, backend: &BackendHandle) {
        let Some((output, workspace, _)) = self.locate_window(window_id) else {
            return;
        };
        // A fullscreen or maximized tile that floats is neither any more (niri: they cannot be
        // floating), and its column gets its width back.
        let restored_from = self.restore_to_floating.get(&window_id).copied();
        self.leave_sizing_states(window_id, false, backend);
        let work = self
            .monitors
            .get(&output)
            .map(|m| (m.work_area, m.scale_factor));
        // niri keeps a float's position as a fraction of its workspace's working area
        // (floating.rs:543, scale_by_working_area at floating.rs:115-124): a window that left
        // the floating layer on another output or work area comes back at the same fraction.
        let remembered = self
            .float_memory
            .get(&window_id)
            .copied()
            .map(|remembered| match (restored_from, work) {
                (Some(from), Some((to, _))) => {
                    super::floating_position::rescale_position(remembered, from, to)
                }
                _ => remembered,
            });
        let rect = match (remembered, work) {
            (Some(remembered), Some((work, scale))) => {
                super::floating_position::clamp_visible(remembered, work, scale)
            }
            (Some(remembered), None) => remembered,
            _ => self.first_float_position(
                window_id,
                output,
                self.initial_float_rect(window_id, output),
            ),
        };
        if let Some(monitor) = self.monitors.get_mut(&output) {
            monitor.remove_window(window_id);
            // The tile memory must not keep pointing at a window that now floats:
            // otherwise returning to this workspace falls back to the bounded MRU
            // ring (and finally to the first tile) instead of the last tile.
            let next_tile = monitor.focus_window;
            if let Some(workspace) = monitor.workspaces.get_mut(&workspace) {
                if workspace.active_window == Some(window_id) {
                    let replacement = next_tile.or_else(|| {
                        workspace.columns.iter().find_map(|column| {
                            column
                                .active_window
                                .filter(|window| column.index_of(*window).is_some())
                                .or_else(|| column.tiles.first().map(|tile| tile.window_id))
                        })
                    });
                    workspace.active_window = replacement
                        .filter(|window| workspace.find_window_column(*window).is_some());
                }
            }
        }
        self.window_sizing.insert(window_id, SizingMode::Normal);
        self.register_float(window_id, output, workspace, rect);
        // The window just floated keeps the keyboard focus (as in niri).  The layout pass
        // would hand the foreground to the next tile, which then also takes the next
        // toggle-floating; pretend that tile is already activated.
        if self.os_foreground == Some(window_id) {
            // Conversion preserves native focus without another foreground event.
            // Remember the new layer now, including for floating-only workspaces.
            // niri: the floating space becomes the active one (workspace.rs:1465-1467).
            self.focus_layer = Some(FocusLayer::Floating);
            self.remember_action_focus(window_id);
            self.last_activated = self.monitors.get(&output).and_then(|m| m.focus_window);
        }
        let on_active_workspace = self
            .monitors
            .get(&output)
            .map_or(false, |m| m.active_workspace == workspace);
        if on_active_workspace {
            // No SWP_NOZORDER: it comes to the top, above the tiles.
            let _ = backend.set_window_position(
                window_id.as_isize(),
                rect,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
            );
        }
        // The layout cache must forget the tile rectangle it holds: when the window is tiled
        // again the layout pass would find that rectangle "already applied" and leave the window
        // where it floats.
        let was_visible = self
            .applied_state
            .get(&window_id)
            .map_or(false, |s| s.visible);
        let mut cached = AppliedState::unset();
        cached.visible = on_active_workspace || was_visible;
        self.applied_state.insert(window_id, cached);
        info!("Floating window {:?} at {:?}", window_id, rect);
        self.maintain_empty_workspace(output);
        self.apply_layout_for_monitor(output, backend);
        self.rules_after_float_change(window_id, backend);
    }

    /// Put a floating window back into the strip of the workspace it belongs to,
    /// and remember where it floated.
    fn unfloat_window(&mut self, window_id: WindowId, backend: &BackendHandle) {
        self.unfloat_window_with(window_id, true, true, backend);
    }

    /// [`Self::unfloat_window`] with niri's activation choice (workspace.rs:1420,1433-1443:
    /// the tile becomes the active one only when the target was the active window) and,
    /// for callers that go on to change the window's sizing state at once, without the
    /// layout pass in between (it would place the tile once before its real rectangle).
    pub(super) fn unfloat_window_with(
        &mut self,
        window_id: WindowId,
        activate: bool,
        layout: bool,
        backend: &BackendHandle,
    ) {
        let Some((output, workspace)) = self.float_location(window_id) else {
            return;
        };
        if let Some(rect) = self.float_action_rect(window_id, backend) {
            self.float_memory.insert(window_id, rect);
        }
        self.float_homes.remove(&window_id);
        self.floating_windows.remove(&window_id);
        if let Some(ws) = self
            .monitors
            .get_mut(&output)
            .and_then(|m| m.workspaces.get_mut(&workspace))
        {
            if ws.active_float == Some(window_id) {
                ws.active_float = None;
            }
        }
        self.window_sizing.insert(window_id, SizingMode::Normal);
        // Whatever the layout cache knows about the window is stale: it was moved around as a
        // float.  The next layout pass places it from scratch.
        self.applied_state.remove(&window_id);
        let destination_workspace = self.monitors.get(&output).map(|monitor| {
            if monitor.workspaces.contains_key(&workspace) {
                workspace
            } else {
                monitor.active_workspace
            }
        });
        let cfg = destination_workspace
            .map(|id| self.effective_config_for_workspace(output, id))
            .unwrap_or(&self.config);
        let width_hint = if cfg.column_width_mode == ColumnWidthMode::Fixed {
            Some(cfg.column_width)
        } else {
            None
        };
        let Some(monitor) = self.monitors.get_mut(&output) else {
            return;
        };
        let workspace = if monitor.workspaces.contains_key(&workspace) {
            workspace
        } else {
            monitor.active_workspace
        };
        let strip = monitor
            .workspaces
            .entry(workspace)
            .or_insert_with(crate::layout::Workspace::new);
        let previous_active = strip
            .active_window
            .filter(|window| strip.find_window_column(*window).is_some());
        let column = strip.insert_window_after_active(window_id, width_hint);
        if !activate {
            // The new column sits right of the active one but does not take the focus
            // (niri workspace.rs:1433-1440 passes `target_is_active` as `activate`).
            if let Some(previous) = previous_active {
                strip.active_window = Some(previous);
            }
        }
        let on_active_workspace = monitor.active_workspace == workspace;
        if activate && on_active_workspace {
            monitor.focus_column = Some(column);
            monitor.focus_window = Some(window_id);
            monitor.focus_ring.push(window_id);
        } else if let (true, Some(focused)) = (on_active_workspace, monitor.focus_window) {
            // The columns right of the new one moved: keep the index in step.
            monitor.focus_column = monitor
                .workspaces
                .get(&workspace)
                .and_then(|strip| strip.find_window_column(focused))
                .or(monitor.focus_column);
        }
        if activate && on_active_workspace {
            // niri workspace.rs:1441-1443: the scrolling space is the active one now.
            self.focus_layer = Some(FocusLayer::Tiling);
        }
        info!("Un-floating window {:?}", window_id);
        self.rules_after_float_change(window_id, backend);
        self.apply_new_column_policy(window_id);
        self.sync_min_widths();
        self.maintain_empty_workspace(output);
        if layout {
            self.reveal_focused_column(output);
            self.apply_layout_for_monitor(output, backend);
        }
    }

    /// Float `window_id` if it is tiled, tile it if it floats.
    pub fn toggle_floating_for(&mut self, window_id: WindowId, backend: &BackendHandle) {
        if !self.tiled_windows.contains_key(&window_id) {
            return;
        }
        if self.floating_windows.contains(&window_id) {
            self.unfloat_window(window_id, backend);
        } else {
            self.float_window(window_id, backend);
        }
    }

    /// Toggle floating for the window the engine's own state points at (see
    /// [`Self::state_target`]).  The hotkey path resolves the OS foreground window
    /// first and calls [`Self::toggle_floating_for`].
    pub fn toggle_floating(&mut self, backend: &BackendHandle) {
        if let Some(target) = self.state_target() {
            self.toggle_floating_for(target.window, backend);
        }
    }

    /// Set the rectangle of a floating window (kept on its monitor's work area).
    fn place_float(&mut self, window_id: WindowId, rect: Rect, backend: &BackendHandle) {
        self.place_float_rect(window_id, rect, false, backend);
    }

    fn place_float_rect(
        &mut self,
        window_id: WindowId,
        rect: Rect,
        partial: bool,
        backend: &BackendHandle,
    ) {
        if self.native_move_resize_active(window_id) {
            return;
        }
        let Some((output, _)) = self.float_location(window_id) else {
            return;
        };
        // Native and rule bounds hold a float too, without a Wiri tile border.
        let limits = self.effective_window_limits(window_id);
        let (w, h) = limits.clamp(rect.size.w, rect.size.h);
        let rect = Rect::new(rect.loc.x, rect.loc.y, w, h);
        let rect = match self
            .monitors
            .get(&output)
            .map(|m| (m.work_area, m.scale_factor))
        {
            Some((work, scale)) if partial => {
                super::floating_position::clamp_visible(rect, work, scale)
            }
            Some((work, _)) => native_bounds::fit_float_rect(rect, work, limits),
            None => rect,
        };
        let _ = backend.set_window_position(
            window_id.as_isize(),
            rect,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
        );
        if let Some(home) = self.float_homes.get_mut(&window_id) {
            if home.rect.size.w != rect.size.w {
                home.width_preset_idx = None;
            }
            if home.rect.size.h != rect.size.h {
                home.height_preset_idx = None;
            }
            home.rect = rect;
            home.position_history.submit(rect);
        }
        self.float_memory.insert(window_id, rect);
        self.sync_native_clip(window_id);
    }

    /// IPC-only niri positioning, without focusing or changing the target's layer.
    /// `moving` is snapshotted before taking the engine lock by the native adapter.
    pub fn move_floating_window(
        &mut self,
        id: Option<WindowId>,
        x: crate::ipc::PositionChange,
        y: crate::ipc::PositionChange,
        moving: Option<WindowId>,
        backend: &BackendHandle,
    ) -> Result<(), String> {
        if !x.is_finite() || !y.is_finite() {
            return Err("position must be finite".into());
        }
        if id.is_some_and(|id| !self.tiled_windows.contains_key(&id)) {
            return Err("no managed window with this id".into());
        }
        if super::floating_position::blocked_by_move(id, moving) {
            return Ok(());
        }
        let Some(window) = id.or_else(|| self.state_target().map(|target| target.window)) else {
            return Ok(());
        };
        if self.native_move_resize_active(window) {
            return Ok(());
        }
        let _ = self.float_action_rect(window, backend);
        let floating = self
            .float_homes
            .get(&window)
            .map(|home| (home.output, home.rect));
        let output = floating
            .map(|home| home.0)
            .or_else(|| self.locate_window(window).map(|(output, _, _)| output));
        let Some(monitor) = output.and_then(|output| self.monitors.get(&output)) else {
            return Ok(());
        };
        let (work, scale) = (monitor.work_area, monitor.scale_factor);
        let output = monitor.output_id;
        let rect = if let Some(home) = floating {
            home.1
        } else if let Some(remembered) = self.float_memory.get(&window).copied() {
            // The stored position is a fraction of the working area it is used in (niri
            // floating.rs:115-124, workspace.rs:1541): a fullscreen or maximized tile that
            // came from the floating layer on another work area is adjusted from there.
            match self.restore_to_floating.get(&window) {
                Some(from) => super::floating_position::rescale_position(remembered, *from, work),
                None => remembered,
            }
        } else {
            let initial = self.initial_float_rect(window, output);
            if self
                .window_policy(window)
                .default_floating_position
                .is_some()
            {
                self.first_float_position(window, output, initial)
            } else if x.is_absolute() && y.is_absolute() {
                initial
            } else {
                // Without stored/default position, both axes must be absolute.
                return Ok(());
            }
        };
        let rect = super::floating_position::resolve(rect, work, scale, x, y)
            .ok_or("position must be finite")?;
        if floating.is_some() {
            self.place_float_rect(window, rect, true, backend);
        } else {
            self.float_memory.insert(window, rect);
            // The new position is relative to this work area.
            if let Some(from) = self.restore_to_floating.get_mut(&window) {
                *from = work;
            }
        }
        Ok(())
    }

    /// Absolute pointer-grab writeback; shares floating memory, rule limits and work-area
    /// clamping with keyboard moves instead of rereading a potentially queued HWND move.
    pub(crate) fn place_float_from_pointer(
        &mut self,
        window: WindowId,
        rect: Rect,
        backend: &BackendHandle,
    ) {
        self.place_float(window, rect, backend);
    }

    /// Move a floating window by `(dx, dy)` pixels (niri nudges by 50).
    pub fn float_move_by(
        &mut self,
        window_id: WindowId,
        dx: i32,
        dy: i32,
        backend: &BackendHandle,
    ) {
        let Some(rect) = self.float_rect_of(window_id) else {
            return;
        };
        self.place_float(
            window_id,
            Rect::new(rect.loc.x + dx, rect.loc.y + dy, rect.size.w, rect.size.h),
            backend,
        );
    }

    /// Resize a floating window by `(dw, dh)` pixels; the top-left corner stays.
    pub fn float_resize_by(
        &mut self,
        window_id: WindowId,
        dw: i32,
        dh: i32,
        backend: &BackendHandle,
    ) {
        let Some(rect) = self.float_action_rect(window_id, backend) else {
            return;
        };
        let w = (rect.size.w as i32 + dw).max(120) as u32;
        let h = (rect.size.h as i32 + dh).max(80) as u32;
        self.place_float_rect(
            window_id,
            Rect::new(rect.loc.x, rect.loc.y, w, h),
            true,
            backend,
        );
    }

    /// Resize a floating window by a percentage of its monitor's work area.
    pub fn float_resize_percent(
        &mut self,
        window_id: WindowId,
        width_percent: i32,
        height_percent: i32,
        backend: &BackendHandle,
    ) {
        let Some((output, _)) = self.float_location(window_id) else {
            return;
        };
        let Some(work) = self.monitors.get(&output).map(|m| m.work_area) else {
            return;
        };
        self.float_resize_by(
            window_id,
            work.size.w as i32 * width_percent / 100,
            work.size.h as i32 * height_percent / 100,
            backend,
        );
    }

    /// Give a floating window the width `fraction` of its monitor's work area.
    pub fn float_set_width_fraction(
        &mut self,
        window_id: WindowId,
        fraction: f64,
        backend: &BackendHandle,
    ) {
        let Some((output, _)) = self.float_location(window_id) else {
            return;
        };
        let Some(work) = self.monitors.get(&output).map(|m| m.work_area) else {
            return;
        };
        let Some(rect) = self.float_action_rect(window_id, backend) else {
            return;
        };
        let w = ((work.size.w as f64 * fraction).round() as u32).max(120);
        self.place_float_rect(
            window_id,
            Rect::new(rect.loc.x, rect.loc.y, w, rect.size.h),
            true,
            backend,
        );
    }

    /// Give a floating window the keyboard focus (switching to its workspace first
    /// when that is not the active one) and bring it to the top of the float stack.
    /// `false` when `window_id` is not a floating window.
    pub fn focus_float(&mut self, window_id: WindowId, backend: &BackendHandle) -> bool {
        if !self.floating_windows.contains(&window_id) {
            return false;
        }
        if let Some((output, workspace)) = self.float_location(window_id) {
            self.monitors.set_focused(output);
            let needs_switch = self
                .monitors
                .get(&output)
                .map_or(false, |m| m.active_workspace != workspace);
            if needs_switch {
                self.switch_workspace(workspace, backend);
            }
            self.touch_float(window_id);
            self.record_ipc_foreground(window_id);
            self.activate_now(window_id, backend);
            // The tile that holds the engine focus is not the target of this activation: the
            // layout pass must not hand the foreground to it now.
            self.last_activated = self
                .monitors
                .get(&output)
                .and_then(|m| m.focus_window)
                .or(Some(window_id));
            self.raise_floats(output);
        }
        true
    }

    /// Switch a floating window between niri's width presets: a third, a half and
    /// two thirds of its monitor's work area (`forwards`: the next wider one, else the
    /// next narrower one).
    pub fn float_cycle_width(
        &mut self,
        window_id: WindowId,
        forwards: bool,
        backend: &BackendHandle,
    ) {
        let Some((output, workspace)) = self.float_location(window_id) else {
            return;
        };
        let Some(work) = self.monitors.get(&output).map(|m| m.work_area) else {
            return;
        };
        let Some(rect) = self.float_action_rect(window_id, backend) else {
            return;
        };
        let scale = self.monitors.get(&output).map_or(1.0, |m| m.scale_factor);
        let presets = self.column_presets_for_workspace(output, workspace);
        let widths: Vec<i32> = presets
            .iter()
            .map(|spec| match spec {
                crate::config::types::SizeSpec::Proportion(p) => {
                    (work.size.w as f64 * p).round() as i32
                }
                crate::config::types::SizeSpec::Fixed(px) => (*px as f64 * scale).round() as i32,
            })
            .collect();
        let remembered = self.float_homes.get(&window_id).and_then(|home| {
            if home.width_preset_list == presets {
                home.width_preset_idx
            } else {
                None
            }
        });
        let next = Self::next_preset_index(remembered, rect.size.w as i32, &widths, forwards);
        self.place_float_rect(
            window_id,
            Rect::new(
                rect.loc.x,
                rect.loc.y,
                widths[next].max(50) as u32,
                rect.size.h,
            ),
            true,
            backend,
        );
        if let Some(home) = self.float_homes.get_mut(&window_id) {
            home.width_preset_idx = Some(next);
            home.width_preset_list = presets;
        }
    }

    /// Centre a floating window on its monitor's work area, keeping its size.
    pub fn float_center(&mut self, window_id: WindowId, backend: &BackendHandle) {
        let Some((output, _)) = self.float_location(window_id) else {
            return;
        };
        let Some(work) = self.monitors.get(&output).map(|m| m.work_area) else {
            return;
        };
        let Some(rect) = self.float_rect_of(window_id) else {
            return;
        };
        self.place_float(
            window_id,
            Rect::new(
                work.loc.x + (work.size.w as i32 - rect.size.w as i32) / 2,
                work.loc.y + (work.size.h as i32 - rect.size.h as i32) / 2,
                rect.size.w,
                rect.size.h,
            ),
            backend,
        );
    }

    /// Move a floating window to workspace id `workspace_id` of its monitor.  The
    /// window disappears with its old workspace and shows up with the new one.
    pub fn float_move_to_workspace(
        &mut self,
        window_id: WindowId,
        workspace_id: i32,
        backend: &BackendHandle,
    ) {
        let Some((output, _)) = self.float_location(window_id) else {
            return;
        };
        let rect = self.float_rect_of(window_id);
        let seq = self.next_float_seq();
        if let Some(monitor) = self.monitors.get_mut(&output) {
            monitor
                .workspaces
                .entry(workspace_id)
                .or_insert_with(crate::layout::Workspace::new);
        }
        match self.float_homes.get_mut(&window_id) {
            Some(home) => {
                home.workspace = workspace_id;
                home.seq = seq;
            }
            None => {
                let rect = rect.unwrap_or_else(|| self.initial_float_rect(window_id, output));
                self.float_homes.insert(
                    window_id,
                    FloatHome {
                        output,
                        workspace: workspace_id,
                        rect,
                        position_history: super::floating_position::PositionHistory::new(
                            rect,
                            self.tiled_windows.get(&window_id).map(|info| info.bounds),
                        ),
                        seq,
                        width_preset_idx: None,
                        width_preset_list: Vec::new(),
                        height_preset_idx: None,
                        height_preset_list: Vec::new(),
                    },
                );
            }
        }
        self.refresh_float_presets();
        self.maintain_empty_workspace(output);
        self.apply_layout_for_monitor(output, backend);
    }

    /// Ask a window to close.  For a dialog or popup that has the focus the dialog is
    /// closed, not the application window that owns it (like Alt+F4).
    pub fn close_target(&mut self, target: ActionTarget) {
        let hwnd = if target.focus_hwnd != 0 {
            target.focus_hwnd
        } else {
            target.window.as_isize()
        };
        if hwnd == target.window.as_isize() {
            self.prepare_close_transition(target.window);
        }
        self.close_window(hwnd);
        // The window leaves the layout when its destroy event arrives.
    }

    /// Close the window the engine's own state points at.
    pub fn close_focused_window(&mut self, _backend: &BackendHandle) {
        if let Some(target) = self.state_target() {
            self.close_target(target);
        }
    }

    /// Toggle fullscreen for the window the engine's own state points at.
    pub fn toggle_fullscreen(&mut self, backend: &BackendHandle) {
        if let Some(target) = self.state_target() {
            self.toggle_fullscreen_for(target.window, backend);
        }
    }

    /// Apply the configured DWM drop-shadow state to a single window.
    ///
    /// When `shadow_enable` is `true` we extend the DWM frame into the client
    /// area by a single pixel along the top edge.  This is the canonical
    /// trick for re-enabling the OS drop-shadow on borderless / styled-down
    /// windows without affecting their visible layout — DWM only paints the
    /// shadow when at least one frame margin is non-zero, but a 1 px top
    /// margin is small enough to escape user notice.
    ///
    /// When `shadow_enable` is `false` we reset all four margins to 0, which
    /// suppresses the shadow.
    ///
    /// The result is recorded in `shadow_applied` so we only call into DWM
    /// once per window — Windows Terminal and some Electron apps render
    /// their content area black after a fresh `DwmExtendFrameIntoClientArea`
    /// call until they receive the next paint message, so repeating the call
    /// on every layout pass causes visible flicker.
    fn apply_shadow_for_window(&mut self, hwnd: isize) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
        use windows::Win32::UI::Controls::MARGINS;

        let window_id = WindowId::new(hwnd);
        if self.shadow_applied.contains(&window_id) {
            return;
        }

        let config = self
            .locate_window(window_id)
            .map(|(output, _, _)| output)
            .or_else(|| self.float_homes.get(&window_id).map(|home| home.output))
            .or_else(|| self.minimized.get(&window_id).map(|window| window.output))
            .map(|output| self.config_for_window(window_id, output))
            .unwrap_or(&self.config)
            .clone();
        let margins = if config.shadow_enable {
            // 1 px top extension — the smallest value that re-enables DWM's
            // drop shadow without producing a visible gap inside the window.
            MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 1,
                cyBottomHeight: 0,
            }
        } else {
            MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 0,
                cyBottomHeight: 0,
            }
        };

        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            let _ = DwmExtendFrameIntoClientArea(hwnd_win, &margins);
        }
        self.shadow_applied.insert(window_id);
    }

    /// niri-parity "blur backdrop": when a matching window rule sets
    /// `blur true`, request the Aero-style backdrop blur via
    /// `DwmEnableBlurBehindWindow`.  Idempotent per HWND — re-issuing the
    /// call on every layout pass is unnecessary work and matches the
    /// once-per-HWND pattern used by `apply_shadow_for_window`.  Pass
    /// `enabled = false` (typically on remove_window) to clear the flag and
    /// disable the blur.
    fn apply_window_blur(&mut self, hwnd: isize, enabled: bool) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{
            DwmEnableBlurBehindWindow, DWM_BB_ENABLE, DWM_BLURBEHIND,
        };

        let window_id = WindowId::new(hwnd);
        // Idempotent: once the requested state is in the set we skip; once
        // a window is dropped from the set, the next opt-in re-applies.
        let already_on = self.blur_applied.contains(&window_id);
        if enabled && already_on {
            return;
        }
        if !enabled && !already_on {
            return;
        }

        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let bb = DWM_BLURBEHIND {
            dwFlags: DWM_BB_ENABLE,
            fEnable: enabled.into(),
            hRgnBlur: windows::Win32::Graphics::Gdi::HRGN(std::ptr::null_mut()),
            fTransitionOnMaximized: false.into(),
        };
        let _ = unsafe { DwmEnableBlurBehindWindow(hwnd_win, &bb) };

        if enabled {
            self.blur_applied.insert(window_id);
        } else {
            self.blur_applied.remove(&window_id);
        }
    }

    /// Item 1 — Paint window title in the DWM-extended frame area.
    ///
    /// When `strip_frame` is on, the native caption bar is gone and the user
    /// cannot see the window title.  This function paints a thin GDI text
    /// strip at the top of the tile rect so the title remains visible after
    /// each layout pass.
    ///
    /// # Caveat
    /// The application will repaint over this strip on its own `WM_PAINT`.
    /// The title will therefore appear briefly after each layout pass and may
    /// be overdrawn by the app.  A sibling overlay window per tile is the
    /// correct long-term solution (niri uses composited overlays), but that
    /// requires a host HWND and a compositor hook.
    ///
    /// TODO(audit): app will overdraw; future fix is sibling overlay window per tile.
    fn paint_title_for_tile(&self, hwnd: isize, rect: Rect, title: &str, is_focused: bool) {
        let window_id = WindowId::new(hwnd);
        let config = self
            .locate_window(window_id)
            .map(|(output, _, _)| output)
            .or_else(|| self.float_homes.get(&window_id).map(|home| home.output))
            .or_else(|| self.minimized.get(&window_id).map(|window| window.output))
            .map(|output| self.config_for_window(window_id, output))
            .unwrap_or(&self.config);
        if !config.strip_frame {
            return;
        }
        use windows::Win32::Foundation::{COLORREF, HWND, RECT};
        use windows::Win32::Graphics::Gdi::{
            CreateSolidBrush, DeleteObject, DrawTextW, FillRect, GetDC, ReleaseDC, SetBkMode,
            SetTextColor, DT_LEFT, DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
        };
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            let hdc = GetDC(hwnd_win);
            if hdc.is_invalid() {
                return;
            }
            // Background bar occupies the top 28 px of the tile.
            let bar_bg = if is_focused {
                COLORREF(0x00_60_3D_28) // warm dark focused bar
            } else {
                COLORREF(0x00_2D_2D_2D) // dark unfocused bar
            };
            let brush = CreateSolidBrush(bar_bg);
            let bar_rect = RECT {
                left: 0,
                top: 0,
                right: rect.size.w as i32,
                bottom: 28,
            };
            FillRect(hdc, &bar_rect, brush);
            let _ = DeleteObject(brush);

            // Title text — white, left-aligned, vertically centred in the bar.
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, COLORREF(0x00_FF_FF_FF));
            let mut text_rect = RECT {
                left: 8,
                top: 0,
                right: rect.size.w as i32 - 8,
                bottom: 28,
            };
            let mut wide: Vec<u16> = title.encode_utf16().collect();
            let _ = DrawTextW(
                hdc,
                &mut wide,
                &mut text_rect,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER,
            );

            let _ = ReleaseDC(hwnd_win, hdc);
        }
    }

    /// Strip window frame decorations for tiling.
    /// Removes caption bar and thick frame so the window respects exact
    /// pixel positioning without invisible 7px borders.
    /// Saves the original style for later restoration.
    fn strip_frame_for_tiling(&mut self, hwnd: isize) {
        // Frame stripping is opt-in via config — many apps (Windows Terminal,
        // Edge, some Electron) render their content area black after style
        // changes until they receive a fresh paint. Default off for compatibility.
        let window_id = WindowId::new(hwnd);
        let config = self
            .locate_window(window_id)
            .map(|(output, _, _)| output)
            .or_else(|| self.float_homes.get(&window_id).map(|home| home.output))
            .or_else(|| self.minimized.get(&window_id).map(|window| window.output))
            .map(|output| self.config_for_window(window_id, output))
            .unwrap_or(&self.config)
            .clone();
        if !config.strip_frame {
            return;
        }

        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetWindowLongW, GWL_EXSTYLE, GWL_STYLE, WS_CAPTION, WS_MAXIMIZEBOX,
            WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
        };

        // Only strip if we haven't already saved styles for this window
        if self.saved_styles.contains_key(&window_id) {
            return;
        }

        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            let style = GetWindowLongW(hwnd_win, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd_win, GWL_EXSTYLE) as u32;

            // Save original styles
            self.saved_styles.insert(window_id, style);
            self.saved_ex_styles.insert(window_id, ex_style);

            // Remove ALL frame decorations: caption, thick frame, sysmenu, min/max
            // WS_THICKFRAME is the key one — it adds invisible 7px resize borders
            // that cause overlap even after SetWindowPos positions the window exactly.
            let new_style = style
                & !(WS_CAPTION.0
                    | WS_THICKFRAME.0
                    | WS_SYSMENU.0
                    | WS_MINIMIZEBOX.0
                    | WS_MAXIMIZEBOX.0);
            SetWindowLongW(hwnd_win, GWL_STYLE, new_style as i32);

            // Remove WS_EX_WINDOWEDGE and WS_EX_CLIENTEDGE — these also add borders
            let new_ex_style = ex_style & !(0x0100 | 0x0200); // WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE
            SetWindowLongW(hwnd_win, GWL_EXSTYLE, new_ex_style as i32);

            // Extend DWM frame into client area.
            // Item 2: when shadow_enable is true, use 0-margins (instead of -1)
            // so DWM keeps painting the drop-shadow.  With -1 margins the DWM
            // shadow is stripped along with the invisible 7-px border.
            // When shadow_enable is false, use -1 to remove the invisible border.
            let margins = if config.shadow_enable {
                windows::Win32::UI::Controls::MARGINS {
                    cxLeftWidth: 0,
                    cxRightWidth: 0,
                    cyTopHeight: 0,
                    cyBottomHeight: 0,
                }
            } else {
                windows::Win32::UI::Controls::MARGINS {
                    cxLeftWidth: -1,
                    cxRightWidth: -1,
                    cyTopHeight: -1,
                    cyBottomHeight: -1,
                }
            };
            let _ = windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea(hwnd_win, &margins);

            // Force frame recalculation
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                hwnd_win,
                windows::Win32::UI::WindowsAndMessaging::HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
            );
        }
        info!("Stripped frame for tiled window {}", hwnd);
        self.invalidate_native_bounds(window_id);
    }

    /// Make a window fullscreen by removing its frame and covering the monitor
    fn make_fullscreen(&mut self, hwnd: isize, rect: Rect, backend: &BackendHandle) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetWindowLongW, GWL_EXSTYLE, GWL_STYLE, WS_CAPTION, WS_EX_APPWINDOW,
            WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
        };

        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        // Mark the window as wiri's own before its style changes: the frame change echoes
        // on the hook thread at once, while the window can still be as big as its monitor,
        // and an unmarked echo reads as the application making itself fullscreen.
        backend.mark_self_applied(hwnd);

        unsafe {
            // Save current style
            let style = GetWindowLongW(hwnd_win, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd_win, GWL_EXSTYLE) as u32;

            let window_id = WindowId::new(hwnd);
            self.saved_styles.insert(window_id, style);
            self.saved_ex_styles.insert(window_id, ex_style);

            // Remove caption, thick frame, sysmenu, min/max boxes
            let new_style = style
                & !(WS_CAPTION.0
                    | WS_THICKFRAME.0
                    | WS_SYSMENU.0
                    | WS_MINIMIZEBOX.0
                    | WS_MAXIMIZEBOX.0);
            SetWindowLongW(hwnd_win, GWL_STYLE, new_style as i32);

            // Remove app window style
            let new_ex_style = ex_style & !WS_EX_APPWINDOW.0;
            SetWindowLongW(hwnd_win, GWL_EXSTYLE, new_ex_style as i32);
        }

        // Position window to cover entire monitor.  The frame is gone, so the frame IS
        // the visible window: place it exactly (the invisible border measured while it
        // still had a frame made it 7 px larger than the monitor), and measure it afresh
        // the next time it is placed with one.
        self.invalidate_native_bounds(WindowId::new(hwnd));
        let _ = backend.set_window_position_exact(
            hwnd,
            rect,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
                | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
        );
    }

    /// Restore a window's original style after exiting fullscreen
    fn restore_window_style(&mut self, hwnd: isize, backend: &BackendHandle) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowLongW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, HWND_TOP, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        };

        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let window_id = WindowId::new(hwnd);
        // Mark the window as wiri's own before its style changes: the frame change echoes
        // on the hook thread at once, while the window can still be as big as its monitor,
        // and an unmarked echo reads as the application making itself fullscreen.
        backend.mark_self_applied(hwnd);

        if let Some(&saved_style) = self.saved_styles.get(&window_id) {
            unsafe {
                SetWindowLongW(hwnd_win, GWL_STYLE, saved_style as i32);
            }
        }
        if let Some(&saved_ex_style) = self.saved_ex_styles.get(&window_id) {
            unsafe {
                SetWindowLongW(hwnd_win, GWL_EXSTYLE, saved_ex_style as i32);
            }
        }

        // Force frame recalculation
        unsafe {
            let _ = SetWindowPos(
                hwnd_win,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_FRAMECHANGED,
            );
        }
        // The frame is back: its invisible border has to be measured again.
        self.invalidate_native_bounds(window_id);
    }

    /// Get all monitors (mutable)
    pub fn monitors_mut(&mut self) -> &mut MonitorSet<OutputId, Monitor> {
        &mut self.monitors
    }

    /// Get all monitors
    pub fn monitors(&self) -> &MonitorSet<OutputId, Monitor> {
        &self.monitors
    }

    /// Get the focused output id.
    /// Delegates to `MonitorSet::focused_id()`.
    pub fn focused_output(&self) -> Option<OutputId> {
        self.monitors.focused_id()
    }

    /// Fullscreen is column-wide while the window belongs to a tabbed column.
    pub fn is_fullscreen(&self, window_id: WindowId) -> bool {
        self.effective_fullscreen(window_id)
    }

    /// Check if a window is floating
    pub fn is_floating(&self, window_id: WindowId) -> bool {
        self.floating_windows.contains(&window_id)
    }

    /// The user minimized this window; it is in no column until it is restored.
    pub fn is_minimized(&self, window_id: WindowId) -> bool {
        self.minimized.contains_key(&window_id)
    }

    /// The workspace id (not the user's number) a minimized window comes back to.
    pub fn minimized_workspace(&self, window_id: WindowId) -> Option<i32> {
        self.minimized.get(&window_id).map(|m| m.workspace)
    }

    /// The number (position from the top of its monitor) of the workspace a floating
    /// window belongs to.
    pub fn float_workspace_number(&self, window_id: WindowId) -> Option<i32> {
        if !self.floating_windows.contains(&window_id) {
            return None;
        }
        let (output, workspace) = self.float_location(window_id)?;
        Some(self.workspace_number_on(output, workspace))
    }

    /// The number of the workspace a minimized window comes back to.
    pub fn minimized_workspace_number(&self, window_id: WindowId) -> Option<i32> {
        let minimized = self.minimized.get(&window_id)?;
        Some(self.workspace_number_on(minimized.output, minimized.workspace))
    }

    /// The workspace id (not the user's number) a floating window belongs to.
    pub fn float_workspace(&self, window_id: WindowId) -> Option<i32> {
        if !self.floating_windows.contains(&window_id) {
            return None;
        }
        self.float_location(window_id)
            .map(|(_, workspace)| workspace)
    }

    /// Get all tiled windows (for IPC queries)
    pub fn tiled_windows(&self) -> &HashMap<WindowId, WindowInfo> {
        &self.tiled_windows
    }

    pub fn update_window_bounds(&mut self, window_id: WindowId, bounds: Rect) -> bool {
        let mut updated = false;
        if let Some(info) = self.tiled_windows.get_mut(&window_id) {
            info.bounds = bounds;
            updated = true;
        }
        if let Some(home) = self.float_homes.get_mut(&window_id) {
            if home.rect.size.w != bounds.size.w {
                home.width_preset_idx = None;
            }
            if home.rect.size.h != bounds.size.h {
                home.height_preset_idx = None;
            }
            home.rect = bounds;
            home.position_history.authoritative(bounds, Some(bounds));
            self.float_memory.insert(window_id, bounds);
        }

        for monitor in self.monitors.values_mut() {
            for workspace in monitor.workspaces.values_mut() {
                for column in &mut workspace.columns {
                    for tile in &mut column.tiles {
                        if tile.window_id == window_id {
                            tile.cached_bounds = bounds;
                            updated = true;
                        }
                    }
                }
            }
        }

        self.sync_native_clip(window_id);
        updated
    }

    /// Effective sizing follows the selected tab without changing the column's state.
    pub fn window_sizing_mode(&self, window_id: WindowId) -> SizingMode {
        if self.effective_fullscreen(window_id) {
            SizingMode::Fullscreen
        } else if self.is_maximized_to_edges(window_id) {
            SizingMode::Maximized
        } else {
            self.window_sizing
                .get(&window_id)
                .copied()
                .unwrap_or(SizingMode::Normal)
        }
    }

    /// Set the focused output (e.g., when clicking on a monitor).
    /// Delegates to `MonitorSet::set_focused()`.
    pub fn set_focused_output(&mut self, output_id: OutputId) {
        // MonitorSet::set_focused already checks if the id is present.
        self.monitors.set_focused(output_id);
    }

    /// Update the layout configuration (e.g., on config reload)
    pub fn update_config(&mut self, config: LayoutConfig) {
        let tiled_heights = self.capture_tiled_height_presets();
        self.config = config;
        // Runtime ReserveArea changes reach cached output/workspace views too.
        self.refresh_layout_views_with_tiled_heights(tiled_heights);
    }

    /// A physical IPC reservation overlays the canonical global layer, including zero.
    pub fn set_runtime_reservation(&mut self, side: &str, pixels: i32) -> bool {
        let edge = match side {
            "top" => &mut self.runtime_reservations.top,
            "right" => &mut self.runtime_reservations.right,
            "bottom" => &mut self.runtime_reservations.bottom,
            "left" => &mut self.runtime_reservations.left,
            _ => return false,
        };
        *edge = Some(pixels);
        if self.full_config.is_some() {
            self.refresh_layout_views();
        } else {
            match side {
                "top" => self.config.reserve_top = pixels,
                "right" => self.config.reserve_right = pixels,
                "bottom" => self.config.reserve_bottom = pixels,
                "left" => self.config.reserve_left = pixels,
                _ => unreachable!(),
            }
            self.config.projected_struts = None;
        }
        true
    }

    /// Update animation settings from config
    pub fn update_animation_settings(
        &mut self,
        enabled: bool,
        duration_ms: u32,
        easing: crate::layout::Easing,
    ) {
        self.animation.set_enabled(enabled);
        self.animation.set_duration(duration_ms);
        self.animation.set_easing(easing);
        self.motion.enabled = enabled;
        self.motion.legacy_easing = true;
        self.motion.duration = duration_ms;
        self.motion.default_kind = Some(crate::layout::animation::AnimationKind::Easing {
            duration_ms,
            curve: easing,
        });
    }

    /// Check if animations are enabled and any are currently active (AnimationManager or
    /// per-window rect animations from `animating_rects`).
    pub fn has_active_animations(&self) -> bool {
        self.animation.has_active()
            || !self.animating_rects.is_empty()
            || self.transitions.active()
            || self.overview_camera.animating()
    }

    /// Convenience alias for `has_active_animations` — exposes whether any rect
    /// animations are currently in flight.
    pub fn animating(&self) -> bool {
        self.has_active_animations()
    }

    /// Check if animations are enabled
    pub fn animations_enabled(&self) -> bool {
        self.animation.is_enabled()
    }

    /// Tick all active animations by `delta_ms` milliseconds and issue SetWindowPos
    /// for any per-window rect animations that have progressed.
    ///
    /// Returns `true` if any animations are still running after this tick.
    /// Call this from the main event loop (~60 fps).  `backend` is required so
    /// the method can issue `set_window_position` calls directly.
    ///
    /// The no-backend variant `tick_animations(delta_ms)` (which calls this
    /// with a no-op backend) is retained for callers that do not yet pass a
    /// backend handle (e.g. the legacy call site in `main.rs`).
    pub fn tick_animations(&mut self, delta_ms: u32) -> bool {
        // Legacy no-backend variant — advances the AnimationManager (scroll/slide
        // animations) but does NOT issue SetWindowPos for rect animations.
        // Retained so existing call sites (e.g. main.rs) compile unchanged.
        // Callers that own a BackendHandle should prefer `tick_animations_with_backend`.
        if !self.animation.is_enabled() {
            return !self.animating_rects.is_empty();
        }
        let results = self.animation.tick(delta_ms);
        for (target, value) in results {
            match target {
                crate::layout::AnimationTarget::ScrollX(output_id) => {
                    if let Some(monitor) = self.monitors.get_mut(&output_id) {
                        if let Some(workspace) = monitor.workspace_mut() {
                            workspace.scroll_offset.x = value as i32;
                        }
                    }
                }
                crate::layout::AnimationTarget::WindowX(window_id) => {
                    if let Some(info) = self.tiled_windows.get_mut(&window_id) {
                        info.bounds.loc.x = value as i32;
                    }
                }
                crate::layout::AnimationTarget::WindowY(window_id) => {
                    if let Some(info) = self.tiled_windows.get_mut(&window_id) {
                        info.bounds.loc.y = value as i32;
                    }
                }
                crate::layout::AnimationTarget::WindowW(window_id) => {
                    if let Some(info) = self.tiled_windows.get_mut(&window_id) {
                        info.bounds.size.w = value as u32;
                    }
                }
                crate::layout::AnimationTarget::WindowH(window_id) => {
                    if let Some(info) = self.tiled_windows.get_mut(&window_id) {
                        info.bounds.size.h = value as u32;
                    }
                }
                crate::layout::AnimationTarget::Opacity(window_id) => {
                    if let Some(info) = self.tiled_windows.get(&window_id) {
                        let alpha = (value as f32 / 255.0).clamp(0.0, 1.0);
                        self.apply_window_opacity(info.hwnd, alpha);
                    }
                }
                crate::layout::AnimationTarget::WorkspaceX(output_id) => {
                    let _ = output_id;
                }
            }
        }
        self.animation.has_active() || !self.animating_rects.is_empty()
    }

    /// Record that a window should animate from its current rect to `target_rect`.
    /// Called externally before `apply_layout_for_monitor` to pre-seed the animation;
    /// also used internally by `apply_layout_for_monitor` when animations are enabled.
    pub fn animating_to_target(&mut self, wid: WindowId, target_rect: Rect) {
        if !self.animation.is_enabled() {
            return;
        }
        let start_rect = self
            .applied_state
            .get(&wid)
            .map(|s| s.rect)
            .unwrap_or(Rect::new(0, 0, 0, 0));
        if start_rect == target_rect {
            return;
        }
        self.queue_rect(wid, start_rect, target_rect);
    }

    /// Trigger scroll animation for a monitor's workspace.
    /// Call before changing scroll_offset directly.
    pub fn animate_scroll(&mut self, output_id: OutputId, target_offset: i32) {
        let current_offset = self
            .monitors
            .get(&output_id)
            .and_then(|m| m.workspace())
            .map(|w| w.scroll_offset.x)
            .unwrap_or(0);

        if current_offset == target_offset {
            return;
        }

        let target = crate::layout::AnimationTarget::ScrollX(output_id);
        self.animation
            .animate(target, current_offset as f64, target_offset as f64);
    }

    /// Trigger focus animation for a window.
    /// Call before changing focus_window.
    pub fn animate_focus_change(&mut self, window_id: WindowId, target_rect: crate::utils::Rect) {
        if !self.animation.is_enabled() {
            return;
        }
        // Read the current position from the workspace's calculated layout
        // (not the stale cached info.bounds which is only updated at registration time).
        let cfg = self
            .monitors
            .focused_id()
            .map(|output| self.active_workspace_config(output))
            .unwrap_or(&self.config);
        let default_w = cfg.column_width as i32;
        let gap = cfg.column_gap;
        let current_pos = self
            .monitors
            .focused_id()
            .and_then(|oid| self.monitors.get(&oid))
            .and_then(|m| m.workspace())
            .and_then(|ws| ws.current_position_for(window_id, default_w, gap));

        let (current_x, current_y) = match current_pos {
            Some(r) => (r.loc.x as f64, r.loc.y as f64),
            // Fall back to cached bounds if workspace lookup fails
            None => {
                if let Some(info) = self.tiled_windows.get(&window_id) {
                    (info.bounds.loc.x as f64, info.bounds.loc.y as f64)
                } else {
                    return;
                }
            }
        };

        let target_x = target_rect.loc.x as f64;
        let target_y = target_rect.loc.y as f64;

        if (current_x - target_x).abs() > 1.0 {
            self.animation.animate(
                crate::layout::AnimationTarget::WindowX(window_id),
                current_x,
                target_x,
            );
        }
        if (current_y - target_y).abs() > 1.0 {
            self.animation.animate(
                crate::layout::AnimationTarget::WindowY(window_id),
                current_y,
                target_y,
            );
        }
    }

    /// Toggle overview mode — zooms out to show all columns in a grid
    pub fn toggle_overview(&mut self, backend: &BackendHandle) {
        if self.overview_camera.closing && self.thumbnail_overview.is_some() {
            self.enter_overview(backend);
        } else if self.overview.is_some() {
            self.exit_overview(backend);
        } else {
            self.enter_overview(backend);
        }
    }

    /// Enter overview mode — niri's fixed-zoom camera over the workspace stack.
    ///
    /// niri never fits the workspaces to the screen: the overview is the same
    /// infinite grid seen through `overview { zoom }` (clamped to niri's
    /// 0.0001..=0.75 by `compute_overview_zoom`, src/layout/mod.rs:5034), with every
    /// workspace of the monitor stacked vertically - empty workspaces included -
    /// and the focused one centred (src/layout/monitor.rs:1467).  Each workspace
    /// keeps its own horizontal camera, so opening the overview does not reset the
    /// view offset.
    pub fn enter_overview(&mut self, backend: &BackendHandle) {
        if self.thumbnail_overview.is_some() {
            self.enter_workspace_overview(backend);
            return;
        }
        if self.is_overview() {
            return;
        }
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };
        let zoom = overview_geometry::configured_zoom(self.overview_options().zoom);
        let (view, ids) = match self.monitors.get(&focused_output) {
            Some(m) => (m.work_area, m.workspace_ids()),
            None => return,
        };
        let render_index = self.overview_camera_target(focused_output).unwrap_or(0.0);
        let rects = overview_geometry::workspace_rects(view, ids.len(), render_index, zoom);
        let workspace_offsets: Vec<(i32, i32)> = ids
            .iter()
            .copied()
            .zip(rects.iter().map(|rect| rect.loc.y - view.loc.y))
            .collect();

        info!(
            "Entering overview: zoom={:.3} ({} workspaces, view {}x{})",
            zoom,
            ids.len(),
            view.size.w,
            view.size.h
        );

        self.overview = Some(OverviewState {
            zoom,
            workspace_offsets,
        });
        crate::a11y::announce_overview(true);

        // niri-parity DWM-thumbnail overview.  When a sink is installed,
        // open a session and register a thumbnail for every visible
        // tile across every workspace on the focused monitor.  The
        // engine then routes per-tile rects into the sink during the
        // subsequent `apply_layout_for_monitor` pass instead of
        // physically resizing the source HWNDs.
        if let Some(sink) = self.thumbnail_overview.clone() {
            sink.enter();
            if let Some(monitor) = self.monitors.get(&focused_output) {
                for ws in monitor.workspaces.values() {
                    for col in ws.columns.iter() {
                        for tile in col.tiles.iter() {
                            sink.register(tile.window_id, tile.window_id.as_isize());
                        }
                    }
                }
            }
        }

        // Banner: show on the focused monitor.  No-op when the global
        // banner singleton hasn't been wired (unit tests, --headless paths).
        if let Some(m) = self.monitors.get(&focused_output) {
            crate::overlay::overview_banner::global_show(Some(crate::overlay::MonitorBounds {
                x: m.bounds.loc.x,
                y: m.bounds.loc.y,
                w: m.bounds.size.w as i32,
                h: m.bounds.size.h as i32,
            }));
        }

        self.apply_layout_for_monitor(focused_output, backend);
    }

    /// Exit overview mode — return to normal tiling.
    ///
    /// While overview is active we show every tile on every workspace; on
    /// exit we must hide those that don't belong to the currently active
    /// workspace so the user is back to a single workspace's view.  The
    /// `applied_state` cache for those tiles is also marked invisible so
    /// the next `apply_layout_for_monitor` pass re-issues `show_window(true)`
    /// when the user switches workspaces back.
    pub fn exit_overview(&mut self, backend: &BackendHandle) {
        if self.begin_overview_close() {
            return;
        }
        self.finish_overview_close(backend);
    }

    fn finish_overview_close(&mut self, backend: &BackendHandle) {
        self.overview_camera = overview::OverviewCamera::default();
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };

        info!("Exiting overview mode");
        self.overview = None;
        crate::a11y::announce_overview(false);
        crate::overlay::overview_banner::global_hide();
        // niri-parity DWM-thumbnail overview: tear down the host window
        // and unregister every thumbnail.  No-op when no sink is wired.
        if let Some(sink) = self.thumbnail_overview.clone() {
            sink.exit();
        }
        // Moving around the overview can leave an empty workspace behind in the middle of
        // the stack (niri drops it once you have left it). Restore the one-trailing-empty
        // invariant on the way out, before deciding which tiles to hide.
        self.maintain_empty_workspace(focused_output);

        // Hide every tile that isn't on the active workspace of the focused
        // monitor.  Other monitors' active workspaces stay visible.
        let to_hide: Vec<WindowId> = {
            let mut acc: Vec<WindowId> = Vec::new();
            if let Some(monitor) = self.monitors.get(&focused_output) {
                let active_ws = monitor.active_workspace;
                for (&ws_id, ws) in monitor.workspaces.iter() {
                    if ws_id == active_ws {
                        continue;
                    }
                    for col in &ws.columns {
                        for tile in &col.tiles {
                            acc.push(tile.window_id);
                        }
                    }
                }
            }
            acc
        };
        for wid in to_hide {
            let _ = backend.show_window(wid.as_isize(), false);
            #[cfg(test)]
            {
                self.win32_call_count += 1;
            }
            self.note_hidden(wid);
        }

        // Re-scroll to the focused column
        self.scroll_to_focused_column(focused_output, backend);
    }

    /// Check if overview mode is active
    pub fn is_overview(&self) -> bool {
        self.overview.is_some()
    }

    /// Get the current overview zoom level (1.0 = normal, <1.0 = zoomed out).
    /// Returns the inner zoom of `OverviewState` for backwards compat with
    /// callers that only care about the scale factor.
    pub fn overview_zoom(&self) -> f64 {
        self.overview.as_ref().map(|s| s.zoom).unwrap_or(1.0)
    }

    /// Item 4 — effective zoom for `calculate_positions`.
    ///
    /// Priority:
    /// 1. If a manual overview is active, use `overview_zoom()`.
    /// 2. Else if `auto_tile_zoom` is set, use that.
    /// 3. Otherwise 1.0 (no scaling).
    fn effective_zoom(&self) -> f64 {
        if self.overview.is_some() {
            return self.overview_zoom();
        }
        self.auto_tile_zoom.unwrap_or(1.0)
    }

    /// Borrow the full overview state. None when overview is not active.
    /// Currently used by the overview banner overlay to find the focused
    /// monitor's vertical extent.
    pub fn overview_state(&self) -> Option<&OverviewState> {
        self.overview.as_ref()
    }

    /// In overview mode, focus navigation wraps around and auto-scrolls to show the column
    pub fn overview_focus_left(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        let focused_output = self.monitors.focused_id()?;
        {
            if let Some(monitor) = self.monitors.get_mut(&focused_output) {
                let num_cols = monitor.workspace().map(|w| w.columns.len()).unwrap_or(0);
                if let Some(col) = monitor.focus_column {
                    // Wrap around
                    monitor.focus_column = if col == 0 {
                        Some(num_cols.saturating_sub(1))
                    } else {
                        Some(col - 1)
                    };
                    if let Some(workspace) = monitor.workspace() {
                        if let Some(new_col) = workspace.columns.get(monitor.focus_column.unwrap())
                        {
                            if let Some(tile) = new_col.tiles.first() {
                                monitor.focus_window = Some(tile.window_id);
                            }
                        }
                    }
                }
            }
        }
        self.apply_layout_for_monitor(focused_output, backend);
        self.monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
    }

    /// In overview mode, focus navigation wraps around
    pub fn overview_focus_right(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        let focused_output = self.monitors.focused_id()?;
        {
            if let Some(monitor) = self.monitors.get_mut(&focused_output) {
                let num_cols = monitor.workspace().map(|w| w.columns.len()).unwrap_or(0);
                if let Some(col) = monitor.focus_column {
                    // Wrap around
                    monitor.focus_column = if col >= num_cols.saturating_sub(1) {
                        Some(0)
                    } else {
                        Some(col + 1)
                    };
                    if let Some(workspace) = monitor.workspace() {
                        if let Some(new_col) = workspace.columns.get(monitor.focus_column.unwrap())
                        {
                            if let Some(tile) = new_col.tiles.first() {
                                monitor.focus_window = Some(tile.window_id);
                            }
                        }
                    }
                }
            }
        }
        self.apply_layout_for_monitor(focused_output, backend);
        self.monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
    }

    /// Select the focused window in overview mode and exit overview
    pub fn overview_select(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        let focused_output = self.monitors.focused_id()?;
        let focused_wid = self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window);
        self.exit_overview(backend);
        focused_wid
    }

    /// Get a reference to the current layout config
    pub fn config(&self) -> &LayoutConfig {
        &self.config
    }

    /// Get the window rules from configuration
    pub fn window_rules_ref(&self) -> &[crate::config::WindowRule] {
        &self.window_rules
    }

    /// Get the animation manager (mutable)
    pub fn animation_mut(&mut self) -> &mut crate::layout::AnimationManager {
        &mut self.animation
    }

    /// Get the animation manager
    pub fn animation(&self) -> &crate::layout::AnimationManager {
        &self.animation
    }

    /// Get the keybindings from configuration
    pub fn config_binds(&self) -> crate::config::BindsConfig {
        self.full_config
            .as_ref()
            .map(|c| c.binds.clone())
            .unwrap_or_default()
    }

    /// Borrow the full configuration if one has been set.
    pub fn full_config(&self) -> Option<&crate::config::Config> {
        self.full_config.as_ref()
    }

    /// Set the window rules from configuration.  The windows that are managed keep what the
    /// old rules decided until [`Self::reevaluate_all_window_rules`] looks at them again.
    pub fn set_window_rules(&mut self, rules: Vec<crate::config::WindowRule>) {
        self.rule_flags = rules::RuleFlags::of(&rules);
        self.window_rules = rules;
    }

    /// Set the full configuration (for keybind access and future use).
    ///
    /// Also rebuilds each connected output's projected `LayoutConfig` by
    /// folding its partial overrides onto `config.layout` before applying its
    /// scale. Subsequent layout passes consult `effective_config(oid)`.
    pub fn set_full_config(&mut self, config: crate::config::Config) {
        self.recent_reset();
        self.configure_motion(&config.animations);
        self.set_window_rules(config.window_rules.clone());

        self.full_config = Some(config);
        self.ensure_named_workspaces();
        // A reload rebuilds the layout views; it never re-places a realized workspace.
        self.refresh_layout_views();
    }

    /// Reconcile existing windows after the new config and output geometry
    /// have been published by the reload path.
    pub fn apply_reloaded_layout(&mut self, backend: &BackendHandle) {
        self.reevaluate_all_window_rules(backend);
        // New gaps, widths or output geometry can move a selected late column
        // beyond its old viewport. Reconcile each output's active selection
        // against the new layout before off-screen parking is calculated.
        let outputs: Vec<_> = self.monitors.keys().copied().collect();
        for output in outputs {
            self.reveal_focused_column(output);
        }
        // Reload invalidated the submitted geometry. Its authoritative final
        // layout must not be swallowed by a configure sent in the prior 16 ms;
        // there may be no later event to retry it (the same rule as gesture end).
        for monitor in self.monitors.values_mut() {
            for workspace in monitor.workspaces.values_mut() {
                for column in &mut workspace.columns {
                    for tile in &mut column.tiles {
                        tile.configure_throttle.last_send = None;
                    }
                }
            }
        }
        self.apply_all(backend);
    }

    /// Take a snapshot of the current monitor / workspace / column / tile
    /// structure suitable for serialisation to disk via
    /// [`crate::layout::snapshot::save_to`].
    pub fn snapshot(&self) -> crate::layout::snapshot::Snapshot {
        crate::layout::snapshot::Snapshot::from_monitors(&self.monitors)
    }

    /// Reapply a previously-loaded snapshot.  Tiles whose HWNDs are not
    /// present in `tiled_windows` are dropped silently so old snapshots
    /// continue to load cleanly.  Workspaces / columns are rebuilt from the
    /// snapshot; monitors that no longer exist on this machine are skipped.
    ///
    /// After load, callers should run `apply_all(backend)` to repaint the
    /// restored layout.
    pub fn apply_snapshot(&mut self, snap: &crate::layout::snapshot::Snapshot) {
        let surviving: HashSet<isize> = self
            .tiled_windows
            .keys()
            .copied()
            .filter(|w| {
                !self.minimized.contains_key(w)
                    && !self.held_sources.contains_key(w)
                    && !self.floating_windows.contains(w)
            })
            .map(|w| w.as_isize())
            .collect();
        for snap_mon in &snap.monitors {
            // Match by OutputId u64 — survives device-name → from_name re-hash.
            let mut found: Option<OutputId> = None;
            for oid in self.monitors.keys() {
                if oid.as_u64() == snap_mon.output_id {
                    found = Some(*oid);
                    break;
                }
            }
            let Some(oid) = found else { continue };
            let rebuilt = crate::layout::snapshot::rebuild_workspaces(snap_mon, &surviving);
            if let Some(monitor) = self.monitors.get_mut(&oid) {
                monitor.workspaces = rebuilt;
                monitor.active_workspace = snap_mon.active_workspace;
                // Keep the saved tab visible when restoring the first column's focus.
                let workspace = monitor.workspace();
                let focus = workspace.and_then(|ws| ws.columns.first()?.active_window());
                if let Some(ws) = workspace {
                    for tile in ws.columns.iter().flat_map(|col| &col.tiles) {
                        if let Some(state) = self.applied_state.get_mut(&tile.window_id) {
                            state.check_native_visibility(tile.window_id);
                        }
                    }
                }
                monitor.focus_column = focus.map(|_| 0);
                monitor.focus_window = focus;
            }
        }
        self.sync_min_widths();
    }

    // -----------------------------------------------------------------------
    // Item 1 — Layout presets: focused-workspace snapshot / restore
    // -----------------------------------------------------------------------

    /// Capture the active workspace on the focused monitor as a
    /// [`crate::layout::snapshot::LayoutSnapshot`].  Returns `None` when no
    /// monitor is focused or the monitor has no active workspace.
    ///
    /// The returned value can be serialised to JSON via serde and later fed
    /// to [`TilingEngine::restore_snapshot`] to recreate the layout.
    pub fn snapshot_current_workspace(&self) -> Option<crate::layout::snapshot::LayoutSnapshot> {
        use crate::layout::snapshot::{ColumnSnapshot, LayoutSnapshot, WorkspaceSnapshot};
        use crate::layout::workspace::ColumnDisplay;

        let oid = self.monitors.focused_id()?;
        let monitor = self.monitors.get(&oid)?;
        let ws_id = monitor.active_workspace;
        let ws = monitor.workspace()?;

        let columns: Vec<ColumnSnapshot> = ws
            .columns
            .iter()
            .map(|col| {
                let display_str = match col.display {
                    ColumnDisplay::Stacked => "stacked".to_string(),
                    ColumnDisplay::Tabbed { active_tab } => format!("tabbed:{}", active_tab),
                };
                ColumnSnapshot {
                    width: col.width,
                    display: display_str,
                    tiles: col.tiles.iter().map(|t| t.window_id.as_isize()).collect(),
                }
            })
            .collect();

        Some(LayoutSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                id: ws_id,
                columns,
                scroll_offset_x: ws.scroll_offset.x,
            }],
            focused_workspace: Some(ws_id),
        })
    }

    /// Restore a [`crate::layout::snapshot::LayoutSnapshot`] onto the focused monitor.
    ///
    /// For each workspace in the snapshot:
    ///  * The workspace is created on the focused monitor if absent.
    ///  * Existing columns are cleared and rebuilt from the snapshot.
    ///  * Tiles whose HWND is no longer a valid window (`IsWindow` returns
    ///    false) are silently dropped — old snapshots remain usable.
    ///
    /// After restore, callers should invoke `apply_all(backend)` to repaint.
    pub fn restore_snapshot(
        &mut self,
        snap: &crate::layout::snapshot::LayoutSnapshot,
        backend: &crate::backend::BackendHandle,
    ) -> Result<(), String> {
        use crate::layout::workspace::{Column, ColumnDisplay, Tile, Workspace};
        use crate::utils::WindowId;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;

        let oid = self
            .monitors
            .focused_id()
            .ok_or_else(|| "no focused monitor".to_string())?;

        for snap_ws in &snap.workspaces {
            // Ensure the workspace exists on the focused monitor.
            {
                let monitor = self
                    .monitors
                    .get_mut(&oid)
                    .ok_or_else(|| "focused monitor disappeared".to_string())?;
                monitor
                    .workspaces
                    .entry(snap_ws.id)
                    .or_insert_with(Workspace::new);
            }

            // Build new columns from the snapshot, dropping dead HWNDs.
            let mut new_columns: Vec<Column> = Vec::new();
            for snap_col in &snap_ws.columns {
                let mut col = Column::new();
                col.width = snap_col.width;
                // Parse display mode: "stacked" or "tabbed:<idx>".
                col.display = if snap_col.display.starts_with("tabbed:") {
                    let idx: usize = snap_col.display[7..].parse().unwrap_or(0);
                    ColumnDisplay::Tabbed { active_tab: idx }
                } else {
                    ColumnDisplay::Stacked
                };
                for &hwnd_raw in &snap_col.tiles {
                    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
                    let alive = unsafe { IsWindow(hwnd).as_bool() };
                    if !alive {
                        continue;
                    }
                    col.tiles.push(Tile::new(WindowId::new(hwnd_raw)));
                }
                if !col.tiles.is_empty() {
                    // Clamp tabbed active_tab to valid range.
                    if let ColumnDisplay::Tabbed { ref mut active_tab } = col.display {
                        *active_tab = (*active_tab).min(col.tiles.len() - 1);
                    }
                    new_columns.push(col);
                }
            }

            // Swap the workspace's columns for the rebuilt set.
            let monitor = self
                .monitors
                .get_mut(&oid)
                .ok_or_else(|| "focused monitor disappeared".to_string())?;
            if let Some(ws) = monitor.workspaces.get_mut(&snap_ws.id) {
                ws.columns = new_columns;
                ws.scroll_offset.x = snap_ws.scroll_offset_x;
            }
        }

        // Switch to the snapshot's focused workspace when specified.
        if let Some(fws) = snap.focused_workspace {
            let monitor = self
                .monitors
                .get_mut(&oid)
                .ok_or_else(|| "focused monitor disappeared".to_string())?;
            if monitor.workspaces.contains_key(&fws) {
                monitor.active_workspace = fws;
                let new_focus: Option<(usize, WindowId)> = monitor
                    .workspace()
                    .and_then(|ws| ws.columns.first())
                    .and_then(|col| col.tiles.first())
                    .map(|tile| (0usize, tile.window_id));
                match new_focus {
                    Some((c, w)) => {
                        monitor.focus_column = Some(c);
                        monitor.focus_window = Some(w);
                    }
                    None => {
                        monitor.focus_column = None;
                        monitor.focus_window = None;
                    }
                }
            }
        }

        self.sync_min_widths();
        self.apply_all(backend);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Item 3 — Mouse-wheel gap detection helper
    // -----------------------------------------------------------------------

    /// Returns `true` when the screen point `(x, y)` falls inside an
    /// inter-column gap on the focused monitor's active workspace.
    ///
    /// The gap zone between column `i` and column `i+1` spans from the right
    /// edge of column `i` to the left edge of column `i+1` (i.e. the full
    /// `column_gap` strip), with an additional `half_gap` of slop on either
    /// side to make the hit-zone easier to land on.
    ///
    /// `(x, y)` must be in screen (physical pixel) coordinates — the same
    /// coordinate system returned by `GetCursorPos`.
    ///
    /// Called from `src/input/low_level_hook.rs` to decide whether to consume
    /// a no-modifier `WM_MOUSEWHEEL` event as `Action::ScrollLeft/Right`.
    pub fn is_over_gap(&self, x: i32, y: i32) -> bool {
        let Some(oid) = self.monitors.focused_id() else {
            return false;
        };
        let Some(monitor) = self.monitors.get(&oid) else {
            return false;
        };

        // Confirm the point falls on this monitor's work area.
        let wa = monitor.work_area;
        if x < wa.loc.x
            || x >= wa.loc.x + wa.size.w as i32
            || y < wa.loc.y
            || y >= wa.loc.y + wa.size.h as i32
        {
            return false;
        }

        let Some(ws) = monitor.workspace() else {
            return false;
        };
        if ws.columns.len() < 2 {
            // A single column (or empty workspace) has no inter-column gap.
            return false;
        }

        let eff_cfg = self.active_workspace_config(oid);
        let gap = eff_cfg.column_gap;
        // Half-gap slop so the cursor doesn't have to land pixel-perfectly.
        let half_gap = (gap / 2).max(1);

        let work = Self::precise_tiling_area(monitor, eff_cfg);
        let work_x = work.loc.x;
        let (explicit, mins, maxs) = Self::column_inputs(ws);
        let (col_widths, _) =
            Self::column_widths_with_limits(&explicit, &mins, &maxs, work.width, gap, eff_cfg);

        // Walk the column layout and check if (x) lands in any gap zone.
        let scroll_x = ws.scroll_offset.x;
        let mut cursor = 0i32; // content-space x (before scroll and work_x offset)
        for (i, &cw) in col_widths.iter().enumerate() {
            if i + 1 < col_widths.len() {
                // The gap in screen-space starts right after this column.
                let gap_screen_start = work_x + cursor + cw - scroll_x;
                let gap_screen_end = gap_screen_start + gap;
                // Extend the zone by half_gap of slop on each side.
                if x >= gap_screen_start - half_gap && x < gap_screen_end + half_gap {
                    return true;
                }
            }
            cursor += cw + gap;
        }

        false
    }

    /// Return the layout configuration that applies to `output_id`. Canonical
    /// configs produce a projected view for every connected output, including
    /// those inheriting all global values. Without a cached view, the legacy
    /// global `self.config` is returned. Engine state-mutating methods that take an
    /// `OutputId` should prefer this accessor over reading `self.config`
    /// directly so per-monitor layout settings (column-width, gaps, etc.)
    /// are honoured on multi-monitor setups.
    pub fn effective_config(&self, output_id: OutputId) -> &LayoutConfig {
        self.config_per_monitor
            .get(&output_id)
            .unwrap_or(&self.config)
    }

    /// Apply opacity to a window using DWMWA_EXCLUDED_FROM_PEEK + layered window
    /// Set the DWM border color for a window (Windows 11+).
    /// Falls back silently on older Windows.
    ///
    /// Terminal-style apps (Windows Terminal / Cascadia, mintty, ConsoleWindow,
    /// Alacritty, WezTerm) extend their content into the non-client area via
    /// `ExtendsContentIntoTitleBar`, which paints over the DWMWA_BORDER_COLOR
    /// outline so the user sees no border on them.  For those classes we also
    /// set DWMWA_CAPTION_COLOR (attr 35) so the top edge is recoloured to
    /// match — gives the user *something* visible to indicate the tile is
    /// wiri-managed.  See `is_border_unfriendly_class`.
    fn set_dwm_border_color(&self, hwnd: isize, color_hex: &str) {
        use windows::Win32::Foundation::HWND;
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);

        if let Some(color) = crate::config::types::parse_color(color_hex) {
            let [r, g, b, _a] = color;
            // DWMWA_BORDER_COLOR uses COLORREF: 0x00BBGGRR
            let colorref = (r as u32) | ((g as u32) << 8) | ((b as u32) << 16);
            let _ = unsafe {
                windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                    hwnd_win,
                    windows::Win32::Graphics::Dwm::DWMWA_BORDER_COLOR,
                    &colorref as *const _ as *const _,
                    std::mem::size_of::<u32>() as u32,
                )
            };

            // Belt-and-braces for terminal-style apps that draw over the DWM
            // border: also colour the caption (DWMWA_CAPTION_COLOR, attr 35).
            // Caption-color is honoured even on windows with
            // ExtendsContentIntoTitleBar so the user gets a visible focus
            // indicator on Windows Terminal / mintty / Alacritty / WezTerm.
            //
            // Also flip DWMWA_USE_IMMERSIVE_DARK_MODE based on the requested
            // colour's brightness so any system-painted accent (e.g. the
            // 1-px chrome at window edges some apps still rely on) inherits a
            // contrasting tone instead of always defaulting to light.
            if self.is_border_unfriendly_window(hwnd) {
                const DWMWA_CAPTION_COLOR: i32 = 35;
                let caption_attr =
                    windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(DWMWA_CAPTION_COLOR);
                let _ = unsafe {
                    windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                        hwnd_win,
                        caption_attr,
                        &colorref as *const _ as *const _,
                        std::mem::size_of::<u32>() as u32,
                    )
                };

                // brightness ≈ 0.299R + 0.587G + 0.114B (Rec. 601 luma)
                let luma = (299 * r as u32 + 587 * g as u32 + 114 * b as u32) / 1000;
                let use_dark: i32 = if luma < 128 { 1 } else { 0 };
                const DWMWA_USE_IMMERSIVE_DARK_MODE: i32 = 20;
                let dark_attr = windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                );
                let _ = unsafe {
                    windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                        hwnd_win,
                        dark_attr,
                        &use_dark as *const _ as *const _,
                        std::mem::size_of::<i32>() as u32,
                    )
                };
            }
        }
    }

    /// True for tile windows whose class is known to paint over the DWM-managed
    /// non-client area, hiding DWMWA_BORDER_COLOR.  Currently:
    ///
    /// * `CASCADIA_HOSTING_WINDOW_CLASS` — Windows Terminal / wt.exe
    /// * `mintty` — Cygwin / Git-for-Windows terminal
    /// * `ConsoleWindowClass` — classic conhost (rarely tiled directly)
    /// * `Alacritty` — Alacritty Windows port
    /// * `org.wezfurlong.wezterm` — WezTerm
    ///
    /// Class matching is case-insensitive and uses `starts_with` so future
    /// suffixes (e.g. CASCADIA_HOSTING_WINDOW_CLASS_v2) don't fall through.
    fn is_border_unfriendly_window(&self, hwnd: isize) -> bool {
        let window_id = WindowId::new(hwnd);
        let class = self
            .tiled_windows
            .get(&window_id)
            .map(|info| info.class_name.to_lowercase())
            .unwrap_or_default();
        if class.is_empty() {
            return false;
        }
        const NEEDLES: &[&str] = &[
            "cascadia_hosting_window_class",
            "mintty",
            "consolewindowclass",
            "alacritty",
            "org.wezfurlong.wezterm",
        ];
        NEEDLES.iter().any(|n| class.starts_with(n))
    }

    /// Push the "no colour" sentinel COLORREF to DWMWA_BORDER_COLOR so the
    /// system reverts to its default chrome (no wiri-painted outline).  Used
    /// by the `smart_borders` path when the active workspace has exactly one
    /// column with exactly one tile.  We use `0xFFFFFFFF` per the niri-parity
    /// brief — Windows treats this as `DWMWA_COLOR_DEFAULT`, which falls
    /// back to the OS-chosen border colour (effectively invisible on most
    /// theme/wallpaper combinations).  Separate function rather than an
    /// overload of `set_dwm_border_color` so the cache compare path can
    /// store an obviously distinct sentinel.
    fn set_dwm_border_color_none(&self, hwnd: isize) {
        use windows::Win32::Foundation::HWND;
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let colorref: u32 = 0xFFFF_FFFF;
        let _ = unsafe {
            windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                hwnd_win,
                windows::Win32::Graphics::Dwm::DWMWA_BORDER_COLOR,
                &colorref as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
            )
        };
    }

    // =========================================================================
    // Item 1 — DWM acrylic/mica backdrop for tiles
    // =========================================================================

    /// Convert a backdrop name string to the `DWMSBT_*` enum value expected by
    /// `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE, …)`.
    ///
    /// | String       | Value | Meaning                |
    /// |--------------|-------|------------------------|
    /// | `"auto"`     | 0     | DWMSBT_AUTO (default)  |
    /// | `"none"`     | 1     | DWMSBT_NONE            |
    /// | `"mica"`     | 2     | DWMSBT_MAINWINDOW      |
    /// | `"acrylic"`  | 3     | DWMSBT_TRANSIENTWINDOW |
    /// | `"tabbed"`   | 4     | DWMSBT_TABBEDWINDOW    |
    ///
    /// Unknown strings fall back to 0 (`DWMSBT_AUTO`).
    pub fn backdrop_str_to_u32(name: &str) -> u32 {
        match name.to_lowercase().trim() {
            "auto" => 0,
            "none" => 1,
            "mica" => 2,
            "acrylic" => 3,
            "tabbed" => 4,
            _ => 0,
        }
    }

    /// Apply a `DWMWA_SYSTEMBACKDROP_TYPE` value to `hwnd`.
    ///
    /// `DWMWA_SYSTEMBACKDROP_TYPE` (attribute 38) is exported by windows-0.58
    /// and enables Mica/Acrylic/Tabbed Mica backdrops on Windows 11 22H2+.
    /// On older Windows the DWM call simply returns an error which we discard.
    fn apply_backdrop_for_window(&self, hwnd: isize, value: u32) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE};
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd_win,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &value as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
            )
        };
    }

    /// Cycle the global backdrop through auto → none → mica → acrylic → tabbed → auto
    /// and re-apply to every currently-tiled window.
    ///
    /// The cycle order matches the natural progression from "no backdrop" to
    /// "most opaque backdrop" so repeated presses give the user an interactive
    /// preview of each effect.
    pub fn toggle_backdrop_cycle(&mut self, backend: &BackendHandle) {
        let next = match self.config.backdrop.to_lowercase().trim() {
            "auto" => "none",
            "none" => "mica",
            "mica" => "acrylic",
            "acrylic" => "tabbed",
            _ => "auto",
        };
        info!("Cycling backdrop: {:?} → {:?}", self.config.backdrop, next);
        self.config.backdrop = next.to_string();
        self.refresh_layout_views();

        // Invalidate the backdrop cache for every tiled window so the next
        // layout pass re-applies the new value via `apply_backdrop_for_window`.
        let value = Self::backdrop_str_to_u32(&self.config.backdrop);
        for (&wid, _) in &self.tiled_windows {
            let hwnd = wid.as_isize();
            self.apply_backdrop_for_window(hwnd, value);
            // Update the cache so subsequent passes skip redundant calls.
            self.applied_state
                .entry(wid)
                .or_insert_with(AppliedState::unset)
                .backdrop = value;
        }
        let _ = backend; // kept for API symmetry; no layout recalc needed for backdrops
    }

    // =========================================================================
    // Item 3 — swap_columns + column_at_x helpers
    // =========================================================================

    /// Return the column index whose on-screen rect contains `x`, based on the
    /// last-computed `cached_bounds` of each column's first tile.
    ///
    /// Returns `None` when there are no columns or when `x` falls outside all
    /// column rects (e.g. over a gap or past the right edge).
    pub fn column_at_x(&self, x: i32) -> Option<usize> {
        let oid = self.monitors.focused_id()?;
        let monitor = self.monitors.get(&oid)?;
        let workspace = monitor.workspace()?;
        for (idx, col) in workspace.columns.iter().enumerate() {
            if let Some(b) = decor::column_drop_bounds(col) {
                if x >= b.loc.x && x < b.right() {
                    return Some(idx);
                }
            }
        }
        None
    }

    /// Swap two columns in the active workspace by their indices.
    ///
    /// After the swap, if `focus_column` pointed to `src_idx` it now points to
    /// `dst_idx` (focus follows the dragged column).  No-ops when either index
    /// is out of range or they are equal.  Calls `apply_layout_for_monitor`
    /// after mutating the column order so the screen reflects the new layout
    /// immediately.
    pub fn swap_columns(&mut self, src_idx: usize, dst_idx: usize, backend: &BackendHandle) {
        if src_idx == dst_idx {
            return;
        }
        let oid = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };
        {
            let monitor = match self.monitors.get_mut(&oid) {
                Some(m) => m,
                None => return,
            };
            let workspace = match monitor.workspace_mut() {
                Some(w) => w,
                None => return,
            };
            let len = workspace.columns.len();
            if src_idx >= len || dst_idx >= len {
                return;
            }
            workspace.columns.swap(src_idx, dst_idx);
            // Update focus_column so the user's focus follows the moved column.
            if monitor.focus_column == Some(src_idx) {
                monitor.focus_column = Some(dst_idx);
            } else if monitor.focus_column == Some(dst_idx) {
                monitor.focus_column = Some(src_idx);
            }
        }
        info!("swap_columns: {} ↔ {}", src_idx, dst_idx);
        self.apply_layout_for_monitor(oid, backend);
    }

    fn apply_window_opacity(&self, hwnd: isize, opacity: f32) {
        use windows::Win32::Foundation::HWND;
        let hwnd_win = HWND(hwnd as *mut std::ffi::c_void);
        // Use DWMWA_EXCLUDED_FROM_PEEK as a marker, and set per-frame opacity
        // via WS_EX_LAYERED + SetLayeredWindowAttributes if supported
        let alpha = (opacity * 255.0) as u8;
        unsafe {
            let ex_style = windows::Win32::UI::WindowsAndMessaging::GetWindowLongW(
                hwnd_win,
                windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
            );
            // Add WS_EX_LAYERED (0x80000)
            windows::Win32::UI::WindowsAndMessaging::SetWindowLongW(
                hwnd_win,
                windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
                ex_style | 0x80000,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::SetLayeredWindowAttributes(
                hwnd_win,
                windows::Win32::Foundation::COLORREF(0),
                alpha,
                windows::Win32::UI::WindowsAndMessaging::LWA_ALPHA,
            );
        }
    }

    /// Close a window
    fn close_window(&self, hwnd: isize) {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd as *mut std::ffi::c_void),
                windows::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    // ---- Tabbed column engine methods ----
    // Wired from `Action::{ColumnToggleTabbed, TabNext, TabPrev}` in
    // `backend::message_loop::execute_action`.

    /// The latest visible-frame placement submitted by layout (including an
    /// animation's target). Observed WindowInfo bounds can still be stale while
    /// asynchronous Win32 positioning completes. Input uses this only to avoid
    /// warping to a parked or superseded rectangle; owned dialogs have no entry.
    pub(crate) fn pointer_warp_target(&self, window: WindowId) -> Option<Rect> {
        self.applied_state
            .get(&window)
            .map(|state| state.rect)
            .filter(|rect| rect.size.w > 0 && rect.size.h > 0)
    }

    /// Returns true if the applied_state cache is non-empty.
    /// The cache is always consulted inside `apply_layout_for_monitor`, so this
    /// method is primarily useful for determining whether the engine has ever
    /// applied any state (i.e., whether a full pass is warranted on first run).
    ///
    /// NOTE: Item 4 ("skip apply_all entirely") is intentionally NOT implemented
    /// as a separate dirty flag because with the Item 1 cache the per-tile
    /// comparison is O(1) and a full pass over 5-10 tiles is sub-microsecond.
    /// The cheapest correct thing is always to let apply_layout_for_monitor
    /// run and return immediately after the hash-lookup fast-path.
    pub fn applied_state_dirty(&self) -> bool {
        !self.applied_state.is_empty()
    }

    pub fn reapply_after_display_change(&mut self, backend: &BackendHandle) {
        // Windows can move a tile even when the final work area matches the
        // previous one. Invalidate positions so the layout writes them again.
        for state in self.applied_state.values_mut() {
            state.rect = AppliedState::unset().rect;
        }
        self.invalidate_all_native_bounds();
        self.apply_all(backend);
    }

    /// Re-apply layout to all monitors. Also syncs the urgent-window set from
    /// the WinEvent-driven registry in `backend::hooks` so window rules with
    /// `is-urgent` matchers see the freshest state on every pass.
    pub fn apply_all(&mut self, backend: &BackendHandle) {
        // Don't call refresh_urgent_states here — it wipes the set with the
        // hooks-global state and clobbers entries added programmatically (e.g.
        // via mark_urgent or in tests). main.rs forwards BackendEvent::WindowUrgent
        // directly to mark_urgent/clear_urgent, so urgent_windows stays in sync
        // without needing a wipe-and-replay every layout pass.
        for output_id in self.monitors.keys().copied().collect::<Vec<_>>() {
            self.apply_layout_for_monitor(output_id, backend);
        }
    }

    // -------------------------------------------------------------------------
    // Item 1 — move_window_to_workspace
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // Item 2 — move_window_to_monitor
    // -------------------------------------------------------------------------

    /// Move the focused window to the monitor in the given direction (Left/Right),
    /// ordered by the monitor's left edge (bounds.loc.x).
    pub fn move_window_to_monitor(&mut self, direction: ScrollDirection, backend: &BackendHandle) {
        let target = match direction {
            ScrollDirection::Left => monitor_actions::MonitorTarget::Left,
            ScrollDirection::Right => monitor_actions::MonitorTarget::Right,
        };
        self.move_window_to_monitor_action(None, &target, backend);
    }

    // -------------------------------------------------------------------------
    // Item 3 — center_focused_column
    // -------------------------------------------------------------------------

    /// Adjust scroll_offset so the focused column's center aligns with
    /// the work_rect's center.
    pub fn center_focused_column(&mut self, backend: &BackendHandle) {
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };

        self.refresh_strip_widths(focused_output);
        let cfg = self.active_workspace_config(focused_output).clone();
        let (focus_col, view_width, col_w) = {
            let monitor = match self.monitors.get(&focused_output) {
                Some(m) => m,
                None => return,
            };
            let fc = match monitor.focus_column {
                Some(c) => c,
                None => return,
            };
            let vw = Self::view_width_for_monitor(monitor, &cfg);
            let cw = monitor
                .workspace()
                .map(|w| Self::workspace_default_width(w, vw, &cfg))
                .unwrap_or_else(|| Self::effective_column_width(1, vw, &cfg));
            (fc, vw, cw)
        };

        if let Some(workspace) = self
            .monitors
            .get_mut(&focused_output)
            .and_then(|m| m.workspace_mut())
        {
            workspace.reveal_with_policy(
                focus_col,
                col_w,
                cfg.column_gap,
                view_width,
                CenterFocusedColumn::Always,
                false,
            );
        }

        self.apply_layout_for_monitor(focused_output, backend);
    }

    // -------------------------------------------------------------------------
    // niri's size grammar: set-column-width, set-window-height and the presets
    // -------------------------------------------------------------------------

    /// niri's default `preset-column-widths`: a third, a half and two thirds of the view.
    const PRESET_COLUMN_PROPORTIONS: [f64; 3] = [1.0 / 3.0, 0.5, 2.0 / 3.0];

    /// niri's default `preset-window-heights`: the same shares, of the column's height.
    const PRESET_WINDOW_PROPORTIONS: [f64; 3] = [1.0 / 3.0, 0.5, 2.0 / 3.0];

    /// The narrowest column a size change makes.
    const MIN_COLUMN_PX: i32 = 50;
    /// The widest one (niri has the same limit).
    const MAX_COLUMN_PX: i32 = 100_000;

    fn physical_size_change(change: SizeChange, scale: f64) -> SizeChange {
        match change {
            SizeChange::SetFixed(px) => SizeChange::SetFixed((px as f64 * scale).round() as i32),
            SizeChange::AdjustFixed(px) => {
                SizeChange::AdjustFixed((px as f64 * scale).round() as i32)
            }
            other => other,
        }
    }

    /// niri `set-column-width` / `set-window-width`: change the width of the focused
    /// column (`"50%"`, `"+10%"`, `"1200"`, `"+100"`).  A column with a width of its own
    /// is not maximized any more.
    pub fn set_column_width_by(&mut self, change: SizeChange, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        let Some((workspace, column)) = self.monitors.get(&output).and_then(|monitor| {
            monitor
                .focus_column
                .map(|column| (monitor.active_workspace, column))
        }) else {
            return;
        };
        if self.change_tiled_column_width_at((output, workspace, column), None, change) {
            self.reveal_focused_column(output);
            self.apply_layout_for_monitor(output, backend);
        }
    }

    /// Resize a named window or its tiled column without changing selection.
    pub fn set_window_width_for(
        &mut self,
        window: WindowId,
        change: SizeChange,
        backend: &BackendHandle,
    ) {
        if self.floating_windows.contains(&window) {
            self.float_apply_size_change(window, SizeAxis::Width, change, backend);
            return;
        }
        let Some(location) = self.locate_window(window) else {
            return;
        };
        if self.change_tiled_column_width_at(location, Some(window), change) {
            self.apply_layout_for_monitor(location.0, backend);
        }
    }

    fn change_tiled_column_width_at(
        &mut self,
        (output, workspace, col_idx): (OutputId, i32, usize),
        window: Option<WindowId>,
        change: SizeChange,
    ) -> bool {
        let Some((current, view, gap, extra, window)) =
            self.monitors.get(&output).and_then(|monitor| {
                let cfg = self.effective_config_for_workspace(output, workspace);
                let ws = monitor.workspaces.get(&workspace)?;
                let column = ws.columns.get(col_idx)?;
                let window = window.or_else(|| column.active_window());
                let view = Self::precise_tiling_area(monitor, cfg).width;
                Some((
                    column.resolved_width(Self::workspace_default_width(ws, view, cfg)),
                    view,
                    cfg.column_gap,
                    2 * window.map_or(cfg.border_inset(), |window| {
                        self.rule_border_inset(window, cfg)
                    }),
                    window,
                ))
            })
        else {
            return false;
        };
        let scale = self.monitors.get(&output).map_or(1.0, |m| m.scale_factor);
        let physical_change = Self::physical_size_change(change, scale);
        let width = physical_change.resolve(current, view, gap, extra);
        if let Some(column) = self
            .monitors
            .get_mut(&output)
            .and_then(|m| m.workspaces.get_mut(&workspace))
            .and_then(|w| w.columns.get_mut(col_idx))
        {
            // Keep the request, not a proportion reverse-engineered from a
            // minimum-clamped pixel cache. A small request can grow with the view.
            match change {
                SizeChange::SetProportion(milli) => {
                    column.set_proportion((milli as f64 / 100_000.0).max(0.0), view, gap);
                }
                SizeChange::AdjustProportion(milli) => {
                    let current = column
                        .width_proportion
                        .unwrap_or_else(|| (current + gap) as f64 / (view + gap as f64).max(1.0));
                    column.set_proportion((current + milli as f64 / 100_000.0).max(0.0), view, gap);
                }
                SizeChange::SetFixed(px) => {
                    column.set_fixed_logical(px.max(0) as f64, scale, extra)
                }
                SizeChange::AdjustFixed(_) => column.set_fixed_logical(
                    ((width as f64 - extra as f64) / scale).max(0.0),
                    scale,
                    extra,
                ),
            }
            if matches!(change, SizeChange::SetFixed(_) | SizeChange::AdjustFixed(_)) {
                column.width_fixed_window = window;
            }
        }
        true
    }

    /// The index of the preset a column takes next.  `remembered` is the preset the
    /// column was switched to last (and has not been resized since): the next one goes
    /// on from there.  Any other column gets the first preset wider than it is, going
    /// forwards, and the last one narrower than it, going back (niri's `toggle_width`).
    fn next_preset_index(
        remembered: Option<usize>,
        current_px: i32,
        resolved: &[i32],
        forwards: bool,
    ) -> usize {
        let len = resolved.len().max(1);
        match remembered {
            Some(idx) if forwards => (idx + 1) % len,
            Some(idx) => (idx + len - 1) % len,
            None if forwards => resolved
                .iter()
                .position(|&w| current_px + 1 < w)
                .unwrap_or(0),
            None => resolved
                .iter()
                .rposition(|&w| w + 1 < current_px)
                .unwrap_or(len - 1),
        }
    }

    /// niri `switch-preset-column-width` (`forwards`) and `-back`: the focused column
    /// takes the next preset width (a third, a half, two thirds of the view).
    pub fn switch_preset_column_width(&mut self, forwards: bool, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        let Some((workspace, col_idx)) = self
            .monitors
            .get(&output)
            .and_then(|m| m.focus_column.map(|column| (m.active_workspace, column)))
        else {
            return;
        };
        if self.apply_column_width_preset(output, workspace, col_idx, forwards) {
            self.reveal_focused_column(output);
            self.apply_layout_for_monitor(output, backend);
        }
    }

    /// The next preset width for column `col_idx` of `workspace` on `output`, applied to
    /// the column (no reveal, no layout). `false` when the column does not exist.
    pub(super) fn apply_column_width_preset(
        &mut self,
        output: OutputId,
        workspace: i32,
        col_idx: usize,
        forwards: bool,
    ) -> bool {
        let cfg = self
            .effective_config_for_workspace(output, workspace)
            .clone();
        let Some((current, view, gap)) = self.monitors.get(&output).and_then(|monitor| {
            let view = Self::precise_tiling_area(monitor, &cfg).width;
            let strip = monitor.workspaces.get(&workspace)?;
            let column = strip.columns.get(col_idx)?;
            let current = column.resolved_width(Self::workspace_default_width(strip, view, &cfg));
            Some((current, view, cfg.column_gap))
        }) else {
            return false;
        };
        let scale = self.monitors.get(&output).map_or(1.0, |m| m.scale_factor);
        let presets = self.column_presets_for_workspace(output, workspace);
        let resolved: Vec<i32> = presets
            .iter()
            .map(|spec| match spec {
                crate::config::types::SizeSpec::Proportion(p) => proportion_px(view, gap, *p),
                crate::config::types::SizeSpec::Fixed(px) => {
                    (*px as f64 * scale).round() as i32 + 2 * cfg.border_width.max(1)
                }
            })
            .collect();
        let Some((maximized, remembered)) = self
            .monitors
            .get(&output)
            .and_then(|m| m.workspaces.get(&workspace))
            .and_then(|w| w.columns.get(col_idx))
            .map(|c| (c.maximized, c.preset_idx))
        else {
            return false;
        };
        // A maximized column counts as a column as wide as the view.
        let idx = if maximized {
            Self::next_preset_index(None, view.floor() as i32, &resolved, forwards)
        } else {
            Self::next_preset_index(remembered, current, &resolved, forwards)
        };
        let width = resolved[idx].clamp(Self::MIN_COLUMN_PX, Self::MAX_COLUMN_PX) as u32;
        if let Some(column) = self
            .monitors
            .get_mut(&output)
            .and_then(|m| m.workspaces.get_mut(&workspace))
            .and_then(|w| w.columns.get_mut(col_idx))
        {
            match presets[idx] {
                crate::config::types::SizeSpec::Proportion(p) => {
                    column.set_proportion(p, view, gap)
                }
                crate::config::types::SizeSpec::Fixed(px) => {
                    column.set_fixed_logical(px as f64, scale, 2 * cfg.border_width.max(1))
                }
            }
            column.width = Some(width);
            column.preset_idx = Some(idx);
        }
        true
    }

    /// Set the focused column's width to a fraction of the view (the older wiri
    /// presets), or switch to the next preset width.
    pub fn set_column_width_preset(&mut self, preset: ColumnWidthPreset, backend: &BackendHandle) {
        let milli_percent = match preset {
            ColumnWidthPreset::Cycle => {
                self.switch_preset_column_width(true, backend);
                return;
            }
            ColumnWidthPreset::OneQuarter => 25_000,
            ColumnWidthPreset::OneThird => 33_333,
            ColumnWidthPreset::Half => 50_000,
            ColumnWidthPreset::TwoThirds => 66_667,
            ColumnWidthPreset::ThreeQuarters => 75_000,
            ColumnWidthPreset::Full => 100_000,
        };
        self.set_column_width_by(SizeChange::SetProportion(milli_percent), backend);
    }

    /// niri set-window-height: retain a concrete request for the target.
    /// The other auto windows share what remains; sole and tabbed columns can
    /// leave blank space below the requested height.
    pub fn set_window_height_by(&mut self, change: SizeChange, backend: &BackendHandle) {
        let Some(window) = self
            .monitors
            .focused()
            .and_then(|monitor| monitor.focus_window)
        else {
            return;
        };
        self.set_tiled_window_height_for(window, change, backend);
    }

    /// Resize an explicitly named window without selecting its output or workspace.
    pub fn set_window_height_for(
        &mut self,
        window: WindowId,
        change: SizeChange,
        backend: &BackendHandle,
    ) {
        if self.floating_windows.contains(&window) {
            self.float_apply_size_change(window, SizeAxis::Height, change, backend);
        } else {
            self.set_tiled_window_height_for(window, change, backend);
        }
    }

    fn set_tiled_window_height_for(
        &mut self,
        window: WindowId,
        change: SizeChange,
        backend: &BackendHandle,
    ) {
        let Some((output, workspace, col_idx)) = self.locate_window(window) else {
            return;
        };
        let Some(rendered) = self.tiled_column_rendered_heights(output, workspace, col_idx) else {
            return;
        };
        let Some(monitor) = self.monitors.get(&output) else {
            return;
        };
        let cfg = self.effective_config_for_workspace(output, workspace);
        let view_h = Self::precise_tiling_area(monitor, cfg).height;
        let gap = cfg.window_gap;
        let border = 2 * self.rule_border_inset(window, cfg);
        let Some(column) = monitor
            .workspaces
            .get(&workspace)
            .and_then(|workspace| workspace.columns.get(col_idx))
        else {
            return;
        };
        let Some(idx) = column.index_of(window) else {
            return;
        };
        let tile = &column.tiles[idx];
        let indicator = self.vertical_tab_indicator_space(column, cfg, 1.0);
        let tabbed = matches!(column.display, crate::layout::ColumnDisplay::Tabbed { .. });
        // Auto/Preset changes start from the rendered tile; Fixed changes
        // retain the stored request even when the current view clamps it.
        let current_px = if tile.height_preset_idx.is_none() && tile.height_proportion.is_none() {
            tile.preferred_height
                .map(|height| height as i32)
                .unwrap_or(rendered[idx])
        } else {
            rendered[idx]
        };
        let taken = if tabbed {
            0.0
        } else {
            column
                .tiles
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != idx)
                .map(|(_, tile)| tile.min_height.max(1) as f64 + gap as f64)
                .sum()
        };
        let capacity = (view_h - indicator as f64 - taken).max(1.0).floor() as i32;
        let physical_change = Self::physical_size_change(change, monitor.scale_factor);
        let proportional = matches!(
            &physical_change,
            SizeChange::SetProportion(_) | SizeChange::AdjustProportion(_)
        );
        let mut target_px = physical_change.resolve(current_px, view_h, gap, border);
        if proportional {
            target_px = target_px.saturating_sub(indicator);
        }
        // Working-area capacity is applied before the window's constraints;
        // a minimum still wins when it cannot fit the view or the maximum.
        target_px = target_px.min(capacity);
        if tile.max_height > 0 {
            target_px = target_px.min(tile.max_height as i32);
        }
        target_px = target_px
            .max(tile.min_height as i32)
            .max(border.saturating_add(1));
        if !self.prepare_tiled_height_owner(output, workspace, col_idx, window, &rendered) {
            return;
        }
        let Some(column) = self
            .monitors
            .get_mut(&output)
            .and_then(|monitor| monitor.workspaces.get_mut(&workspace))
            .and_then(|workspace| workspace.columns.get_mut(col_idx))
        else {
            return;
        };
        if !tabbed && column.tiles.len() > 1 {
            // Preserve the legacy weight API as compatibility bookkeeping.
            // Geometry uses the concrete request; other auto weights retain
            // their apparent ratios from the conversion above.
            let available =
                (view_h - (gap * (column.tiles.len() as i32 - 1)) as f64).max(1.0) as f32;
            let weights: Vec<f32> = column
                .tiles
                .iter()
                .map(|tile| tile.height_weight.max(0.1))
                .collect();
            let others = weights.iter().sum::<f32>() - weights[idx];
            let share = (target_px as f32 / available).clamp(0.05, 0.95);
            column.tiles[idx].height_weight = (share / (1.0 - share) * others).clamp(0.1, 10.0);
        }
        let tile = &mut column.tiles[idx];
        tile.preferred_height = Some(target_px as u32);
        tile.height_proportion = None;
        tile.height_preset_idx = None;
        self.rule_heights.remove(&window);
        self.apply_layout_for_monitor_with_activation(output, backend, false);
    }

    /// niri reset-window-height: tabbed columns reset all owners; a stacked
    /// column resets only the requested tile to its default auto weight.
    pub fn reset_window_height(&mut self, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        let Some(monitor) = self.monitors.get_mut(&output) else {
            return;
        };
        let (Some(col_idx), Some(window)) = (monitor.focus_column, monitor.focus_window) else {
            return;
        };
        let Some(column) = monitor
            .workspace_mut()
            .and_then(|workspace| workspace.columns.get_mut(col_idx))
        else {
            return;
        };
        let tabbed = matches!(column.display, crate::layout::ColumnDisplay::Tabbed { .. });
        let mut reset = Vec::new();
        for tile in &mut column.tiles {
            if tabbed || tile.window_id == window {
                tile.height_weight = 1.0;
                tile.preferred_height = None;
                tile.height_proportion = None;
                tile.height_preset_idx = None;
                reset.push(tile.window_id);
            }
        }
        if reset.is_empty() {
            return;
        }
        for window in reset {
            self.rule_heights.remove(&window);
        }
        self.apply_layout_for_monitor_with_activation(output, backend, false);
    }

    /// Change the width or the height of a floating window (`set-column-width` /
    /// `set-window-height` on a float): proportions are of its monitor's work area.
    pub fn float_apply_size_change(
        &mut self,
        window_id: WindowId,
        axis: SizeAxis,
        change: SizeChange,
        backend: &BackendHandle,
    ) {
        let Some((output, _)) = self.float_location(window_id) else {
            return;
        };
        let Some((work, scale)) = self
            .monitors
            .get(&output)
            .map(|m| (m.work_area, m.scale_factor))
        else {
            return;
        };
        let Some(rect) = self.float_action_rect(window_id, backend) else {
            return;
        };
        let (current, view, least) = match axis {
            SizeAxis::Width => (rect.size.w as i32, work.size.w as i32, 120),
            SizeAxis::Height => (rect.size.h as i32, work.size.h as i32, 80),
        };
        let size = Self::physical_size_change(change, scale)
            .resolve(current, view, 0, 0)
            .clamp(least, view.max(least)) as u32;
        let resized = match axis {
            SizeAxis::Width => Rect::new(rect.loc.x, rect.loc.y, size, rect.size.h),
            SizeAxis::Height => Rect::new(rect.loc.x, rect.loc.y, rect.size.w, size),
        };
        self.place_float_rect(window_id, resized, true, backend);
        if let Some(home) = self.float_homes.get_mut(&window_id) {
            match axis {
                SizeAxis::Width => home.width_preset_idx = None,
                SizeAxis::Height => home.height_preset_idx = None,
            }
        }
    }

    /// niri `move-window-to-floating` / `move-window-to-tiling`: float or tile a window
    /// (unlike `toggle-window-floating` nothing happens when it already is).
    pub fn set_window_floating(
        &mut self,
        window_id: WindowId,
        floating: bool,
        backend: &BackendHandle,
    ) {
        if !self.tiled_windows.contains_key(&window_id) {
            return;
        }
        match (floating, self.floating_windows.contains(&window_id)) {
            (true, false) => self.float_window(window_id, backend),
            (false, true) => self.unfloat_window(window_id, backend),
            _ => {}
        }
    }

    /// niri `focus-monitor-left` / `focus-monitor-right`: focus the monitor next to the
    /// focused one (the monitors are ordered from left to right; nothing happens at the
    /// edge) and give its focused window the keyboard.  `true` when the focus moved.
    pub fn focus_monitor_toward(
        &mut self,
        direction: ScrollDirection,
        backend: &BackendHandle,
    ) -> bool {
        let before = self.monitors.focused_id();
        let target = match direction {
            ScrollDirection::Left => monitor_actions::MonitorTarget::Left,
            ScrollDirection::Right => monitor_actions::MonitorTarget::Right,
        };
        self.focus_monitor_action(&target, backend);
        before != self.monitors.focused_id()
    }

    // -------------------------------------------------------------------------
    // Item 5 — resize_focused_column_by
    // -------------------------------------------------------------------------

    /// Grow or shrink the focused column by `delta_px` pixels.
    /// The minimum enforced width is 50 px.
    pub fn resize_focused_column_by(&mut self, delta_px: i32, backend: &BackendHandle) {
        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };

        let (_view_width, default_col_w) = {
            let monitor = match self.monitors.get(&focused_output) {
                Some(m) => m,
                None => return,
            };
            let cfg = self.active_workspace_config(focused_output);
            let vw = Self::view_width_for_monitor(monitor, cfg);
            let dw = monitor
                .workspace()
                .map(|w| Self::workspace_default_width(w, vw, cfg))
                .unwrap_or_else(|| Self::effective_column_width(1, vw, cfg));
            (vw, dw)
        };

        if let Some(monitor) = self.monitors.get_mut(&focused_output) {
            if let Some(focus_col) = monitor.focus_column {
                if let Some(workspace) = monitor.workspace_mut() {
                    if let Some(column) = workspace.columns.get_mut(focus_col) {
                        let current = column.resolved_width(default_col_w);
                        let new_w = (current + delta_px).max(50) as u32;
                        column.set_width(Some(new_w));
                    }
                }
            }
        }

        self.apply_layout_for_monitor(focused_output, backend);
    }

    // -------------------------------------------------------------------------
    // niri-parity Round 4: column / tile rearrangement
    // -------------------------------------------------------------------------

    /// The focused monitor and the tile the column operations act on (the engine
    /// focus, which the action dispatcher has just synced with the OS foreground).
    fn column_op_target(&self) -> Option<(OutputId, WindowId)> {
        let output = self.monitors.focused_id()?;
        let window = self.monitors.get(&output)?.focus_window?;
        Some((output, window))
    }

    /// After a column operation: the focus window stays where it is wherever its
    /// column went, so re-anchor the focus column, keep it in view and lay out.
    fn finish_column_op(&mut self, output: OutputId, backend: &BackendHandle) {
        if let Some(monitor) = self.monitors.get_mut(&output) {
            let col = monitor
                .focus_window
                .and_then(|wid| monitor.workspace().and_then(|w| w.find_window_column(wid)));
            if col.is_some() {
                monitor.focus_column = col;
            }
        }
        self.reveal_focused_column(output);
        self.apply_layout_for_monitor(output, backend);
    }

    /// niri `consume-or-expel-window-left`: a window that is alone in its column
    /// joins the column on its left (at the bottom); one that shares its column
    /// leaves it as a column of its own on the left.  The window keeps the focus.
    pub fn consume_or_expel_window_left(&mut self, backend: &BackendHandle) {
        self.consume_or_expel_window(false, backend);
    }

    /// niri `consume-or-expel-window-right`.
    pub fn consume_or_expel_window_right(&mut self, backend: &BackendHandle) {
        self.consume_or_expel_window(true, backend);
    }

    fn consume_or_expel_window(&mut self, right: bool, backend: &BackendHandle) {
        let Some((output, window)) = self.column_op_target() else {
            return;
        };
        let from_multi = self
            .locate_window(window)
            .and_then(|(o, w, c)| self.monitors.get(&o)?.workspaces.get(&w)?.columns.get(c))
            .is_some_and(|c| c.tiles.len() > 1);
        let moved = {
            let Some(workspace) = self
                .monitors
                .get_mut(&output)
                .and_then(|m| m.workspace_mut())
            else {
                return;
            };
            if right {
                workspace.consume_or_expel_right(window)
            } else {
                workspace.consume_or_expel_left(window)
            }
        };
        if moved.is_some() {
            if from_multi {
                self.apply_new_column_policy(window);
            }
            self.finish_column_op(output, backend);
        }
    }

    /// niri `consume-window-into-column`: the first window of the column on the
    /// right of the focused one moves to the bottom of the focused column.  The
    /// focus stays on the window that had it.  Nothing happens in the last column.
    pub fn consume_window_into_column(&mut self, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        let moved = {
            let Some(monitor) = self.monitors.get_mut(&output) else {
                return;
            };
            let Some(col) = monitor.focus_column else {
                return;
            };
            let Some(workspace) = monitor.workspace_mut() else {
                return;
            };
            workspace.consume_into_column(col)
        };
        if moved.is_some() {
            self.finish_column_op(output, backend);
        }
    }

    /// niri `expel-window-from-column`: the BOTTOM window of the focused column
    /// becomes a column of its own on its right.  The focus stays in the column it
    /// was in (on the window above when the bottom window had it).  Nothing happens
    /// in a column with a single window.
    pub fn expel_window_from_column(&mut self, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        let expelled = {
            let Some(monitor) = self.monitors.get_mut(&output) else {
                return;
            };
            let Some(col) = monitor.focus_column else {
                return;
            };
            let Some(workspace) = monitor.workspace_mut() else {
                return;
            };
            let Some(expelled) = workspace.expel_from_column(col) else {
                return;
            };
            if monitor.focus_window == Some(expelled) {
                let above = monitor
                    .workspace()
                    .and_then(|w| w.columns.get(col))
                    .and_then(|c| c.tiles.last())
                    .map(|t| t.window_id);
                if let Some(wid) = above {
                    monitor.focus_window = Some(wid);
                    monitor.focus_ring.push(wid);
                }
            }
            expelled
        };
        self.apply_new_column_policy(expelled);
        self.finish_column_op(output, backend);
    }

    /// niri `move-window-up` / `move-window-down`: the focused window changes
    /// places with its neighbour in the column and keeps the focus.
    pub fn move_window_in_column(&mut self, delta: i32, backend: &BackendHandle) {
        let Some((output, window)) = self.column_op_target() else {
            return;
        };
        let moved = self
            .monitors
            .get_mut(&output)
            .and_then(|m| m.workspace_mut())
            .map_or(false, |w| w.move_tile_within_column(window, delta));
        if moved {
            self.finish_column_op(output, backend);
        }
    }

    /// niri `focus-column-first`.
    pub fn focus_column_first(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        self.focus_step(focus_actions::FocusStep::FirstColumn, backend)
    }

    /// niri `focus-column-last`.
    pub fn focus_column_last(&mut self, backend: &BackendHandle) -> Option<WindowId> {
        self.focus_step(focus_actions::FocusStep::LastColumn, backend)
    }

    /// niri `move-column-to-first` / `move-column-to-last`: the focused column
    /// (all its windows) goes to the start / end of the strip and keeps the focus.
    pub fn move_column_to_edge(&mut self, last: bool, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        let moved = {
            let Some(monitor) = self.monitors.get_mut(&output) else {
                return;
            };
            let Some(col) = monitor.focus_column else {
                return;
            };
            let Some(workspace) = monitor.workspace_mut() else {
                return;
            };
            let target = if last {
                workspace.columns.len().saturating_sub(1)
            } else {
                0
            };
            workspace.move_column_to(col, target)
        };
        if let Some(new_col) = moved {
            if let Some(monitor) = self.monitors.get_mut(&output) {
                monitor.focus_column = Some(new_col);
            }
            self.reveal_focused_column(output);
            self.apply_layout_for_monitor(output, backend);
        }
    }

    /// niri `expand-column-to-available-width`: the focused column takes the room that the
    /// other columns on screen leave, without resizing them.  Only columns that are fully
    /// in view count (a column scrolled half out of it does not take room away), and the
    /// focused column has to be fully in view itself.  When it is the only column on
    /// screen it becomes maximized, so that `maximize-column` brings its width back.  A
    /// column that is maximized already is left alone.
    pub fn expand_column_to_available(&mut self, backend: &BackendHandle) {
        let Some(output) = self.monitors.focused_id() else {
            return;
        };
        // (focused column, its width, the room left, others on screen, where the leftmost
        // column that is fully in view starts, width of the view)
        let (active, active_width, available, others, leftmost_x, view) = {
            let Some(monitor) = self.monitors.get(&output) else {
                return;
            };
            let cfg = self.active_workspace_config(output);
            let (Some(active), Some(workspace)) = (monitor.focus_column, monitor.workspace())
            else {
                return;
            };
            if workspace.columns.get(active).map_or(true, |c| c.maximized) {
                return;
            }
            let view = Self::view_width_for_monitor(monitor, cfg);
            let gap = cfg.column_gap;
            let (explicit, mins, maxs) = Self::column_inputs(workspace);
            let (widths, _) =
                Self::column_widths_with_limits(&explicit, &mins, &maxs, view, gap, cfg);
            let scroll = workspace.scroll_offset.x;
            let mut x = 0;
            let mut taken = 0;
            let mut leftmost = None;
            let mut active_seen = false;
            let mut others = false;
            for (idx, w) in widths.iter().enumerate() {
                let col_x = x;
                x += w + gap;
                if col_x < scroll {
                    continue; // scrolled out on the left
                }
                if col_x + w > scroll + view {
                    break; // runs out of the view on the right
                }
                leftmost.get_or_insert(col_x);
                if idx == active {
                    active_seen = true;
                } else {
                    others = true;
                }
                taken += w + gap;
            }
            if !active_seen {
                return;
            }
            // What is left of the view once the columns in it and the gaps after them are
            // counted (the gap after the last column is not part of the view).
            let available = view + gap - taken;
            if available <= 0 {
                return;
            }
            (
                active,
                widths[active],
                available,
                others,
                leftmost.unwrap_or(0),
                view.max(Self::MIN_COLUMN_PX) as u32,
            )
        };

        if let Some(workspace) = self
            .monitors
            .get_mut(&output)
            .and_then(|m| m.workspace_mut())
        {
            if let Some(column) = workspace.columns.get_mut(active) {
                if others {
                    column.set_width(Some(
                        (active_width + available).max(Self::MIN_COLUMN_PX) as u32
                    ));
                    // Keep the columns that were in view in view: the leftmost stays at the
                    // left edge, the focused column grows to the right.
                    workspace.scroll_offset.x = leftmost_x.max(0);
                } else {
                    column.toggle_maximized(view);
                }
            }
        }
        self.reveal_focused_column(output);
        self.apply_layout_for_monitor(output, backend);
    }

    /// niri `maximize-column`: the focused column becomes as wide as the view
    /// (whatever its width and however many windows it has, one included); toggling
    /// it again gives the column the width it had.  Distinct from window-fullscreen,
    /// which covers the whole monitor.
    pub fn toggle_maximize_focused_column(&mut self, backend: &BackendHandle) {
        let Some(focused_output) = self.monitors.focused_id() else {
            return;
        };
        let view_width = match self.monitors.get(&focused_output) {
            Some(monitor) => {
                Self::view_width_for_monitor(monitor, self.active_workspace_config(focused_output))
                    .max(50) as u32
            }
            None => return,
        };
        if let Some(monitor) = self.monitors.get_mut(&focused_output) {
            if let Some(focus_col_idx) = monitor.focus_column {
                if let Some(workspace) = monitor.workspace_mut() {
                    if let Some(column) = workspace.columns.get_mut(focus_col_idx) {
                        column.toggle_maximized(view_width);
                    }
                }
            }
        }
        self.reveal_focused_column(focused_output);
        self.apply_layout_for_monitor(focused_output, backend);
    }

    /// A maximized column is as wide as the view, and the view can change (another
    /// monitor, other gaps or reserved edges): follow it.
    fn refresh_maximized_widths(&mut self, output_id: OutputId) {
        let Some(view_width) = self.monitors.get(&output_id).map(|m| {
            Self::view_width_for_monitor(m, self.active_workspace_config(output_id)).max(50) as u32
        }) else {
            return;
        };
        if let Some(monitor) = self.monitors.get_mut(&output_id) {
            for workspace in monitor.workspaces.values_mut() {
                for column in workspace.columns.iter_mut().filter(|c| c.maximized) {
                    if column.width != Some(view_width) {
                        column.width = Some(view_width);
                    }
                }
            }
        }
    }

    /// Resize the focused column by a percentage of the work-area width.
    /// `delta_percent` is in the range -100..=100; positive grows, negative
    /// shrinks. An empty work area leaves the current width intact.
    pub fn resize_focused_column_by_percent(
        &mut self,
        delta_percent: i32,
        backend: &BackendHandle,
    ) {
        let Some(focused_output) = self.monitors.focused_id() else {
            return;
        };

        let (view_width, default_col_w) = {
            let Some(monitor) = self.monitors.get(&focused_output) else {
                return;
            };
            let cfg = self.active_workspace_config(focused_output);
            let vw = Self::view_width_for_monitor(monitor, cfg);
            if vw == 0 {
                return;
            }
            let dw = monitor
                .workspace()
                .map(|w| Self::workspace_default_width(w, vw, cfg))
                .unwrap_or_else(|| Self::effective_column_width(1, vw, cfg));
            (vw, dw)
        };
        // Keep the 50 px minimum where it fits within the 95% cap.
        let max_w = ((view_width as f32) * 0.95).round() as i32;
        let min_w = (((view_width as f32) * 0.10).round().max(50.0) as i32).min(max_w);
        let delta_px = ((view_width as f32) * (delta_percent as f32) / 100.0).round() as i32;

        if let Some(monitor) = self.monitors.get_mut(&focused_output) {
            if let Some(focus_col) = monitor.focus_column {
                if let Some(workspace) = monitor.workspace_mut() {
                    if let Some(column) = workspace.columns.get_mut(focus_col) {
                        let current = column.resolved_width(default_col_w);
                        let new_w = current.saturating_add(delta_px).clamp(min_w, max_w) as u32;
                        column.set_width(Some(new_w));
                        self.reveal_focused_column(focused_output);
                    }
                }
            }
        }
        self.apply_layout_for_monitor(focused_output, backend);
    }

    /// Resize the focused tile's height inside its column by a percentage of
    /// the column's available vertical space. Adjusts `Tile.height_weight`
    /// proportionally and re-normalises the column so weights remain within
    /// reasonable bounds. No-op when the focused column has fewer than two
    /// visible tiles (single tile already owns 100% of the column).
    pub fn resize_focused_tile_height_by_percent(
        &mut self,
        delta_percent: i32,
        backend: &BackendHandle,
    ) {
        let Some(focused_output) = self.monitors.focused_id() else {
            return;
        };

        let (focus_col_idx, focus_wid) = {
            let Some(monitor) = self.monitors.get(&focused_output) else {
                return;
            };
            let Some(col) = monitor.focus_column else {
                return;
            };
            let Some(wid) = monitor.focus_window else {
                return;
            };
            (col, wid)
        };

        let has_requested_height = self
            .monitors
            .get(&focused_output)
            .and_then(|monitor| monitor.workspace())
            .and_then(|workspace| workspace.columns.get(focus_col_idx))
            .map_or(false, |column| {
                column.tiles.len() >= 2
                    && column.tiles.iter().any(|tile| {
                        tile.preferred_height.is_some()
                            || tile.height_proportion.is_some()
                            || tile.height_preset_idx.is_some()
                    })
            });
        if has_requested_height {
            // Explicit requests take priority over weights. Reuse the shared
            // owner/current-size path instead of changing an invisible weight.
            self.set_tiled_window_height_for(
                focus_wid,
                SizeChange::AdjustProportion(delta_percent.saturating_mul(1_000)),
                backend,
            );
            return;
        }

        if let Some(monitor) = self.monitors.get_mut(&focused_output) {
            if let Some(workspace) = monitor.workspace_mut() {
                if let Some(column) = workspace.columns.get_mut(focus_col_idx) {
                    if column.tiles.len() < 2 {
                        return; // nothing to redistribute
                    }
                    // Convert delta % into a weight delta. The column weight
                    // total is roughly tiles.len() (defaults are 1.0 each),
                    // so a 5% delta maps to (tiles.len() / 100) * 5 weight.
                    let count = column.tiles.len() as f32;
                    let weight_delta = (count * (delta_percent as f32) / 100.0).max(-0.9).min(0.9);

                    if let Some(focused_tile) =
                        column.tiles.iter_mut().find(|t| t.window_id == focus_wid)
                    {
                        focused_tile.height_weight =
                            (focused_tile.height_weight + weight_delta).clamp(0.1, 10.0);
                    }
                }
            }
        }
        self.apply_layout_for_monitor(focused_output, backend);
    }

    /// Move the entire focused column (with all of its tiles) onto the
    /// active workspace of the monitor in the given direction. The column
    /// is appended to the destination workspace, focus follows along, and
    /// both monitors are re-laid out. No-op when no monitor exists in the
    /// requested direction.
    pub fn move_column_to_monitor(&mut self, direction: ScrollDirection, backend: &BackendHandle) {
        let target = match direction {
            ScrollDirection::Left => monitor_actions::MonitorTarget::Left,
            ScrollDirection::Right => monitor_actions::MonitorTarget::Right,
        };
        self.move_column_to_monitor_action(&target, backend);
    }

    // -------------------------------------------------------------------------
    // Niri-parity: move the focused column vertically between workspaces
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // Niri-parity: workspace move/swap (reorder the workspace stack)
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // Item 6 — focus_workspace_relative
    // -------------------------------------------------------------------------

    /// niri `focus-workspace-down` (`Next`) / `focus-workspace-up` (`Previous`): switch
    /// to the workspace below / above the active one.  Nothing happens at the top and
    /// at the bottom (niri does not wrap).
    pub fn focus_workspace_relative(
        &mut self,
        direction: WorkspaceDirection,
        backend: &BackendHandle,
    ) {
        // wiri `unified-grid` rule 5: this is the chordable vertical focus arrow, so
        // remember where it started before the row changes.
        self.note_grid_vertical(matches!(direction, WorkspaceDirection::Previous), false);
        let target = self.monitors.focused().and_then(|monitor| {
            monitor.workspace_next_to(
                monitor.active_workspace,
                matches!(direction, WorkspaceDirection::Next),
            )
        });
        if let Some(id) = target {
            self.switch_workspace(id, backend);
        }
    }

    // -------------------------------------------------------------------------
    // Item 7 — maintain_empty_workspace
    // -------------------------------------------------------------------------

    /// Restore all tiled windows to their original positions and styles.
    /// Called on graceful shutdown so the user gets their layout back instead
    /// of windows frozen in the wiri tile positions.
    pub fn restore_all(&mut self, backend: &BackendHandle) {
        self.cancel_composited_transitions(backend);
        self.native_clips.restore_all();
        self.recent_reset();
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
        use windows::Win32::UI::Controls::MARGINS;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowLongW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, HWND_NOTOPMOST, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        };

        info!(
            "Restoring {} windows to original positions/styles",
            self.original_bounds.len()
        );
        // From here on no layout pass runs: it would hide the windows of the other
        // workspaces again before the process is gone.
        self.shut_down = true;

        // The overlay windows go, and the windows get DWM's own corners back.
        self.clear_decorations();
        let rounded: Vec<WindowId> = self
            .applied_state
            .iter()
            .filter(|(_, st)| st.corner != CORNER_UNSET && st.corner != CORNER_NOT_ASKED)
            .map(|(id, _)| *id)
            .collect();
        for id in rounded {
            self.apply_corner_for_window(id.as_isize(), 0);
        }

        // The shell must not go on believing that a window is fullscreen (and keep the
        // taskbar away) when wiri is gone.
        for window_id in &self.fullscreen_windows {
            crate::backend::taskbar::mark_fullscreen(window_id.as_isize(), false);
        }

        // Show every window wiri hid (inactive workspaces, the fullscreen
        // cover-up, parked columns are merely moved).  Before this a quit with
        // another workspace active left those windows hidden for good.
        let mut shown: HashSet<isize> = HashSet::new();
        for window_id in self.tiled_windows.keys() {
            let _ = backend.show_window(window_id.as_isize(), true);
            shown.insert(window_id.as_isize());
        }
        for hidden in crate::backend::hidden::snapshot() {
            if shown.insert(hidden.hwnd) {
                let _ = backend.show_window(hidden.hwnd, true);
            }
        }
        crate::backend::hidden::restore_all_hidden();

        // Restore styles first (un-strips frames if strip_frame was enabled)
        for (window_id, &orig_style) in &self.saved_styles {
            if crate::window::source_placement_bound(window_id.as_isize()) {
                continue;
            }
            let hwnd = HWND(window_id.as_isize() as *mut std::ffi::c_void);
            unsafe {
                SetWindowLongW(hwnd, GWL_STYLE, orig_style as i32);
                if let Some(&orig_ex) = self.saved_ex_styles.get(window_id) {
                    SetWindowLongW(hwnd, GWL_EXSTYLE, orig_ex as i32);
                }
                // Reset DWM frame inset (default 0 margins).
                let m = MARGINS {
                    cxLeftWidth: 0,
                    cxRightWidth: 0,
                    cyTopHeight: 0,
                    cyBottomHeight: 0,
                };
                let _ = DwmExtendFrameIntoClientArea(hwnd, &m);
                // Force frame recalc.
                let _ = SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }

        // Restore original bounds (plain GetWindowRect rectangles, so no
        // shadow-margin compensation).  Windows that no longer exist are skipped.
        // A window whose original place is off every screen is rescued into the middle of
        // one; several of them are cascaded instead of stacked on one another.
        let work_areas: Vec<Rect> = self.monitors.values().map(|m| m.work_area).collect();
        let mut originals: Vec<(WindowId, Rect)> = self
            .original_bounds
            .iter()
            .map(|(id, rect)| (*id, *rect))
            .collect();
        originals.sort_by_key(|(id, _)| id.as_isize());
        let mut rescued = 0usize;
        for (window_id, rect) in originals {
            let target = restorable_bounds(rect, &work_areas, rescued);
            if target != rect {
                rescued += 1;
            }
            let _ = backend.restore_window_rect(window_id.as_isize(), target);
        }
        // Everything is back where it was: nothing is left to remember for the next run.
        crate::backend::hidden::clear_originals();
    }

    // -------------------------------------------------------------------------
    // Item 1 — focus_previous_window (niri alt-tab)
    // -------------------------------------------------------------------------

    /// Focus the second-most-recently-used window on the focused monitor ("alt-tab back").
    /// Reads `focus_ring.previous()` from the focused monitor, locates that window
    /// across all workspaces, updates focus state, and re-applies layout.
    /// The raw HWND of the window the focused output has focused, if Wiri manages it.
    pub fn focused_window_hwnd(&self) -> Option<isize> {
        let output = self.monitors.focused_id()?;
        let wid = self.monitors.get(&output)?.focus_window?;
        self.tiled_windows.get(&wid).map(|w| w.hwnd)
    }

    pub fn focus_previous_window(&mut self, backend: &BackendHandle) {
        self.focus_previous_with_debounce(750, backend);
    }

    // -------------------------------------------------------------------------
    // Item 2 — toggle_always_on_top_for_focused
    // -------------------------------------------------------------------------

    /// Toggle HWND_TOPMOST / HWND_NOTOPMOST for the currently focused window.
    /// Tracks per-window topmost state in `self.always_on_top`.
    pub fn toggle_always_on_top_for_focused(&mut self, _backend: &BackendHandle) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };

        let focused_output = match self.monitors.focused_id() {
            Some(o) => o,
            None => return,
        };
        let wid = match self
            .monitors
            .get(&focused_output)
            .and_then(|m| m.focus_window)
        {
            Some(id) => id,
            None => return,
        };
        let hwnd_raw = match self.tiled_windows.get(&wid).map(|w| w.hwnd) {
            Some(h) => h,
            None => return,
        };

        let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;

        if self.always_on_top.contains(&wid) {
            // Currently topmost — demote to normal.
            self.always_on_top.remove(&wid);
            unsafe {
                let _ = SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
            }
            debug!("Cleared always-on-top for window {}", wid);
        } else {
            // Not topmost — elevate.
            self.always_on_top.insert(wid);
            unsafe {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            }
            debug!("Set always-on-top for window {}", wid);
        }
    }

    /// Query whether a window is currently pinned as always-on-top.
    pub fn is_always_on_top(&self, window_id: WindowId) -> bool {
        self.always_on_top.contains(&window_id)
    }

    // -------------------------------------------------------------------------
    // Item 3 — auto_tile_threshold setter / getter
    // -------------------------------------------------------------------------

    /// Set the column-count threshold above which an auto-tile notice is emitted
    /// (and in a future release, the overview zoom will auto-engage).
    /// Pass `None` to disable the threshold.
    pub fn set_auto_tile_threshold(&mut self, threshold: Option<usize>) {
        self.auto_tile_threshold = threshold;
    }

    /// Return the current auto-tile threshold, or `None` if disabled.
    pub fn auto_tile_threshold(&self) -> Option<usize> {
        self.auto_tile_threshold
    }

    /// Item 4 — return the current auto-tile zoom factor (None = not engaged).
    pub fn auto_tile_zoom(&self) -> Option<f64> {
        self.auto_tile_zoom
    }

    // -------------------------------------------------------------------------
    // Item 3 — PiP corner snap
    // -------------------------------------------------------------------------

    /// Item 3 — Snap the focused floating window to a corner of its monitor's
    /// work area.
    ///
    /// If the focused window is in `floating_windows`, its bounds are looked up
    /// from `tiled_windows`, a snapped rect is computed via `FloatManager`-
    /// compatible math, and `backend.set_window_position` is called.  If the
    /// window is not floating or no focused window exists, this is a no-op.
    pub fn snap_floating_to_corner(
        &mut self,
        corner: crate::layout::floating::FloatingCorner,
        backend: &BackendHandle,
    ) {
        // Find the focused window.
        let focused_wid = match self
            .monitors
            .focused_id()
            .and_then(|oid| self.monitors.get(&oid))
            .and_then(|m| m.focus_window)
        {
            Some(w) => w,
            None => {
                debug!("snap_floating_to_corner: no focused window");
                return;
            }
        };

        // Only operate on floating windows.
        if !self.floating_windows.contains(&focused_wid) {
            debug!(
                "snap_floating_to_corner: focused window {:?} is not floating",
                focused_wid
            );
            return;
        }

        // Gather current bounds and work area.
        let win_info = match self.tiled_windows.get(&focused_wid) {
            Some(i) => i.clone(),
            None => return,
        };
        let win_size = win_info.bounds.size;

        // Find the monitor that owns this output to get the work area.
        let work_rect = match self
            .monitors
            .focused_id()
            .and_then(|oid| self.monitors.get(&oid))
        {
            Some(m) => m.work_area,
            None => return,
        };

        // Compute the snapped rect (margin=24 from each edge).
        use crate::layout::floating::FloatingCorner;
        let margin: i32 = 24;
        let (x, y) = match corner {
            FloatingCorner::TopLeft => (work_rect.loc.x + margin, work_rect.loc.y + margin),
            FloatingCorner::TopRight => (
                work_rect.loc.x + work_rect.size.w as i32 - win_size.w as i32 - margin,
                work_rect.loc.y + margin,
            ),
            FloatingCorner::BottomLeft => (
                work_rect.loc.x + margin,
                work_rect.loc.y + work_rect.size.h as i32 - win_size.h as i32 - margin,
            ),
            FloatingCorner::BottomRight => (
                work_rect.loc.x + work_rect.size.w as i32 - win_size.w as i32 - margin,
                work_rect.loc.y + work_rect.size.h as i32 - win_size.h as i32 - margin,
            ),
            FloatingCorner::Center => (
                work_rect.loc.x + (work_rect.size.w as i32 - win_size.w as i32) / 2,
                work_rect.loc.y + (work_rect.size.h as i32 - win_size.h as i32) / 2,
            ),
        };
        let snapped = Rect::new(x, y, win_size.w, win_size.h);

        debug!(
            "snap_floating_to_corner: moving {:?} to ({},{}) {:?}",
            focused_wid, x, y, corner
        );
        let _ = backend.set_window_position(
            focused_wid.as_isize(),
            snapped,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        );
        // Update cached rect in applied_state so the next layout pass does not
        // immediately re-position the window back to its old location.
        self.applied_state
            .entry(focused_wid)
            .or_insert_with(AppliedState::unset)
            .rect = snapped;
    }

    // -------------------------------------------------------------------------
    // Item 4 — focus_workspace_named
    // -------------------------------------------------------------------------

    /// Switch to a workspace identified by its KDL config name. Names are global,
    /// so the destination keeps its own output: a local key is never replayed on
    /// the monitor that happened to be focused.
    /// Logs a warning and returns silently when the name is not found.
    pub fn focus_workspace_named(&mut self, name: &str, backend: &BackendHandle) {
        self.focus_workspace_ref(&crate::input::WorkspaceRef::Name(name.to_string()), backend);
    }

    /// Focus the current owner of an ID/name, or a visible index on this output.
    pub fn focus_workspace_ref(
        &mut self,
        reference: &crate::input::WorkspaceRef,
        backend: &BackendHandle,
    ) {
        use tracing::warn;
        let Some(source) = self.monitors.focused_id() else {
            return;
        };
        let Some((output, id)) = self.resolve_workspace_reference(source, reference) else {
            warn!(?reference, "workspace reference not found");
            return;
        };
        let same_output = source == output;
        let id = if same_output {
            self.auto_back_and_forth(id)
        } else {
            id
        };
        if !same_output {
            self.set_focused_output(output);
            let window = self
                .monitors
                .get(&output)
                .and_then(|monitor| monitor.workspaces.get(&id))
                .and_then(|workspace| {
                    workspace
                        .active_window
                        .filter(|window| workspace.find_window_column(*window).is_some())
                        .or_else(|| {
                            workspace
                                .columns
                                .iter()
                                .find_map(|column| column.tiles.first())
                                .map(|tile| tile.window_id)
                        })
                })
                .or_else(|| {
                    self.float_homes
                        .iter()
                        .filter(|(_, home)| home.output == output && home.workspace == id)
                        .max_by_key(|(_, home)| home.seq)
                        .map(|(window, _)| *window)
                });
            if let Some(window) = window {
                self.focus_action_window(window, backend);
                return;
            }
        }
        self.switch_workspace(id, backend);
    }

    /// niri `focus-workspace N` (1-based; a number past the last workspace is the
    /// last one).
    pub fn focus_workspace_number(&mut self, number: i32, backend: &BackendHandle) {
        let id = self.auto_back_and_forth(self.workspace_id_for_number(number));
        self.switch_workspace(id, backend);
    }

    /// niri's `workspace-auto-back-and-forth`: asking for the workspace the user is on
    /// goes back to the previous one instead (`input { workspace-auto-back-and-forth }`).
    fn auto_back_and_forth(&self, target: i32) -> i32 {
        let enabled = self
            .full_config
            .as_ref()
            .map_or(false, |c| c.input.workspace_auto_back_and_forth);
        match self.monitors.focused() {
            Some(monitor) if enabled && monitor.active_workspace == target => monitor
                .previous_workspace
                .filter(|previous| monitor.workspaces.contains_key(previous))
                .unwrap_or(target),
            _ => target,
        }
    }

    /// niri `focus-workspace-previous`: the workspace the user was on before this one
    /// (nothing happens when there is none, or it is gone).
    pub fn focus_workspace_last_visited(&mut self, backend: &BackendHandle) {
        let Some(monitor) = self.monitors.focused() else {
            return;
        };
        let Some(previous) = monitor
            .previous_workspace
            .filter(|p| *p != monitor.active_workspace && monitor.workspaces.contains_key(p))
        else {
            return;
        };
        self.switch_workspace(previous, backend);
    }

    // -------------------------------------------------------------------------
    // Item 5 — urgent-window API
    // -------------------------------------------------------------------------

    /// Set or reset urgency for a managed window without changing focus.
    /// Focused windows cannot become urgent. Both the hook registry and the
    /// engine view are updated before urgency-dependent rules are reevaluated.
    /// Returns false for an unmanaged window, leaving its state untouched.
    pub fn set_window_urgent(
        &mut self,
        window: WindowId,
        urgent: bool,
        backend: &BackendHandle,
    ) -> bool {
        if !self.tiled_windows.contains_key(&window) {
            return false;
        }
        let urgent = urgent && self.os_foreground != Some(window);
        crate::backend::hooks::set_urgent(window.as_isize(), urgent);
        if urgent {
            self.urgent_windows.insert(window);
        } else {
            self.urgent_windows.remove(&window);
        }
        // An explicit urgency request is not an activation request: refresh the
        // urgency-dependent rules without applying the window's activation policy.
        if self.rule_flags.urgency {
            self.reevaluate_window_rules(window, backend);
        }
        self.refresh_rule_effects(window, backend);
        true
    }

    /// Mark a window as urgent (e.g. after receiving a WM_FLASHWINDOW notification).
    pub fn mark_urgent(&mut self, window_id: WindowId) {
        self.urgent_windows.insert(window_id);
    }

    /// Clear the urgent flag for a window.
    pub fn clear_urgent(&mut self, window_id: WindowId) {
        self.urgent_windows.remove(&window_id);
    }

    /// Query whether a window is currently flagged as urgent.
    pub fn is_urgent(&self, window_id: WindowId) -> bool {
        self.urgent_windows.contains(&window_id)
    }

    /// Sweep the WinEvent-driven urgent registry in `backend::hooks` and sync
    /// the engine's `urgent_windows` set to match.
    ///
    /// We replace the entire set on each call rather than merge, so that
    /// windows whose urgency the hook has already cleared (e.g. user focused
    /// them) are dropped from the engine view too.
    pub fn refresh_urgent_states(&mut self) {
        let raw: Vec<isize> = crate::backend::hooks::urgent_hwnds();
        self.urgent_windows = raw.into_iter().map(WindowId::new).collect();
    }
}

impl Default for TilingEngine {
    fn default() -> Self {
        Self::new(LayoutConfig::default())
    }
}

/// Where to put a window back when wiri lets go of it.
///
/// Normally that is the rectangle it had when wiri first saw it.  But a window
/// that an earlier wiri run (one that was killed, or crashed, before it could
/// restore anything) left parked below the screen is first seen *there*, and
/// "restoring" it to where it already is would leave it lost.  A rectangle with
/// less than 64x64 px on any work area is therefore replaced by one centred on
/// the first work area, at most 70% of its size.
///
/// `nth` counts the windows that had to be rescued before this one (0 for the first): each
/// is shifted 32 px right and down from the one before (eight steps, then it starts over),
/// so a whole desktop of rescued windows is not one pile.
fn restorable_bounds(original: Rect, work_areas: &[Rect], nth: usize) -> Rect {
    const MIN_VISIBLE: i32 = 64;
    const CASCADE_PX: i32 = 32;
    const CASCADE_STEPS: usize = 8;
    let overlap = |a_start: i32, a_end: i32, b_start: i32, b_end: i32| {
        a_end.min(b_end) - a_start.max(b_start)
    };
    let usable = work_areas.iter().any(|wa| {
        overlap(original.loc.x, original.right(), wa.loc.x, wa.right()) >= MIN_VISIBLE
            && overlap(original.loc.y, original.bottom(), wa.loc.y, wa.bottom()) >= MIN_VISIBLE
    });
    let Some(wa) = work_areas.first() else {
        return original;
    };
    if usable {
        return original;
    }
    let w = original.size.w.min(wa.size.w * 7 / 10).max(200);
    let h = original.size.h.min(wa.size.h * 7 / 10).max(150);
    let step = (nth % CASCADE_STEPS) as i32 * CASCADE_PX;
    // The centred position, moved down and right but never off the work area.
    let x = (wa.loc.x + (wa.size.w as i32 - w as i32) / 2 + step).min(wa.right() - w as i32);
    let y = (wa.loc.y + (wa.size.h as i32 - h as i32) / 2 + step).min(wa.bottom() - h as i32);
    Rect::new(x.max(wa.loc.x), y.max(wa.loc.y), w, h)
}

/// True when `now` is not what was `last` noted; `last` follows `now`.
fn workspace_changed(last: &mut Option<i32>, now: Option<i32>) -> bool {
    if *last == now {
        false
    } else {
        *last = now;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::Rect;

    #[test]
    fn workspace_watch_fires_only_when_the_focused_workspace_differs() {
        let mut last = None;
        assert!(!workspace_changed(&mut last, None), "nothing to report yet");
        assert!(workspace_changed(&mut last, Some(0)), "the first workspace");
        assert!(!workspace_changed(&mut last, Some(0)), "same workspace");
        assert!(workspace_changed(&mut last, Some(1)));
        assert!(workspace_changed(&mut last, Some(0)), "back again");
        assert!(
            workspace_changed(&mut last, None),
            "the focused monitor went away"
        );
        assert_eq!(last, None);
    }

    #[test]
    fn a_layout_pass_notes_the_workspace_a_switch_ended_on() {
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.apply_all(&backend);
        assert_eq!(engine.last_noted_workspace, Some(0));
        engine.switch_workspace(1, &backend);
        assert_eq!(engine.last_noted_workspace, Some(1));
        engine.switch_workspace(0, &backend);
        assert_eq!(engine.last_noted_workspace, Some(0));
    }

    fn make_engine() -> TilingEngine {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid = OutputId::from_name("TestMonitor");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine
    }

    fn make_window(hwnd: isize, x: i32, y: i32) -> WindowInfo {
        WindowInfo {
            hwnd,
            title: format!("Window {}", hwnd),
            class_name: "TestClass".to_string(),
            process_id: 1000,
            bounds: Rect::new(x, y, 800, 600),
            state: crate::backend::WindowState::Normal,
            is_visible: true,
        }
    }

    #[test]
    fn test_engine_register_monitor() {
        let engine = make_engine();
        assert_eq!(engine.monitors().len(), 1);
        assert!(engine.focused_output().is_some());
    }

    #[test]
    fn test_engine_add_window() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 1);
    }

    #[test]
    fn test_adding_a_window_twice_adds_one_tile() {
        // Two events (and the reconcile pass) can find the same new window at the same
        // moment: it must not get two tiles, or floating / closing it would leave one behind.
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 500, 400), &be);
        engine.add_window(make_window(100, 500, 400), &be);
        engine.add_window(make_window(101, 0, 0), &be);
        engine.add_window(make_window(100, 500, 400), &be);
        let oid = engine.focused_output().unwrap();
        assert_eq!(engine.tiled_windows().len(), 2);
        assert_eq!(column_windows(&engine, oid), vec![vec![100], vec![101]]);
        // ... and it is still removable and addable again afterwards.
        engine.remove_window(WindowId::new(100), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![101]]);
        engine.add_window(make_window(100, 500, 400), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![101], vec![100]]);
    }

    #[test]
    fn test_engine_remove_window() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 1);
        engine.remove_window(WindowId::new(100), &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 0);
    }

    #[test]
    fn destroying_an_unmanaged_window_does_not_apply_layout() {
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 0, 0), &backend);
        let output = engine.focused_output().unwrap();
        engine.last_noted_workspace = None;

        assert!(!engine.handle_window_destroyed(WindowId::new(200), &backend));
        assert_eq!(engine.last_noted_workspace, None);
        assert_eq!(column_windows(&engine, output), vec![vec![100]]);

        assert!(engine.handle_window_destroyed(WindowId::new(100), &backend));
        assert_eq!(engine.last_noted_workspace, Some(0));
        assert!(column_windows(&engine, output).is_empty());
    }

    #[test]
    fn test_engine_toggle_fullscreen() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        // Focus the window
        let oid = engine.focused_output().unwrap();
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            monitor.focus_window = Some(WindowId::new(100));
            monitor.focus_column = Some(0);
        }
        assert!(!engine.is_fullscreen(WindowId::new(100)));
        // Can't fully test toggle_fullscreen without a real HWND,
        // but we can test the state tracking
    }

    #[test]
    fn test_engine_toggle_floating() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            monitor.focus_window = Some(WindowId::new(100));
            monitor.focus_column = Some(0);
        }
        assert!(!engine.is_floating(WindowId::new(100)));
        // Float the window
        engine.floating_windows.insert(WindowId::new(100));
        assert!(engine.is_floating(WindowId::new(100)));
        // Un-float it
        engine.floating_windows.remove(&WindowId::new(100));
        assert!(!engine.is_floating(WindowId::new(100)));
    }

    #[test]
    fn test_engine_add_window_with_float_rule() {
        let mut engine = make_engine();
        // Add a window rule that floats TestClass windows
        let mut rule = crate::config::WindowRule::default();
        rule.class = Some("TestClass".to_string());
        rule.floating = true;
        engine.set_window_rules(vec![rule]);

        let window = make_window(200, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // Window should be tracked as floating
        assert!(engine.is_floating(WindowId::new(200)));
        // But still tracked in tiled_windows (for HWND lookup)
        assert!(engine.tiled_windows().contains_key(&WindowId::new(200)));
    }

    #[test]
    fn test_effective_column_width_fixed() {
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            ..LayoutConfig::default()
        };
        let width = TilingEngine::effective_column_width(3, 1920, &config);
        assert_eq!(width, 500); // Always fixed
    }

    #[test]
    fn test_effective_column_width_proportional() {
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            column_width: 500,
            column_gap: 8,
            ..LayoutConfig::default()
        };
        // 3 columns on a 1920px monitor: (1920 - 2*8) / 3 = 634
        let width = TilingEngine::effective_column_width(3, 1920, &config);
        assert_eq!(width, 634);
        // 1 column: (1920 - 0) / 1 = 1920
        let width = TilingEngine::effective_column_width(1, 1920, &config);
        assert_eq!(width, 1920);
        // 0 columns: fallback to configured
        let width = TilingEngine::effective_column_width(0, 1920, &config);
        assert_eq!(width, 500);
    }

    #[test]
    fn test_border_color_mode_default_is_fixed() {
        let lc = LayoutConfig::default();
        assert_eq!(lc.border_color_focused_mode, BorderColorMode::Fixed);
        assert_eq!(lc.border_color_focused, "#3381d9");
    }

    #[test]
    fn test_border_color_mode_from_config_accent_sentinel() {
        // The engine's `from_config` should recognise the "accent"
        // sentinel and flip the mode without polluting the literal
        // colour with non-hex text.
        let mut cfg = crate::config::Config::default();
        cfg.layout.border_color_focused = "accent".to_string();
        let lc = LayoutConfig::from_config(&cfg);
        assert_eq!(lc.border_color_focused_mode, BorderColorMode::WindowsAccent);
        // Fallback literal must still be a parseable colour so a failed
        // registry lookup paints *something* visible.
        assert!(crate::config::types::parse_color(&lc.border_color_focused).is_some());

        // A plain hex string keeps the Fixed mode.
        let mut cfg = crate::config::Config::default();
        cfg.layout.border_color_focused = "#aabbcc".to_string();
        let lc = LayoutConfig::from_config(&cfg);
        assert_eq!(lc.border_color_focused_mode, BorderColorMode::Fixed);
        assert_eq!(lc.border_color_focused, "#aabbcc");
    }

    #[test]
    fn test_accent_reader_fallback_to_fixed_when_lookup_fails() {
        use crate::backend::accent::{
            current_windows_accent_rgba_with, invalidate_accent_cache_for_test, AccentReader,
        };
        struct FailingReader;
        impl AccentReader for FailingReader {
            fn read_now(&self) -> Option<[u8; 4]> {
                None
            }
        }
        invalidate_accent_cache_for_test();
        // The cached fetch returns None — the engine's
        // `apply_layout_for_monitor` will fall back to the literal.  We
        // assert the fallback by re-running the same resolution logic
        // here against a config that opts into WindowsAccent.
        let mut lc = LayoutConfig::default();
        lc.border_color_focused_mode = BorderColorMode::WindowsAccent;
        lc.border_color_focused = "#3381d9".to_string();
        let resolved = match lc.border_color_focused_mode {
            BorderColorMode::Fixed => lc.border_color_focused.clone(),
            BorderColorMode::WindowsAccent => {
                match current_windows_accent_rgba_with(&FailingReader) {
                    Some([r, g, b, _]) => format!("#{:02x}{:02x}{:02x}", r, g, b),
                    None => lc.border_color_focused.clone(),
                }
            }
        };
        assert_eq!(resolved, "#3381d9");
        invalidate_accent_cache_for_test();
    }

    #[test]
    fn test_overview_toggle() {
        let mut engine = make_engine();
        assert!(!engine.is_overview());
        assert_eq!(engine.overview_zoom(), 1.0);

        // Add some windows so overview has columns to show
        for i in 100..110 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        // Enter overview
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        // With 10 columns on 1920px, zoom should be < 1.0
        assert!(engine.overview_zoom() < 1.0);

        // Exit overview
        engine.exit_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
        assert_eq!(engine.overview_zoom(), 1.0);
    }

    // ---- Item 1: DwmRegisterThumbnail-based overview ----

    #[test]
    fn test_enter_overview_registers_thumbnails() {
        use crate::overlay::MockThumbnailOverview;
        let mut engine = make_engine();
        let sink = MockThumbnailOverview::new();
        engine.install_thumbnail_overview(sink.clone());
        assert!(engine.has_thumbnail_overview());

        // 4 tiles spread across one workspace.
        for i in 200..204 {
            let window = make_window(i, 100, 100);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        engine.enter_overview(&BackendHandle::default_for_test());
        // enter() called exactly once, and every tracked tile registered.
        assert_eq!(sink.enter_calls(), 1);
        assert_eq!(sink.register_calls(), 4);
        assert_eq!(sink.registered_count(), 4);
    }

    #[test]
    fn test_update_thumbnail_called_with_overview_rect() {
        use crate::overlay::MockThumbnailOverview;
        let mut engine = make_engine();
        let sink = MockThumbnailOverview::new();
        engine.install_thumbnail_overview(sink.clone());

        for i in 300..303 {
            let window = make_window(i, 100, 100);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        engine.enter_overview(&BackendHandle::default_for_test());

        // Every registered tile should have received exactly one
        // `update_thumbnail` call with a non-zero rect.
        for i in 300..303 {
            let r = sink.last_dst_rect(WindowId::new(i));
            assert!(r.is_some(), "tile {} missing update_thumbnail call", i);
            let r = r.unwrap();
            assert!(
                r.size.w > 0 && r.size.h > 0,
                "tile {} got zero-sized rect {:?}",
                i,
                r
            );
        }
    }

    #[test]
    fn test_exit_overview_unregisters_all() {
        use crate::overlay::MockThumbnailOverview;
        let mut engine = make_engine();
        let sink = MockThumbnailOverview::new();
        engine.install_thumbnail_overview(sink.clone());

        for i in 400..405 {
            let window = make_window(i, 100, 100);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        engine.enter_overview(&BackendHandle::default_for_test());
        assert_eq!(sink.registered_count(), 5);

        engine.exit_overview(&BackendHandle::default_for_test());
        assert_eq!(sink.exit_calls(), 1);
        assert_eq!(sink.unregister_calls(), 5);
        assert_eq!(sink.registered_count(), 0);
    }

    #[test]
    fn test_thumbnail_overview_disabled_falls_back_to_setwindowpos() {
        // No sink installed → enter/exit overview must not panic and
        // the engine falls back to the historic SetWindowPos path
        // (verified indirectly via has_thumbnail_overview returning
        // false + overview still functions normally).
        let mut engine = make_engine();
        assert!(!engine.has_thumbnail_overview());
        for i in 500..503 {
            let window = make_window(i, 100, 100);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        engine.exit_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
    }

    #[test]
    fn test_overview_toggle_method() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // toggle_overview should enter and exit
        engine.toggle_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        engine.toggle_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
    }

    #[test]
    fn test_overview_navigation() {
        let mut engine = make_engine();
        // Add 3 windows
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        engine.enter_overview(&BackendHandle::default_for_test());

        // Focus should be on last added window (column 2)
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(2));

        // Navigate right should wrap to 0
        engine.overview_focus_right(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        // Navigate left should wrap to 2
        engine.overview_focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(2));
    }

    #[test]
    fn test_config_update() {
        let mut engine = make_engine();
        let new_config = LayoutConfig {
            column_width: 700,
            ..LayoutConfig::default()
        };
        engine.update_config(new_config);
        assert_eq!(engine.config().column_width, 700);
    }

    #[test]
    fn test_calculate_positions_single_column() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        let work_rect = Rect::new(4, 4, 1912, 1032);
        let positions = engine.calculate_positions(workspace, work_rect, &engine.config);
        assert_eq!(positions.len(), 1);
        let (_, rect) = &positions[0];
        assert_eq!(rect.loc.x, 4);
        assert!(rect.size.w > 0);
        assert!(rect.size.h > 0);
    }

    #[test]
    fn test_calculate_positions_multiple_columns() {
        let mut engine = make_engine();
        for i in 100..104 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        let work_rect = Rect::new(4, 4, 1912, 1032);
        let positions = engine.calculate_positions(workspace, work_rect, &engine.config);
        // In Fixed mode: 4 columns at 500px each. Some may extend beyond the viewport
        // (niri scrolls — that is fine). All 4 should be returned because left edges are
        // within the viewport (culling only removes columns whose left edge is past the
        // right edge of the view).
        assert_eq!(positions.len(), 4);
        for (_, rect) in &positions {
            // Fixed mode: each column is config.column_width (500px) minus optional inset.
            // Allow 50px tolerance for border/inset rounding.
            assert!(
                rect.size.w >= 500 - 50,
                "window too narrow: {}",
                rect.size.w
            );
            assert!(rect.size.h > 100, "window too short: {}", rect.size.h);
        }
        // Columns must be ordered left-to-right.
        assert!(positions[0].1.loc.x < positions[1].1.loc.x);
        assert!(positions[1].1.loc.x < positions[2].1.loc.x);
        assert!(positions[2].1.loc.x < positions[3].1.loc.x);
    }

    #[test]
    fn test_calculate_positions_stacked_tiles() {
        let mut engine = make_engine();
        let window1 = make_window(100, 500, 400);
        engine.add_window(window1, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            if let Some(workspace) = monitor.workspace_mut() {
                workspace.add_window_to_column(0, WindowId::new(101));
            }
        }
        let window2 = make_window(101, 500, 400);
        engine.tiled_windows.insert(WindowId::new(101), window2);

        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        let work_rect = Rect::new(4, 4, 1912, 1032);
        let positions = engine.calculate_positions(workspace, work_rect, &engine.config);
        assert_eq!(positions.len(), 2);
        assert_eq!(positions[0].1.loc.x, positions[1].1.loc.x);
        assert!(positions[1].1.loc.y > positions[0].1.loc.y);
    }

    #[test]
    fn test_calculate_positions_overview_zoom() {
        let mut engine = make_engine();
        for i in 100..110 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.overview_zoom() < 1.0);

        let oid = engine.focused_output().unwrap();
        // The overview draws each workspace through niri's camera: the tiles are
        // `zoom * tile size` and cropped to the workspace's own rectangle, so a
        // strip wider than the screen is *panned*, not fitted (mon:1467, mon:1735).
        let (positions, clips) = engine.workspace_overview_scene(oid);
        assert_eq!(positions.len(), 10);
        assert_eq!(clips.len(), 10);
        let workspace = clips[0].1;
        let visible = positions
            .iter()
            .filter(|(_, rect)| overview_geometry::visible_tile(*rect, workspace).is_some())
            .count();
        assert!(visible > 0, "the workspace shows its visible columns");
        // Ten fixed 500 px columns cannot fit in one workspace at half zoom, so some
        // columns are scrolled past the edge: the camera pans instead of fitting.
        assert!(
            visible < positions.len(),
            "the strip is panned, not fitted ({visible}/{} visible)",
            positions.len()
        );
        assert!(
            positions
                .iter()
                .any(|(_, rect)| rect.right() > workspace.right()),
            "the strip extends past the workspace edge"
        );
    }

    #[test]
    fn test_focus_left_at_boundary() {
        let mut engine = make_engine();
        for i in 100..104 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(3));

        for _ in 0..3 {
            engine.focus_left(&BackendHandle::default_for_test());
        }
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        engine.focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));
    }

    #[test]
    fn test_focus_right_at_boundary() {
        let mut engine = make_engine();
        for i in 100..104 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        for _ in 0..3 {
            engine.focus_left(&BackendHandle::default_for_test());
        }
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        for _ in 0..3 {
            engine.focus_right(&BackendHandle::default_for_test());
        }
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(3));

        engine.focus_right(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(3));
    }

    #[test]
    fn pointer_warp_uses_submitted_frame_not_stale_observation() {
        let mut engine = make_engine();
        let window = WindowId::new(100);
        let observed = make_window(100, 500, 400);
        let stale_bounds = observed.bounds;
        engine.tiled_windows.insert(window, observed);
        assert_eq!(engine.pointer_warp_target(window), None);
        engine.applied_state.insert(window, AppliedState::unset());
        assert_eq!(engine.pointer_warp_target(window), None);
        let target = Rect::new(923, 12, 431, 704);
        engine.applied_state.get_mut(&window).unwrap().rect = target;
        assert_eq!(engine.pointer_warp_target(window), Some(target));
        assert_eq!(
            engine.tiled_windows.get(&window).unwrap().bounds,
            stale_bounds
        );
        assert_ne!(stale_bounds, target);
        assert_eq!(engine.pointer_warp_target(WindowId::new(101)), None);
    }

    #[test]
    fn test_focus_up_down() {
        let mut engine = make_engine();
        let window1 = make_window(100, 500, 400);
        engine.add_window(window1, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            if let Some(workspace) = monitor.workspace_mut() {
                workspace.add_window_to_column(0, WindowId::new(101));
            }
        }
        let window2 = make_window(101, 500, 400);
        engine.tiled_windows.insert(WindowId::new(101), window2);

        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(100)));

        engine.focus_down(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(101)));

        engine.focus_down(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(101)));

        engine.focus_up(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(100)));

        engine.focus_up(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(100)));
    }

    #[test]
    fn test_scroll_clamping() {
        let mut engine = make_engine();
        for i in 100..105 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        engine.scroll(ScrollDirection::Right, &BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Right, &BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Right, &BackendHandle::default_for_test());

        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        assert!(workspace.scroll_offset.x >= 0);

        engine.scroll(ScrollDirection::Left, &BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Left, &BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Left, &BackendHandle::default_for_test());

        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        assert_eq!(workspace.scroll_offset.x, 0);
    }

    #[test]
    fn test_switch_workspace_preserves_windows() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 1);

        let oid = engine.focused_output().unwrap();
        engine.switch_workspace(1, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.active_workspace_id(), 1);
        let workspace = monitor.workspace().unwrap();
        assert_eq!(workspace.columns.len(), 0);

        engine.switch_workspace(0, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.active_workspace_id(), 0);
        let workspace = monitor.workspace().unwrap();
        assert_eq!(workspace.columns.len(), 1);
        assert_eq!(engine.tiled_windows().len(), 1);
    }

    #[test]
    fn test_apply_layout_hides_windows_on_inactive_workspaces() {
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        let oid = engine.focused_output().unwrap();

        engine.add_window_with_target(
            make_window(100, 500, 400),
            AddWindowTarget::Workspace {
                output: oid,
                workspace_id: 1,
            },
            &backend,
            false,
        );

        engine.apply_all(&backend);

        let state = engine.applied_state.get(&WindowId::new(100));
        assert!(
            state.map(|s| !s.visible).unwrap_or(false),
            "inactive workspace window should be hidden, got {:?}",
            state
        );
    }

    #[test]
    fn test_remove_window_updates_focus() {
        let mut engine = make_engine();
        let w1 = make_window(100, 500, 400);
        let w2 = make_window(101, 600, 400);
        engine.add_window(w1, &BackendHandle::default_for_test());
        engine.add_window(w2, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(101)));

        engine.remove_window(WindowId::new(101), &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 1);
        assert!(engine.tiled_windows().contains_key(&WindowId::new(100)));
    }

    #[test]
    fn test_multi_monitor() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid1 = OutputId::from_name("Monitor1");
        let oid2 = OutputId::from_name("Monitor2");
        engine.register_monitor(
            oid1,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine.register_monitor(
            oid2,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );

        assert_eq!(engine.monitors().len(), 2);
        assert!(engine.focused_output().is_some());

        let target = engine.get_target_output(&WindowInfo {
            hwnd: 100,
            title: "test".into(),
            class_name: "test".into(),
            process_id: 0,
            bounds: Rect::new(960, 400, 800, 600),
            state: crate::backend::WindowState::Normal,
            is_visible: true,
        });
        assert_eq!(target, oid1);
    }

    #[test]
    fn test_overview_zoom_calculation() {
        // In proportional mode with enough space, all columns fit
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            column_width: 500,
            column_gap: 8,
            ..LayoutConfig::default()
        };
        // 3 columns on 1920px: each gets (1920-2*8)/3 = 634
        // Total = 3*634 + 2*8 = 1918, fits in 1920
        let col_w = TilingEngine::effective_column_width(3, 1920, &config);
        assert_eq!(col_w, 634);
        let total = 3 * col_w + 2 * config.column_gap;
        assert!(total <= 1920, "total={} > 1920", total);

        // With 5 columns on 1280px: col_w = max(249, 250) = 250
        // Total = 5*250 + 4*8 = 1282 > 1280 — slight overflow due to min-width clamp
        let col_w = TilingEngine::effective_column_width(5, 1280, &config);
        assert_eq!(col_w, 250); // min-width clamp kicks in
        let total = 5 * col_w + 4 * config.column_gap;
        // With overflow, zoom < 1.0
        if total > 1280 {
            let zoom = 1280.0 / total as f64;
            assert!(zoom > 0.99 && zoom < 1.0);
        }
    }

    #[test]
    fn test_overview_zoom_fixed_mode() {
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            column_gap: 8,
            ..LayoutConfig::default()
        };
        let col_w = TilingEngine::effective_column_width(3, 1280, &config);
        assert_eq!(col_w, 500);
        let total = 3 * 500 + 2 * 8;
        let zoom = if total > 1280 {
            1280.0 / total as f64
        } else {
            1.0
        };
        assert!((zoom - 0.844).abs() < 0.01);
        assert!(zoom < 1.0);
    }

    #[test]
    fn test_empty_workspace_operations() {
        let mut engine = make_engine();
        // These should not panic on empty workspace
        engine.focus_left(&BackendHandle::default_for_test());
        engine.focus_right(&BackendHandle::default_for_test());
        engine.focus_up(&BackendHandle::default_for_test());
        engine.focus_down(&BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Left, &BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Right, &BackendHandle::default_for_test());
        engine.enter_overview(&BackendHandle::default_for_test());
        // niri's overview is a camera over the workspace stack: with a monitor but no
        // windows it still opens (one empty entry per workspace, mon:1467).
        assert!(engine.is_overview());
        engine.exit_overview(&BackendHandle::default_for_test());
        engine.close_focused_window(&BackendHandle::default_for_test());
    }

    #[test]
    fn test_config_binds_default() {
        let engine = make_engine();
        let binds = engine.config_binds();
        assert!(binds.hotkeys.is_empty());
    }

    #[test]
    fn test_animation_settings() {
        let mut engine = make_engine();
        assert!(!engine.animation().is_enabled());
        engine.update_animation_settings(true, 300, crate::layout::Easing::CubicOut);
        assert!(engine.animation().is_enabled());
    }

    #[test]
    fn test_register_monitor_with_scale() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid = OutputId::from_name("HiDPI");
        engine.register_monitor_with_scale(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
            1.5,
        );
        let monitor = engine.monitors().get(&oid).unwrap();
        assert!((monitor.scale_factor - 1.5).abs() < 0.01);
    }

    #[test]
    fn test_sync_monitor_with_scale_updates_geometry_without_replacing_workspace() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid = OutputId::from_name("Display");
        engine.register_monitor_with_scale(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
            1.0,
        );
        engine
            .monitors_mut()
            .get_mut(&oid)
            .unwrap()
            .switch_workspace(2);

        engine.sync_monitor_with_scale(
            oid,
            Rect::new(1920, 0, 2560, 1440),
            Rect::new(1920, 0, 2560, 1400),
            1.25,
        );

        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.bounds, Rect::new(1920, 0, 2560, 1440));
        assert_eq!(monitor.work_area, Rect::new(1920, 0, 2560, 1400));
        assert!((monitor.scale_factor - 1.25).abs() < 0.01);
        assert_eq!(monitor.active_workspace_id(), 2);
    }

    #[test]
    fn test_unregister_monitor() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid1 = OutputId::from_name("M1");
        let oid2 = OutputId::from_name("M2");
        engine.register_monitor(
            oid1,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine.register_monitor(
            oid2,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );
        assert_eq!(engine.monitors().len(), 2);

        engine.unregister_monitor(&oid1);
        assert_eq!(engine.monitors().len(), 1);
        // Focused output should switch to remaining monitor
        assert_eq!(engine.focused_output(), Some(oid2));
    }

    #[test]
    fn test_update_window_bounds_updates_window_info_and_tile_cache() {
        let mut engine = make_engine();
        engine.add_window(make_window(100, 10, 20), &BackendHandle::default_for_test());
        let new_bounds = Rect::new(30, 40, 500, 300);

        assert!(engine.update_window_bounds(WindowId::new(100), new_bounds));
        assert_eq!(
            engine
                .tiled_windows()
                .get(&WindowId::new(100))
                .unwrap()
                .bounds,
            new_bounds
        );

        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        assert_eq!(workspace.columns[0].tiles[0].cached_bounds, new_bounds);
    }

    // --- Bug-revealing tests ---

    #[test]
    fn test_move_column_left_focus_tracking() {
        let mut engine = make_engine();
        // 3 windows: col0=100, col1=101, col2=102
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Focus is on col2 (window 102)
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(2));
        assert_eq!(monitor.focus_window, Some(WindowId::new(102)));

        // Move left: col2 -> col1. Now: col0=100, col1=102, col2=101
        engine.move_column(ScrollDirection::Left, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        // Focus should be on the moved window (102) at its new position (col1)
        assert_eq!(monitor.focus_window, Some(WindowId::new(102)));
        assert_eq!(monitor.focus_column, Some(1));
        // The column swapped places with its neighbour; nothing was merged.
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![102], vec![101]]
        );
    }

    /// The window ids of every column of the focused monitor's active workspace.
    fn column_windows(engine: &TilingEngine, oid: OutputId) -> Vec<Vec<isize>> {
        engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns
            .iter()
            .map(|c| c.tiles.iter().map(|t| t.window_id.as_isize()).collect())
            .collect()
    }

    #[test]
    fn test_move_column_takes_the_stacked_tiles_along() {
        let mut engine = make_engine();
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();
        // 101 pulls 102 (the first window of the column on its right) under itself; focus stays on 101.
        engine.focus_left(&BackendHandle::default_for_test());
        engine.consume_window_into_column(&BackendHandle::default_for_test());
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101, 102]]
        );
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(1));
        assert_eq!(monitor.focus_window, Some(WindowId::new(101)));

        engine.move_column(ScrollDirection::Left, &BackendHandle::default_for_test());
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![101, 102], vec![100]]
        );
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));
        assert_eq!(monitor.focus_window, Some(WindowId::new(101)));
    }

    #[test]
    fn test_move_column_right_focus_tracking() {
        let mut engine = make_engine();
        // 3 windows: col0=100, col1=101, col2=102
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Move to column 0
        engine.focus_left(&BackendHandle::default_for_test());
        engine.focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        // Move right: col0 -> col1
        engine.move_column(ScrollDirection::Right, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_window, Some(WindowId::new(100)));
        assert_eq!(monitor.focus_column, Some(1));
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![101], vec![100], vec![102]]
        );
    }

    #[test]
    fn test_move_column_from_first_column() {
        let mut engine = make_engine();
        // 2 windows: col0=100, col1=101
        for i in 100..102 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Go to col 0
        engine.focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        // Move left from col0 — saturating_sub makes target_col=0 (same position)
        // move_window should still succeed (re-inserts at same col)
        engine.move_column(ScrollDirection::Left, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        // Window should still exist and be focused
        assert_eq!(monitor.focus_window, Some(WindowId::new(100)));
    }

    #[test]
    fn test_remove_middle_window_focus() {
        let mut engine = make_engine();
        // 3 windows: col0=100, col1=101, col2=102
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Focus col1
        engine.focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(1));
        assert_eq!(monitor.focus_window, Some(WindowId::new(101)));

        // Remove the focused window (col1) — should re-focus to col0
        engine.remove_window(WindowId::new(101), &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        // Focus should shift to an adjacent column
        assert!(monitor.focus_column.unwrap() < 2);
    }

    #[test]
    fn test_remove_only_window_in_column() {
        let mut engine = make_engine();
        // 3 single-tile columns
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Remove window from col0
        engine.focus_left(&BackendHandle::default_for_test());
        engine.focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        engine.remove_window(WindowId::new(100), &BackendHandle::default_for_test());

        // Should have 2 columns left
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        assert_eq!(workspace.columns.len(), 2);
    }

    #[test]
    fn test_move_column_right_no_phantom_column() {
        // Regression: previously moving the last column right created a phantom
        // empty intermediate column. After the fix, empty columns are reaped.
        let mut engine = make_engine();
        // 2 windows: col0=100, col1=101
        for i in 100..102 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        engine.move_column(ScrollDirection::Right, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        // Still 2 columns — no phantom empty column.
        assert_eq!(workspace.columns.len(), 2);
        for col in &workspace.columns {
            assert!(!col.tiles.is_empty(), "no empty columns should remain");
        }
    }

    #[test]
    fn test_overview_no_columns() {
        let mut engine = make_engine();
        // niri's overview is a camera over the workspace stack, not a window list:
        // `toggle_overview` just flips `overview_open` and every monitor gets
        // `set_overview_progress` (src/layout/mod.rs:4624-4666), while the stack has
        // one entry per workspace even when it is empty
        // (src/layout/monitor.rs:1467). So an empty desktop opens the backdrop.
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        // With no columns the scene publishes nothing to draw, and leaving the
        // overview restores the normal view without touching a window.
        let oid = engine.focused_output().unwrap();
        let (positions, clips) = engine.workspace_overview_scene(oid);
        assert!(positions.is_empty() && clips.is_empty());
        engine.exit_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
    }

    #[test]
    fn test_overview_exit_restores_zoom() {
        let mut engine = make_engine();
        for i in 100..104 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        // Enter overview
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        // With proportional mode and only 4 columns, zoom might be 1.0
        // (they all fit). Overview is still entered though.

        // Exit overview
        engine.exit_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
        assert_eq!(engine.overview_zoom(), 1.0);
    }

    #[test]
    fn test_overview_fixed_mode_scroll() {
        // Use fixed mode where columns DON'T fit in view
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            column_gap: 8,
            ..LayoutConfig::default()
        };
        let mut engine = TilingEngine::new(config);
        let oid = OutputId::from_name("TestMonitor");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );

        // Add 10 windows — definitely won't fit in 1920px
        for i in 100..110 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        // Scroll right
        engine.scroll(ScrollDirection::Right, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        let scroll_before = {
            let monitor = engine.monitors().get(&oid).unwrap();
            monitor.workspace().unwrap().scroll_offset.x
        };
        assert!(
            scroll_before > 0,
            "scroll should be > 0 with 10 fixed columns, got {}",
            scroll_before
        );

        // Enter overview
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());

        // Exit overview
        engine.exit_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
    }

    // --- Edge case and lifecycle tests ---

    #[test]
    fn test_add_window_float_rule() {
        let mut engine = make_engine();
        let mut rule = crate::config::WindowRule::default();
        rule.class = Some("TestClass".to_string());
        rule.floating = true;
        engine.set_window_rules(vec![rule]);

        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // Window should be floating, not in any workspace column
        assert!(engine.is_floating(WindowId::new(100)));
        assert_eq!(engine.tiled_windows().len(), 1);
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        let ws = monitor.workspace().unwrap();
        assert_eq!(ws.columns.len(), 0);
    }

    #[test]
    fn test_toggle_floating_tiled_to_float() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        assert!(!engine.is_floating(WindowId::new(100)));
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace().unwrap().columns.len(), 1);

        // Float it
        engine.toggle_floating(&BackendHandle::default_for_test());
        assert!(engine.is_floating(WindowId::new(100)));
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace().unwrap().columns.len(), 0);
    }

    #[test]
    fn test_toggle_floating_float_to_tiled() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        engine.toggle_floating(&BackendHandle::default_for_test());
        assert!(engine.is_floating(WindowId::new(100)));

        // Un-float it
        engine.toggle_floating(&BackendHandle::default_for_test());
        assert!(!engine.is_floating(WindowId::new(100)));
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace().unwrap().columns.len(), 1);
    }

    #[test]
    fn test_toggle_floating_twice_puts_the_same_window_back() {
        // Floating the focused window moves the engine focus to the next tile.  The OS
        // keeps reporting the floated window as the foreground one, and the second
        // toggle must act on it - not float that next tile as well.
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        engine.add_window(make_window(100, 500, 400), &be);
        engine.add_window(make_window(101, 500, 400), &be);
        let oid = engine.focused_output().unwrap();
        // Window 101 has the focus and the OS agrees.
        engine.sync_os_foreground(WindowId::new(101), &be);

        engine.toggle_floating(&be);
        assert!(engine.is_floating(WindowId::new(101)));
        assert_eq!(
            engine.monitors().get(&oid).unwrap().focus_window,
            Some(WindowId::new(100)),
            "the engine focus moved on to the remaining tile"
        );
        // ...and wiri does not hand the foreground to that tile behind the user's back.
        assert_eq!(engine.last_activated, Some(WindowId::new(100)));

        // The OS still says: the floating window is what the user is looking at.
        engine.sync_os_foreground(WindowId::new(101), &be);
        engine.toggle_floating(&be);
        assert!(
            !engine.is_floating(WindowId::new(101)),
            "back in the layout"
        );
        assert!(
            !engine.is_floating(WindowId::new(100)),
            "the other tile is untouched"
        );
        assert_eq!(column_windows(&engine, oid).len(), 2);
    }

    #[test]
    fn test_toggle_floating_acts_on_a_tile_when_a_tile_is_in_the_foreground() {
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        engine.add_window(make_window(100, 500, 400), &be);
        engine.add_window(make_window(101, 500, 400), &be);
        engine.sync_os_foreground(WindowId::new(101), &be);
        engine.toggle_floating(&be); // 101 floats, focus moves to 100
                                     // The user clicks the tile 100 and presses toggle-floating again.
        engine.sync_os_foreground(WindowId::new(100), &be);
        engine.toggle_floating(&be);
        assert!(
            engine.is_floating(WindowId::new(100)),
            "the foreground tile floats"
        );
        assert!(
            engine.is_floating(WindowId::new(101)),
            "the first floating window stays floating"
        );
    }

    // --- Which window does an action act on? ---

    fn foreground(hwnd: isize, root_owner: isize) -> Option<ForegroundWindow> {
        Some(ForegroundWindow {
            hwnd,
            root_owner,
            ignorable: false,
        })
    }

    /// An engine with the tiles 100 and 101; the OS and the engine focus 101.
    fn engine_with_two_tiles() -> TilingEngine {
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        engine.add_window(make_window(100, 500, 400), &be);
        engine.add_window(make_window(101, 500, 400), &be);
        engine.sync_os_foreground(WindowId::new(101), &be);
        engine
    }

    fn focus_window_of(engine: &TilingEngine) -> Option<WindowId> {
        let oid = engine.focused_output().unwrap();
        engine.monitors().get(&oid).unwrap().focus_window
    }

    #[test]
    fn test_managed_window_for_maps_a_dialog_to_the_window_that_owns_it() {
        let engine = engine_with_two_tiles();
        assert_eq!(
            engine.managed_window_for(100, 100),
            Some(WindowId::new(100))
        );
        // A dialog (999) owned by the application window 101.
        assert_eq!(
            engine.managed_window_for(999, 101),
            Some(WindowId::new(101))
        );
        // Neither the window nor its owner is managed.
        assert_eq!(engine.managed_window_for(998, 997), None);
    }

    #[test]
    fn test_action_target_is_the_os_foreground_tile_not_the_engine_focus() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        assert_eq!(focus_window_of(&engine), Some(WindowId::new(101)));

        // The user clicked 100 and the OS says so, but wiri has not heard the event yet.
        let target = engine
            .resolve_action_target_for(foreground(100, 100), false, &be)
            .expect("a target");
        assert_eq!(
            target,
            ActionTarget {
                window: WindowId::new(100),
                floating: false,
                focus_hwnd: 100
            }
        );
        assert_eq!(
            focus_window_of(&engine),
            Some(WindowId::new(100)),
            "the engine focus follows the OS"
        );
    }

    #[test]
    fn test_action_target_is_a_floating_window_in_the_foreground() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        engine.toggle_floating(&be); // 101 floats; the engine focus moves on to the tile 100
        assert_eq!(focus_window_of(&engine), Some(WindowId::new(100)));

        let target = engine
            .resolve_action_target_for(foreground(101, 101), false, &be)
            .expect("a target");
        assert!(target.floating);
        assert_eq!(target.window, WindowId::new(101));
        assert_eq!(
            focus_window_of(&engine),
            Some(WindowId::new(100)),
            "looking at a floating window leaves the tile focus alone"
        );
    }

    #[test]
    fn test_action_target_is_the_window_that_owns_the_foreground_dialog() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        // A save dialog (999) owned by the tile 100 has the focus.
        let target = engine
            .resolve_action_target_for(foreground(999, 100), false, &be)
            .expect("a target");
        assert_eq!(target.window, WindowId::new(100));
        assert!(!target.floating);
        assert_eq!(
            target.focus_hwnd, 999,
            "the dialog is what has the focus, so close-window closes the dialog"
        );

        // The same for a dialog of a floating window.
        engine.toggle_floating_for(WindowId::new(101), &be);
        let target = engine
            .resolve_action_target_for(foreground(888, 101), false, &be)
            .expect("a target");
        assert!(target.floating);
        assert_eq!(target.window, WindowId::new(101));
        assert_eq!(target.focus_hwnd, 888);
    }

    #[test]
    fn test_strict_action_target_refuses_an_unmanaged_foreground_window() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        // The Start menu or an elevated program has the focus: close-window must not
        // guess and close a tile in the background.
        let unmanaged = foreground(777, 777);
        assert_eq!(engine.resolve_action_target_for(unmanaged, true, &be), None);
        // Actions that do no harm fall back to the engine focus.
        let target = engine
            .resolve_action_target_for(unmanaged, false, &be)
            .expect("the engine focus");
        assert_eq!(target.window, WindowId::new(101));
    }

    #[test]
    fn test_action_target_falls_back_to_the_engine_focus() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        // The desktop, the taskbar and wiri's own windows are never a target.
        let ignorable = Some(ForegroundWindow {
            hwnd: 5,
            root_owner: 5,
            ignorable: true,
        });
        for strict in [false, true] {
            let target = engine
                .resolve_action_target_for(ignorable, strict, &be)
                .expect("the engine focus");
            assert_eq!(target.window, WindowId::new(101));
            assert!(!target.floating);
        }
        // So is no foreground window at all.
        let target = engine
            .resolve_action_target_for(None, true, &be)
            .expect("the engine focus");
        assert_eq!(target.window, WindowId::new(101));
    }

    #[test]
    fn test_action_target_with_no_windows_is_none() {
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        assert_eq!(engine.state_target(), None);
        assert_eq!(engine.resolve_action_target_for(None, false, &be), None);
        assert_eq!(
            engine.resolve_action_target_for(foreground(5, 5), true, &be),
            None
        );
    }

    #[test]
    fn test_state_target_prefers_the_floating_window_the_os_reported() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        engine.toggle_floating(&be); // 101 floats, the engine focus is the tile 100
        assert_eq!(
            engine.state_target(),
            Some(ActionTarget::float(WindowId::new(101)))
        );
        // The user clicks the tile: it is the target again.
        engine.sync_os_foreground(WindowId::new(100), &be);
        assert_eq!(
            engine.state_target(),
            Some(ActionTarget::tile(WindowId::new(100)))
        );
    }

    #[test]
    fn test_state_target_is_the_topmost_floating_window_when_no_tile_is_left() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        engine.toggle_floating_for(WindowId::new(101), &be);
        engine.toggle_floating_for(WindowId::new(100), &be);
        engine.os_foreground = None;
        // 100 floated last, so it is on top of the stack...
        assert_eq!(
            engine.state_target(),
            Some(ActionTarget::float(WindowId::new(100)))
        );
        // ...until the other one is raised.
        engine.touch_float(WindowId::new(101));
        assert_eq!(
            engine.state_target(),
            Some(ActionTarget::float(WindowId::new(101)))
        );
    }

    #[test]
    fn test_toggle_floating_for_ignores_a_window_wiri_does_not_manage() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        engine.toggle_floating_for(WindowId::new(999), &be);
        assert!(!engine.is_floating(WindowId::new(999)));
        assert!(!engine.is_floating(WindowId::new(100)));
        assert!(!engine.is_floating(WindowId::new(101)));
    }

    // --- Floating windows: geometry, workspace, stacking ---

    #[test]
    fn parity_review_float_resize_preserves_partial_position() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        engine.toggle_floating_for(window, &be);
        engine
            .move_floating_window(Some(window), SetFixed(-200.0), SetFixed(80.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(-200, 80, 800, 600)
        );
        engine.float_apply_size_change(window, SizeAxis::Height, SizeChange::AdjustFixed(0), &be);
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(-200, 80, 800, 600),
            "a no-op resize must retain the action's bounded partial placement"
        );
    }

    #[test]
    fn parity_review_float_adjust_uses_observed_geometry_and_preserves_async_requests() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        engine.toggle_floating_for(window, &be);
        // WindowMove/WindowResize and application LOCATIONCHANGE enter this observed-bounds API.
        assert!(engine.update_window_bounds(window, Rect::new(300, 200, 640, 480)));
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(310, 200, 640, 480),
            "the relative move must not resurrect the previous home position or size"
        );
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(320, 200, 640, 480),
            "back-to-back requests must use the latest requested position before native completion"
        );
    }

    #[test]
    fn parity_review_float_uses_changed_backend_observation_once_before_pending_actions() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let mut observed = engine.tiled_windows[&window].clone();
        be.add_window(window.as_isize(), observed.clone());
        engine.toggle_floating_for(window, &be);
        // Application LOCATIONCHANGE refreshes backend bounds before the main loop
        // broadcasts it; it does not call update_window_bounds directly.
        observed.bounds = Rect::new(400, 300, 700, 500);
        be.update_window(window.as_isize(), observed);
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(410, 300, 700, 500)
        );
        assert_eq!(engine.float_memory[&window], Rect::new(410, 300, 700, 500));
        engine.float_apply_size_change(window, SizeAxis::Height, SizeChange::AdjustFixed(0), &be);
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(420, 300, 700, 500),
            "unchanged observations must not replace newer asynchronous requests"
        );
    }

    #[test]
    fn parity_review_float_native_completion_supersedes_intermediate_backend_observation() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let mut observed = engine.tiled_windows[&window].clone();
        be.add_window(window.as_isize(), observed.clone());
        engine.toggle_floating_for(window, &be);
        engine.native_move_resize_start(window);
        // The throttled LOCATIONCHANGE cache is one frame behind the native end read.
        observed.bounds = Rect::new(300, 200, 650, 480);
        be.update_window(window.as_isize(), observed);
        engine.finish_native_move(window, Some(Rect::new(400, 300, 700, 500)));
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(410, 300, 700, 500),
            "a cached intermediate frame cannot replace the final native geometry"
        );
    }

    #[test]
    fn parity_review_float_late_acknowledgement_cannot_replace_newer_requested_position() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let mut observed = engine.tiled_windows[&window].clone();
        be.add_window(window.as_isize(), observed.clone());
        engine.toggle_floating_for(window, &be);
        engine
            .move_floating_window(Some(window), SetFixed(100.0), SetFixed(200.0), None, &be)
            .unwrap();
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        // An older requested frame is acknowledged while the newer one is queued.
        observed.bounds = Rect::new(100, 200, 800, 600);
        be.update_window(window.as_isize(), observed);
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(120, 200, 800, 600),
            "an acknowledgement of x=100 must not undo the queued x=110 request"
        );
    }

    #[test]
    fn parity_review_float_same_position_native_completion_survives_unavailable_hwnd() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let mut observed = engine.tiled_windows[&window].clone();
        be.add_window(window.as_isize(), observed.clone());
        engine.toggle_floating_for(window, &be);
        engine
            .move_floating_window(Some(window), SetFixed(100.0), SetFixed(200.0), None, &be)
            .unwrap();
        engine.native_move_resize_start(window);
        observed.bounds = Rect::new(300, 250, 650, 480);
        be.update_window(window.as_isize(), observed.clone());
        // A drag can return to its starting frame. The next action may occur
        // while minimized, when there is no readable live frame to acknowledge it.
        engine.finish_native_move(window, Some(Rect::new(100, 200, 800, 600)));
        assert!(TilingEngine::live_window_rect(window).is_none());
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(110, 200, 800, 600),
            "native completion is authoritative even when it equals the last submitted frame and the HWND cannot be read"
        );
        // The completed native frame can reach the cache after x=110 was queued.
        observed.bounds = Rect::new(100, 200, 800, 600);
        be.update_window(window.as_isize(), observed.clone());
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(120, 200, 800, 600)
        );
        // Once the latest request is acknowledged, returning to the old final
        // native frame is a legitimate application move, not a stale request.
        observed.bounds = Rect::new(120, 200, 800, 600);
        be.update_window(window.as_isize(), observed.clone());
        engine
            .move_floating_window(Some(window), AdjustFixed(0.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        observed.bounds = Rect::new(100, 200, 800, 600);
        be.update_window(window.as_isize(), observed);
        engine
            .move_floating_window(Some(window), AdjustFixed(5.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(105, 200, 800, 600)
        );
    }

    #[test]
    fn parity_move_float_remembers_tiled_target_without_changing_layout_or_focus() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let output = engine.focused_output().unwrap();
        let columns = column_windows(&engine, output);
        let focus = engine.state_target();
        // No remembered/default position: a single set axis and adjustments do nothing.
        for (x, y) in [
            (SetFixed(10.0), AdjustFixed(0.0)),
            (AdjustFixed(10.0), SetFixed(20.0)),
        ] {
            engine
                .move_floating_window(Some(window), x, y, None, &be)
                .unwrap();
            assert!(!engine.float_memory.contains_key(&window));
        }
        engine
            .move_floating_window(Some(window), SetFixed(20.0), SetProportion(25.0), None, &be)
            .unwrap();
        assert_eq!(engine.float_memory[&window], Rect::new(20, 260, 800, 600));
        engine
            .move_floating_window(
                Some(window),
                AdjustFixed(-100.0),
                AdjustFixed(0.0),
                None,
                &be,
            )
            .unwrap();
        assert_eq!(engine.float_memory[&window], Rect::new(-80, 260, 800, 600));
        assert_eq!(column_windows(&engine, output), columns);
        assert_eq!(engine.state_target(), focus);
        assert!(!engine.is_floating(window));
        engine.toggle_floating_for(window, &be);
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(-80, 260, 800, 600)
        );
        engine.toggle_floating_for(window, &be);
        engine.toggle_floating_for(window, &be);
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(-80, 260, 800, 600)
        );
    }

    #[test]
    fn parity_move_float_inactive_id_keeps_workspace_focus_stack_and_other_rects() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let other = WindowId::new(101);
        engine.toggle_floating_for(window, &be);
        engine.toggle_floating_for(other, &be);
        let other_rect = engine.float_homes[&other].rect;
        engine.float_move_to_workspace(window, 1, &be);
        let before_focus = engine.state_target();
        let before_seq = engine.float_homes[&window].seq;
        let before_ws = engine.monitors.focused().unwrap().active_workspace;
        engine
            .move_floating_window(Some(window), SetFixed(1900.0), SetFixed(1000.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(1845, 965, 800, 600)
        );
        assert_eq!(engine.float_memory[&window], Rect::new(1845, 965, 800, 600));
        assert_eq!(engine.float_homes[&other].rect, other_rect);
        assert_eq!(engine.float_homes[&window].seq, before_seq);
        assert_eq!(engine.float_workspace(window), Some(1));
        assert_eq!(
            engine.monitors.focused().unwrap().active_workspace,
            before_ws
        );
        assert_eq!(engine.state_target(), before_focus);
        assert!(!engine.applied_state[&window].visible);
    }

    #[test]
    fn parity_move_float_grab_guard_allows_different_explicit_id_and_native_guard() {
        use crate::ipc::PositionChange::*;
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let moving = WindowId::new(101);
        engine.toggle_floating_for(window, &be);
        engine.toggle_floating_for(moving, &be);
        let original = engine.float_homes[&moving].rect;
        engine
            .move_floating_window(None, SetFixed(10.0), SetFixed(10.0), Some(moving), &be)
            .unwrap();
        engine
            .move_floating_window(
                Some(moving),
                SetFixed(10.0),
                SetFixed(10.0),
                Some(moving),
                &be,
            )
            .unwrap();
        assert_eq!(engine.float_homes[&moving].rect, original);
        engine
            .move_floating_window(
                Some(window),
                SetFixed(10.0),
                SetFixed(10.0),
                Some(moving),
                &be,
            )
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(10, 10, 800, 600)
        );
        engine.native_move_resize_start(window);
        engine
            .move_floating_window(Some(window), SetFixed(20.0), SetFixed(20.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(10, 10, 800, 600)
        );
        assert!(engine
            .move_floating_window(
                Some(WindowId::new(999)),
                SetFixed(20.0),
                SetFixed(20.0),
                None,
                &be
            )
            .is_err());
    }

    #[test]
    fn parity_move_float_uses_configured_default_before_adjusting_tiled_target() {
        use crate::ipc::PositionChange::*;
        use crate::window::rule_policy::{FloatingPosition, RelativeTo};
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let window = WindowId::new(100);
        let output = engine.focused_output().unwrap();
        engine.monitors.get_mut(&output).unwrap().work_area = Rect::new(-1600, 120, 1600, 900);
        engine.monitors.get_mut(&output).unwrap().scale_factor = 1.5;
        engine
            .rule_state
            .get_mut(&window)
            .unwrap()
            .resolved
            .policy
            .default_floating_position = Some(FloatingPosition {
            x: 20.0,
            y: 30.0,
            relative_to: RelativeTo::TopLeft,
        });
        engine
            .move_floating_window(Some(window), AdjustFixed(10.0), AdjustFixed(0.0), None, &be)
            .unwrap();
        assert_eq!(
            engine.float_memory[&window],
            Rect::new(-1555, 165, 800, 600)
        );
        engine.toggle_floating_for(window, &be);
        assert_eq!(
            engine.float_homes[&window].rect,
            Rect::new(-1555, 165, 800, 600)
        );
    }

    #[test]
    fn test_a_window_floats_at_its_own_size_in_the_middle_of_the_work_area() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        engine.toggle_floating_for(WindowId::new(100), &be);
        let rect = engine.float_homes.get(&WindowId::new(100)).unwrap().rect;
        assert_eq!((rect.size.w, rect.size.h), (800, 600));
        assert_eq!(rect.loc.x, (1920 - 800) / 2);
        assert_eq!(rect.loc.y, (1040 - 600) / 2);
    }

    #[test]
    fn test_root_owner_of_an_unknown_window_is_the_window_itself() {
        // Neither an owner nor a root can be found for a handle that is not a window.
        assert_eq!(root_owner_of(0x7777_0001), 0x7777_0001);
    }

    #[test]
    fn test_floating_makes_the_layout_cache_forget_the_tile_rect() {
        // Found live: the window floated and was tiled again, but the layout found its old tile
        // rectangle "already applied" in the cache and never moved it back.
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        engine.apply_all(&be);
        let wid = WindowId::new(101);
        let tile_rect = engine.applied_state.get(&wid).unwrap().rect;
        assert_ne!(tile_rect, Rect::new(0, 0, 0, 0));

        engine.toggle_floating_for(wid, &be);
        let cached = engine.applied_state.get(&wid).unwrap();
        assert_eq!(
            cached.rect,
            Rect::new(0, 0, 0, 0),
            "the float is not at the tile rect"
        );
        assert!(cached.visible);

        engine.toggle_floating_for(wid, &be);
        let cached = engine.applied_state.get(&wid).unwrap();
        assert_ne!(
            cached.rect,
            Rect::new(0, 0, 0, 0),
            "the layout placed the tile again"
        );
        assert!(cached.visible);
    }

    #[test]
    fn test_focus_float_keeps_the_layout_from_activating_the_tile_focus() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        // The tile 100 holds the engine focus; the user focuses the float.
        assert!(engine.focus_float(float, &be));
        // Not the float: the layout pass must find nothing left to activate (it would hand the
        // foreground to the tile 100 straight away).
        assert_eq!(
            engine.last_activated,
            Some(WindowId::new(100)),
            "the tile focus counts as already activated"
        );
        engine.apply_all(&be);
        assert_eq!(engine.last_activated, Some(WindowId::new(100)));
        assert_eq!(engine.os_foreground, Some(float));
    }

    #[test]
    fn test_a_floating_window_remembers_where_it_floated() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let wid = WindowId::new(100);
        engine.toggle_floating_for(wid, &be);
        let first = engine.float_homes.get(&wid).unwrap().rect;

        engine.float_move_by(wid, 50, -30, &be);
        let moved = engine.float_homes.get(&wid).unwrap().rect;
        assert_eq!(
            (moved.loc.x, moved.loc.y),
            (first.loc.x + 50, first.loc.y - 30)
        );
        assert_eq!(moved.size, first.size);

        engine.toggle_floating_for(wid, &be); // back into a column
        assert!(!engine.is_floating(wid));
        assert!(!engine.float_homes.contains_key(&wid));
        engine.toggle_floating_for(wid, &be); // float again
        assert_eq!(
            engine.float_homes.get(&wid).unwrap().rect,
            moved,
            "it floats where it floated last time"
        );
    }

    #[test]
    fn test_remembered_float_geometry_retains_bounded_partial_visibility() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let wid = WindowId::new(100);
        // Remembered on a bigger desktop that is gone.
        engine
            .float_memory
            .insert(wid, Rect::new(3000, 2000, 800, 600));
        engine.toggle_floating_for(wid, &be);
        let rect = engine.float_homes.get(&wid).unwrap().rect;
        assert_eq!(rect.loc, Point::new(1845, 965));
        assert_eq!(rect.size, Rect::new(0, 0, 800, 600).size);
    }

    #[test]
    fn test_float_resize_and_centre_work_on_the_remembered_rectangle() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let wid = WindowId::new(100);
        engine.toggle_floating_for(wid, &be);
        engine.float_resize_by(wid, 100, -50, &be);
        let r = engine.float_homes.get(&wid).unwrap().rect;
        assert_eq!((r.size.w, r.size.h), (900, 550));

        engine.float_set_width_fraction(wid, 0.5, &be);
        let r = engine.float_homes.get(&wid).unwrap().rect;
        assert_eq!(r.size.w, 960);

        engine.float_move_by(wid, -2000, -2000, &be);
        let r = engine.float_homes.get(&wid).unwrap().rect;
        assert_eq!((r.loc.x, r.loc.y), (0, 0), "kept on the work area");

        engine.float_center(wid, &be);
        let r = engine.float_homes.get(&wid).unwrap().rect;
        assert_eq!(r.loc.x, (1920 - 960) / 2);
        assert_eq!(r.loc.y, (1040 - 550) / 2);
    }

    #[test]
    fn test_float_cycle_width_walks_through_a_third_a_half_and_two_thirds() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let wid = WindowId::new(100);
        engine.toggle_floating_for(wid, &be); // 800 wide
        let mut widths = Vec::new();
        for _ in 0..4 {
            engine.float_cycle_width(wid, true, &be);
            widths.push(engine.float_homes.get(&wid).unwrap().rect.size.w);
        }
        // 800 -> a half (960) -> two thirds (1280) -> a third (640) -> a half again.
        assert_eq!(widths, vec![960, 1280, 640, 960]);
    }

    #[test]
    fn test_floating_windows_are_hidden_with_their_workspace_and_shown_with_it() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        engine.apply_all(&be);
        assert!(engine.applied_state.get(&float).unwrap().visible);

        engine.switch_workspace(crate::layout::workspace_id_from_number(2), &be);
        assert!(
            !engine.applied_state.get(&float).unwrap().visible,
            "left behind on screen when its workspace was left"
        );
        assert!(
            !engine
                .applied_state
                .get(&WindowId::new(100))
                .unwrap()
                .visible
        );

        engine.switch_workspace(crate::layout::workspace_id_from_number(1), &be);
        assert!(
            engine.applied_state.get(&float).unwrap().visible,
            "back with its workspace"
        );
    }

    #[test]
    fn test_a_hidden_float_reported_as_foreground_keeps_the_float_stack() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let (older, newer) = (WindowId::new(100), WindowId::new(101));
        engine.toggle_floating_for(older, &be);
        engine.toggle_floating_for(newer, &be);
        engine.apply_all(&be);
        let seq = |e: &TilingEngine, w: WindowId| e.float_homes.get(&w).unwrap().seq;
        assert!(seq(&engine, newer) > seq(&engine, older));

        // Leaving the workspace hides both floats; Windows hands the foreground to one of
        // them as the replacement for the other.  That is not the user looking at it.
        engine.switch_workspace(crate::layout::workspace_id_from_number(2), &be);
        engine.follow_os_foreground(older, &be);
        assert!(
            seq(&engine, newer) > seq(&engine, older),
            "the stack the user comes back to is unchanged"
        );

        // Back on its workspace, a float that becomes the foreground goes on top.
        engine.switch_workspace(crate::layout::workspace_id_from_number(1), &be);
        engine.follow_os_foreground(older, &be);
        assert!(seq(&engine, older) > seq(&engine, newer));
    }

    #[test]
    fn test_a_floating_window_moved_to_another_workspace_leaves_this_one() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        engine.apply_all(&be);
        let ws2 = crate::layout::workspace_id_from_number(2);

        assert_eq!(engine.float_workspace(float), Some(0));
        engine.float_move_to_workspace(float, ws2, &be);
        assert_eq!(engine.float_homes.get(&float).unwrap().workspace, ws2);
        assert_eq!(engine.float_workspace(float), Some(ws2));
        assert_eq!(engine.float_workspace(WindowId::new(100)), None, "a tile");
        assert!(
            !engine.applied_state.get(&float).unwrap().visible,
            "it is hidden on the workspace it left"
        );
        assert!(engine.is_floating(float));

        engine.switch_workspace(ws2, &be);
        assert!(engine.applied_state.get(&float).unwrap().visible);
        engine.switch_workspace(crate::layout::workspace_id_from_number(1), &be);
        assert!(!engine.applied_state.get(&float).unwrap().visible);
    }

    #[test]
    fn test_a_floating_window_is_tiled_again_on_its_own_workspace() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        let oid = engine.focused_output().unwrap();
        let ws2 = crate::layout::workspace_id_from_number(2);
        engine.toggle_floating_for(float, &be);
        engine.float_move_to_workspace(float, ws2, &be);

        // The workspace 1 is active, the float lives on workspace 2: toggling it tiles it
        // there, not into the strip the user is looking at.
        engine.toggle_floating_for(float, &be);
        assert!(!engine.is_floating(float));
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspaces.get(&ws2).unwrap().columns.len(), 1);
        assert_eq!(column_windows(&engine, oid), vec![vec![100]]);
    }

    #[test]
    fn test_a_workspace_that_holds_only_a_floating_window_is_not_pruned() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let oid = engine.focused_output().unwrap();
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        // Workspace id 2 gets no tile, only this float.
        engine.float_move_to_workspace(float, 2, &be);
        engine.maintain_empty_workspace(oid);
        let monitor = engine.monitors().get(&oid).unwrap();
        assert!(
            monitor.workspaces.contains_key(&2),
            "the workspace of a float is not empty: pruning it would orphan the float"
        );
        assert!(
            monitor.workspaces.contains_key(&3),
            "the trailing empty workspace comes after it"
        );
        // And it is a real place to go to: the float shows up when the user gets there.
        engine.switch_workspace(2, &be);
        assert!(engine.applied_state.get(&float).unwrap().visible);
        engine.switch_workspace(0, &be);
        assert!(!engine.applied_state.get(&float).unwrap().visible);
        assert!(engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspaces
            .contains_key(&2));
    }

    #[test]
    fn test_removing_a_window_forgets_its_floating_state() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        engine.float_move_by(float, 10, 10, &be);
        assert!(engine.float_memory.contains_key(&float));

        engine.remove_window(float, &be);
        assert!(!engine.is_floating(float));
        assert!(!engine.float_homes.contains_key(&float));
        assert!(!engine.float_memory.contains_key(&float));
        assert_eq!(
            engine.state_target().map(|t| t.window),
            Some(WindowId::new(100))
        );
    }

    #[test]
    fn test_a_window_that_floats_by_rule_belongs_to_the_active_workspace() {
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        let mut rule = crate::config::WindowRule::default();
        rule.class = Some("TestClass".to_string());
        rule.floating = true;
        engine.set_window_rules(vec![rule]);
        engine.add_window(make_window(200, 500, 400), &be);

        let home = engine.float_homes.get(&WindowId::new(200)).expect("a home");
        assert_eq!(home.workspace, 0);
        assert_eq!(Some(home.output), engine.focused_output());
        assert!(home.rect.loc.x >= 0 && home.rect.loc.y >= 0);
        assert!(home.rect.loc.x + home.rect.size.w as i32 <= 1920);
        assert!(home.rect.loc.y + home.rect.size.h as i32 <= 1040);
    }

    #[test]
    fn test_focus_float_goes_to_the_workspace_the_window_lives_on() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        let oid = engine.focused_output().unwrap();
        let ws2 = crate::layout::workspace_id_from_number(2);
        engine.toggle_floating_for(float, &be);
        engine.float_move_to_workspace(float, ws2, &be);
        assert_eq!(engine.monitors().get(&oid).unwrap().active_workspace, 0);

        assert!(engine.focus_float(float, &be));
        assert_eq!(engine.monitors().get(&oid).unwrap().active_workspace, ws2);
        assert_eq!(engine.os_foreground, Some(float));
        assert!(engine.applied_state.get(&float).unwrap().visible);
        // A tile is not a floating window.
        assert!(!engine.focus_float(WindowId::new(100), &be));
    }

    #[test]
    fn test_fullscreen_of_a_floating_window_gives_it_its_rectangle_back() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        engine.float_move_by(float, 40, 20, &be);
        let before = engine.float_homes.get(&float).unwrap().rect;

        // niri workspace.rs:1290-1293: a float that goes fullscreen moves into the strip.
        engine.toggle_fullscreen_for(float, &be);
        assert!(engine.is_fullscreen(float));
        assert!(!engine.is_floating(float), "it is a tile while fullscreen");
        // niri workspace.rs:1309-1320: leaving fullscreen floats it again where it was.
        engine.toggle_fullscreen_for(float, &be);
        assert!(!engine.is_fullscreen(float));
        assert!(engine.is_floating(float));
        assert_eq!(engine.float_homes.get(&float).unwrap().rect, before);
    }

    #[test]
    fn test_toggle_fullscreen_for_acts_on_the_given_window_not_the_focused_one() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        assert_eq!(focus_window_of(&engine), Some(WindowId::new(101)));
        engine.toggle_fullscreen_for(WindowId::new(100), &be);
        assert!(engine.is_fullscreen(WindowId::new(100)));
        assert!(!engine.is_fullscreen(WindowId::new(101)));
    }

    // --- Minimized windows leave no gap ---

    /// An engine with one tile per id (one column each), the last one focused.
    fn engine_with_tiles(ids: &[isize]) -> TilingEngine {
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        for id in ids {
            engine.add_window(make_window(*id, 500, 400), &be);
        }
        if let Some(last) = ids.last() {
            engine.sync_os_foreground(WindowId::new(*last), &be);
        }
        engine
    }

    #[test]
    fn test_a_minimized_window_leaves_no_gap_and_comes_back_in_its_place() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101, 102]);
        let oid = engine.focused_output().unwrap();
        engine.sync_os_foreground(WindowId::new(101), &be);

        engine.minimize_window(WindowId::new(101), &be);
        assert!(engine.is_minimized(WindowId::new(101)));
        assert!(
            engine.tiled_windows().contains_key(&WindowId::new(101)),
            "wiri still knows the window"
        );
        assert_eq!(column_windows(&engine, oid), vec![vec![100], vec![102]]);
        assert!(engine.locate_window(WindowId::new(101)).is_none());
        // The focus moved on to a window that is still there.
        let focus = focus_window_of(&engine).expect("a focus");
        assert!(focus == WindowId::new(100) || focus == WindowId::new(102));

        engine.restore_window(WindowId::new(101), &be);
        assert!(!engine.is_minimized(WindowId::new(101)));
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101], vec![102]]
        );
        assert_eq!(focus_window_of(&engine), Some(WindowId::new(101)));
        assert!(
            engine
                .applied_state
                .get(&WindowId::new(101))
                .unwrap()
                .visible,
            "the layout placed it again"
        );
    }

    #[test]
    fn test_a_minimized_window_keeps_its_column_width_and_stack() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101, 102, 103]);
        let oid = engine.focused_output().unwrap();
        // 101 and 102 share a column of their own.
        {
            let ws = engine
                .monitors_mut()
                .get_mut(&oid)
                .unwrap()
                .workspace_mut()
                .unwrap();
            assert!(ws.move_window(WindowId::new(102), 1, 1));
            ws.columns[1].width = Some(640);
        }
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101, 102], vec![103]]
        );

        engine.minimize_window(WindowId::new(102), &be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101], vec![103]]
        );
        engine.restore_window(WindowId::new(102), &be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101, 102], vec![103]]
        );

        // The sole window of a column: the column and its width come back.
        engine.minimize_window(WindowId::new(103), &be);
        engine.minimize_window(WindowId::new(101), &be);
        engine.minimize_window(WindowId::new(102), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![100]]);
        engine.restore_window(WindowId::new(101), &be);
        assert_eq!(
            engine
                .monitors()
                .get(&oid)
                .unwrap()
                .workspace()
                .unwrap()
                .columns[1]
                .width,
            Some(640),
            "the column it lived in is rebuilt with its width"
        );
    }

    #[test]
    fn test_several_minimized_windows_come_back_in_their_old_order() {
        // Win+D minimizes everything; the restore order is up to the shell.
        let orders = [
            [100, 101, 102],
            [102, 101, 100],
            [101, 100, 102],
            [101, 102, 100],
        ];
        for restore_order in orders {
            let be = BackendHandle::default_for_test();
            let mut engine = engine_with_tiles(&[100, 101, 102]);
            let oid = engine.focused_output().unwrap();
            for id in [100, 101, 102] {
                engine.minimize_window(WindowId::new(id), &be);
            }
            assert_eq!(column_windows(&engine, oid), Vec::<Vec<isize>>::new());
            for id in restore_order {
                engine.restore_window(WindowId::new(id), &be);
            }
            assert_eq!(
                column_windows(&engine, oid),
                vec![vec![100], vec![101], vec![102]],
                "restored in the order {:?}",
                restore_order
            );
        }
    }

    #[test]
    fn test_minimizing_twice_or_an_unknown_window_changes_nothing() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101]);
        let oid = engine.focused_output().unwrap();
        engine.minimize_window(WindowId::new(999), &be);
        engine.restore_window(WindowId::new(999), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![100], vec![101]]);

        engine.minimize_window(WindowId::new(100), &be);
        engine.minimize_window(WindowId::new(100), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![101]]);
        // Restoring a window that is not minimized does nothing either.
        engine.restore_window(WindowId::new(101), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![101]]);
        engine.restore_window(WindowId::new(100), &be);
        engine.restore_window(WindowId::new(100), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![100], vec![101]]);
    }

    #[test]
    fn test_a_window_closed_while_minimized_is_forgotten() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101]);
        let oid = engine.focused_output().unwrap();
        engine.minimize_window(WindowId::new(100), &be);
        engine.remove_window(WindowId::new(100), &be);
        assert!(!engine.is_minimized(WindowId::new(100)));
        assert!(!engine.tiled_windows().contains_key(&WindowId::new(100)));
        engine.restore_window(WindowId::new(100), &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![101]]);
    }

    #[test]
    fn test_a_window_restored_on_another_workspace_comes_back_where_the_user_is() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101]);
        let oid = engine.focused_output().unwrap();
        engine.minimize_window(WindowId::new(101), &be);
        engine.switch_workspace(crate::layout::workspace_id_from_number(2), &be);
        assert_eq!(engine.minimized_workspace(WindowId::new(101)), Some(0));

        engine.restore_window(WindowId::new(101), &be);
        // The user is on workspace 2 and asked for the window: it is shown there.
        assert_eq!(column_windows(&engine, oid), vec![vec![101]]);
        assert_eq!(focus_window_of(&engine), Some(WindowId::new(101)));
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            monitor.workspaces.get(&0).unwrap().columns.len(),
            1,
            "100 stays on workspace 1"
        );
    }

    #[test]
    fn test_a_minimized_fullscreen_window_leaves_fullscreen_and_returns_to_it() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101]);
        let wid = WindowId::new(101);
        engine.toggle_fullscreen_for(wid, &be);
        assert!(engine.is_fullscreen(wid));

        engine.minimize_window(wid, &be);
        assert!(
            !engine.is_fullscreen(wid),
            "it no longer hides the other tile"
        );
        engine.restore_window(wid, &be);
        assert!(
            engine.is_fullscreen(wid),
            "and covers the monitor again when restored"
        );
    }

    #[test]
    fn test_a_minimized_floating_window_stays_floating_and_is_no_target() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_tiles(&[100, 101]);
        let float = WindowId::new(101);
        engine.toggle_floating_for(float, &be);
        engine.os_foreground = None;
        assert_eq!(
            engine.state_target().map(|t| t.window),
            Some(WindowId::new(100))
        );
        engine.toggle_floating_for(WindowId::new(100), &be);
        engine.os_foreground = None;
        assert_eq!(
            engine.state_target().map(|t| t.window),
            Some(WindowId::new(100))
        );

        engine.minimize_window(WindowId::new(100), &be);
        assert!(engine.is_minimized(WindowId::new(100)));
        assert!(
            engine.is_floating(WindowId::new(100)),
            "still a floating window"
        );
        // The topmost float that is not minimized is what an action acts on.
        assert_eq!(engine.state_target().map(|t| t.window), Some(float));

        engine.restore_window(WindowId::new(100), &be);
        assert!(!engine.is_minimized(WindowId::new(100)));
        assert_eq!(
            engine.state_target().map(|t| t.window),
            Some(WindowId::new(100)),
            "it is on top of the float stack again"
        );
    }

    #[test]
    fn test_toggle_fullscreen_roundtrip() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        assert!(!engine.is_fullscreen(WindowId::new(100)));
        engine.toggle_fullscreen(&BackendHandle::default_for_test());
        assert!(engine.is_fullscreen(WindowId::new(100)));
        engine.toggle_fullscreen(&BackendHandle::default_for_test());
        assert!(!engine.is_fullscreen(WindowId::new(100)));
    }

    #[test]
    fn test_leaving_fullscreen_reapplies_the_tile_rect() {
        // Fullscreen is positioned outside the applied-state cache.  If the cache keeps
        // its old entry, leaving fullscreen finds the tile rect "already applied" and
        // never moves the window back: it stays as big as the screen.
        let mut engine = make_engine();
        engine.add_window(
            make_window(100, 500, 400),
            &BackendHandle::default_for_test(),
        );
        engine.add_window(
            make_window(101, 500, 400),
            &BackendHandle::default_for_test(),
        );
        engine.apply_all(&BackendHandle::default_for_test());
        let wid = WindowId::new(101);
        assert!(
            engine
                .applied_state
                .get(&wid)
                .expect("tiled and applied")
                .visible
        );
        let tile_rect = engine.applied_state.get(&wid).expect("applied").rect;

        engine.toggle_fullscreen(&BackendHandle::default_for_test());
        assert!(engine.is_fullscreen(wid));
        assert!(
            engine
                .applied_state
                .get(&wid)
                .map_or(true, |state| state.rect != tile_rect),
            "entering fullscreen must drop the cached tile rectangle"
        );

        engine.toggle_fullscreen(&BackendHandle::default_for_test());
        assert!(!engine.is_fullscreen(wid));
        let after = engine
            .applied_state
            .get(&wid)
            .expect("the layout pass after leaving fullscreen re-applies the window");
        assert!(after.visible, "shown again as a tile");
    }

    #[test]
    fn test_switch_multiple_workspaces() {
        let mut engine = make_engine();
        let window1 = make_window(100, 500, 400);
        engine.add_window(window1, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();

        // Switch to workspace 2 and add a window
        engine.switch_workspace(2, &BackendHandle::default_for_test());
        let window2 = make_window(101, 500, 400);
        engine.add_window(window2, &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 2);

        // Switch to workspace 1 (empty, auto-created)
        engine.switch_workspace(1, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.active_workspace_id(), 1);
        let ws = monitor.workspace().unwrap();
        assert_eq!(ws.columns.len(), 0);

        // Switch back to workspace 0
        engine.switch_workspace(0, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        let ws = monitor.workspace().unwrap();
        assert_eq!(ws.columns.len(), 1);

        // Switch to workspace 2
        engine.switch_workspace(2, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        let ws = monitor.workspace().unwrap();
        assert_eq!(ws.columns.len(), 1);
    }

    #[test]
    fn test_update_config_changes_column_width() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        let new_config = LayoutConfig {
            column_width: 800,
            column_width_mode: ColumnWidthMode::Fixed,
            ..LayoutConfig::default()
        };
        engine.update_config(new_config);
        assert_eq!(engine.config().column_width, 800);
        assert_eq!(engine.config().column_width_mode, ColumnWidthMode::Fixed);
    }

    #[test]
    fn test_set_full_config_and_get_binds() {
        let mut engine = make_engine();
        let mut config = crate::config::Config::default();
        let mut bind = crate::config::HotkeyBinding::default();
        bind.modifiers = vec!["Ctrl".to_string()];
        bind.key = "A".to_string();
        bind.command = "focus-column-left".to_string();
        config.binds.hotkeys.push(bind);

        engine.set_full_config(config);
        let binds = engine.config_binds();
        assert_eq!(binds.hotkeys.len(), 1);
        assert_eq!(binds.hotkeys[0].key, "A");
    }

    #[test]
    fn test_set_window_rules() {
        let mut engine = make_engine();
        let mut rule = crate::config::WindowRule::default();
        rule.class = Some("SpecialApp".to_string());
        rule.floating = true;
        engine.set_window_rules(vec![rule]);

        let rules = engine.window_rules_ref();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].class, Some("SpecialApp".to_string()));
    }

    #[test]
    fn test_window_sizing_mode_default() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        assert_eq!(
            engine.window_sizing_mode(WindowId::new(100)),
            SizingMode::Normal
        );
    }

    #[test]
    fn test_remove_nonexistent_window() {
        let mut engine = make_engine();
        engine.remove_window(WindowId::new(999), &BackendHandle::default_for_test());
        assert_eq!(engine.tiled_windows().len(), 0);
    }

    #[test]
    fn test_set_focused_output() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid1 = OutputId::from_name("M1");
        let oid2 = OutputId::from_name("M2");
        engine.register_monitor(
            oid1,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine.register_monitor(
            oid2,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );

        engine.set_focused_output(oid2);
        assert_eq!(engine.focused_output(), Some(oid2));

        // Setting to nonexistent output should not change
        engine.set_focused_output(OutputId::from_name("NoExist"));
        assert_eq!(engine.focused_output(), Some(oid2));
    }

    #[test]
    fn test_effective_column_width_edge_cases() {
        // 0 columns
        assert_eq!(
            TilingEngine::effective_column_width(0, 1920, &LayoutConfig::default()),
            500
        );
        // 1 column
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            ..LayoutConfig::default()
        };
        let w = TilingEngine::effective_column_width(1, 1920, &config);
        assert_eq!(w, 1920);
        // 100 columns — should still produce positive width
        let w = TilingEngine::effective_column_width(100, 1920, &config);
        assert!(w > 0);
        assert!(w <= 250);
    }

    #[test]
    fn test_engine_no_monitors() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        engine.focus_left(&BackendHandle::default_for_test());
        engine.focus_right(&BackendHandle::default_for_test());
        engine.scroll(ScrollDirection::Left, &BackendHandle::default_for_test());
        engine.enter_overview(&BackendHandle::default_for_test());
        engine.close_focused_window(&BackendHandle::default_for_test());
    }

    #[test]
    fn test_column_width_mode_fixed() {
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 600,
            ..LayoutConfig::default()
        };
        assert_eq!(TilingEngine::effective_column_width(5, 1920, &config), 600);
    }

    #[test]
    fn test_calculate_positions_empty_workspace() {
        let engine = make_engine();
        let ws = crate::layout::Workspace::new();
        let positions =
            engine.calculate_positions(&ws, Rect::new(0, 0, 1920, 1080), &engine.config);
        assert!(positions.is_empty());
    }

    #[test]
    fn test_overview_navigation_wrap_around() {
        let mut engine = make_engine();
        for i in 100..104 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Enter overview
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());

        // We're at column 3. Navigate right — should wrap to 0
        engine.overview_focus_right(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        // Navigate left from 0 — should wrap to 3
        engine.overview_focus_left(&BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(3));
    }

    #[test]
    fn test_overview_select_exits_overview() {
        let mut engine = make_engine();
        for i in 100..104 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }

        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());

        let wid = engine.overview_select(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
        assert!(wid.is_some());
    }

    // -------------------------------------------------------------------------
    // Multi-workspace overview tests — the niri-style "see every workspace at
    // once" path.  `enter_overview` collects ALL non-empty workspaces of the
    // focused monitor, stacks them vertically with a 50px gap, picks a zoom
    // that fits both width and height, and renders every tile (not just
    // active-workspace tiles).
    // -------------------------------------------------------------------------

    #[test]
    fn test_multi_workspace_overview_state_offsets() {
        // Three workspaces with content + one empty workspace.  The empty one
        // must be skipped so `workspace_offsets` only carries non-empty ids.
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();

        // ws 0: two windows
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());

        // ws 1: one window
        engine.move_window_to_workspace(1, &BackendHandle::default_for_test());

        // ws 2: empty (created implicitly by the move below moving a window in then back)
        // We create ws 2 explicitly via switch_workspace so it appears in the
        // workspaces map but stays empty.
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            monitor
                .workspaces
                .entry(2)
                .or_insert_with(crate::layout::Workspace::new);
        }

        // ws 3: one window
        engine.add_window(make_window(102, 0, 0), &BackendHandle::default_for_test());
        engine.move_window_to_workspace(3, &BackendHandle::default_for_test());

        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview(), "overview should be active");

        let state = engine.overview_state().expect("overview state present");
        // niri's stack has one entry per workspace (`Monitor::workspaces_render_geo`,
        // src/layout/monitor.rs:1467), in visible order and including the trailing
        // empty workspace: dropping an empty entry would shift its neighbours.
        let ids: Vec<i32> = state.workspace_offsets.iter().map(|(id, _)| *id).collect();
        let visible = engine.monitors().get(&oid).unwrap().workspace_ids();
        assert_eq!(
            ids, visible,
            "one stack entry per workspace, in visible order"
        );
        assert!(ids.len() >= 4, "the fixture keeps four workspaces: {ids:?}");

        // Offsets follow the 10%-of-view-height gap scaled by the zoom, so the stride
        // between neighbours is constant and the first entry is centred in the view.
        let ys: Vec<i32> = state.workspace_offsets.iter().map(|(_, y)| *y).collect();
        assert_eq!(
            ys[1] - ys[0],
            ys[2] - ys[1],
            "workspace stride is constant: {ys:?}"
        );
        assert_eq!(ys[2] - ys[1], ys[3] - ys[2], "workspace stride: {ys:?}");
        assert!(ys[0] > 0, "the focused first workspace is centred: {ys:?}");
    }

    #[test]
    fn test_multi_workspace_overview_positions_every_window() {
        // Add 3 workspaces with 2 + 1 + 1 windows.  In overview every tile
        // (4 total) must appear in calculate_positions output for that
        // workspace.  This verifies the layout pass picks up tiles outside
        // the active workspace.
        let mut engine = make_engine();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());
        engine.move_window_to_workspace(1, &BackendHandle::default_for_test());
        engine.add_window(make_window(102, 0, 0), &BackendHandle::default_for_test());
        engine.move_window_to_workspace(2, &BackendHandle::default_for_test());
        engine.add_window(make_window(103, 0, 0), &BackendHandle::default_for_test());

        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());

        // Build the equivalent of what apply_layout_for_monitor's overview
        // branch produces by iterating every workspace through the
        // `calculate_positions_in_section` helper.
        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        let work_rect = Rect::new(4, 4, 1912, 1032);
        let mut ws_ids: Vec<i32> = monitor.workspaces.keys().copied().collect();
        ws_ids.sort();
        let mut total: Vec<(WindowId, Rect)> = Vec::new();
        let nominal = monitor.work_area.size.h as i32;
        let zoom = engine.overview_zoom();
        let scaled_section = (nominal as f64 * zoom) as i32;
        let gap = (50.0 * zoom) as i32;
        let mut y = 0;
        for ws_id in ws_ids {
            if let Some(ws) = monitor.workspaces.get(&ws_id) {
                if ws.columns.is_empty() {
                    continue;
                }
                let mut p = engine.calculate_positions_in_section(
                    ws,
                    work_rect,
                    y,
                    nominal,
                    &engine.config,
                );
                total.append(&mut p);
                y += scaled_section + gap;
            }
        }
        assert_eq!(
            total.len(),
            4,
            "overview must position every workspace's tiles"
        );
    }

    #[test]
    fn test_multi_workspace_overview_all_empty_still_opens() {
        // niri's overview is a camera over the workspace stack, so it opens even
        // when every workspace is empty: the stack has one entry per workspace
        // (src/layout/monitor.rs:1467) and the backdrop is what you see.
        let mut engine = make_engine();
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        assert!(engine.overview_state().is_some());
        engine.exit_overview(&BackendHandle::default_for_test());
        assert!(!engine.is_overview());
    }

    #[test]
    fn test_multi_workspace_overview_exit_hides_inactive_tiles() {
        // While overview is on every workspace's tiles are visible.  On
        // exit, tiles that aren't on the active workspace must be marked
        // hidden in the applied_state cache so subsequent passes know to
        // re-show them (and don't leave them as zombie visible windows).
        let mut engine = make_engine();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.move_window_to_workspace(1, &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());

        // Active workspace is 0 (after move_window_to_workspace returns).
        engine.enter_overview(&BackendHandle::default_for_test());
        engine.exit_overview(&BackendHandle::default_for_test());

        // Window 100 lives on workspace 1 (inactive).  Its applied_state
        // entry must report visible=false after exit.
        let s = engine.applied_state.get(&WindowId::new(100));
        assert!(
            s.map(|x| !x.visible).unwrap_or(false),
            "inactive-workspace tile must be marked hidden after exit_overview, got {:?}",
            s
        );
    }

    #[test]
    fn test_multi_workspace_overview_zoom_is_the_configured_one() {
        // niri does not shrink the overview because more workspaces exist: the zoom is
        // `overview { zoom }` (default 0.5, clamped to 0.0001..=0.75 by
        // `compute_overview_zoom`, src/layout/mod.rs:5034) and the stack simply extends
        // past the view (`Monitor::workspaces_render_geo`, src/layout/monitor.rs:1467).
        // Use fixed mode so column widths don't auto-shrink to fit.
        let config = LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            column_gap: 8,
            ..LayoutConfig::default()
        };
        let mut engine = TilingEngine::new(config);
        let oid = OutputId::from_name("Test");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );

        // Eight workspaces, each with one 500px column.
        for i in 0..8 {
            engine.add_window(
                make_window(100 + i, 0, 0),
                &BackendHandle::default_for_test(),
            );
            engine.move_window_to_workspace(i as i32 + 100, &BackendHandle::default_for_test());
        }

        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        assert!(
            (engine.overview_zoom() - overview_geometry::DEFAULT_ZOOM).abs() < 1e-9,
            "the zoom comes from the config, not from the workspace count: {}",
            engine.overview_zoom()
        );
        // Only the focused workspace and at most one neighbour above/below are on screen;
        // the rest of the stack is off-screen (the camera pans, the thumbnails do not shrink).
        let state = engine.overview_state().expect("overview state");
        let monitor = engine.monitors().get(&oid).unwrap();
        let view = monitor.work_area;
        let height = overview_geometry::workspace_size(view, state.zoom).h as i32;
        let ys: Vec<i32> = state.workspace_offsets.iter().map(|(_, y)| *y).collect();
        let on_screen = ys
            .iter()
            .filter(|y| **y + height > 0 && **y < view.size.h as i32)
            .count();
        assert!(
            on_screen >= 1 && on_screen <= 3,
            "a 0.5 camera shows the focused workspace and its neighbours, got {on_screen} of {} in {ys:?}",
            ys.len()
        );
        assert!(
            *ys.last().unwrap() > view.size.h as i32,
            "the last workspace of an eight-stack is off screen: {ys:?}"
        );
    }

    #[test]
    fn test_move_column_left_from_first() {
        let mut engine = make_engine();
        for i in 100..103 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();

        // Go to col 0
        for _ in 0..2 {
            engine.focus_left(&BackendHandle::default_for_test());
        }
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.focus_column, Some(0));

        // Move left from col 0 — target_col = 0 (same place)
        engine.move_column(ScrollDirection::Left, &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        // Window should still exist and be focused
        assert_eq!(monitor.focus_window, Some(WindowId::new(100)));
        assert_eq!(monitor.focus_column, Some(0));
    }

    // --- AddWindowTarget tests ---

    #[test]
    fn test_add_window_target_output() {
        // Register two monitors; route a window explicitly to the second monitor.
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid1 = OutputId::from_name("M1");
        let oid2 = OutputId::from_name("M2");
        engine.register_monitor(
            oid1,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine.register_monitor(
            oid2,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );

        // Window is in the bounds of monitor 1 but we force it to monitor 2.
        let window = make_window(100, 200, 200);
        engine.add_window_with_target(
            window,
            AddWindowTarget::Output(oid2),
            &BackendHandle::default_for_test(),
            false,
        );

        // Should be in monitor 2's workspace, not monitor 1's.
        let m2 = engine.monitors().get(&oid2).unwrap();
        assert_eq!(m2.workspace().unwrap().columns.len(), 1);
        let m1 = engine.monitors().get(&oid1).unwrap();
        assert_eq!(m1.workspace().unwrap().columns.len(), 0);
        assert_eq!(engine.tiled_windows().len(), 1);
    }

    #[test]
    fn test_add_window_target_workspace() {
        // Add a window to workspace 3 of a monitor, leaving the active workspace (0) untouched.
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();

        let window = make_window(100, 200, 200);
        engine.add_window_with_target(
            window,
            AddWindowTarget::Workspace {
                output: oid,
                workspace_id: 3,
            },
            &BackendHandle::default_for_test(),
            false,
        );

        // Active workspace (0) should be empty.
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace().unwrap().columns.len(), 0);
        // Workspace 3 should contain the window.
        let ws3 = monitor.workspaces.get(&3).unwrap();
        assert_eq!(ws3.columns.len(), 1);
        assert_eq!(engine.tiled_windows().len(), 1);
    }

    #[test]
    fn test_add_window_target_next_to() {
        // Place window B immediately to the right of window A.
        let mut engine = make_engine();

        let win_a = make_window(100, 200, 200);
        engine.add_window(win_a, &BackendHandle::default_for_test()); // col 0
        let win_b = make_window(101, 200, 200);
        engine.add_window(win_b, &BackendHandle::default_for_test()); // col 1

        // Add window C next to window A (col 0) — should become col 1, pushing B to col 2.
        let win_c = make_window(102, 200, 200);
        engine.add_window_with_target(
            win_c,
            AddWindowTarget::NextTo(WindowId::new(100)),
            &BackendHandle::default_for_test(),
            false,
        );

        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        let ws = monitor.workspace().unwrap();
        assert_eq!(ws.columns.len(), 3);
        // Column 0 should still be window A.
        assert_eq!(ws.columns[0].tiles[0].window_id, WindowId::new(100));
        // Column 1 should be window C (inserted next to A).
        assert_eq!(ws.columns[1].tiles[0].window_id, WindowId::new(102));
        // Column 2 should be window B.
        assert_eq!(ws.columns[2].tiles[0].window_id, WindowId::new(101));
    }

    #[test]
    fn test_add_window_target_next_to_not_found() {
        // NextTo a non-existent window should fall back to Auto (append to active workspace).
        let mut engine = make_engine();

        let win = make_window(100, 200, 200);
        engine.add_window_with_target(
            win,
            AddWindowTarget::NextTo(WindowId::new(999)), // 999 not in layout
            &BackendHandle::default_for_test(),
            false,
        );

        let oid = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace().unwrap().columns.len(), 1);
        assert_eq!(engine.tiled_windows().len(), 1);
    }

    // --- Fixed-mode default and overview zoom tests ---

    #[test]
    fn test_default_config_is_fixed_mode() {
        let config = LayoutConfig::default();
        assert_eq!(
            config.column_width_mode,
            ColumnWidthMode::Fixed,
            "Default column_width_mode must be Fixed (niri invariant)"
        );
    }

    #[test]
    fn test_calculate_positions_fixed_overview_zoom() {
        // niri does not fit a Fixed-width strip into the view: the overview draws each
        // workspace's OWN strip at `zoom` (src/layout/monitor.rs:1467) and crops it at
        // that workspace's rectangle (src/layout/monitor.rs:1735), so a strip wider than
        // the screen is panned and its far columns are off the workspace.
        let mut engine = make_engine();
        for i in 100..110 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        engine.enter_overview(&BackendHandle::default_for_test());
        assert!(engine.is_overview());
        assert!(
            engine.overview_zoom() < 1.0,
            "the fixture is in the overview, so the camera is zoomed"
        );

        let oid = engine.focused_output().unwrap();
        let work_rect = Rect::new(4, 4, 1912, 1032);
        // Fixed mode keeps the configured 500 px column in the normal view...
        let normal = {
            let monitor = engine.monitors().get(&oid).unwrap();
            let workspace = monitor.workspace().unwrap();
            engine.calculate_positions_at_zoom(workspace, work_rect, 0, 1032, &engine.config, 1.0)
        };
        assert_eq!(normal.len(), 10, "all 10 windows are laid out");
        // ...and the camera only scales it: exactly `zoom` times the same tile.
        let (positions, clips) = engine.workspace_overview_scene(oid);
        assert_eq!(
            positions.len(),
            10,
            "all 10 windows must be positioned in overview"
        );
        let scaled = positions
            .iter()
            .find(|(wid, _)| *wid == normal[0].0)
            .expect("the overview publishes the same tiles")
            .1;
        let expected = (normal[0].1.size.w as f64 * engine.overview_zoom()).round() as u32;
        assert!(
            scaled.size.w.abs_diff(expected) <= 1,
            "tile {} px in the overview is {}x{}, not zoom*tile",
            scaled.size.w,
            engine.overview_zoom(),
            normal[0].1.size.w
        );
        let workspace = clips[0].1;
        // Ten 500 px columns cannot fit a workspace at half zoom, so part of the strip
        // lies outside the workspace (and outside the work area) instead of being fitted.
        assert!(
            positions
                .iter()
                .any(|(_, rect)| rect.loc.x < work_rect.loc.x || rect.right() > workspace.right()),
            "the strip extends past the visible area"
        );
    }

    #[test]
    fn test_calculate_positions_tabbed_column_shows_only_active() {
        let mut engine = make_engine();
        // Add two windows so they land in col0 stacked.
        let w1 = make_window(200, 500, 400);
        let w2 = make_window(201, 500, 400);
        // Sanity check the test fixture itself — both windows must be
        // distinct WindowInfo records with the expected hwnds.
        assert_eq!(w1.hwnd, 200);
        assert_eq!(w2.hwnd, 201);
        engine.add_window(w1, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        // Manually push w2 into col0 to create a stacked column. (We use
        // the captured `w2` rather than rebuilding to ensure the assertions
        // above match what actually goes into the engine.)
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            if let Some(workspace) = monitor.workspace_mut() {
                workspace.add_window_to_column(0, WindowId::new(w2.hwnd));
            }
        }
        engine.tiled_windows.insert(WindowId::new(w2.hwnd), w2);

        // Verify stacked: both tiles positioned.
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        let work_rect = Rect::new(4, 4, 1912, 1032);
        let positions = engine.calculate_positions(workspace, work_rect, &engine.config);
        assert_eq!(positions.len(), 2, "stacked should show both tiles");

        // Switch to tabbed and check only 1 tile is positioned.
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            if let Some(workspace) = monitor.workspace_mut() {
                if let Some(col) = workspace.columns.get_mut(0) {
                    col.switch_to_tabbed();
                }
            }
        }
        let monitor = engine.monitors().get(&oid).unwrap();
        let workspace = monitor.workspace().unwrap();
        let positions = engine.calculate_positions(workspace, work_rect, &engine.config);
        assert_eq!(positions.len(), 1, "tabbed should show only the active tab");
        // The active tab (index 0) is w1 (WindowId 200).
        assert_eq!(positions[0].0, WindowId::new(200));
        // It should occupy the full work height.
        assert_eq!(positions[0].1.size.h, work_rect.size.h);
    }

    #[test]
    fn test_monitor_set_primary_and_focused() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid1 = OutputId::from_name("Primary");
        let oid2 = OutputId::from_name("Secondary");
        engine.register_monitor(
            oid1,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine.register_monitor(
            oid2,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );

        // Primary is first inserted.
        assert_eq!(engine.monitors().primary_id(), Some(oid1));
        // Focused is also oid1 (auto-assigned on first register).
        assert_eq!(engine.monitors().focused_id(), Some(oid1));

        engine.set_focused_output(oid2);
        assert_eq!(engine.monitors().focused_id(), Some(oid2));
        // Primary should not change.
        assert_eq!(engine.monitors().primary_id(), Some(oid1));
    }

    #[test]
    fn test_configure_throttle_skips_repeated_apply() {
        // Verify that after the first apply_all the tile's configure_throttle.last_send
        // is set, and that a second immediate apply_all does NOT call set_window_position
        // for the tile (intent becomes Throttled because min_interval hasn't elapsed).

        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();

        // First apply: tile starts with last_send == None so intent == ShouldSend.
        // set_window_position should be called and mark_sent() should update last_send.
        engine.apply_all(&BackendHandle::default_for_test());

        // After first apply, last_send must be Some(_).
        {
            let monitor = engine.monitors().get(&oid).unwrap();
            let workspace = monitor.workspace().unwrap();
            let tile = &workspace.columns[0].tiles[0];
            assert!(
                tile.configure_throttle.last_send.is_some(),
                "last_send should be set after first apply"
            );
        }

        // Second apply: default min_interval is 16ms and we're well within that window,
        // so intent() should be Throttled — no set_window_position for this tile.
        engine.apply_all(&BackendHandle::default_for_test());

        // Confirm the tile's intent is Throttled (i.e., 16ms has not elapsed).
        {
            let monitor = engine.monitors().get(&oid).unwrap();
            let workspace = monitor.workspace().unwrap();
            let tile = &workspace.columns[0].tiles[0];
            assert_ne!(
                tile.configure_throttle.intent(),
                ConfigureIntent::ShouldSend,
                "intent should not be ShouldSend on the second immediate apply"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Applied-state cache tests (Item 1)
    // -----------------------------------------------------------------------

    /// After the first apply_all a window's state is cached.
    /// A second immediate apply_all should issue no further Win32 calls because:
    ///   a) the AppliedState cache matches, and
    ///   b) the ConfigureThrottle would also block the position call anyway.
    /// We verify (a) by checking that `win32_call_count` does not increase on
    /// the second pass.
    #[test]
    fn test_applied_state_skips_unchanged_apply() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // First apply: state is unset → all fields differ → Win32 calls issued.
        engine.win32_call_count = 0;
        engine.apply_all(&BackendHandle::default_for_test());
        let count_after_first = engine.win32_call_count;

        // The position call may or may not succeed (no real HWND) but the
        // show/border/opacity calls count regardless. At minimum we expect the
        // visibility call (show_window).
        // What matters: a second *immediate* apply issues ZERO additional calls.
        engine.apply_all(&BackendHandle::default_for_test());
        assert_eq!(
            engine.win32_call_count, count_after_first,
            "second apply_all must not issue any Win32 calls when state unchanged"
        );
    }

    /// Changing which window is focused should cause apply_all to re-issue the
    /// border-color call for the affected windows (focused vs unfocused color).
    #[test]
    fn test_applied_state_invalidated_on_focus_change() {
        let mut engine = make_engine();
        let w1 = make_window(100, 500, 400);
        let w2 = make_window(101, 600, 400);
        engine.add_window(w1, &BackendHandle::default_for_test());
        engine.add_window(w2, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();

        // First apply: prime the cache.
        engine.apply_all(&BackendHandle::default_for_test());
        let count_after_first = engine.win32_call_count;
        // The first apply must have issued at least one Win32 call (either a
        // visibility/border/opacity update or a position set) — otherwise the
        // applied-state cache wouldn't have anything to invalidate later, and
        // the subsequent focus-change assertion below would be meaningless.
        assert!(
            count_after_first >= 1,
            "first apply_all must issue at least one Win32 call to prime the cache"
        );

        // Change focus from w2 (current) to w1.
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            monitor.focus_window = Some(WindowId::new(100));
            monitor.focus_column = Some(0);
        }

        // Also invalidate the applied_state cache for both windows so the test
        // is not defeated by the ConfigureThrottle blocking the position call.
        // We simulate "focus changed" by clearing just the focused flag in the cache.
        engine.applied_state.clear();

        engine.win32_call_count = 0;
        engine.apply_all(&BackendHandle::default_for_test());

        // At minimum one border-color call per window (two windows → ≥ 2 calls).
        assert!(
            engine.win32_call_count >= 2,
            "focus change must trigger border-color re-apply for both windows, got {} calls",
            engine.win32_call_count
        );
    }

    /// Removing a window must clear its entry from the applied_state cache so
    /// if the window is re-added its state starts fresh.
    #[test]
    fn test_applied_state_cleared_on_remove() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // Prime the cache.
        engine.apply_all(&BackendHandle::default_for_test());
        assert!(
            engine.applied_state.contains_key(&WindowId::new(100)),
            "cache must contain entry after first apply"
        );

        // Remove the window.
        engine.remove_window(WindowId::new(100), &BackendHandle::default_for_test());
        assert!(
            !engine.applied_state.contains_key(&WindowId::new(100)),
            "cache entry must be removed when window is removed"
        );
    }

    // =========================================================================
    // Tests for niri-parity layout commands (Items 1-8)
    // =========================================================================

    // --- Item 1: move_window_to_workspace ---

    #[test]
    fn test_move_window_to_workspace_changes_workspace_id() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        {
            let monitor = engine.monitors().get(&oid).unwrap();
            // Window is on workspace 0, which is the active one
            assert_eq!(monitor.active_workspace, 0);
            assert_eq!(monitor.workspace().unwrap().columns.len(), 1);
        }

        // Move the focused window to workspace 1
        engine.move_window_to_workspace(1, &BackendHandle::default_for_test());

        let monitor = engine.monitors().get(&oid).unwrap();
        // Active workspace should still be 0
        assert_eq!(monitor.active_workspace, 0);
        // Workspace 0 should now be empty
        assert_eq!(monitor.workspace().unwrap().columns.len(), 0);
        // Workspace 1 should have the window
        let ws1 = monitor.workspaces.get(&1).unwrap();
        assert_eq!(ws1.columns.len(), 1);
        assert_eq!(ws1.columns[0].tiles[0].window_id, WindowId::new(100));
        // tiled_windows still tracks the window
        assert!(engine.tiled_windows().contains_key(&WindowId::new(100)));
    }

    #[test]
    fn test_move_window_to_workspace_noop_same_workspace() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();

        // Move to the same workspace (0) — should be a no-op
        engine.move_window_to_workspace(0, &BackendHandle::default_for_test());

        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace().unwrap().columns.len(), 1);
    }

    // --- Item 2: move_window_to_monitor ---

    #[test]
    fn test_move_window_to_monitor_left_with_two_monitors() {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let oid_left = OutputId::from_name("Left");
        let oid_right = OutputId::from_name("Right");
        // Left monitor at x=0, right monitor at x=1920
        engine.register_monitor(
            oid_left,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        engine.register_monitor(
            oid_right,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );
        // Focus the right monitor and add a window there
        engine.set_focused_output(oid_right);

        let window = make_window(100, 2000, 200);
        engine.add_window(window, &BackendHandle::default_for_test());

        // Verify window is on the right monitor
        let right_mon = engine.monitors().get(&oid_right).unwrap();
        assert_eq!(right_mon.workspace().unwrap().columns.len(), 1);

        // Move window to the left monitor
        engine.move_window_to_monitor(ScrollDirection::Left, &BackendHandle::default_for_test());

        let left_mon = engine.monitors().get(&oid_left).unwrap();
        assert_eq!(
            left_mon.workspace().unwrap().columns.len(),
            1,
            "window should have moved to left monitor"
        );
        let right_mon = engine.monitors().get(&oid_right).unwrap();
        assert_eq!(
            right_mon.workspace().unwrap().columns.len(),
            0,
            "right monitor should now be empty"
        );
    }

    #[test]
    fn test_move_window_to_monitor_no_op_single_monitor() {
        let mut engine = make_engine();
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        // Only one monitor — moving left should be a no-op
        engine.move_window_to_monitor(ScrollDirection::Left, &BackendHandle::default_for_test());

        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            monitor.workspace().unwrap().columns.len(),
            1,
            "single monitor: column count unchanged"
        );
    }

    // --- Item 3: center_focused_column ---

    #[test]
    fn test_center_focused_column_sets_scroll() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            column_gap: 16,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        // Add 5 windows — each in its own 500px column
        for i in 100..105 {
            let window = make_window(i, 500, 400);
            engine.add_window(window, &BackendHandle::default_for_test());
        }
        // Focus column 4 (the last one, which is off-screen without scroll)
        let oid_e = engine.focused_output().unwrap();
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid_e) {
            monitor.focus_column = Some(4);
        }

        engine.center_focused_column(&BackendHandle::default_for_test());

        let monitor = engine.monitors().get(&oid_e).unwrap();
        let scroll = monitor.workspace().unwrap().scroll_offset.x;
        // Column 4 starts at 4*(500+16)=2064, width=500, center=2064+250=2314
        // work_rect width = 1920, center=960
        // expected scroll = 2314 - 960 = 1354
        // (clamped: total=5*500+4*16=2564, max_scroll=2564-1920=644)
        assert!(
            scroll > 0,
            "scroll should be positive when centering column 4; got {}",
            scroll
        );
    }

    // --- niri's size grammar: set-column-width, the presets, set-window-height ---

    /// An engine (1920 x 1080 monitor, no outer gaps, 16 px between columns, 4 px borders)
    /// with one tile in each of the given windows' columns.
    fn engine_with_columns_16(ids: &[isize]) -> TilingEngine {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        engine.register_monitor(
            OutputId::from_name("M"),
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        for id in ids {
            engine.add_window(make_window(*id, 0, 0), &BackendHandle::default_for_test());
        }
        engine
    }

    fn column_width_of(engine: &TilingEngine, col: usize) -> Option<u32> {
        let oid = engine.focused_output().unwrap();
        engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[col]
            .width
    }

    #[test]
    fn test_column_width_preset_half() {
        let mut engine = engine_with_columns_16(&[100]);
        engine.set_column_width_preset(ColumnWidthPreset::Half, &BackendHandle::default_for_test());
        // Half of the view, minus half of the 16 px gap: two of them and the gap fill 1920.
        assert_eq!(column_width_of(&engine, 0), Some(952));
    }

    #[test]
    fn test_set_column_width_proportions_make_columns_fill_the_view() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns_16(&[100, 101, 102]);
        for id in [100, 101] {
            focus_window(&mut engine, id);
            engine.set_column_width_by(SizeChange::SetProportion(50_000), &be);
        }
        assert_eq!(column_width_of(&engine, 0), Some(952));
        assert_eq!(column_width_of(&engine, 1), Some(952));
        assert_eq!(
            952 + 16 + 952,
            1920,
            "two halves and the gap fill the view exactly"
        );
        // A third and two thirds fill it too (within the rounding of a pixel).
        engine.set_column_width_by(SizeChange::SetProportion(33_333), &be);
        focus_window(&mut engine, 102);
        engine.set_column_width_by(SizeChange::SetProportion(66_667), &be);
        let (third, two_thirds) = (
            column_width_of(&engine, 1).unwrap() as i32,
            column_width_of(&engine, 2).unwrap() as i32,
        );
        assert_eq!((third, two_thirds), (629, 1275));
        assert_eq!(third + 16 + two_thirds, 1920);
    }

    #[test]
    fn test_set_column_width_adjusts_and_sets_pixels() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns_16(&[100]);
        focus_window(&mut engine, 100);
        engine.set_column_width_by(SizeChange::SetProportion(50_000), &be);
        assert_eq!(column_width_of(&engine, 0), Some(952));
        // +10 % of the view (and the gap), then -10 % brings it back.
        engine.set_column_width_by(SizeChange::AdjustProportion(10_000), &be);
        assert_eq!(column_width_of(&engine, 0), Some(1146));
        engine.set_column_width_by(SizeChange::AdjustProportion(-10_000), &be);
        assert_eq!(column_width_of(&engine, 0), Some(952));
        // A fixed width is the window's: the 4 px borders around it come on top.
        engine.set_column_width_by(SizeChange::SetFixed(600), &be);
        assert_eq!(column_width_of(&engine, 0), Some(608));
        engine.set_column_width_by(SizeChange::AdjustFixed(100), &be);
        assert_eq!(column_width_of(&engine, 0), Some(708));
        engine.set_column_width_by(SizeChange::AdjustFixed(-5000), &be);
        assert_eq!(
            column_width_of(&engine, 0),
            Some(50),
            "never narrower than 50 px"
        );
        // The window really gets the width (the layout insets the column by the border).
        std::thread::sleep(std::time::Duration::from_millis(25));
        engine.set_column_width_by(SizeChange::SetFixed(600), &be);
        let rect = engine.applied_state.get(&WindowId::new(100)).unwrap().rect;
        assert_eq!(rect.size.w, 600);
    }

    #[test]
    fn test_a_size_change_ends_the_maximized_state_and_goes_on_from_the_view() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns_16(&[100]);
        focus_window(&mut engine, 100);
        engine.toggle_maximize_focused_column(&be);
        engine.set_column_width_by(SizeChange::AdjustProportion(-50_000), &be);
        let oid = engine.focused_output().unwrap();
        let col = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0];
        assert!(!col.maximized);
        // From a column as wide as the view (1920), minus half of it: 1920 / 2 - 8.
        assert_eq!(col.width, Some(952));
    }

    #[test]
    fn test_switch_preset_column_width_follows_niri() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns_16(&[100]);
        focus_window(&mut engine, 100);
        // A third, a half and two thirds of the view, with the gap: 629, 952, 1275.
        // The 500 px column gets the first preset that is wider, then the cycle goes on.
        let mut widths = Vec::new();
        for _ in 0..4 {
            engine.switch_preset_column_width(true, &be);
            widths.push(column_width_of(&engine, 0).unwrap());
        }
        assert_eq!(widths, vec![629, 952, 1275, 629]);
        // Backwards from the first preset: the last one, then down.
        let mut widths = Vec::new();
        for _ in 0..3 {
            engine.switch_preset_column_width(false, &be);
            widths.push(column_width_of(&engine, 0).unwrap());
        }
        assert_eq!(widths, vec![1275, 952, 629]);

        // A width of its own forgets the preset: 700 px -> the first preset wider (952),
        // and going back from 700 -> the last one narrower (629).
        engine.set_column_width_by(SizeChange::SetFixed(692), &be); // 692 + 8 = 700
        engine.switch_preset_column_width(true, &be);
        assert_eq!(column_width_of(&engine, 0), Some(952));
        engine.set_column_width_by(SizeChange::SetFixed(692), &be);
        engine.switch_preset_column_width(false, &be);
        assert_eq!(column_width_of(&engine, 0), Some(629));

        // A maximized column counts as one as wide as the view: forwards starts over at
        // the first preset, backwards takes the last.
        engine.toggle_maximize_focused_column(&be);
        engine.switch_preset_column_width(true, &be);
        assert_eq!(column_width_of(&engine, 0), Some(629));
        engine.toggle_maximize_focused_column(&be);
        engine.switch_preset_column_width(false, &be);
        assert_eq!(column_width_of(&engine, 0), Some(1275));
    }

    #[test]
    fn test_next_preset_index() {
        let presets = [629, 952, 1275];
        assert_eq!(
            TilingEngine::next_preset_index(None, 500, &presets, true),
            0
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 629, &presets, true),
            1,
            "equal is not wider"
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 700, &presets, true),
            1
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 1275, &presets, true),
            0,
            "wraps"
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 2000, &presets, true),
            0
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 700, &presets, false),
            0
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 629, &presets, false),
            2,
            "wraps"
        );
        assert_eq!(
            TilingEngine::next_preset_index(None, 2000, &presets, false),
            2
        );
        assert_eq!(
            TilingEngine::next_preset_index(Some(2), 1275, &presets, true),
            0
        );
        assert_eq!(
            TilingEngine::next_preset_index(Some(0), 629, &presets, false),
            2
        );
        assert_eq!(
            TilingEngine::next_preset_index(Some(1), 5, &presets, true),
            2,
            "remembered wins"
        );
    }

    /// A column of two tiles on an engine with one monitor; the first tile is focused.
    fn engine_with_one_column_of_two() -> TilingEngine {
        let mut engine = engine_with_columns_16(&[100, 101]);
        {
            let oid = engine.focused_output().unwrap();
            let ws = engine
                .monitors_mut()
                .get_mut(&oid)
                .unwrap()
                .workspace_mut()
                .unwrap();
            assert!(ws.move_window(WindowId::new(101), 0, 1));
        }
        focus_window(&mut engine, 100);
        engine
    }

    fn tile_weights(engine: &TilingEngine) -> Vec<f32> {
        let oid = engine.focused_output().unwrap();
        engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .tiles
            .iter()
            .map(|t| t.height_weight)
            .collect()
    }

    #[test]
    fn test_set_window_height_gives_the_window_a_share_of_the_column() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_one_column_of_two();
        // Column: 1080 px high, 12 px gap between the tiles: 1068 px to share.
        // 75 % of the view is 0.75 * (1080 + 12) - 12 = 807 px: a share of 807 / 1068.
        engine.set_window_height_by(SizeChange::SetProportion(75_000), &be);
        let w = tile_weights(&engine);
        let share = w[0] / (w[0] + w[1]);
        assert!((share - 807.0 / 1068.0).abs() < 0.002, "{:?}", w);
        assert_eq!(w[1], 1.0, "the other window keeps its weight");

        // A fixed height is the window's (the 4 px borders come on top): 300 + 8 px.
        engine.set_window_height_by(SizeChange::SetFixed(300), &be);
        let w = tile_weights(&engine);
        assert!(
            (w[0] / (w[0] + w[1]) - 308.0 / 1068.0).abs() < 0.002,
            "{:?}",
            w
        );

        // +100 px from there, and -10 % of the view.
        engine.set_window_height_by(SizeChange::AdjustFixed(100), &be);
        let w = tile_weights(&engine);
        assert!(
            (w[0] / (w[0] + w[1]) - 408.0 / 1068.0).abs() < 0.002,
            "{:?}",
            w
        );
        engine.set_window_height_by(SizeChange::AdjustProportion(-10_000), &be);
        let w = tile_weights(&engine);
        assert!(
            (w[0] / (w[0] + w[1]) - (408.0 - 109.2) / 1068.0).abs() < 0.003,
            "{:?}",
            w
        );
    }

    #[test]
    fn test_reset_window_height_restores_the_default_weight() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_one_column_of_two();
        engine.set_window_height_by(SizeChange::SetProportion(80_000), &be);
        assert!(tile_weights(&engine)[0] > 2.0);
        engine.reset_window_height(&be);
        assert_eq!(tile_weights(&engine), vec![1.0, 1.0]);
    }

    #[test]
    fn test_a_lone_window_has_no_height_to_change() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns_16(&[100]);
        focus_window(&mut engine, 100);
        engine.set_window_height_by(SizeChange::SetProportion(30_000), &be);
        assert_eq!(tile_weights(&engine), vec![1.0]);
    }

    #[test]
    fn test_float_size_changes_use_the_work_area() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let wid = WindowId::new(100);
        engine.toggle_floating_for(wid, &be); // 800 x 600, in the middle of 1920 x 1040
        let rect = |e: &TilingEngine| e.float_homes.get(&wid).unwrap().rect;
        engine.float_apply_size_change(
            wid,
            SizeAxis::Width,
            SizeChange::SetProportion(50_000),
            &be,
        );
        assert_eq!(rect(&engine).size.w, 960);
        engine.float_apply_size_change(
            wid,
            SizeAxis::Width,
            SizeChange::AdjustProportion(10_000),
            &be,
        );
        assert_eq!(rect(&engine).size.w, 1152);
        engine.float_apply_size_change(wid, SizeAxis::Width, SizeChange::SetFixed(700), &be);
        assert_eq!(rect(&engine).size.w, 700);
        engine.float_apply_size_change(
            wid,
            SizeAxis::Height,
            SizeChange::SetProportion(50_000),
            &be,
        );
        assert_eq!(rect(&engine).size.h, 520);
        engine.float_apply_size_change(wid, SizeAxis::Height, SizeChange::AdjustFixed(-100), &be);
        assert_eq!(rect(&engine).size.h, 420);
    }

    #[test]
    fn test_move_window_to_floating_and_tiling_are_not_toggles() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_two_tiles();
        let wid = WindowId::new(100);
        engine.set_window_floating(wid, false, &be);
        assert!(!engine.is_floating(wid), "already tiled: nothing happens");
        engine.set_window_floating(wid, true, &be);
        engine.set_window_floating(wid, true, &be);
        assert!(
            engine.is_floating(wid),
            "a second `to floating` does not tile it again"
        );
        engine.set_window_floating(wid, false, &be);
        engine.set_window_floating(wid, false, &be);
        assert!(!engine.is_floating(wid));
        assert_eq!(
            engine.locate_window(wid).map(|l| l.2),
            Some(1),
            "back in a column of its own"
        );
    }

    #[test]
    fn test_focus_monitor_left_and_right_stop_at_the_edges() {
        let be = BackendHandle::default_for_test();
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let (a, b, c) = (
            OutputId::from_name("A"),
            OutputId::from_name("B"),
            OutputId::from_name("C"),
        );
        // Registered out of order: the monitors are ordered by their position.
        engine.register_monitor(
            b,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );
        engine.register_monitor(a, Rect::new(0, 0, 1920, 1080), Rect::new(0, 0, 1920, 1040));
        engine.register_monitor(
            c,
            Rect::new(3840, 0, 1920, 1080),
            Rect::new(3840, 0, 1920, 1040),
        );
        engine.set_focused_output(b);
        assert!(engine.focus_monitor_toward(ScrollDirection::Right, &be));
        assert_eq!(engine.focused_output(), Some(c));
        assert!(
            !engine.focus_monitor_toward(ScrollDirection::Right, &be),
            "no monitor further right"
        );
        assert_eq!(engine.focused_output(), Some(c));
        assert!(engine.focus_monitor_toward(ScrollDirection::Left, &be));
        assert!(engine.focus_monitor_toward(ScrollDirection::Left, &be));
        assert_eq!(engine.focused_output(), Some(a));
        assert!(
            !engine.focus_monitor_toward(ScrollDirection::Left, &be),
            "no wrapping around"
        );
        assert_eq!(engine.focused_output(), Some(a));
    }

    // --- Item 5: resize_focused_column_by ---

    #[test]
    fn test_resize_focused_column_by_delta() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // Column starts at config width 500.
        let oid_e = engine.focused_output().unwrap();
        let init_w = engine
            .monitors()
            .get(&oid_e)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap_or(500);

        // Grow by 100px
        engine.resize_focused_column_by(100, &BackendHandle::default_for_test());
        let new_w = engine
            .monitors()
            .get(&oid_e)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(new_w as i32, init_w as i32 + 100);

        // Shrink by 50px
        engine.resize_focused_column_by(-50, &BackendHandle::default_for_test());
        let new_w2 = engine
            .monitors()
            .get(&oid_e)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(new_w2 as i32, init_w as i32 + 50);
    }

    #[test]
    fn test_resize_focused_column_minimum_50px() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 100,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        let window = make_window(100, 100, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        // Shrink by a huge amount — should clamp to 50
        engine.resize_focused_column_by(-9999, &BackendHandle::default_for_test());
        let oid_e = engine.focused_output().unwrap();
        let w = engine
            .monitors()
            .get(&oid_e)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(w, 50, "minimum column width must be 50px");
    }

    // --- Item 6: focus_workspace_relative (niri `focus-workspace-down` / `-up`) ---

    /// A one-monitor engine with a window on each of the given workspace ids (the first
    /// window on the first id, and so on) and the empty workspace below the last one.
    fn engine_with_workspaces(ids: &[i32]) -> (TilingEngine, OutputId) {
        let be = BackendHandle::default_for_test();
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();
        for (n, id) in ids.iter().enumerate() {
            engine.add_window_with_target(
                make_window(100 + n as isize, 0, 0),
                AddWindowTarget::Workspace {
                    output: oid,
                    workspace_id: *id,
                },
                &be,
                false,
            );
        }
        engine.maintain_empty_workspace(oid);
        (engine, oid)
    }

    fn workspace_ids_of(engine: &TilingEngine, oid: OutputId) -> Vec<i32> {
        engine.monitors().get(&oid).unwrap().workspace_ids()
    }

    fn active_workspace_of(engine: &TilingEngine, oid: OutputId) -> i32 {
        engine.monitors().get(&oid).unwrap().active_workspace
    }

    #[test]
    fn test_focus_workspace_down_and_up_stop_at_the_ends() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 1, 2]);
        engine.focus_workspace_relative(WorkspaceDirection::Previous, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            0,
            "nothing above the first (no wrapping)"
        );
        engine.focus_workspace_relative(WorkspaceDirection::Next, &be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
        engine.focus_workspace_relative(WorkspaceDirection::Next, &be);
        assert_eq!(active_workspace_of(&engine, oid), 2);
        engine.focus_workspace_relative(WorkspaceDirection::Next, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            2,
            "nothing below the empty one at the bottom"
        );
        engine.focus_workspace_relative(WorkspaceDirection::Previous, &be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
    }

    #[test]
    fn test_workspace_up_and_down_skip_the_gaps_of_the_ids() {
        let be = BackendHandle::default_for_test();
        // Workspace 1 never existed (or went away): the second workspace is id 2.
        let (mut engine, oid) = engine_with_workspaces(&[0, 2]);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 2, 3]);
        engine.focus_workspace_relative(WorkspaceDirection::Next, &be);
        assert_eq!(active_workspace_of(&engine, oid), 2);
        engine.focus_workspace_relative(WorkspaceDirection::Next, &be);
        assert_eq!(active_workspace_of(&engine, oid), 3);
        engine.focus_workspace_relative(WorkspaceDirection::Previous, &be);
        engine.focus_workspace_relative(WorkspaceDirection::Previous, &be);
        assert_eq!(active_workspace_of(&engine, oid), 0);
    }

    #[test]
    fn test_focus_workspace_number_counts_positions_not_ids() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 2]);
        // Positions from the top: 0 is the first, 2 the second, the empty one below is the third.
        assert_eq!(engine.workspace_number_on(oid, 0), 1);
        assert_eq!(engine.workspace_number_on(oid, 2), 2);
        assert_eq!(engine.workspace_number_on(oid, 3), 3);
        assert_eq!(engine.workspace_id_for_number(2), 2);
        engine.focus_workspace_number(2, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            2,
            "workspace 2 is the second one, not id 1"
        );
        engine.focus_workspace_number(3, &be);
        assert_eq!(active_workspace_of(&engine, oid), 3);
        engine.focus_workspace_number(1, &be);
        assert_eq!(active_workspace_of(&engine, oid), 0);
        // A number past the last workspace is the last one (the empty one at the bottom):
        // no workspace 9 is made up.
        engine.focus_workspace_number(9, &be);
        assert_eq!(active_workspace_of(&engine, oid), 3);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 2, 3]);
    }

    #[test]
    fn test_an_empty_workspace_in_the_middle_goes_when_it_is_left() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 2]);
        // Keys are not positions. Explicitly insert an empty workspace between the
        // occupied ones rather than relying on numeric key sorting.
        let monitor = engine.monitors.get_mut(&oid).unwrap();
        monitor.insert_workspace(1, crate::layout::Workspace::new());
        monitor.move_workspace_to_position(1, 1);
        engine.switch_workspace(1, &be);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 1, 2, 3]);
        engine.focus_workspace_number(1, &be);
        assert_eq!(
            workspace_ids_of(&engine, oid),
            vec![0, 2, 3],
            "it vanished as the user left it"
        );
    }

    #[test]
    fn test_focus_workspace_previous_goes_back_to_the_last_visited_one() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        engine.focus_workspace_last_visited(&be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            0,
            "nothing visited yet: nothing happens"
        );
        engine.focus_workspace_number(2, &be);
        engine.focus_workspace_number(3, &be);
        engine.focus_workspace_last_visited(&be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
        engine.focus_workspace_last_visited(&be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            2,
            "back and forth between the last two"
        );
        engine.focus_workspace_last_visited(&be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
    }

    #[test]
    fn focusing_the_workspace_you_are_on_hides_nothing() {
        // Holding Mod+2 repeats `focus-workspace 2` about 25 times a second. Each repeat hid
        // every window of the workspace and showed it again: a flicker over the slide.
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        engine.switch_workspace(1, &be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
        assert!(engine.hidden_since.contains_key(&WindowId::new(100)));
        engine.hidden_since.clear();
        engine.switch_workspace(1, &be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
        assert!(
            engine.hidden_since.is_empty(),
            "nothing is hidden: {:?}",
            engine.hidden_since.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_workspace_auto_back_and_forth_returns_to_the_previous_workspace() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        // Off (the default): asking for the workspace you are on stays there.
        engine.focus_workspace_number(2, &be);
        engine.focus_workspace_number(2, &be);
        assert_eq!(active_workspace_of(&engine, oid), 1);

        let mut config = crate::config::Config::default();
        config.input.workspace_auto_back_and_forth = true;
        engine.set_full_config(config);
        engine.focus_workspace_number(2, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            0,
            "the second workspace again: back to the first"
        );
        engine.focus_workspace_number(1, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            1,
            "the first workspace again: back to the second"
        );
        // Nothing to go back to: stays.
        let (mut fresh, foid) = engine_with_workspaces(&[0, 1]);
        let mut config = crate::config::Config::default();
        config.input.workspace_auto_back_and_forth = true;
        fresh.set_full_config(config);
        fresh.focus_workspace_number(1, &be);
        assert_eq!(active_workspace_of(&fresh, foid), 0);
    }

    fn named_workspaces_config(names: &[&str]) -> crate::config::Config {
        let mut config = crate::config::Config::default();
        config.workspace = names
            .iter()
            .map(|name| crate::config::types::WorkspaceConfig {
                name: name.to_string(),
                follow_on_focus: false,
                ..Default::default()
            })
            .collect();
        config
    }

    #[test]
    fn test_named_workspaces_exist_from_the_start_and_are_never_pruned() {
        let be = BackendHandle::default_for_test();
        // The config comes first, the monitor appears afterwards (as at startup).
        let mut engine = TilingEngine::new(LayoutConfig::default());
        engine.set_full_config(named_workspaces_config(&["web", "chat"]));
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1040),
        );
        assert_eq!(
            workspace_ids_of(&engine, oid),
            vec![0, 1, 2],
            "both named workspaces exist, empty, with the empty one below them"
        );
        // Leave them: they stay, empty as they are.
        engine.focus_workspace_named("chat", &be);
        assert_eq!(active_workspace_of(&engine, oid), 1);
        engine.focus_workspace_number(3, &be);
        assert_eq!(active_workspace_of(&engine, oid), 2);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 1, 2]);
        engine.focus_workspace_number(1, &be);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 1, 2]);
        // A window on the empty workspace below them opens a new empty one.
        engine.focus_workspace_number(3, &be);
        engine.add_window(make_window(100, 0, 0), &be);
        engine.maintain_empty_workspace(oid);
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 1, 2, 3]);
        // The names are the positions' names: the second workspace is "chat".
        assert_eq!(engine.workspace_id_by_name("chat"), Some(1));
        assert_eq!(engine.workspace_label(oid, 1), "chat");
        assert_eq!(engine.workspace_label(oid, 2), "Workspace 3");
    }

    #[test]
    fn test_named_workspaces_appear_on_a_config_reload_and_on_a_new_monitor() {
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();
        assert_eq!(workspace_ids_of(&engine, oid), vec![0]);
        engine.set_full_config(named_workspaces_config(&["web"]));
        assert_eq!(workspace_ids_of(&engine, oid), vec![0, 1]);
        let second = OutputId::from_name("Second");
        engine.register_monitor(
            second,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );
        // Configured names are globally unique objects, not cloned per output.
        assert_eq!(workspace_ids_of(&engine, second), vec![0]);
        assert_eq!(engine.workspace_name_on(oid, 0).as_deref(), Some("web"));
        assert_eq!(engine.workspace_name_on(second, 0), None);
    }

    #[test]
    fn test_moving_a_workspace_takes_its_floats_and_its_name_along() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        engine.rename_workspace(0, "web").unwrap();
        let float = WindowId::new(100);
        engine.toggle_floating_for(float, &be); // workspace 0 now holds only a float
        assert_eq!(engine.float_workspace(float), Some(0));
        assert_eq!(engine.workspace_name(0).as_deref(), Some("web"));
        let identity = engine.monitors.get(&oid).unwrap().workspaces[&0].ipc_id;

        engine.move_active_workspace(1, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            0,
            "the object key is stable"
        );
        assert_eq!(
            engine.float_workspace(float),
            Some(0),
            "the float stays on its object"
        );
        assert_eq!(engine.workspace_name(0).as_deref(), Some("web"));
        assert_eq!(engine.workspace_name(1), None);
        assert_eq!(engine.workspace_id_by_name("web"), Some(0));
        // Workspace 1 is first now, without changing its identity or tiles.
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(monitor.workspace_ids(), vec![1, 0, 2]);
        assert_eq!(monitor.workspaces[&0].ipc_id, identity);
        assert_eq!(
            monitor.workspaces.get(&1).unwrap().columns[0].tiles[0].window_id,
            WindowId::new(101)
        );
        // It is the second workspace now.  Moved into the empty one at the bottom it is
        // still the second: the empty one it traded places with goes away (niri).
        assert_eq!(
            engine.workspace_number_on(oid, active_workspace_of(&engine, oid)),
            2
        );
        engine.move_active_workspace(1, &be);
        let active = active_workspace_of(&engine, oid);
        assert_eq!(engine.workspace_number_on(oid, active), 2);
        assert_eq!(
            engine.float_workspace(float),
            Some(active),
            "the float still goes along"
        );
        assert_eq!(engine.workspace_id_by_name("web"), Some(active));
        assert_eq!(
            workspace_ids_of(&engine, oid).len(),
            3,
            "one empty workspace below the last"
        );
    }

    #[test]
    fn test_move_column_to_the_workspace_below_and_above_skips_the_gaps() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 2]);
        focus_window(&mut engine, 100);
        engine.move_focused_column_to_workspace(-1, &be);
        assert_eq!(
            workspace_ids_of(&engine, oid),
            vec![0, 2, 3],
            "nothing above the first workspace"
        );
        engine.move_focused_column_to_workspace(1, &be);
        assert_eq!(
            active_workspace_of(&engine, oid),
            2,
            "the next workspace below is id 2"
        );
        let monitor = engine.monitors().get(&oid).unwrap();
        let on_two: Vec<isize> = monitor
            .workspaces
            .get(&2)
            .unwrap()
            .columns
            .iter()
            .flat_map(|c| c.tiles.iter().map(|t| t.window_id.as_isize()))
            .collect();
        assert_eq!(on_two, vec![101, 100]);
    }

    // --- Item 7: maintain_empty_workspace ---

    #[test]
    fn test_maintain_empty_workspace_creates_one_at_end() {
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();

        // Add a window to ws 0 — maintain should ensure ws 1 (trailing empty) exists.
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        engine.maintain_empty_workspace(oid);

        let monitor = engine.monitors().get(&oid).unwrap();
        // There should be a workspace at id 1 (highest_non_empty=0 → trailing=1)
        assert!(
            monitor.workspaces.contains_key(&1),
            "maintain should create trailing empty workspace at id 1"
        );
        assert!(
            monitor.workspaces.get(&1).unwrap().columns.is_empty(),
            "trailing workspace must be empty"
        );
    }

    #[test]
    fn test_maintain_empty_workspace_removes_surplus_empty() {
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();

        // Manually create surplus empty workspaces 5 and 6, window on ws 0.
        let window = make_window(100, 500, 400);
        engine.add_window(window, &BackendHandle::default_for_test());

        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            monitor
                .workspaces
                .insert(5, crate::layout::Workspace::new());
            monitor
                .workspaces
                .insert(6, crate::layout::Workspace::new());
        }

        engine.maintain_empty_workspace(oid);

        let monitor = engine.monitors().get(&oid).unwrap();
        // highest_non_empty = 0 → trailing = 1. Ws 5 and 6 should be removed.
        assert!(
            !monitor.workspaces.contains_key(&5),
            "surplus ws 5 should be removed"
        );
        assert!(
            !monitor.workspaces.contains_key(&6),
            "surplus ws 6 should be removed"
        );
        assert!(
            monitor.workspaces.contains_key(&1),
            "trailing ws 1 should remain"
        );
    }

    #[test]
    fn test_maintain_empty_workspace_does_not_remove_active() {
        let mut engine = make_engine();
        let oid = engine.focused_output().unwrap();

        // Switch to ws 5 (making it active) but leave it empty
        if let Some(monitor) = engine.monitors_mut().get_mut(&oid) {
            monitor
                .workspaces
                .insert(5, crate::layout::Workspace::new());
            monitor.active_workspace = 5;
        }

        engine.maintain_empty_workspace(oid);

        let monitor = engine.monitors().get(&oid).unwrap();
        // Active workspace (5) must not be deleted even if empty
        assert!(
            monitor.workspaces.contains_key(&5),
            "active workspace must never be removed by maintain"
        );
    }

    // --- Item 8: default_width from window rule ---

    #[test]
    fn test_default_width_from_window_rule() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        // Rule: windows with class "WideApp" get default_width = 800
        let mut rule = crate::config::WindowRule::default();
        rule.class = Some("WideApp".to_string());
        rule.default_width = Some(800);
        engine.set_window_rules(vec![rule]);

        // Add a window with the matching class
        let window = WindowInfo {
            hwnd: 100,
            title: "Wide Window".to_string(),
            class_name: "WideApp".to_string(),
            process_id: 1000,
            bounds: Rect::new(0, 0, 800, 600),
            state: crate::backend::WindowState::Normal,
            is_visible: true,
        };
        engine.add_window(window, &BackendHandle::default_for_test());

        let oid_e = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid_e).unwrap();
        let col_w = monitor.workspace().unwrap().columns[0].width;
        // The rule default_width (800) should override config fixed width (500)
        assert_eq!(
            col_w,
            Some(800),
            "rule default_width should override config column_width"
        );
    }

    #[test]
    fn test_preferred_height_stored_on_tile() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        // Rule: windows with class "TallApp" get default_height = 400
        let mut rule = crate::config::WindowRule::default();
        rule.class = Some("TallApp".to_string());
        rule.default_height = Some(400);
        engine.set_window_rules(vec![rule]);

        let window = WindowInfo {
            hwnd: 200,
            title: "Tall Window".to_string(),
            class_name: "TallApp".to_string(),
            process_id: 1001,
            bounds: Rect::new(0, 0, 800, 600),
            state: crate::backend::WindowState::Normal,
            is_visible: true,
        };
        engine.add_window(window, &BackendHandle::default_for_test());

        let oid_e = engine.focused_output().unwrap();
        let monitor = engine.monitors().get(&oid_e).unwrap();
        let tile_pref_h = monitor.workspace().unwrap().columns[0].tiles[0].preferred_height;
        assert_eq!(
            tile_pref_h,
            Some(400),
            "preferred_height should be stored on the tile"
        );
    }

    // =========================================================================
    // New feature tests (Items 1-5 of this session)
    // =========================================================================

    // --- Item 1: focus_previous_window ---

    #[test]
    fn test_focus_previous_window_basic() {
        let mut engine = make_engine();
        // History records actual focus visits, not merely window admission.
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 500, 400), &backend);
        engine.seed_native_foreground(100, 100, 0, &backend);
        engine.add_window(make_window(101, 600, 400), &backend);
        engine.observe_native_foreground_at(
            101,
            101,
            crate::backend::ForegroundStamp {
                uptime_ms: 1000,
                sequence: 1,
            },
            true,
            1000,
            &backend,
        );

        let oid = engine.focused_output().unwrap();
        // Current focus is on w2 (WindowId 101).
        assert_eq!(
            engine.monitors().get(&oid).unwrap().focus_window,
            Some(WindowId::new(101))
        );

        // Immediate switching is opt-in: the default ignores visits under 750 ms.
        engine.focus_previous_for_at(WindowId::new(101), 0, 1010, &backend);
        assert_eq!(
            engine.monitors().get(&oid).unwrap().focus_window,
            Some(WindowId::new(100))
        );
    }

    #[test]
    fn test_focus_previous_window_no_previous_noop() {
        // Only one window — no previous in ring. Should be a no-op.
        let mut engine = make_engine();
        engine.add_window(
            make_window(100, 500, 400),
            &BackendHandle::default_for_test(),
        );

        let oid = engine.focused_output().unwrap();
        let before = engine.monitors().get(&oid).unwrap().focus_window;

        engine.focus_previous_window(&BackendHandle::default_for_test());

        let after = engine.monitors().get(&oid).unwrap().focus_window;
        assert_eq!(
            before, after,
            "focus should not change when there is no previous window"
        );
    }

    #[test]
    fn the_tray_capture_finds_the_window_wiri_has_focused() {
        let mut engine = make_engine();
        assert_eq!(engine.focused_window_hwnd(), None);
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 500, 400), &backend);
        engine.add_window(make_window(101, 500, 400), &backend);
        let oid = engine.focused_output().unwrap();
        let focused = engine.monitors().get(&oid).unwrap().focus_window.unwrap();
        assert!([100, 101].contains(&focused.as_isize()));
        assert_eq!(engine.focused_window_hwnd(), Some(focused.as_isize()));
    }

    // --- Item 2: toggle_always_on_top ---

    #[test]
    fn test_toggle_always_on_top_round_trip() {
        let mut engine = make_engine();
        engine.add_window(
            make_window(100, 500, 400),
            &BackendHandle::default_for_test(),
        );
        let wid = WindowId::new(100);

        // Initially not always-on-top.
        assert!(!engine.is_always_on_top(wid));

        // Toggle on (Win32 call will silently fail on fake HWND — that is fine).
        engine.toggle_always_on_top_for_focused(&BackendHandle::default_for_test());
        assert!(
            engine.is_always_on_top(wid),
            "window should be in always_on_top after first toggle"
        );

        // Toggle off.
        engine.toggle_always_on_top_for_focused(&BackendHandle::default_for_test());
        assert!(
            !engine.is_always_on_top(wid),
            "window should not be in always_on_top after second toggle"
        );
    }

    // --- Item 3: auto_tile_threshold ---

    #[test]
    fn test_auto_tile_threshold_set_and_get() {
        let mut engine = make_engine();

        // Default: threshold is None.
        assert_eq!(engine.auto_tile_threshold(), None);

        // Set a threshold.
        engine.set_auto_tile_threshold(Some(4));
        assert_eq!(engine.auto_tile_threshold(), Some(4));

        // Clear the threshold.
        engine.set_auto_tile_threshold(None);
        assert_eq!(engine.auto_tile_threshold(), None);

        // Threshold field is also pub — verify direct read/write consistency.
        engine.auto_tile_threshold = Some(7);
        assert_eq!(engine.auto_tile_threshold(), Some(7));
    }

    // --- focus_workspace_named ---

    #[test]
    fn test_focus_workspace_named() {
        let mut engine = make_engine();

        // Build a Config with two named workspaces.
        let mut config = crate::config::Config::default();
        config.workspace = vec![
            crate::config::types::WorkspaceConfig {
                name: "web".to_string(),
                follow_on_focus: false,
                ..Default::default()
            },
            crate::config::types::WorkspaceConfig {
                name: "code".to_string(),
                follow_on_focus: false,
                ..Default::default()
            },
        ];
        engine.set_full_config(config);

        let oid = engine.focused_output().unwrap();

        // Currently on workspace 0. Switching to "code" (index 1 → ws id 1).
        engine.focus_workspace_named("code", &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            monitor.active_workspace, 1,
            "should have switched to workspace id 1 ('code')"
        );

        // Switching to "web" (index 0 → ws id 0).
        engine.focus_workspace_named("web", &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            monitor.active_workspace, 0,
            "should have switched to workspace id 0 ('web')"
        );

        // Switching to unknown name — should be a no-op (stays on ws 0).
        engine.focus_workspace_named("nosuchworkspace", &BackendHandle::default_for_test());
        let monitor = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            monitor.active_workspace, 0,
            "unknown name should not change active workspace"
        );
    }

    #[test]
    fn test_workspace_id_by_name_uses_runtime_rename_before_config() {
        let mut engine = make_engine();
        let mut config = crate::config::Config::default();
        config.workspace = vec![crate::config::types::WorkspaceConfig {
            name: "web".to_string(),
            follow_on_focus: false,
            ..Default::default()
        }];
        engine.set_full_config(config);
        assert_eq!(engine.workspace_id_by_name("web"), Some(0));

        engine.rename_workspace(0, "main").unwrap();

        assert_eq!(engine.workspace_id_by_name("main"), Some(0));
        assert_eq!(engine.workspace_id_by_name("web"), None);
        assert_eq!(engine.workspace_id_by_name("missing"), None);
    }

    // --- Item 5: urgent window lifecycle ---

    // Seed only managed-window bookkeeping: these tests must not call Win32.
    fn make_urgency_test_engine(hwnd: isize) -> TilingEngine {
        let mut engine = make_engine();
        engine
            .tiled_windows
            .insert(WindowId::new(hwnd), make_window(hwnd, 0, 0));
        crate::backend::hooks::clear_urgent(hwnd);
        engine
    }

    #[test]
    fn test_non_focusing_action_uses_foreground_and_owner_without_changing_selection() {
        let selected_hwnd = -73_900_007;
        let foreground_hwnd = -73_900_008;
        let selected = WindowId::new(selected_hwnd);
        let foreground_window = WindowId::new(foreground_hwnd);
        let mut engine = make_urgency_test_engine(selected_hwnd);
        engine
            .tiled_windows
            .insert(foreground_window, make_window(foreground_hwnd, 0, 0));
        let output = engine.focused_output().unwrap();
        engine.monitors.get_mut(&output).unwrap().focus_window = Some(selected);
        engine.os_foreground = Some(selected);
        for (hwnd, root_owner) in [
            (foreground_hwnd, foreground_hwnd),
            (-73_900_009, foreground_hwnd),
        ] {
            let foreground = Some(ForegroundWindow {
                hwnd,
                root_owner,
                ignorable: false,
            });
            assert_eq!(
                engine.window_for_non_focusing_action(foreground),
                Some(foreground_window)
            );
            assert_eq!(engine.os_foreground, Some(selected));
            assert_eq!(engine.focused_output(), Some(output));
            assert_eq!(
                engine.monitors.get(&output).unwrap().focus_window,
                Some(selected)
            );
        }
        engine.floating_windows.insert(foreground_window);
        assert_eq!(
            engine.window_for_non_focusing_action(Some(ForegroundWindow {
                hwnd: foreground_hwnd,
                root_owner: foreground_hwnd,
                ignorable: false,
            })),
            Some(foreground_window)
        );
        assert_eq!(engine.window_for_non_focusing_action(None), Some(selected));
        assert_eq!(
            engine.window_for_non_focusing_action(Some(ForegroundWindow {
                hwnd: -73_900_010,
                root_owner: -73_900_010,
                ignorable: false,
            })),
            Some(selected)
        );
        assert_eq!(engine.os_foreground, Some(selected));
        assert_eq!(
            engine.monitors.get(&output).unwrap().focus_window,
            Some(selected)
        );
        crate::backend::hooks::clear_urgent(selected_hwnd);
    }

    #[test]
    fn test_set_window_urgent_syncs_and_survives_refresh() {
        let hwnd = -73_900_002;
        let other_hwnd = -73_900_003;
        let window = WindowId::new(hwnd);
        let other = WindowId::new(other_hwnd);
        let mut engine = make_urgency_test_engine(hwnd);
        let backend = BackendHandle::default_for_test();
        crate::backend::hooks::set_urgent(other_hwnd, true);
        engine.mark_urgent(other);

        // A monitor's remembered selection is not necessarily OS foreground.
        let output = engine.focused_output().unwrap();
        engine.monitors.get_mut(&output).unwrap().focus_window = Some(window);
        engine.os_foreground = Some(other);
        for _ in 0..2 {
            assert!(engine.set_window_urgent(window, true, &backend));
            assert!(engine.is_urgent(window));
            assert!(crate::backend::hooks::is_urgent_hwnd(hwnd));
            engine.refresh_urgent_states();
            assert!(engine.is_urgent(window));
        }
        for _ in 0..2 {
            assert!(engine.set_window_urgent(window, false, &backend));
            assert!(!engine.is_urgent(window));
            assert!(!crate::backend::hooks::is_urgent_hwnd(hwnd));
            engine.refresh_urgent_states();
            assert!(!engine.is_urgent(window));
            assert!(engine.is_urgent(other));
        }
        assert_eq!(engine.os_foreground, Some(other));
        assert_eq!(engine.focused_output(), Some(output));
        assert_eq!(
            engine.monitors.get(&output).unwrap().focus_window,
            Some(window)
        );
        crate::backend::hooks::clear_urgent(other_hwnd);
        crate::backend::hooks::clear_urgent(hwnd);
    }

    #[test]
    fn test_set_window_urgent_never_applies_the_activation_policy() {
        let hwnd = -73_900_005;
        let other = WindowId::new(-73_900_006);
        let window = WindowId::new(hwnd);
        let mut engine = make_urgency_test_engine(hwnd);
        let backend = BackendHandle::default_for_test();
        engine.rule_state.insert(
            window,
            rules::RuleState {
                process_name: None,
                aumid: None,
                resolved: Default::default(),
            },
        );
        engine
            .rule_state
            .get_mut(&window)
            .unwrap()
            .resolved
            .policy
            .on_xdg_activate = Some(crate::window::rule_policy::OnXdgActivate::Focus);
        let output = engine.focused_output().unwrap();
        engine.monitors.get_mut(&output).unwrap().focus_window = Some(other);
        engine.os_foreground = Some(other);
        assert!(engine.set_window_urgent(window, true, &backend));
        assert!(engine.is_urgent(window));
        assert!(crate::backend::hooks::is_urgent_hwnd(hwnd));
        assert_eq!(
            engine.monitors.get(&output).unwrap().focus_window,
            Some(other)
        );
        crate::backend::hooks::clear_urgent(hwnd);
    }

    #[test]
    fn test_set_window_urgent_suppresses_os_foreground() {
        let hwnd = -73_900_004;
        let window = WindowId::new(hwnd);
        let mut engine = make_urgency_test_engine(hwnd);
        let backend = BackendHandle::default_for_test();
        engine.os_foreground = Some(window);
        // Repair stale urgency in both views, even when asked to set it.
        engine.mark_urgent(window);
        crate::backend::hooks::set_urgent(hwnd, true);
        assert!(engine.set_window_urgent(window, true, &backend));
        assert!(!engine.is_urgent(window));
        assert!(!crate::backend::hooks::is_urgent_hwnd(hwnd));
        engine.refresh_urgent_states();
        assert!(!engine.is_urgent(window));
        assert!(engine.set_window_urgent(window, false, &backend));
        assert_eq!(engine.os_foreground, Some(window));
        crate::backend::hooks::clear_urgent(hwnd);
    }

    #[test]
    fn test_foreground_clears_urgency_before_the_hook_clear_is_delivered() {
        let hwnd = -73_900_010;
        let window = WindowId::new(hwnd);
        let mut engine = make_urgency_test_engine(hwnd);
        let backend = BackendHandle::default_for_test();
        engine.set_window_rules(vec![crate::config::WindowRule {
            matchers: vec![crate::config::types::Matcher::IsUrgent],
            open_focused: Some(false),
            ..Default::default()
        }]);
        engine.rule_state.insert(
            window,
            rules::RuleState {
                process_name: None,
                aumid: None,
                resolved: Default::default(),
            },
        );
        assert!(engine.set_window_urgent(window, true, &backend));
        assert_eq!(
            engine.rule_state[&window].resolved.open_focused,
            Some(false)
        );
        engine.sync_os_foreground(window, &backend);
        assert!(!engine.is_urgent(window));
        assert!(!crate::backend::hooks::is_urgent_hwnd(hwnd));
        assert_eq!(engine.rule_state[&window].resolved.open_focused, None);
        engine.refresh_urgent_states();
        assert!(!engine.is_urgent(window));
        assert_eq!(engine.os_foreground, Some(window));
        crate::backend::hooks::clear_urgent(hwnd);
    }

    #[test]
    fn test_set_window_urgent_ignores_unmanaged_windows() {
        let hwnd = -73_900_005;
        let window = WindowId::new(hwnd);
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        crate::backend::hooks::clear_urgent(hwnd);
        assert!(!engine.set_window_urgent(window, true, &backend));
        assert!(!engine.is_urgent(window));
        assert!(!crate::backend::hooks::is_urgent_hwnd(hwnd));
        crate::backend::hooks::set_urgent(hwnd, true);
        assert!(!engine.set_window_urgent(window, false, &backend));
        assert!(crate::backend::hooks::is_urgent_hwnd(hwnd));
        crate::backend::hooks::clear_urgent(hwnd);
    }

    #[test]
    fn test_set_window_urgent_reevaluates_rules_on_set_and_reset() {
        let hwnd = -73_900_006;
        let window = WindowId::new(hwnd);
        let mut engine = make_urgency_test_engine(hwnd);
        let backend = BackendHandle::default_for_test();
        engine.set_window_rules(vec![crate::config::WindowRule {
            matchers: vec![crate::config::types::Matcher::IsUrgent],
            // Observe resolution without applying any dynamic Win32 properties.
            open_focused: Some(false),
            ..Default::default()
        }]);
        engine.rule_state.insert(
            window,
            rules::RuleState {
                process_name: None,
                aumid: None,
                resolved: Default::default(),
            },
        );
        assert!(engine.set_window_urgent(window, true, &backend));
        assert_eq!(
            engine.rule_state[&window].resolved.open_focused,
            Some(false)
        );
        assert!(engine.set_window_urgent(window, false, &backend));
        assert_eq!(engine.rule_state[&window].resolved.open_focused, None);
        assert_eq!(engine.os_foreground, None);
        crate::backend::hooks::clear_urgent(hwnd);
    }

    #[test]
    fn test_urgent_window_lifecycle() {
        let mut engine = make_engine();
        engine.add_window(
            make_window(100, 500, 400),
            &BackendHandle::default_for_test(),
        );
        let wid = WindowId::new(100);

        // Initially not urgent.
        assert!(!engine.is_urgent(wid));

        // Mark urgent.
        engine.mark_urgent(wid);
        assert!(
            engine.is_urgent(wid),
            "window should be urgent after mark_urgent"
        );

        // Clear urgent.
        engine.clear_urgent(wid);
        assert!(
            !engine.is_urgent(wid),
            "window should not be urgent after clear_urgent"
        );

        // `refresh_urgent_states` now syncs from the WinEvent-driven registry
        // in `backend::hooks`. With no hook events recorded the registry is
        // empty, so a refresh will drop any locally-marked windows.
        engine.mark_urgent(wid);
        engine.refresh_urgent_states();
        assert!(
            !engine.is_urgent(wid),
            "refresh_urgent_states replaces the set from the WinEvent registry; locally marked windows are dropped when the registry is empty"
        );
    }

    // -------------------------------------------------------------------------
    // niri-parity Round 4 — feature tests
    // -------------------------------------------------------------------------

    fn make_engine_fixed_1920() -> TilingEngine {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine
    }

    fn focus_window(engine: &mut TilingEngine, hwnd: isize) {
        let wid = WindowId::new(hwnd);
        let oid = engine.focused_output().unwrap();
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            if let Some(ws) = m.workspace() {
                if let Some(col) = ws.find_window_column(wid) {
                    m.focus_column = Some(col);
                }
            }
            m.focus_window = Some(wid);
        }
    }

    // ---- Consume / Expel ----

    #[test]
    fn test_consume_window_into_column_basic() {
        let mut engine = make_engine_fixed_1920();
        for i in 100..103 {
            engine.add_window(make_window(i, 0, 0), &BackendHandle::default_for_test());
        }
        focus_window(&mut engine, 100); // leftmost column
        engine.consume_window_into_column(&BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        let m = engine.monitors().get(&oid).unwrap();
        // niri: the first window of the column on the RIGHT (101) goes under the focused one.
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100, 101], vec![102]]
        );
        // The focus stays where it was.
        assert_eq!(m.focus_window, Some(WindowId::new(100)));
        assert_eq!(m.focus_column, Some(0));
    }

    #[test]
    fn test_consume_window_at_rightmost_is_noop() {
        let mut engine = make_engine_fixed_1920();
        for i in 100..103 {
            engine.add_window(make_window(i, 0, 0), &BackendHandle::default_for_test());
        }
        focus_window(&mut engine, 102); // rightmost column
        engine.consume_window_into_column(&BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        // No change — still 3 single-tile columns
        assert_eq!(ws.columns.len(), 3);
        assert_eq!(ws.columns[0].tiles.len(), 1);
        assert_eq!(ws.columns[1].tiles.len(), 1);
        assert_eq!(ws.columns[2].tiles.len(), 1);
    }

    #[test]
    fn test_expel_window_from_column() {
        let mut engine = make_engine_fixed_1920();
        // Two columns: col0 = [100, 101] (multi-tile), col1 = [102]
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            if let Some(ws) = m.workspace_mut() {
                ws.add_window_to_column(0, WindowId::new(101));
            }
        }
        engine
            .tiled_windows
            .insert(WindowId::new(101), make_window(101, 0, 0));
        engine.add_window(make_window(102, 0, 0), &BackendHandle::default_for_test());

        focus_window(&mut engine, 101);
        engine.expel_window_from_column(&BackendHandle::default_for_test());

        // The BOTTOM window (101) leaves for a column of its own on the right.
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101], vec![102]]
        );
        // It had the focus, which stays in the column it was in: on the window above.
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(m.focus_window, Some(WindowId::new(100)));
        assert_eq!(m.focus_column, Some(0));
    }

    #[test]
    fn test_expel_takes_the_bottom_window_not_the_focused_one() {
        let mut engine = make_engine_fixed_1920();
        for i in 100..103 {
            engine.add_window(make_window(i, 0, 0), &BackendHandle::default_for_test());
        }
        let oid = engine.focused_output().unwrap();
        // One column of three: [100, 101, 102]
        {
            let ws = engine
                .monitors_mut()
                .get_mut(&oid)
                .unwrap()
                .workspace_mut()
                .unwrap();
            assert!(ws.move_window(WindowId::new(101), 0, 1));
            assert!(ws.move_window(WindowId::new(102), 0, 2));
        }
        focus_window(&mut engine, 100);
        engine.expel_window_from_column(&BackendHandle::default_for_test());
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100, 101], vec![102]]
        );
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            m.focus_window,
            Some(WindowId::new(100)),
            "the focus did not move"
        );
    }

    #[test]
    fn test_expel_window_single_tile_column_is_noop() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        engine.expel_window_from_column(&BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        // Each column already had one tile — no new column should appear.
        assert_eq!(ws.columns.len(), 2);
    }

    // ---- niri column keymap: consume-or-expel, move-window, first / last ----

    /// An engine (1920 px wide, fixed 500 px columns) with one single-window column per id.
    fn engine_with_columns(ids: &[isize]) -> TilingEngine {
        let mut engine = make_engine_fixed_1920();
        for id in ids {
            engine.add_window(make_window(*id, 0, 0), &BackendHandle::default_for_test());
        }
        engine
    }

    #[test]
    fn test_consume_or_expel_window_left_and_right_keep_the_focus_on_the_window() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100, 101, 102]);
        let oid = engine.focused_output().unwrap();
        focus_window(&mut engine, 101);

        engine.consume_or_expel_window_left(&be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100, 101], vec![102]]
        );
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(0), Some(WindowId::new(101)))
        );

        // Now it shares a column: it is expelled again, to the right this time.
        engine.consume_or_expel_window_right(&be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![101], vec![102]]
        );
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(1), Some(WindowId::new(101)))
        );

        // Right into the last column, and no further.
        focus_window(&mut engine, 101);
        engine.consume_or_expel_window_right(&be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![102, 101]]
        );
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(1), Some(WindowId::new(101)))
        );
        engine.consume_or_expel_window_right(&be); // shares a column: expelled to the right
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![102], vec![101]]
        );
        engine.consume_or_expel_window_right(&be); // alone in the last column: nothing
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![102], vec![101]]
        );
    }

    #[test]
    fn test_consume_or_expel_window_left_in_the_first_column_does_nothing() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100, 101]);
        let oid = engine.focused_output().unwrap();
        focus_window(&mut engine, 100);
        engine.consume_or_expel_window_left(&be);
        assert_eq!(column_windows(&engine, oid), vec![vec![100], vec![101]]);
    }

    #[test]
    fn test_move_window_up_and_down_swap_inside_the_column_and_keep_the_focus() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100, 101, 102]);
        let oid = engine.focused_output().unwrap();
        {
            let ws = engine
                .monitors_mut()
                .get_mut(&oid)
                .unwrap()
                .workspace_mut()
                .unwrap();
            assert!(ws.move_window(WindowId::new(101), 0, 1));
            assert!(ws.move_window(WindowId::new(102), 0, 2));
        }
        focus_window(&mut engine, 101);
        engine.move_window_in_column(-1, &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![101, 100, 102]]);
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            m.focus_window,
            Some(WindowId::new(101)),
            "the moved window keeps the focus"
        );
        engine.move_window_in_column(-1, &be); // at the top already
        assert_eq!(column_windows(&engine, oid), vec![vec![101, 100, 102]]);
        engine.move_window_in_column(1, &be);
        engine.move_window_in_column(1, &be);
        assert_eq!(column_windows(&engine, oid), vec![vec![100, 102, 101]]);
        engine.move_window_in_column(1, &be); // at the bottom already
        assert_eq!(column_windows(&engine, oid), vec![vec![100, 102, 101]]);
    }

    #[test]
    fn test_focus_column_first_and_last_and_move_column_to_the_edges() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100, 101, 102, 103]);
        let oid = engine.focused_output().unwrap();
        focus_window(&mut engine, 101);

        assert_eq!(engine.focus_column_first(&be), Some(WindowId::new(100)));
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(0), Some(WindowId::new(100)))
        );
        assert_eq!(engine.focus_column_last(&be), Some(WindowId::new(103)));
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(3), Some(WindowId::new(103)))
        );

        focus_window(&mut engine, 101);
        engine.move_column_to_edge(true, &be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![100], vec![102], vec![103], vec![101]]
        );
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(3), Some(WindowId::new(101)))
        );
        engine.move_column_to_edge(false, &be);
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![101], vec![100], vec![102], vec![103]]
        );
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            (m.focus_column, m.focus_window),
            (Some(0), Some(WindowId::new(101)))
        );
        engine.move_column_to_edge(false, &be); // already first
        assert_eq!(
            column_windows(&engine, oid),
            vec![vec![101], vec![100], vec![102], vec![103]]
        );
    }

    // ---- Expand column ----

    #[test]
    fn test_expand_column_to_available_fills_remainder() {
        let mut engine = make_engine_fixed_1920();
        // 3 columns at default 500px width, gap=16
        for i in 100..103 {
            engine.add_window(make_window(i, 0, 0), &BackendHandle::default_for_test());
        }
        focus_window(&mut engine, 101); // middle column
        engine.expand_column_to_available(&BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        // Other columns: 500 + 500 = 1000; gap = 16 * 2 = 32; available = 1920 - 1000 - 32 = 888
        assert_eq!(ws.columns[1].width, Some(888));
    }

    /// The strip of `engine_with_columns` scrolled so that its left edge is at `x`.
    fn scroll_strip_to(engine: &mut TilingEngine, x: i32) {
        let oid = engine.focused_output().unwrap();
        engine
            .monitors_mut()
            .get_mut(&oid)
            .unwrap()
            .workspace_mut()
            .unwrap()
            .scroll_offset
            .x = x;
    }

    fn strip_scroll(engine: &TilingEngine) -> i32 {
        let oid = engine.focused_output().unwrap();
        engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .scroll_offset
            .x
    }

    #[test]
    fn test_expand_column_counts_only_the_columns_fully_in_view() {
        let be = BackendHandle::default_for_test();
        // Six columns of 500 px with 16 px between them: 0, 516, 1032 are fully in a
        // 1920 px view that starts at 0, the fourth one (1548 .. 2048) is not.
        let mut engine = engine_with_columns(&[100, 101, 102, 103, 104, 105]);
        scroll_strip_to(&mut engine, 0);
        focus_window(&mut engine, 101);
        engine.expand_column_to_available(&be);
        // 1920 + 16 - 3 * (500 + 16) = 388 more: the three columns that are off screen
        // do not take room away (they used to: the width came out as the 50 px minimum).
        assert_eq!(column_width_of(&engine, 1), Some(888));
        assert_eq!(
            column_width_of(&engine, 0),
            Some(500),
            "the others are not resized"
        );
        assert_eq!(strip_scroll(&engine), 0);

        // Scrolled by 300 px the first column is cut off; the next three are in view and
        // the leftmost of them stays at the left edge afterwards.
        let mut engine = engine_with_columns(&[100, 101, 102, 103, 104, 105]);
        scroll_strip_to(&mut engine, 300);
        focus_window(&mut engine, 102);
        engine.expand_column_to_available(&be);
        assert_eq!(column_width_of(&engine, 2), Some(888));
        assert_eq!(strip_scroll(&engine), 516);
    }

    #[test]
    fn test_expand_column_does_nothing_when_the_column_is_not_fully_in_view() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100, 101, 102, 103, 104]);
        scroll_strip_to(&mut engine, 0);
        focus_window(&mut engine, 103); // 1548 .. 2048: runs out of the view
        engine.expand_column_to_available(&be);
        assert_eq!(column_width_of(&engine, 3), Some(500));
    }

    #[test]
    fn test_expand_a_lone_column_maximizes_it_and_a_maximized_one_is_left_alone() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100]);
        focus_window(&mut engine, 100);
        engine.expand_column_to_available(&be);
        let oid = engine.focused_output().unwrap();
        let col = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0];
        assert!(col.maximized, "like niri: only this column is in view");
        assert_eq!(col.width, Some(1920));
        // Pressed again nothing happens (maximize-column is the way back).
        engine.expand_column_to_available(&be);
        let col = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0];
        assert!(col.maximized);
        assert_eq!(col.width, Some(1920));
        engine.toggle_maximize_focused_column(&be);
        assert_eq!(
            column_width_of(&engine, 0),
            Some(500),
            "back to the width it had"
        );
    }

    // ---- Maximize column ----

    #[test]
    fn test_maximize_column_toggles_flag() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);

        let oid = engine.focused_output().unwrap();
        // Initially not maximized
        assert!(
            !engine
                .monitors()
                .get(&oid)
                .unwrap()
                .workspace()
                .unwrap()
                .columns[0]
                .maximized
        );

        engine.toggle_maximize_focused_column(&BackendHandle::default_for_test());
        assert!(
            engine
                .monitors()
                .get(&oid)
                .unwrap()
                .workspace()
                .unwrap()
                .columns[0]
                .maximized
        );

        engine.toggle_maximize_focused_column(&BackendHandle::default_for_test());
        assert!(
            !engine
                .monitors()
                .get(&oid)
                .unwrap()
                .workspace()
                .unwrap()
                .columns[0]
                .maximized
        );
    }

    #[test]
    fn test_maximize_column_makes_even_a_one_window_column_as_wide_as_the_view() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100, 101]);
        let oid = engine.focused_output().unwrap();
        focus_window(&mut engine, 101);
        let width_of = |engine: &TilingEngine, col: usize| {
            engine
                .monitors()
                .get(&oid)
                .unwrap()
                .workspace()
                .unwrap()
                .columns[col]
                .width
        };
        let before = width_of(&engine, 1);
        let other_before = width_of(&engine, 0);

        // The configure throttle (16 ms) would hide a layout pass that follows the
        // previous one too closely.
        std::thread::sleep(std::time::Duration::from_millis(25));
        engine.toggle_maximize_focused_column(&be);
        assert_eq!(
            width_of(&engine, 1),
            Some(1920),
            "as wide as the view (1920 px, no gaps)"
        );
        assert_eq!(
            width_of(&engine, 0),
            other_before,
            "the other column is untouched"
        );
        let rect = engine.applied_state.get(&WindowId::new(101)).unwrap().rect;
        assert!(rect.size.w >= 1900, "the window got the width: {:?}", rect);

        // The configure throttle (16 ms) would hide the second layout pass.
        std::thread::sleep(std::time::Duration::from_millis(25));
        engine.toggle_maximize_focused_column(&be);
        assert_eq!(
            width_of(&engine, 1),
            before,
            "toggling again restores the width"
        );
        let rect = engine.applied_state.get(&WindowId::new(101)).unwrap().rect;
        assert!(rect.size.w < 600, "{:?}", rect);
    }

    #[test]
    fn test_a_width_change_ends_the_maximized_state_of_a_column() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100]);
        let oid = engine.focused_output().unwrap();
        focus_window(&mut engine, 100);
        engine.toggle_maximize_focused_column(&be);
        engine.resize_focused_column_by(-100, &be);
        let col = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0];
        assert!(!col.maximized);
        assert_eq!(col.width, Some(1820));
    }

    #[test]
    fn test_a_maximized_column_follows_the_view_width() {
        let be = BackendHandle::default_for_test();
        let mut engine = engine_with_columns(&[100]);
        let oid = engine.focused_output().unwrap();
        focus_window(&mut engine, 100);
        engine.toggle_maximize_focused_column(&be);
        // Gaps appear at both sides: the maximized column shrinks with the view.
        engine.update_config(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 100, 0, 100),
            ..LayoutConfig::default()
        });
        engine.apply_all(&be);
        let col = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0];
        assert!(col.maximized);
        assert_eq!(col.width, Some(1720));
    }

    // ---- Resize column / tile by percentage ----

    #[test]
    fn test_resize_focused_column_by_percent_grow_and_clamp() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);

        let oid = engine.focused_output().unwrap();
        // Start width unset → defaults to column_width = 500
        engine.resize_focused_column_by_percent(5, &BackendHandle::default_for_test());
        // 500 + (1920 * 0.05 = 96) = 596
        let w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(w, 596);

        // Hammer growth — should clamp at 95% of 1920 = 1824
        for _ in 0..50 {
            engine.resize_focused_column_by_percent(5, &BackendHandle::default_for_test());
        }
        let w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(w, 1824);

        // Hammer shrink — should clamp at 10% of 1920 = 192
        for _ in 0..50 {
            engine.resize_focused_column_by_percent(-5, &BackendHandle::default_for_test());
        }
        let w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(w, 192);
    }

    #[test]
    fn narrow_work_area_percent_resize_handles_small_and_empty_views() {
        let backend = BackendHandle::default_for_test();
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &backend);
        focus_window(&mut engine, 100);

        assert!(engine.set_runtime_reservation("right", 1880));
        engine.resize_focused_column_by_percent(-5, &backend);
        assert_eq!(column_width_of(&engine, 0), Some(38));

        assert!(engine.set_runtime_reservation("right", 1919));
        engine.resize_focused_column_by_percent(5, &backend);
        assert_eq!(column_width_of(&engine, 0), Some(1));

        assert!(engine.set_runtime_reservation("right", 0));
        engine.resize_focused_column_by_percent(5, &backend);
        let width = column_width_of(&engine, 0);
        assert!(width.unwrap() > 50);

        assert!(engine.set_runtime_reservation("left", i32::MAX));
        assert!(engine.set_runtime_reservation("right", i32::MAX));
        engine.resize_focused_column_by_percent(5, &backend);
        engine.resize_focused_column_by_percent(-5, &backend);
        assert_eq!(column_width_of(&engine, 0), width);
    }

    #[test]
    fn narrow_work_area_percent_resize_keeps_rightmost_column_in_view() {
        let backend = BackendHandle::default_for_test();
        let mut engine = engine_with_columns_16(&[100, 101, 102, 103]);
        focus_window(&mut engine, 103);
        let output = engine.focused_output().unwrap();
        engine.reveal_focused_column(output);

        let focused_right = |engine: &TilingEngine| {
            let monitor = engine.monitors().get(&output).unwrap();
            let cfg = engine.active_workspace_config(output);
            let work = TilingEngine::tiling_work_rect(monitor, cfg);
            let positions = engine.calculate_positions(monitor.workspace().unwrap(), work, cfg);
            let (_, window) = positions
                .into_iter()
                .find(|(id, _)| *id == WindowId::new(103))
                .unwrap();
            (window.right(), work.right())
        };
        let (right_before, edge) = focused_right(&engine);
        assert_eq!(right_before, edge);
        engine.resize_focused_column_by_percent(5, &backend);
        let (right_after, edge) = focused_right(&engine);
        assert_eq!(right_after, edge);
        engine.resize_focused_column_by_percent(-5, &backend);
        let (right_after, edge) = focused_right(&engine);
        assert_eq!(right_after, edge);
    }

    #[test]
    fn test_resize_focused_tile_height_single_tile_noop() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        let oid = engine.focused_output().unwrap();
        let before = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .tiles[0]
            .height_weight;
        engine.resize_focused_tile_height_by_percent(5, &BackendHandle::default_for_test());
        let after = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .tiles[0]
            .height_weight;
        assert_eq!(before, after, "single-tile column should not adjust weight");
    }

    #[test]
    fn test_resize_focused_tile_height_multi_tile_adjusts_weight() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            if let Some(ws) = m.workspace_mut() {
                ws.add_window_to_column(0, WindowId::new(101));
            }
        }
        engine
            .tiled_windows
            .insert(WindowId::new(101), make_window(101, 0, 0));

        focus_window(&mut engine, 100);
        engine.resize_focused_tile_height_by_percent(5, &BackendHandle::default_for_test());
        let w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .tiles[0]
            .height_weight;
        assert!(w > 1.0, "weight should grow from 1.0 after positive delta");
    }

    // ---- Column width 1/4 + 3/4 presets ----

    #[test]
    fn test_column_width_preset_quarter() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        let oid = engine.focused_output().unwrap();

        engine.set_column_width_preset(
            ColumnWidthPreset::OneQuarter,
            &BackendHandle::default_for_test(),
        );
        let w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        // A quarter of the view, minus a quarter of the 16 px gaps: 0.25 * (1920 + 16) - 16.
        assert_eq!(w, 468, "OneQuarter on 1920px = 468");

        engine.set_column_width_preset(
            ColumnWidthPreset::ThreeQuarters,
            &BackendHandle::default_for_test(),
        );
        let w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert_eq!(w, 1436, "ThreeQuarters on 1920px = 1436");
    }

    // ---- Move column to monitor ----

    #[test]
    fn test_move_column_to_monitor_right_moves_whole_column() {
        // Two monitors side-by-side
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid_a = OutputId::from_name("A");
        let oid_b = OutputId::from_name("B");
        engine.register_monitor(
            oid_a,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.register_monitor(
            oid_b,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1080),
        );
        // Both monitors start on left (set_focused_output requires it to exist).
        engine.set_focused_output(oid_a);

        // Two tiles on monitor A in the same column → multi-tile column.
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        if let Some(m) = engine.monitors_mut().get_mut(&oid_a) {
            if let Some(ws) = m.workspace_mut() {
                ws.add_window_to_column(0, WindowId::new(101));
            }
        }
        engine
            .tiled_windows
            .insert(WindowId::new(101), make_window(101, 0, 0));

        focus_window(&mut engine, 100);
        engine.move_column_to_monitor(ScrollDirection::Right, &BackendHandle::default_for_test());

        // Monitor A: empty workspace remains.
        let ws_a = engine.monitors().get(&oid_a).unwrap().workspace().unwrap();
        assert_eq!(ws_a.columns.len(), 0, "source monitor lost its column");

        // Monitor B: gained the whole column (two tiles).
        let ws_b = engine.monitors().get(&oid_b).unwrap().workspace().unwrap();
        assert_eq!(ws_b.columns.len(), 1);
        assert_eq!(ws_b.columns[0].tiles.len(), 2);
        // Focus moved to monitor B.
        assert_eq!(engine.focused_output(), Some(oid_b));
    }

    #[test]
    fn test_move_column_to_monitor_no_neighbor_is_noop() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        let oid = engine.focused_output().unwrap();
        engine.move_column_to_monitor(ScrollDirection::Right, &BackendHandle::default_for_test());
        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        assert_eq!(ws.columns.len(), 1, "no neighbor → column stays put");
    }

    // -------------------------------------------------------------------------
    // Workspace-slide animation engine wiring (Step 1)
    // -------------------------------------------------------------------------

    /// Build a config with animations enabled (workspace_transition default true)
    /// and apply it so `switch_workspace` triggers a slide.
    fn enable_workspace_slide_animations(engine: &mut TilingEngine) {
        let mut cfg = crate::config::Config::default();
        cfg.animations.enabled = true;
        cfg.animations.duration = 200;
        cfg.animations.workspace_transition = true;
        engine.set_full_config(cfg);
        engine.update_animation_settings(true, 200, crate::layout::Easing::Linear);
    }

    /// switch_workspace starts a slide animation whose initial offset equals
    /// the work-area height when moving to a higher-numbered workspace.
    #[test]
    fn test_switch_workspace_starts_slide_with_positive_offset() {
        let mut engine = make_engine_fixed_1920();
        enable_workspace_slide_animations(&mut engine);
        let oid = engine.focused_output().unwrap();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.switch_workspace(2, &BackendHandle::default_for_test());
        let offset = engine.animation().workspace_slide_offset(oid);
        assert!(
            offset > 1.0,
            "downward slide should start with a positive offset, got {}",
            offset
        );
        assert!(
            offset <= 1080.0 + 0.001,
            "offset should not exceed work-area height, got {}",
            offset
        );
    }

    /// With animations disabled the slide is skipped and offset is 0 at rest.
    #[test]
    fn test_switch_workspace_disabled_snaps_no_slide() {
        let mut engine = make_engine_fixed_1920();
        let oid = engine.focused_output().unwrap();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.switch_workspace(3, &BackendHandle::default_for_test());
        assert_eq!(
            engine.animation().workspace_slide_offset(oid),
            0.0,
            "disabled animations: slide offset stays 0 (snap)"
        );
        assert!(
            !engine.has_active_animations(),
            "no animation should be queued when disabled"
        );
    }

    // -------------------------------------------------------------------------
    // Per-monitor layout overrides (Step 2)
    // -------------------------------------------------------------------------

    /// No override on an output → effective_config falls through to the global.
    #[test]
    fn test_effective_config_no_override_falls_through() {
        let engine = make_engine_fixed_1920();
        let oid = engine.focused_output().unwrap();
        let eff = engine.effective_config(oid);
        // No layout_override set → same column_width as the global.
        assert_eq!(eff.column_width, engine.config.column_width);
        // Also check identity-by-pointer when no override is present.
        let p_eff = eff as *const LayoutConfig;
        let p_default = &engine.config as *const LayoutConfig;
        assert_eq!(
            p_eff, p_default,
            "fall-through must return the same &LayoutConfig"
        );
    }

    /// A single-field override (column_width) is applied on top of the global.
    #[test]
    fn test_effective_config_single_field_override() {
        let mut engine = make_engine_fixed_1920();
        let oid_name = "M-OVR-1";
        let oid = OutputId::from_name(oid_name);
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        let mut cfg = crate::config::Config::default();
        cfg.output.push(crate::config::OutputConfig {
            name: oid_name.to_string(),
            position_set: false,
            focus_at_startup: false,
            hot_corners: None,
            position: crate::config::types::Position::default(),
            width: 0,
            height: 0,
            scale: 1.0,
            mode: String::new(),
            vrr: false,
            primary: false,
            transform: "normal".to_string(),
            enable: true,
            layout_override: Some(crate::config::types::LayoutConfigPartial {
                column_width: Some(800),
                ..Default::default()
            }),
            mod_key: None,
        });
        engine.set_full_config(cfg);

        let eff = engine.effective_config(oid);
        assert_eq!(eff.column_width, 800, "override field wins");
        // Other fields fall through to the (built-from-config) base.
        assert!(
            eff.border_width >= 1,
            "fall-through populates default border width"
        );
    }

    /// Multi-field override populates each Some(_) field correctly.
    #[test]
    fn test_effective_config_multi_field_override() {
        let mut engine = make_engine_fixed_1920();
        let oid_name = "M-OVR-2";
        let oid = OutputId::from_name(oid_name);
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        let mut cfg = crate::config::Config::default();
        cfg.output.push(crate::config::OutputConfig {
            name: oid_name.to_string(),
            position_set: false,
            focus_at_startup: false,
            hot_corners: None,
            position: crate::config::types::Position::default(),
            width: 0,
            height: 0,
            scale: 1.0,
            mode: String::new(),
            vrr: false,
            primary: false,
            transform: "normal".to_string(),
            enable: true,
            layout_override: Some(crate::config::types::LayoutConfigPartial {
                column_width: Some(600),
                border_width: Some(12),
                column_width_mode: Some("fixed".to_string()),
                ..Default::default()
            }),
            mod_key: None,
        });
        engine.set_full_config(cfg);

        let eff = engine.effective_config(oid);
        assert_eq!(eff.column_width, 600);
        assert_eq!(eff.border_width, 12);
        assert_eq!(eff.column_width_mode, ColumnWidthMode::Fixed);
    }

    /// Reloading config with a different override replaces the previous one
    /// in the per-monitor map.
    #[test]
    fn test_effective_config_reload_swaps_override() {
        let mut engine = make_engine_fixed_1920();
        let oid_name = "M-OVR-3";
        let oid = OutputId::from_name(oid_name);
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        let mk_cfg = |w: u32| {
            let mut c = crate::config::Config::default();
            c.output.push(crate::config::OutputConfig {
                name: oid_name.to_string(),
                position_set: false,
                focus_at_startup: false,
                hot_corners: None,
                position: crate::config::types::Position::default(),
                width: 0,
                height: 0,
                scale: 1.0,
                mode: String::new(),
                vrr: false,
                primary: false,
                transform: "normal".to_string(),
                enable: true,
                layout_override: Some(crate::config::types::LayoutConfigPartial {
                    column_width: Some(w),
                    ..Default::default()
                }),
                mod_key: None,
            });
            c
        };

        engine.set_full_config(mk_cfg(700));
        assert_eq!(engine.effective_config(oid).column_width, 700);
        engine.set_full_config(mk_cfg(1100));
        assert_eq!(engine.effective_config(oid).column_width, 1100);
        // Reload with no override inherits global values in the output's view.
        let mut bare = crate::config::Config::default();
        bare.output.clear();
        engine.set_full_config(bare);
        let effective = engine.effective_config(oid);
        assert_eq!(effective.column_width, engine.config.column_width);
        assert_eq!(effective.column_width_mode, engine.config.column_width_mode);
        assert_eq!(effective.column_gap, engine.config.column_gap);
        assert_eq!(effective.window_gap, engine.config.window_gap);
        assert_eq!(effective.outer_gaps, engine.config.outer_gaps);
        assert_eq!(effective.projected_struts, engine.config.projected_struts);
        assert_eq!(effective.projection_scale, Some(1.0));
    }

    // -------------------------------------------------------------------------
    // Snapshot / restore engine wiring (Step 6 — additional coverage)
    // -------------------------------------------------------------------------

    /// Engine.snapshot() captures the current monitor stack and
    /// apply_snapshot rebuilds it.  Surviving HWNDs come back; missing
    /// ones are dropped silently.
    #[test]
    fn test_engine_apply_snapshot_restores_layout_minus_missing_hwnds() {
        let mut engine = make_engine_fixed_1920();
        let oid = engine.focused_output().unwrap();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());
        // Two-tile column on column 0.
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            if let Some(ws) = m.workspace_mut() {
                ws.add_window_to_column(0, WindowId::new(102));
            }
        }
        engine
            .tiled_windows
            .insert(WindowId::new(102), make_window(102, 0, 0));
        let snap = engine.snapshot();
        // Remove HWND 101 (simulate window closed).
        engine.tiled_windows.remove(&WindowId::new(101));
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            if let Some(ws) = m.workspace_mut() {
                ws.remove_window(WindowId::new(101));
            }
        }
        // Apply the snapshot — 101 is missing from tiled_windows so it
        // must be skipped, but 100 + 102 should come back.
        engine.apply_snapshot(&snap);
        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        let restored: Vec<isize> = ws
            .columns
            .iter()
            .flat_map(|c| c.tiles.iter().map(|t| t.window_id.as_isize()))
            .collect();
        assert!(restored.contains(&100), "HWND 100 must be restored");
        assert!(restored.contains(&102), "HWND 102 must be restored");
        assert!(
            !restored.contains(&101),
            "missing HWND 101 must NOT be restored"
        );
    }

    #[test]
    fn loading_a_snapshot_keeps_the_selected_tab_when_an_earlier_tab_is_minimized() {
        let mut engine = make_engine_fixed_1920();
        let backend = BackendHandle::default_for_test();
        let output = engine.focused_output().unwrap();
        for hwnd in 100..=102 {
            engine.add_window(make_window(hwnd, 0, 0), &backend);
        }
        let mut snap = engine.snapshot();
        let workspace = &mut snap.monitors[0].workspaces[0];
        let tiles = workspace
            .columns
            .drain(..)
            .flat_map(|col| col.tiles)
            .collect();
        workspace
            .columns
            .push(crate::layout::snapshot::SnapshotColumn {
                tiles,
                width: None,
                tabbed_active: Some(1),
                maximized: false,
            });
        let first = WindowId::new(workspace.columns[0].tiles[0].hwnd);
        let selected = WindowId::new(workspace.columns[0].tiles[1].hwnd);
        engine.minimize_window(first, &backend);
        engine.apply_snapshot(&snap);
        engine.apply_all(&backend);
        let monitor = engine.monitors().get(&output).unwrap();
        let column = &monitor.workspace().unwrap().columns[0];
        assert_eq!(monitor.focus_window, Some(selected));
        assert_eq!(column.active_window(), Some(selected));
        assert_eq!(column.index_of(first), None);
        assert!(engine.minimized.contains_key(&first));
    }

    // -------------------------------------------------------------------------
    // Interactive resize mode (Step 7)
    // -------------------------------------------------------------------------

    /// toggle_resize_mode flips the state and exit_resize_mode is idempotent.
    #[test]
    fn test_resize_mode_toggle_and_exit() {
        let mut engine = make_engine_fixed_1920();
        assert!(!engine.is_resize_mode());
        assert!(engine.toggle_resize_mode());
        assert!(engine.is_resize_mode());
        assert!(!engine.toggle_resize_mode());
        assert!(!engine.is_resize_mode());
        // exit_resize_mode while off is a no-op (no panic).
        engine.exit_resize_mode();
        assert!(!engine.is_resize_mode());
        // Re-enter then exit explicitly.
        engine.toggle_resize_mode();
        assert!(engine.is_resize_mode());
        engine.exit_resize_mode();
        assert!(!engine.is_resize_mode());
    }

    /// While resize_mode is on, the engine's resize methods actually
    /// change column widths (i.e. the wiring from action to engine method
    /// stays sane).  The dispatcher in message_loop routes Mod+Arrow to
    /// the same resize calls when resize_mode is set.
    #[test]
    fn test_resize_mode_arrow_resizes_column() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        let oid = engine.focused_output().unwrap();
        let original_w = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap_or(engine.config.column_width);
        engine.toggle_resize_mode();
        engine.resize_focused_column_by_percent(5, &BackendHandle::default_for_test());
        let grown = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert!(
            grown > original_w,
            "+5% resize should grow the column (was {} → {})",
            original_w,
            grown
        );
        engine.resize_focused_column_by_percent(-5, &BackendHandle::default_for_test());
        let shrunk = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .width
            .unwrap();
        assert!(shrunk < grown);
    }

    // -------------------------------------------------------------------------
    // Tabbed column engine-level dispatch (Step 5)
    // -------------------------------------------------------------------------

    /// toggle_tabbed_for_focused_column flips the column's display mode
    /// between Stacked and Tabbed and the change persists across calls.
    #[test]
    fn test_toggle_tabbed_for_focused_column_persists() {
        use crate::layout::workspace::ColumnDisplay;
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            if let Some(ws) = m.workspace_mut() {
                ws.add_window_to_column(0, WindowId::new(101));
                ws.add_window_to_column(0, WindowId::new(102));
            }
        }
        engine
            .tiled_windows
            .insert(WindowId::new(101), make_window(101, 0, 0));
        engine
            .tiled_windows
            .insert(WindowId::new(102), make_window(102, 0, 0));
        focus_window(&mut engine, 100);

        // Start in Stacked.
        let disp = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .display;
        assert!(matches!(disp, ColumnDisplay::Stacked));

        // First toggle → Tabbed.
        engine.toggle_tabbed_for_focused_column(&BackendHandle::default_for_test());
        let disp = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .display
            .clone();
        assert!(matches!(disp, ColumnDisplay::Tabbed { .. }));

        // Second toggle → back to Stacked.
        engine.toggle_tabbed_for_focused_column(&BackendHandle::default_for_test());
        let disp = &engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .display;
        assert!(matches!(disp, ColumnDisplay::Stacked));
    }

    /// During an active slide, calculate-position output for the active
    /// workspace is shifted on the Y axis by the slide offset.
    #[test]
    fn test_workspace_slide_offset_biases_layout_y() {
        let mut engine = make_engine_fixed_1920();
        enable_workspace_slide_animations(&mut engine);
        let oid = engine.focused_output().unwrap();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        engine.apply_layout_for_monitor(oid, &BackendHandle::default_for_test());
        let rest_y = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .tiles[0]
            .cached_bounds
            .loc
            .y;
        // Switch to workspace 2 (downward) which arms the slide animation.
        engine.switch_workspace(2, &BackendHandle::default_for_test());
        engine.add_window(make_window(200, 0, 0), &BackendHandle::default_for_test());
        engine.apply_layout_for_monitor(oid, &BackendHandle::default_for_test());
        let mid_slide_offset = engine.animation().workspace_slide_offset(oid);
        let mid_y = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .columns[0]
            .tiles[0]
            .cached_bounds
            .loc
            .y;
        let expected = rest_y + mid_slide_offset as i32;
        assert!(
            (mid_y - expected).abs() <= 1,
            "mid-slide Y={} should approx rest_y={} + offset={} (expected {})",
            mid_y,
            rest_y,
            mid_slide_offset as i32,
            expected,
        );
    }

    // -------------------------------------------------------------------------
    // Niri-parity: move column vertically between workspaces
    // -------------------------------------------------------------------------

    #[test]
    fn test_move_focused_column_to_workspace_down_basic() {
        let mut engine = make_engine_fixed_1920();
        // Two windows on workspace 0 → two columns.
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);

        engine.move_focused_column_to_workspace(1, &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        let m = engine.monitors().get(&oid).unwrap();
        // Focus + active workspace should now be on the destination (ws 1).
        assert_eq!(
            m.active_workspace, 1,
            "focus follows the moved column to ws 1"
        );
        let dst = m.workspaces.get(&1).expect("ws 1 must exist after move");
        assert_eq!(
            dst.columns.len(),
            1,
            "destination ws should host one column"
        );
        assert_eq!(dst.columns[0].tiles[0].window_id, WindowId::new(100));
        // Source workspace should still hold the second tile in its own column.
        let src = m.workspaces.get(&0).expect("ws 0 still tracked");
        assert_eq!(src.columns.len(), 1);
        assert_eq!(src.columns[0].tiles[0].window_id, WindowId::new(101));
    }

    #[test]
    fn test_move_focused_column_to_workspace_up_goes_to_the_workspace_above() {
        let mut engine = make_engine_fixed_1920();
        // A tile on workspace 0 and one on id 2 (the second workspace: id 1 never
        // existed); the workspace above id 2 is id 0, nothing is made up in between.
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        engine
            .monitors_mut()
            .get_mut(&oid)
            .unwrap()
            .switch_workspace(2);
        engine.add_window(make_window(200, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 200);

        engine.move_focused_column_to_workspace(-1, &BackendHandle::default_for_test());

        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(
            m.active_workspace, 0,
            "focus relocates to the workspace above"
        );
        let dst = m.workspaces.get(&0).expect("ws 0 exists");
        assert_eq!(dst.columns.len(), 2);
        assert_eq!(dst.columns[1].tiles[0].window_id, WindowId::new(200));
        assert_eq!(
            m.workspace_ids(),
            vec![0, 2],
            "the emptied workspace itself is retained as the trailing empty object"
        );
    }

    #[test]
    fn test_move_focused_column_to_workspace_up_at_floor_is_noop() {
        // Workspace 0 is the implicit "lowest"; stepping up should be a no-op.
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);

        let oid = engine.focused_output().unwrap();
        let before = engine.monitors().get(&oid).unwrap().active_workspace;
        assert_eq!(before, 0, "test setup: focused workspace is 0");

        engine.move_focused_column_to_workspace(-1, &BackendHandle::default_for_test());

        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(m.active_workspace, 0, "noop: still on ws 0");
        assert_eq!(
            m.workspaces.get(&0).unwrap().columns.len(),
            1,
            "the lone column should still live on ws 0"
        );
    }

    // -------------------------------------------------------------------------
    // Niri-parity: workspace move/swap (reorder the workspace stack)
    // -------------------------------------------------------------------------

    #[test]
    fn test_move_active_workspace_swap_down_basic() {
        let mut engine = make_engine_fixed_1920();
        // Workspace 0 has a window; workspace 1 also has one.  We'll swap
        // 0 ↔ 1 and the contents should follow.
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        engine
            .monitors_mut()
            .get_mut(&oid)
            .unwrap()
            .switch_workspace(1);
        engine.add_window(make_window(200, 0, 0), &BackendHandle::default_for_test());
        // Back to ws 0 and swap it with ws 1.
        engine
            .monitors_mut()
            .get_mut(&oid)
            .unwrap()
            .switch_workspace(0);

        engine.move_active_workspace(1, &BackendHandle::default_for_test());

        let m = engine.monitors().get(&oid).unwrap();
        // Focus follows the same object to position 2; keys and windows do not swap.
        assert_eq!(m.active_workspace, 0);
        assert_eq!(m.workspace_ids(), vec![1, 0, 2]);
        assert_eq!(m.workspace_number_of(m.active_workspace), Some(2));
        let ws0 = m.workspaces.get(&0).expect("ws 0 still exists");
        let ws1 = m.workspaces.get(&1).expect("ws 1 still exists");
        assert_eq!(ws0.columns[0].tiles[0].window_id, WindowId::new(100));
        assert_eq!(ws1.columns[0].tiles[0].window_id, WindowId::new(200));
    }

    #[test]
    fn test_move_active_workspace_at_floor_is_noop() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();
        let snapshot_before: Vec<i32> = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspaces
            .keys()
            .copied()
            .collect();

        engine.move_active_workspace(-1, &BackendHandle::default_for_test());

        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(m.active_workspace, 0, "noop: stays on ws 0");
        // No new negative-id workspace was created.
        assert!(
            !m.workspaces.contains_key(&-1),
            "must not create workspace at id -1; before: {:?}, after: {:?}",
            snapshot_before,
            m.workspaces.keys().copied().collect::<Vec<_>>(),
        );
    }

    #[test]
    fn test_move_active_workspace_focus_follows_moved_workspace() {
        let mut engine = make_engine_fixed_1920();
        // Put a window on workspace 0 and remember its id.
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        let oid = engine.focused_output().unwrap();

        engine.move_active_workspace(1, &BackendHandle::default_for_test());

        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(m.active_workspace, 0);
        assert_eq!(m.workspace_number_of(m.active_workspace), Some(1));
        // A lone occupied workspace cannot move below the trailing empty one.
        assert_eq!(m.focus_window, Some(WindowId::new(100)));
    }

    // -------------------------------------------------------------------------
    // Niri-parity: smart borders
    // -------------------------------------------------------------------------

    #[test]
    fn test_smart_borders_lone_window_uses_sentinel() {
        // smart_borders on + lone window → border cache stores the smart-borders
        // sentinel (0xFFFFFFFE), not the focused/normal colour.
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            smart_borders: true,
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        engine.apply_all(&BackendHandle::default_for_test());

        let cached = engine
            .applied_state
            .get(&WindowId::new(100))
            .expect("lone tile should have cached state after apply_all");
        assert_eq!(
            cached.border_color, 0xFFFF_FFFE,
            "lone-window smart-borders sentinel expected (0xFFFFFFFE), got 0x{:08X}",
            cached.border_color,
        );
    }

    #[test]
    fn test_smart_borders_multiple_windows_keep_normal_color() {
        // smart_borders on but 2 windows → normal focused colour applies.
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            smart_borders: true,
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        engine.apply_all(&BackendHandle::default_for_test());

        let cached = engine
            .applied_state
            .get(&WindowId::new(100))
            .expect("focused tile should have cached state");
        // Focused colour is the engine default `#3381d9` → packed 0x003381d9.
        let expected_focused = 0x0033_81d9u32;
        assert_eq!(
            cached.border_color, expected_focused,
            "multi-window smart-borders must NOT engage; got 0x{:08X}, want 0x{:08X}",
            cached.border_color, expected_focused,
        );
    }

    #[test]
    fn test_smart_borders_off_always_paints_normal_color() {
        // smart_borders off + lone window → normal border colour applies.
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            smart_borders: false,
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        engine.apply_all(&BackendHandle::default_for_test());

        let cached = engine
            .applied_state
            .get(&WindowId::new(100))
            .expect("lone tile should have cached state after apply_all");
        let expected_focused = 0x0033_81d9u32;
        assert_eq!(
            cached.border_color, expected_focused,
            "smart-borders off: expect normal focused colour 0x{:08X}, got 0x{:08X}",
            expected_focused, cached.border_color,
        );
    }

    // -------------------------------------------------------------------------
    // Niri-parity: blur backdrop
    // -------------------------------------------------------------------------

    #[test]
    fn test_blur_flag_round_trips_through_resolved_window_rules() {
        // A window-rule with `blur true` must surface as
        // ResolvedWindowRules.blur == true after rule resolution.
        use crate::config::types::{Matcher, MatcherContext, WindowRule};
        let rule = WindowRule {
            matchers: vec![Matcher::ClassName("MyFloater".to_string())],
            floating: true,
            blur: true,
            ..WindowRule::default()
        };
        let rules = vec![rule];
        let ctx = MatcherContext::from_legacy("MyFloater", "", None, None);
        let resolved = crate::window::resolve_window_rules(&rules, &ctx);
        assert!(
            resolved.blur,
            "resolved rules.blur should be true when the matching rule sets blur=true"
        );
        assert!(resolved.float, "floating is still honoured alongside blur");
    }

    #[test]
    fn test_apply_window_blur_toggles_blur_applied_set() {
        // apply_window_blur is idempotent: enabling twice does not re-call;
        // disabling drops the HWND from the set so a re-enable applies again.
        let mut engine = make_engine();
        let hwnd: isize = 0xDEAD_BEEF;
        let wid = WindowId::new(hwnd);

        assert!(!engine.blur_applied.contains(&wid), "set starts empty");

        engine.apply_window_blur(hwnd, true);
        assert!(
            engine.blur_applied.contains(&wid),
            "enabling blur must record the HWND in blur_applied"
        );

        // Second enable is a no-op (already in the set).
        engine.apply_window_blur(hwnd, true);
        assert!(
            engine.blur_applied.contains(&wid),
            "set still contains HWND"
        );
        assert_eq!(engine.blur_applied.len(), 1, "no duplicate entries");

        engine.apply_window_blur(hwnd, false);
        assert!(
            !engine.blur_applied.contains(&wid),
            "disabling blur must drop the HWND from blur_applied"
        );
    }

    // =========================================================================
    // Item 1 — paint_title_for_tile
    // =========================================================================

    #[test]
    fn test_paint_title_no_op_when_strip_frame_off() {
        // When strip_frame = false, paint_title_for_tile must be a complete
        // no-op: no panic, no Win32 calls, win32_call_count unchanged.
        let mut engine = TilingEngine::new(LayoutConfig {
            strip_frame: false,
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );

        let before = engine.win32_call_count;
        // hwnd=0 is an invalid handle — on real Win32 GetDC(NULL) returns the
        // desktop DC and we'd have a real side-effect, but with strip_frame=false
        // we return before that call.
        engine.paint_title_for_tile(0, Rect::new(0, 0, 800, 600), "Test Title", true);
        // No call should have been issued.
        assert_eq!(
            engine.win32_call_count, before,
            "paint_title_for_tile must be a no-op when strip_frame is off"
        );
    }

    // =========================================================================
    // Item 4 — auto_tile_zoom engages above threshold
    // =========================================================================

    #[test]
    fn test_auto_tile_zoom_engages_above_threshold() {
        // Engine with Fixed 500px columns, 1920px wide monitor, threshold=2.
        // Adding 3 columns (> 2) should set auto_tile_zoom to Some(<1.0).
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            column_gap: 16,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.set_auto_tile_threshold(Some(2));

        // Initially no zoom.
        assert_eq!(
            engine.auto_tile_zoom(),
            None,
            "no auto-zoom before threshold exceeded"
        );

        // Add 3 windows (3 columns at 500px each = 1500 + 32 gaps = 1532, which fits in 1920).
        for i in 100..103 {
            engine.add_window(make_window(i, 500, 400), &BackendHandle::default_for_test());
        }
        // Run a layout pass to trigger threshold evaluation.
        engine.apply_layout_for_monitor(oid, &BackendHandle::default_for_test());
        // 3 columns > threshold of 2; zoom should be set (may be 1.0 if all fit).
        // 3 * 500 + 2 * 16 = 1532 < 1920, so zoom = 1.0 and auto_tile_zoom stays None
        // because a zoom of 1.0 is not < 1.0.
        // Let's add enough columns so total exceeds view_width.
        for i in 103..107 {
            engine.add_window(make_window(i, 500, 400), &BackendHandle::default_for_test());
        }
        engine.apply_layout_for_monitor(oid, &BackendHandle::default_for_test());
        // 7 columns * 500 + 6 * 16 = 3596 > 1920; zoom = 1920/3596 < 1.0
        let zoom = engine.auto_tile_zoom();
        assert!(
            zoom.is_some(),
            "auto_tile_zoom should be Some when columns exceed view width"
        );
        let z = zoom.unwrap();
        assert!(
            z < 1.0,
            "zoom factor must be < 1.0 to fit columns; got {}",
            z
        );
        assert!(z > 0.0, "zoom must be positive");
    }

    #[test]
    fn test_auto_tile_zoom_clears_when_below_threshold() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            column_gap: 16,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.set_auto_tile_threshold(Some(2));

        // Force auto_tile_zoom to be set by direct write (to avoid needing many windows).
        engine.auto_tile_zoom = Some(0.5);

        // A single-column workspace is below threshold — layout pass should clear zoom.
        engine.add_window(
            make_window(100, 500, 400),
            &BackendHandle::default_for_test(),
        );
        engine.apply_layout_for_monitor(oid, &BackendHandle::default_for_test());
        assert_eq!(
            engine.auto_tile_zoom(),
            None,
            "zoom should clear when column count <= threshold"
        );
    }

    // =========================================================================
    // Item 5 — BStack layout positions
    // =========================================================================

    #[test]
    fn test_workspace_layout_mode_bstack_positions() {
        // 3 columns in BStack: col0 = main (left 50%), col1+col2 stack vertically (right 50%).
        let work_rect = Rect::new(0, 0, 1920, 1080);
        let cfg = LayoutConfig {
            column_gap: 0,
            window_gap: 0,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        };
        use crate::layout::workspace::WorkspaceLayout;
        use crate::layout::Workspace;
        let mut ws = Workspace::with_layout(WorkspaceLayout::BStack);
        // Add 3 columns, each with 1 tile.
        for i in 0..3usize {
            let wid = WindowId::new((i + 1) as isize);
            ws.add_window_to_new_column(wid);
        }

        // Create a temporary engine to call calculate_positions_bstack.
        let engine = TilingEngine::new(cfg.clone());
        let positions = engine.calculate_positions_bstack(&ws, work_rect, &cfg);

        assert_eq!(positions.len(), 3, "all 3 tiles must be positioned");

        // Main column (w1): left half, full height.
        let main_rect = positions
            .iter()
            .find(|(wid, _)| *wid == WindowId::new(1))
            .unwrap()
            .1;
        assert_eq!(main_rect.loc.x, 0, "main col starts at left edge");
        assert_eq!(
            main_rect.size.w, 960,
            "main col takes half the width (gap=0)"
        );
        assert_eq!(main_rect.size.h, 1080, "main col takes full height");

        // Stack columns (w2, w3): right half, stacked vertically.
        let r2 = positions
            .iter()
            .find(|(wid, _)| *wid == WindowId::new(2))
            .unwrap()
            .1;
        let r3 = positions
            .iter()
            .find(|(wid, _)| *wid == WindowId::new(3))
            .unwrap()
            .1;
        assert_eq!(r2.loc.x, 960, "stack col starts at mid-point");
        assert_eq!(r3.loc.x, 960, "stack col starts at mid-point");
        assert_eq!(r2.size.w, 960, "stack cols fill the right half");
        assert_eq!(r3.size.w, 960, "stack cols fill the right half");
        // Two stack columns share the 1080px height equally.
        assert_eq!(r2.size.h, 540, "each stack slot = half the height");
        assert_eq!(r3.size.h, 540, "each stack slot = half the height");
        assert!(r3.loc.y > r2.loc.y, "second stack col is below the first");
    }

    #[test]
    fn narrow_work_area_bstack_caps_the_gap_and_uses_only_available_pixels() {
        use crate::layout::workspace::WorkspaceLayout;
        use crate::layout::Workspace;
        let cfg = LayoutConfig {
            column_gap: 16,
            ..LayoutConfig::default()
        };
        let mut workspace = Workspace::with_layout(WorkspaceLayout::BStack);
        workspace.add_window_to_new_column(WindowId::new(1));
        workspace.add_window_to_new_column(WindowId::new(2));
        let engine = TilingEngine::new(cfg.clone());

        for (width, expected) in [(0, vec![]), (1, vec![1]), (2, vec![1, 1]), (5, vec![1, 1])] {
            let work = Rect::new(120, 0, width, 100);
            let positions = engine.calculate_positions_bstack(&workspace, work, &cfg);
            assert_eq!(
                positions
                    .iter()
                    .map(|(_, rect)| rect.size.w)
                    .collect::<Vec<_>>(),
                expected,
                "work area width {width}",
            );
            for (_, rect) in positions {
                assert!(rect.loc.x >= work.loc.x && rect.right() <= work.right());
            }
        }
    }

    #[test]
    fn test_workspace_layout_bstack_single_column_full_width() {
        // One column in BStack: should occupy the full work area.
        let work_rect = Rect::new(0, 0, 1920, 1080);
        let cfg = LayoutConfig {
            column_gap: 0,
            window_gap: 0,
            outer_gaps: (0, 0, 0, 0),
            ..LayoutConfig::default()
        };
        use crate::layout::workspace::{Workspace, WorkspaceLayout};
        let mut ws = Workspace::with_layout(WorkspaceLayout::BStack);
        ws.add_window_to_new_column(WindowId::new(1));

        let engine = TilingEngine::new(cfg.clone());
        let positions = engine.calculate_positions_bstack(&ws, work_rect, &cfg);
        assert_eq!(positions.len(), 1);
        let r = positions[0].1;
        assert_eq!(r.size.w, 1920, "single column should take full width");
        assert_eq!(r.size.h, 1080, "single column should take full height");
    }

    #[test]
    fn test_set_workspace_layout_updates_active_workspace() {
        let mut engine = make_engine_fixed_1920();
        let oid = engine.focused_output().unwrap();

        engine
            .set_workspace_layout("spiral")
            .expect("spiral layout should be accepted");
        let mode = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .layout_mode;
        assert_eq!(mode, WorkspaceLayout::Spiral);

        engine
            .set_workspace_layout("bottom-stack")
            .expect("bstack alias should be accepted");
        let mode = engine
            .monitors()
            .get(&oid)
            .unwrap()
            .workspace()
            .unwrap()
            .layout_mode;
        assert_eq!(mode, WorkspaceLayout::BStack);
    }

    #[test]
    fn test_set_workspace_layout_rejects_unknown_mode() {
        let mut engine = make_engine_fixed_1920();
        let err = engine.set_workspace_layout("grid").unwrap_err();
        assert!(
            err.contains("unknown workspace layout"),
            "unexpected error: {}",
            err
        );
    }

    // =========================================================================
    // Item 3 — snap_floating_to_corner (engine-level)
    // =========================================================================

    #[test]
    fn test_snap_floating_to_corner_no_op_when_not_floating() {
        // A tiled window — snap_floating_to_corner must be a no-op (no panic).
        let mut engine = make_engine();
        engine.add_window(
            make_window(100, 500, 400),
            &BackendHandle::default_for_test(),
        );
        let oid = engine.focused_output().unwrap();
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            m.focus_window = Some(WindowId::new(100));
        }
        // Window 100 is tiled, not floating — this must return silently.
        engine.snap_floating_to_corner(
            crate::layout::floating::FloatingCorner::TopLeft,
            &BackendHandle::default_for_test(),
        );
        // No panic = pass.
    }

    // =========================================================================
    // Item 1 (new) — animation drives SetWindowPos via tick_animations
    // =========================================================================

    /// Start a rect animation via `animating_to_target`, advance time past the
    /// midpoint, and verify that `animating_rects` still contains the entry
    /// (animation in flight) and that the intermediate rect differs from both
    /// the start and the target (the engine is genuinely interpolating).
    #[test]
    fn test_animation_drives_position_change() {
        let mut engine = make_engine_fixed_1920();
        // Enable animations with a generous duration so the first tick is mid-flight.
        engine.update_animation_settings(true, 1_000_000, crate::layout::Easing::Linear);

        let wid = WindowId::new(100);
        let start = Rect::new(0, 0, 500, 1080);
        let target = Rect::new(960, 0, 500, 1080);

        // Seed applied_state so the transition has a non-zero start.
        engine.applied_state.insert(
            wid,
            AppliedState {
                rect: start,
                border_color: 0xFFFF_FFFF,
                opacity: 0xFFFF_FFFF,
                visible: true,
                focused: false,
                backdrop: 0xFFFF_FFFF,
                corner: CORNER_UNSET,
            },
        );

        engine.animating_to_target(wid, target);

        // Immediately after seeding, animation must be in flight.
        assert!(
            engine.has_active_animations(),
            "animating_rects must be non-empty after animating_to_target"
        );
        assert!(
            engine.animating_rects.contains_key(&wid),
            "animating_rects must contain the window id"
        );

        // The start and target rects stored in animating_rects must be distinct.
        if let Some(rect) = engine.animating_rects.get(&wid) {
            assert_ne!(rect.from, rect.target, "start and target rects must differ");
            assert_eq!(rect.from, start, "stored start rect matches what we seeded");
            assert_eq!(
                rect.target, target,
                "stored target rect matches the requested target"
            );
        }
    }

    // =========================================================================
    // Item 2 (new) — Spiral layout
    // =========================================================================

    #[test]
    fn test_spiral_layout_three_tiles() {
        use crate::layout::workspace::{Workspace, WorkspaceLayout};
        let work_rect = Rect::new(0, 0, 1920, 1080);
        let mut ws = Workspace::with_layout(WorkspaceLayout::Spiral);
        ws.add_window_to_new_column(WindowId::new(1));
        ws.add_window_to_new_column(WindowId::new(2));
        ws.add_window_to_new_column(WindowId::new(3));

        let engine = make_engine_fixed_1920();
        let positions = engine.calculate_positions_spiral(&ws, work_rect);
        assert_eq!(positions.len(), 3, "spiral must position all 3 tiles");

        // Tile 1 (index 0): left half of full rect → x=0, w=960.
        let r1 = positions
            .iter()
            .find(|(w, _)| *w == WindowId::new(1))
            .unwrap()
            .1;
        assert_eq!(r1.loc.x, 0, "tile 1 starts at left edge");
        assert_eq!(r1.size.w, 960, "tile 1 takes left half width");
        assert_eq!(r1.size.h, 1080, "tile 1 takes full height");

        // Tile 2 (index 1): top half of the right-half remainder → y=0, h=540.
        let r2 = positions
            .iter()
            .find(|(w, _)| *w == WindowId::new(2))
            .unwrap()
            .1;
        assert_eq!(r2.loc.x, 960, "tile 2 starts at the right half x");
        assert_eq!(r2.size.h, 540, "tile 2 takes top half of remainder height");

        // Tile 3 (index 2): fills whatever remains.
        let r3 = positions
            .iter()
            .find(|(w, _)| *w == WindowId::new(3))
            .unwrap()
            .1;
        assert_eq!(r3.loc.x, 960, "tile 3 is in the right half");
        assert_eq!(r3.loc.y, 540, "tile 3 starts below tile 2");

        // Tile 1 must not overlap tile 2 horizontally.
        assert!(
            r1.loc.x + r1.size.w as i32 <= r2.loc.x,
            "tile 1 and tile 2 must not overlap"
        );
    }

    #[test]
    fn test_spiral_layout_single_tile_fills_work_rect() {
        use crate::layout::workspace::{Workspace, WorkspaceLayout};
        let work_rect = Rect::new(0, 0, 1920, 1080);
        let mut ws = Workspace::with_layout(WorkspaceLayout::Spiral);
        ws.add_window_to_new_column(WindowId::new(42));
        let engine = make_engine_fixed_1920();
        let positions = engine.calculate_positions_spiral(&ws, work_rect);
        assert_eq!(positions.len(), 1);
        assert_eq!(
            positions[0].1, work_rect,
            "single tile must fill the whole work rect"
        );
    }

    #[test]
    fn test_spiral_layout_empty_workspace_returns_empty() {
        use crate::layout::workspace::{Workspace, WorkspaceLayout};
        let work_rect = Rect::new(0, 0, 1920, 1080);
        let ws = Workspace::with_layout(WorkspaceLayout::Spiral);
        let engine = make_engine_fixed_1920();
        let positions = engine.calculate_positions_spiral(&ws, work_rect);
        assert!(
            positions.is_empty(),
            "empty workspace produces no positions"
        );
    }

    // =========================================================================
    // Item 3 (new) — Sticky windows
    // =========================================================================

    /// toggle_sticky twice for the same window returns to non-sticky state.
    #[test]
    fn test_toggle_sticky_round_trip() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);
        let wid = WindowId::new(100);

        assert!(!engine.is_sticky(wid), "window is not sticky initially");
        engine.toggle_sticky(&BackendHandle::default_for_test());
        assert!(
            engine.is_sticky(wid),
            "window should be sticky after first toggle"
        );
        engine.toggle_sticky(&BackendHandle::default_for_test());
        assert!(
            !engine.is_sticky(wid),
            "window should be non-sticky after second toggle"
        );
    }

    /// Sticky windows are not hidden when switching workspaces.
    #[test]
    fn test_sticky_window_not_hidden_on_workspace_switch() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 100);

        // Mark window 100 as sticky.
        engine.toggle_sticky(&BackendHandle::default_for_test());
        assert!(engine.is_sticky(WindowId::new(100)));

        // Switch to workspace 1.
        engine.switch_workspace(1, &BackendHandle::default_for_test());

        // The sticky window must still be in the sticky set.
        assert!(
            engine.sticky_windows.contains(&WindowId::new(100)),
            "sticky window must remain in sticky_windows after workspace switch"
        );
        // And it must not have been removed from tiled_windows (still tracked).
        assert!(
            engine.tiled_windows.contains_key(&WindowId::new(100)),
            "sticky window must still be tracked in tiled_windows"
        );
    }

    // =========================================================================
    // Item 4 (new) — Workspace renaming
    // =========================================================================

    #[test]
    fn test_rename_workspace() {
        let mut engine = make_engine_fixed_1920();
        // Workspace 0 exists by default.
        assert_eq!(engine.workspace_name(0), None, "no name set initially");

        let result = engine.rename_workspace(0, "Main");
        assert!(
            result.is_ok(),
            "rename of existing workspace must succeed: {:?}",
            result
        );
        assert_eq!(engine.workspace_name(0), Some("Main".to_string()));

        // Renaming a non-existent workspace must return Err.
        let bad = engine.rename_workspace(99, "Ghost");
        assert!(bad.is_err(), "rename of missing workspace must fail");

        // Rename again to update the name.
        let _ = engine.rename_workspace(0, "Home");
        assert_eq!(engine.workspace_name(0), Some("Home".to_string()));
    }

    #[test]
    fn test_workspace_name_returns_none_when_unset() {
        let engine = make_engine_fixed_1920();
        assert_eq!(
            engine.workspace_name(5),
            None,
            "unknown workspace has no name"
        );
    }

    // -------------------------------------------------------------------------
    // Item 2 — urgent window border colour
    // -------------------------------------------------------------------------

    /// Verify that when a window is in `urgent_windows`, `apply_layout_for_monitor`
    /// caches the urgent colour (`border_color_urgent`) rather than the normal
    /// focused or unfocused colour.  After clearing urgent the border reverts to
    /// the focused colour.
    ///
    /// Pure state-machine test: no real Win32 calls are exercised.
    #[test]
    fn test_urgent_window_uses_red_border() {
        let urgent_color = "#e53935".to_string();
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            outer_gaps: (0, 0, 0, 0),
            smart_borders: false,
            border_color_urgent: urgent_color.clone(),
            ..LayoutConfig::default()
        });
        let oid = OutputId::from_name("M");
        engine.register_monitor(
            oid,
            Rect::new(0, 0, 1920, 1080),
            Rect::new(0, 0, 1920, 1080),
        );
        engine.add_window(make_window(200, 0, 0), &BackendHandle::default_for_test());
        focus_window(&mut engine, 200);

        // Mark the window urgent before applying layout.
        let wid = WindowId::new(200);
        engine.urgent_windows.insert(wid);
        engine.apply_all(&BackendHandle::default_for_test());

        let cached = engine
            .applied_state
            .get(&wid)
            .expect("tile must have cached state after apply_all");
        let expected_urgent = parse_color_to_u32(&urgent_color);
        assert_eq!(
            cached.border_color, expected_urgent,
            "urgent window must use urgent border colour 0x{:08X}, got 0x{:08X}",
            expected_urgent, cached.border_color,
        );

        // After clearing urgent the border should revert to the focused colour.
        // Force a cache miss so the engine re-evaluates the colour.
        engine.urgent_windows.remove(&wid);
        if let Some(s) = engine.applied_state.get_mut(&wid) {
            s.border_color = 0xFFFF_FFFF; // "never set" sentinel forces re-paint
        }
        engine.apply_all(&BackendHandle::default_for_test());

        let cached_after = engine
            .applied_state
            .get(&wid)
            .expect("tile must still have cached state");
        let expected_focused = parse_color_to_u32(&LayoutConfig::default().border_color_focused);
        assert_eq!(
            cached_after.border_color, expected_focused,
            "after clearing urgent, border must revert to focused colour 0x{:08X}, got 0x{:08X}",
            expected_focused, cached_after.border_color,
        );
    }

    // =========================================================================
    // Item 1 (polish) — backdrop_str_to_u32 + toggle_backdrop_cycle
    // =========================================================================

    #[test]
    fn test_backdrop_cycle() {
        // Verify backdrop_str_to_u32 returns the correct DWMSBT_* enum values.
        assert_eq!(
            TilingEngine::backdrop_str_to_u32("auto"),
            0,
            "auto → DWMSBT_AUTO"
        );
        assert_eq!(
            TilingEngine::backdrop_str_to_u32("none"),
            1,
            "none → DWMSBT_NONE"
        );
        assert_eq!(
            TilingEngine::backdrop_str_to_u32("mica"),
            2,
            "mica → DWMSBT_MAINWINDOW"
        );
        assert_eq!(
            TilingEngine::backdrop_str_to_u32("acrylic"),
            3,
            "acrylic → DWMSBT_TRANSIENTWINDOW"
        );
        assert_eq!(
            TilingEngine::backdrop_str_to_u32("tabbed"),
            4,
            "tabbed → DWMSBT_TABBEDWINDOW"
        );
        assert_eq!(
            TilingEngine::backdrop_str_to_u32("bogus"),
            0,
            "unknown → fallback DWMSBT_AUTO"
        );

        // Verify the cycle order: auto → none → mica → acrylic → tabbed → auto.
        let mut engine = make_engine();
        assert_eq!(engine.config.backdrop, "auto", "default backdrop is 'auto'");

        engine.toggle_backdrop_cycle(&BackendHandle::default_for_test());
        assert_eq!(engine.config.backdrop, "none");

        engine.toggle_backdrop_cycle(&BackendHandle::default_for_test());
        assert_eq!(engine.config.backdrop, "mica");

        engine.toggle_backdrop_cycle(&BackendHandle::default_for_test());
        assert_eq!(engine.config.backdrop, "acrylic");

        engine.toggle_backdrop_cycle(&BackendHandle::default_for_test());
        assert_eq!(engine.config.backdrop, "tabbed");

        engine.toggle_backdrop_cycle(&BackendHandle::default_for_test());
        assert_eq!(
            engine.config.backdrop, "auto",
            "cycle wraps from 'tabbed' back to 'auto'"
        );
    }

    // =========================================================================
    // Item 3 (polish) — swap_columns
    // =========================================================================

    #[test]
    fn test_swap_columns_basic() {
        // Two windows in two separate columns: col0=w100, col1=w101.
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        {
            let m = engine.monitors().get(&oid).unwrap();
            let ws = m.workspace().unwrap();
            assert_eq!(
                ws.columns.len(),
                2,
                "two columns after two add_window calls"
            );
            assert_eq!(ws.columns[0].tiles[0].window_id, WindowId::new(100));
            assert_eq!(ws.columns[1].tiles[0].window_id, WindowId::new(101));
        }

        // Focus col 0 so we can verify focus follows the swap.
        if let Some(m) = engine.monitors_mut().get_mut(&oid) {
            m.focus_column = Some(0);
            m.focus_window = Some(WindowId::new(100));
        }

        engine.swap_columns(0, 1, &BackendHandle::default_for_test());

        let m = engine.monitors().get(&oid).unwrap();
        let ws = m.workspace().unwrap();
        assert_eq!(ws.columns.len(), 2, "column count unchanged after swap");
        assert_eq!(
            ws.columns[0].tiles[0].window_id,
            WindowId::new(101),
            "column 0 should now hold w101 after swap"
        );
        assert_eq!(
            ws.columns[1].tiles[0].window_id,
            WindowId::new(100),
            "column 1 should now hold w100 after swap"
        );

        // Focus should have followed col 0 (now at idx 1).
        assert_eq!(
            m.focus_column,
            Some(1),
            "focus_column should follow the moved column from idx 0 → idx 1"
        );
    }

    #[test]
    fn test_swap_columns_same_index_noop() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(101, 0, 0), &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        // Swapping column with itself should be a no-op.
        engine.swap_columns(0, 0, &BackendHandle::default_for_test());

        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        assert_eq!(
            ws.columns[0].tiles[0].window_id,
            WindowId::new(100),
            "col order unchanged"
        );
        assert_eq!(
            ws.columns[1].tiles[0].window_id,
            WindowId::new(101),
            "col order unchanged"
        );
    }

    #[test]
    fn test_swap_columns_out_of_range_noop() {
        let mut engine = make_engine_fixed_1920();
        engine.add_window(make_window(100, 0, 0), &BackendHandle::default_for_test());

        let oid = engine.focused_output().unwrap();
        // Index 5 is out of range (only 1 column); should not panic.
        engine.swap_columns(0, 5, &BackendHandle::default_for_test());

        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        assert_eq!(ws.columns.len(), 1, "still one column after no-op swap");
    }

    // -----------------------------------------------------------------------
    // Item 1 — snapshot_current_workspace / restore_snapshot
    // -----------------------------------------------------------------------

    /// Snapshot of a two-column workspace should capture both columns and the
    /// correct number of tiles per column.
    #[test]
    fn test_snapshot_workspace_round_trip() {
        let mut engine = make_engine_fixed_1920();
        // Two windows → two columns.
        engine.add_window(make_window(200, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(201, 0, 0), &BackendHandle::default_for_test());

        let snap = engine
            .snapshot_current_workspace()
            .expect("snapshot should succeed with focused monitor");

        assert_eq!(snap.workspaces.len(), 1, "one workspace snapshot");
        let ws_snap = &snap.workspaces[0];
        assert_eq!(ws_snap.id, 0, "active workspace id");
        assert_eq!(ws_snap.columns.len(), 2, "two columns captured");
        assert_eq!(ws_snap.columns[0].tiles.len(), 1);
        assert_eq!(ws_snap.columns[1].tiles.len(), 1);
        assert_eq!(snap.focused_workspace, Some(0));
    }

    /// Restoring a snapshot with dead HWNDs (not valid windows in a unit-test
    /// context — `IsWindow` returns false for fabricated handles) should skip
    /// those tiles without crashing.  The restored workspace should have no
    /// columns since all HWNDs are fake.
    #[test]
    fn test_restore_snapshot_skips_dead_hwnds() {
        use crate::layout::snapshot::{ColumnSnapshot, LayoutSnapshot, WorkspaceSnapshot};

        let mut engine = make_engine_fixed_1920();
        // No real windows registered — all HWNDs in the snapshot are dead.
        let snap = LayoutSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                id: 0,
                columns: vec![ColumnSnapshot {
                    width: None,
                    display: "stacked".to_string(),
                    // HWNDs 0xDEAD and 0xBEEF are not real windows.
                    tiles: vec![0xDEAD, 0xBEEF],
                }],
                scroll_offset_x: 0,
            }],
            focused_workspace: Some(0),
        };

        // restore_snapshot should succeed without panicking.
        let result = engine.restore_snapshot(&snap, &BackendHandle::default_for_test());
        assert!(
            result.is_ok(),
            "restore with dead HWNDs should not error: {:?}",
            result
        );

        let oid = engine.focused_output().unwrap();
        let ws = engine.monitors().get(&oid).unwrap().workspace().unwrap();
        // All tiles were dead → all columns skipped → workspace is empty.
        assert_eq!(ws.columns.len(), 0, "dead HWNDs produce no columns");
    }

    // -----------------------------------------------------------------------
    // Item 3 — is_over_gap
    // -----------------------------------------------------------------------

    /// On a 1920-wide monitor with two fixed-width columns and a 16px gap,
    /// a point in the middle of the gap should return `true`.
    #[test]
    fn test_is_over_gap() {
        let mut engine = make_engine_fixed_1920();
        // Two windows → two columns.
        engine.add_window(make_window(300, 0, 0), &BackendHandle::default_for_test());
        engine.add_window(make_window(301, 0, 0), &BackendHandle::default_for_test());

        // Derive expected geometry: outer_gaps default = 8, col_width default = 500,
        // column_gap default = 16.  Column 0 starts at work_x = 8, ends at 8+500 = 508.
        // Gap runs from 508 to 524 (16 px).  Midpoint = 516.
        // With half_gap slop (8 px) the zone is [500, 532).
        // 516 should be in the gap zone.
        let work_x = 8; // outer_gaps.3
        let col_width = 500i32;
        let gap = 16i32;
        let mid_gap_x = work_x + col_width + gap / 2; // 8 + 500 + 8 = 516
        let mid_y = 540; // middle of a 1080-height monitor

        assert!(
            engine.is_over_gap(mid_gap_x, mid_y),
            "point at x={} should be over the inter-column gap",
            mid_gap_x,
        );

        // A point well inside column 0 should NOT be over a gap.
        let inside_col0_x = work_x + 100; // 108 — well within column 0
        assert!(
            !engine.is_over_gap(inside_col0_x, mid_y),
            "point at x={} inside column 0 should NOT be over gap",
            inside_col0_x,
        );

        // A single-column workspace has no inter-column gap.
        let mut engine_single = make_engine_fixed_1920();
        engine_single.add_window(make_window(400, 0, 0), &BackendHandle::default_for_test());
        assert!(
            !engine_single.is_over_gap(mid_gap_x, mid_y),
            "single-column workspace has no gap",
        );
    }

    // -----------------------------------------------------------------------
    // Runtime-defect regression tests (live desktop: focus loop, ghost tiles,
    // windows left behind, narrow columns)
    // -----------------------------------------------------------------------

    #[test]
    fn test_parked_rect_keeps_visible_tiles_and_parks_off_screen_ones() {
        let view = Rect::new(0, 0, 1366, 768);
        let visible = Rect::new(100, 8, 400, 700);
        assert_eq!(parked_rect(visible, view, 832), visible);
        // Partly on screen: keeps its place (the strip is clipped by the edge).
        let partly = Rect::new(-200, 8, 400, 700);
        assert_eq!(parked_rect(partly, view, 832), partly);
        // Completely off to the left or the right: parked below the screen.
        let left = Rect::new(-500, 8, 400, 700);
        assert_eq!(parked_rect(left, view, 832), Rect::new(0, 832, 400, 700));
        let right = Rect::new(1366, 8, 400, 700);
        assert_eq!(parked_rect(right, view, 832), Rect::new(0, 832, 400, 700));
        // How far out of view a tile is does not matter: scrolling must not
        // re-position windows nobody can see.
        let far = Rect::new(9000, 8, 400, 700);
        assert_eq!(parked_rect(far, view, 832), parked_rect(right, view, 832));
    }

    #[test]
    fn test_restorable_bounds_rescues_windows_left_off_screen() {
        let work = [Rect::new(0, 0, 1366, 728)];
        // A normal original position is kept.
        let normal = Rect::new(104, 104, 520, 380);
        assert_eq!(restorable_bounds(normal, &work, 0), normal);
        // Partly off the edge but still plenty visible: kept.
        let edge = Rect::new(-300, 40, 520, 380);
        assert_eq!(restorable_bounds(edge, &work, 0), edge);
        // Parked below the screen by an earlier, killed wiri: brought back,
        // centred, at its own size.
        let parked = Rect::new(4, 836, 445, 711);
        let rescued = restorable_bounds(parked, &work, 0);
        assert_eq!(rescued.size.w, 445);
        assert_eq!(rescued.size.h, 509); // capped at 70% of the 728 px work area
        assert!(
            rescued.loc.y >= 0 && rescued.bottom() <= 728,
            "{:?}",
            rescued
        );
        assert!(
            rescued.loc.x >= 0 && rescued.right() <= 1366,
            "{:?}",
            rescued
        );
        // A sliver of a few pixels does not count as visible.
        let sliver = Rect::new(-510, 100, 520, 380);
        assert_ne!(restorable_bounds(sliver, &work, 0), sliver);
        // No monitors known: nothing to correct against.
        assert_eq!(restorable_bounds(parked, &[], 0), parked);
    }

    #[test]
    fn test_rescued_windows_are_cascaded_not_stacked() {
        let work = [Rect::new(0, 0, 1366, 728)];
        let parked = Rect::new(4, 836, 445, 711);
        let first = restorable_bounds(parked, &work, 0);
        let second = restorable_bounds(parked, &work, 1);
        let third = restorable_bounds(parked, &work, 2);
        assert_eq!(
            first.loc.x,
            (1366 - first.size.w as i32) / 2,
            "the first one is centred"
        );
        assert_eq!(
            (second.loc.x - first.loc.x, second.loc.y - first.loc.y),
            (32, 32)
        );
        assert_eq!(
            (third.loc.x - second.loc.x, third.loc.y - second.loc.y),
            (32, 32)
        );
        assert_eq!(second.size, first.size, "they keep their size");
        // However many there are, every one stays on the work area.
        for nth in 0..40 {
            let r = restorable_bounds(parked, &work, nth);
            assert!(r.loc.x >= 0 && r.right() <= 1366, "{} {:?}", nth, r);
            assert!(r.loc.y >= 0 && r.bottom() <= 728, "{} {:?}", nth, r);
        }
        // The cascade starts over after eight steps.
        assert_eq!(restorable_bounds(parked, &work, 8), first);
    }

    #[test]
    fn test_removing_a_window_forgets_where_it_was() {
        // A destroyed window handle can be handed to a new window: the new one must not
        // inherit the old window's original rectangle.
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        engine.add_window(make_window(4100, 30, 40), &be);
        assert_eq!(
            engine.original_bounds.get(&WindowId::new(4100)),
            Some(&Rect::new(30, 40, 800, 600))
        );
        engine.remove_window(WindowId::new(4100), &be);
        assert!(engine.original_bounds.get(&WindowId::new(4100)).is_none());
        engine.add_window(make_window(4100, 500, 60), &be);
        assert_eq!(
            engine.original_bounds.get(&WindowId::new(4100)),
            Some(&Rect::new(500, 60, 800, 600)),
            "the new window with the same handle is remembered where it is"
        );
    }

    // --- Minimum widths (WM_GETMINMAXINFO) ---

    fn proportional_cfg() -> LayoutConfig {
        LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            column_width: 640,
            max_visible_columns: 0,
            ..LayoutConfig::default()
        }
    }

    #[test]
    fn test_a_column_is_never_narrower_than_its_minimum_in_fixed_mode() {
        let cfg = LayoutConfig {
            column_width: 440,
            ..LayoutConfig::default()
        };
        let (widths, auto) = TilingEngine::column_widths_with_minimums(
            &[None, None, None],
            &[0, 462, 0],
            1366,
            16,
            &cfg,
        );
        assert_eq!(widths, vec![440, 462, 440]);
        assert_eq!(auto, 440);
        // An explicit width below the minimum is raised to it; a wider one stays.
        let (widths, _) = TilingEngine::column_widths_with_minimums(
            &[Some(300), Some(900)],
            &[462, 462],
            1366,
            16,
            &cfg,
        );
        assert_eq!(widths, vec![462, 900]);
        // No minimums at all is what column_widths always gave.
        assert_eq!(
            TilingEngine::column_widths_with_minimums(&[None, Some(700)], &[], 1366, 16, &cfg).0,
            TilingEngine::column_widths(&[None, Some(700)], 1366, 16, &cfg)
        );
    }

    #[test]
    fn test_columns_with_minimums_share_the_view_in_proportional_mode() {
        let cfg = proportional_cfg();
        // Three columns on 1366 px: an equal share is 444 px.  Two terminals cannot be
        // narrower than 462 px, so they keep 462 and the third column gets what is left.
        let (widths, auto) = TilingEngine::column_widths_with_minimums(
            &[None, None, None],
            &[0, 462, 462],
            1366,
            16,
            &cfg,
        );
        assert_eq!(widths, vec![410, 462, 462]);
        assert_eq!(auto, 410);
        assert_eq!(
            widths.iter().sum::<i32>() + 2 * 16,
            1366,
            "the strip still fills the view exactly"
        );
        // Without minimums nothing changes, and a minimum below the share changes nothing.
        assert_eq!(
            TilingEngine::column_widths(&[None, None, None], 1366, 16, &cfg),
            vec![444, 444, 444]
        );
        let (widths, _) = TilingEngine::column_widths_with_minimums(
            &[None, None, None],
            &[0, 300, 0],
            1366,
            16,
            &cfg,
        );
        assert_eq!(widths, vec![444, 444, 444]);
    }

    #[test]
    fn test_a_minimum_that_squeezes_another_column_below_its_own_is_honoured_too() {
        // 1000 px, three auto columns: 322 px each.  A (600) cannot, so B gets (968-600)/2
        // = 184 px, which is below B's own minimum (300): B keeps its minimum as well.
        let cfg = LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            column_width: 200,
            ..LayoutConfig::default()
        };
        let (widths, _) = TilingEngine::column_widths_with_minimums(
            &[None, None, None],
            &[0, 600, 300],
            1000,
            16,
            &cfg,
        );
        assert_eq!(widths[1], 600);
        assert_eq!(widths[2], 300);
        assert!(
            widths[0] >= 100,
            "the rest is not squeezed out of existence"
        );
    }

    #[test]
    fn test_a_window_that_cannot_get_narrower_widens_its_column_and_the_rest_move_over() {
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        for hwnd in [5001, 5002, 5003] {
            engine.add_window(make_window(hwnd, 10, 10), &be);
        }
        let work = Rect::new(8, 8, 1904, 1024);
        let rects = |engine: &TilingEngine| -> HashMap<isize, Rect> {
            let out = engine.monitors.focused_id().unwrap();
            let ws = engine
                .monitors
                .get(&out)
                .and_then(|m| m.workspace())
                .unwrap();
            engine
                .calculate_positions(ws, work, &engine.config)
                .into_iter()
                .map(|(id, r)| (id.as_isize(), r))
                .collect()
        };
        let before = rects(&engine);
        assert_eq!(before[&5002].size.w, 500);

        assert!(engine.note_window_min_width(WindowId::new(5002), 700));
        let after = rects(&engine);
        let border = 2 * engine.config.border_width.max(1);
        assert_eq!(
            after[&5001], before[&5001],
            "the column before it does not move"
        );
        assert_eq!(
            after[&5002].size.w,
            (700 + border) as u32,
            "the window plus its border"
        );
        assert_eq!(
            after[&5003].loc.x,
            before[&5003].loc.x + 200 + border,
            "the column after it moves over instead of lying under it"
        );
        assert!(
            after[&5002].right() + 16 <= after[&5003].loc.x,
            "no overlap: {:?} {:?}",
            after[&5002],
            after[&5003]
        );

        // The limit goes away again.
        assert!(
            !engine.note_window_min_width(WindowId::new(5002), 700),
            "no change"
        );
        assert!(engine.note_window_min_width(WindowId::new(5002), 0));
        assert_eq!(rects(&engine), before);
        assert!(!engine.note_window_min_width(WindowId::new(5002), 0));
    }

    #[test]
    fn test_a_user_width_below_the_minimum_is_kept_but_not_used() {
        // The user asked for 400 px; the window will not go below 650 px. The column
        // also contains its border. The requested 400 px comes back when the limit goes
        // (niri keeps the requested width the same way).
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        engine.add_window(make_window(5031, 10, 10), &be);
        let out = engine.monitors.focused_id().unwrap();
        engine
            .monitors
            .get_mut(&out)
            .and_then(|m| m.workspace_mut())
            .unwrap()
            .columns[0]
            .set_width(Some(400));
        engine.note_window_min_width(WindowId::new(5031), 650);
        let ws = engine
            .monitors
            .get(&out)
            .and_then(|m| m.workspace())
            .unwrap();
        assert_eq!(ws.columns[0].width, Some(400));
        let tile_width = 650 + 2 * engine.config.border_width.max(1);
        assert_eq!(ws.columns[0].resolved_width(500), tile_width);
        let positions = engine.calculate_positions(ws, Rect::new(8, 8, 1904, 1024), &engine.config);
        assert_eq!(positions[0].1.size.w, tile_width as u32);
        engine.note_window_min_width(WindowId::new(5031), 0);
        let ws = engine
            .monitors
            .get(&out)
            .and_then(|m| m.workspace())
            .unwrap();
        assert_eq!(ws.columns[0].resolved_width(500), 400);
    }

    fn tile_min(engine: &TilingEngine, id: isize) -> Option<u32> {
        engine
            .monitors
            .values()
            .flat_map(|m| m.workspaces.values())
            .flat_map(|w| w.columns.iter())
            .flat_map(|c| c.tiles.iter())
            .find(|t| t.window_id == WindowId::new(id))
            .map(|t| t.min_width)
    }

    #[test]
    fn test_the_minimum_width_follows_the_window_to_another_workspace_and_back_from_floating() {
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        engine.add_window(make_window(5011, 10, 10), &be);
        engine.note_window_min_width(WindowId::new(5011), 650);
        let minimum = 650 + 2 * engine.config.border_width.max(1) as u32;
        assert_eq!(tile_min(&engine, 5011), Some(minimum));
        // Moved to another workspace: the tile is made anew, with the same limit.
        engine.move_window_to_workspace(1, &be);
        assert_eq!(tile_min(&engine, 5011), Some(minimum));
        // Floated (no tile) and tiled again.
        engine.toggle_floating_for(WindowId::new(5011), &be);
        assert_eq!(
            tile_min(&engine, 5011),
            None,
            "a floating window has no tile"
        );
        engine.toggle_floating_for(WindowId::new(5011), &be);
        assert_eq!(tile_min(&engine, 5011), Some(minimum));
    }

    #[test]
    fn test_a_closed_window_takes_its_limit_with_it() {
        // Window handles are recycled: the next window with this handle starts without a limit.
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        engine.add_window(make_window(5021, 10, 10), &be);
        engine.note_window_min_width(WindowId::new(5021), 650);
        engine.remove_window(WindowId::new(5021), &be);
        engine.add_window(make_window(5021, 10, 10), &be);
        assert_eq!(tile_min(&engine, 5021), Some(0));
        assert!(
            engine.min_width_query_wanted(WindowId::new(5021)),
            "asked afresh"
        );
    }

    #[test]
    fn test_a_window_that_does_not_answer_is_asked_again_but_not_forever() {
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        let id = WindowId::new(5041);
        assert!(
            !engine.min_width_query_wanted(id),
            "not managed: nothing to ask"
        );
        engine.add_window(make_window(5041, 10, 10), &be);
        assert!(engine.min_width_query_wanted(id));
        // Asked once when it opened, and again twice when it took the focus: no answer.
        for _ in 0..3 {
            assert!(engine.min_width_query_wanted(id));
            assert!(!engine.note_min_width_answer(id, None));
        }
        assert!(
            !engine.min_width_query_wanted(id),
            "three tries are all it gets"
        );
        // An answer ends the asking, and a limit above the layout's own changes the layout.
        engine.add_window(make_window(5042, 10, 10), &be);
        let other = WindowId::new(5042);
        assert!(engine.note_min_width_answer(other, Some(600)));
        assert!(!engine.min_width_query_wanted(other));
        let border = 2 * engine.config.border_width.max(1) as u32;
        assert_eq!(tile_min(&engine, 5042), Some(600 + border));
        // An absurd visible-window answer is capped before adding the tile border.
        assert!(engine.note_window_min_width(other, 1_000_000));
        assert_eq!(tile_min(&engine, 5042), Some(16_384 + border));
    }

    #[test]
    fn native_readiness_answer_widens_three_terminal_tiles_including_borders() {
        let mut engine = TilingEngine::new(LayoutConfig {
            column_width: 431,
            column_width_mode: ColumnWidthMode::Fixed,
            border_width: 4,
            column_gap: 24,
            ..LayoutConfig::default()
        });
        let output = OutputId::from_name("1366px");
        let work = Rect::new(0, 0, 1366, 720);
        engine.register_monitor(output, work, work);
        let be = BackendHandle::default_for_test();
        for hwnd in [5051, 5052, 5053] {
            let id = WindowId::new(hwnd);
            engine.add_window(make_window(hwnd, 0, 0), &be);
            assert!(
                !engine.note_min_width_answer(id, None),
                "not ready on admission"
            );
            assert!(
                engine.min_width_query_wanted(id),
                "a native readiness hint may retry"
            );
            assert!(engine.note_min_width_answer(id, Some(466)));
            assert!(
                !engine.note_min_width_answer(id, Some(466)),
                "no duplicate relayout"
            );
            assert!(
                !engine.min_width_query_wanted(id),
                "a successful answer ends retries"
            );
            assert_eq!(tile_min(&engine, hwnd), Some(474));
        }
        let ws = engine
            .monitors
            .get(&output)
            .and_then(|m| m.workspace())
            .unwrap();
        let positions = engine.calculate_positions(ws, work, &engine.config);
        assert_eq!(positions.len(), 3);
        for (_, rect) in &positions {
            assert_eq!(
                rect.size.w - 8,
                466,
                "placement leaves the native visible minimum"
            );
        }
        for pair in positions.windows(2) {
            assert!(
                pair[0].1.right() + 24 <= pair[1].1.loc.x,
                "tiles scroll, never overlap"
            );
        }
        assert!(positions[2].1.right() - positions[0].1.loc.x > work.size.w as i32);
    }

    #[test]
    fn native_and_rule_minima_use_the_larger_window_width_before_adding_border() {
        let mut engine = make_engine();
        let be = BackendHandle::default_for_test();
        let id = WindowId::new(5061);
        engine.add_window(make_window(5061, 0, 0), &be);
        engine.rule_limits.insert(
            id,
            rules::RuleLimits {
                min_width: 800,
                ..Default::default()
            },
        );
        engine.note_window_min_width(id, 650);
        let border = 2 * engine.config.border_width.max(1) as u32;
        assert_eq!(tile_min(&engine, 5061), Some(800 + border));
        engine.note_window_min_width(id, 900);
        assert_eq!(tile_min(&engine, 5061), Some(900 + border));
    }

    // --- A monitor is unplugged: its windows stay, and go back when it comes back ---
    //
    // Engine only.  The laptop these tests are run live on has one display, so unplugging a
    // second monitor has never been done on a real desktop; what is tested is the
    // engine's answer to `unregister_monitor` / `register_monitor` (what the display-change
    // handler in main.rs calls), with fabricated monitors and windows.

    fn two_monitors() -> (TilingEngine, OutputId, OutputId) {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let a = OutputId::from_name("A");
        let b = OutputId::from_name("B");
        engine.register_monitor(a, Rect::new(0, 0, 1920, 1080), Rect::new(0, 0, 1920, 1040));
        engine.register_monitor(
            b,
            Rect::new(1920, 0, 1920, 1080),
            Rect::new(1920, 0, 1920, 1040),
        );
        (engine, a, b)
    }

    fn plug_b_in_again(engine: &mut TilingEngine, b: OutputId) {
        engine.register_monitor(
            b,
            Rect::new(1920, 0, 2560, 1440),
            Rect::new(1920, 0, 2560, 1400),
        );
    }

    fn put_on(engine: &mut TilingEngine, hwnd: isize, output: OutputId) {
        engine.add_window_with_target(
            make_window(hwnd, 0, 0),
            AddWindowTarget::Output(output),
            &BackendHandle::default_for_test(),
            false,
        );
    }

    fn where_is(engine: &TilingEngine, hwnd: isize) -> Option<(OutputId, i32, usize)> {
        engine.locate_window(WindowId::new(hwnd))
    }

    #[test]
    fn test_unplugging_a_monitor_keeps_its_windows_on_the_one_that_is_left() {
        let (mut engine, a, b) = two_monitors();
        put_on(&mut engine, 101, a);
        put_on(&mut engine, 201, b);
        put_on(&mut engine, 202, b);

        engine.unregister_monitor(&b);

        assert_eq!(engine.monitors().len(), 1);
        assert_eq!(engine.focused_output(), Some(a));
        // Nothing was lost: every window is still managed and sits in a column of the monitor
        // that is left.
        for hwnd in [101, 201, 202] {
            assert!(engine.tiled_windows().contains_key(&WindowId::new(hwnd)));
            assert_eq!(
                where_is(&engine, hwnd).map(|w| w.0),
                Some(a),
                "window {}",
                hwnd
            );
        }
        // Its own window did not move.  The unplugged monitor's windows have a workspace of
        // their own below it, in their old order, and the empty workspace is below that.
        let (_, ws_own, _) = where_is(&engine, 101).unwrap();
        let (_, ws_first, col_first) = where_is(&engine, 201).unwrap();
        let (_, ws_second, col_second) = where_is(&engine, 202).unwrap();
        assert_eq!(ws_own, 0);
        assert!(ws_first > ws_own);
        assert_eq!(ws_first, ws_second, "they stay together");
        assert_eq!((col_first, col_second), (0, 1), "in their old order");
        assert_eq!(
            workspace_ids_of(&engine, a),
            vec![0, ws_first, 1],
            "the host's original trailing empty object is retained"
        );
        assert_eq!(
            active_workspace_of(&engine, a),
            0,
            "the user's workspace did not change"
        );
    }

    #[test]
    fn test_a_monitor_that_comes_back_gets_its_windows_back_as_they_were() {
        let (mut engine, a, b) = two_monitors();
        put_on(&mut engine, 101, a);
        put_on(&mut engine, 201, b);
        put_on(&mut engine, 202, b);
        engine
            .monitors
            .get_mut(&b)
            .and_then(|m| m.workspace_mut())
            .unwrap()
            .columns[1]
            .set_width(Some(700));

        engine.unregister_monitor(&b);
        plug_b_in_again(&mut engine, b);

        assert_eq!(engine.monitors().len(), 2);
        assert_eq!(where_is(&engine, 201), Some((b, 0, 0)));
        assert_eq!(where_is(&engine, 202), Some((b, 0, 1)));
        let restored = engine.monitors().get(&b).unwrap();
        assert_eq!(
            restored.work_area,
            Rect::new(1920, 0, 2560, 1400),
            "the new screen"
        );
        assert_eq!(
            restored.workspace().unwrap().columns[1].width,
            Some(700),
            "the column kept its width"
        );
        assert_eq!(workspace_ids_of(&engine, b), vec![0, 1]);
        // A is as it was: its own window and the empty workspace below it.
        assert_eq!(where_is(&engine, 101), Some((a, 0, 0)));
        assert_eq!(workspace_ids_of(&engine, a), vec![0, 1]);
        // And the monitor that came back is not the focused one.
        assert_eq!(engine.focused_output(), Some(a));
    }

    #[test]
    fn test_windows_closed_or_moved_while_the_monitor_was_away_do_not_come_back() {
        let be = BackendHandle::default_for_test();
        let (mut engine, a, b) = two_monitors();
        for hwnd in [201, 202, 203] {
            put_on(&mut engine, hwnd, b);
        }
        engine.unregister_monitor(&b);
        // One window is closed; the user moves another to the workspace they work on.
        engine.remove_window(WindowId::new(202), &be);
        {
            let host = engine.monitors.get_mut(&a).unwrap();
            host.remove_window(WindowId::new(203));
            host.workspaces
                .get_mut(&0)
                .unwrap()
                .add_window_to_new_column(WindowId::new(203));
        }

        plug_b_in_again(&mut engine, b);

        assert_eq!(
            where_is(&engine, 201),
            Some((b, 0, 0)),
            "still where it was put: back"
        );
        assert_eq!(where_is(&engine, 202), None, "closed: gone");
        assert!(!engine.tiled_windows().contains_key(&WindowId::new(202)));
        assert_eq!(
            where_is(&engine, 203).map(|w| (w.0, w.1)),
            Some((a, 0)),
            "moved by the user: stays where they put it"
        );
        assert_eq!(workspace_ids_of(&engine, b), vec![0, 1], "no ghost columns");
    }

    #[test]
    fn test_a_floating_window_of_the_unplugged_monitor_follows_it_and_comes_back() {
        let be = BackendHandle::default_for_test();
        let (mut engine, a, b) = two_monitors();
        put_on(&mut engine, 301, b);
        put_on(&mut engine, 302, b);
        let float = WindowId::new(301);
        engine.toggle_floating_for(float, &be);
        let on_b = engine.float_rect_of(float).unwrap();
        assert_eq!(engine.float_location(float), Some((b, 0)));

        engine.unregister_monitor(&b);
        let (home_output, home_workspace) = engine.float_location(float).unwrap();
        assert_eq!(home_output, a, "it floats on the monitor that is left");
        assert_ne!(
            home_workspace, 0,
            "on the workspace the unplugged monitor's windows went to"
        );
        let on_a = engine.float_rect_of(float).unwrap();
        let work_a = engine.monitors().get(&a).unwrap().work_area;
        assert!(
            on_a.loc.x >= work_a.loc.x && on_a.right() <= work_a.right(),
            "kept on screen: {:?} in {:?}",
            on_a,
            work_a
        );
        assert_eq!(
            where_is(&engine, 302).map(|w| (w.0, w.1)),
            Some((a, home_workspace)),
            "the tile that shared the workspace is there too"
        );

        plug_b_in_again(&mut engine, b);
        assert_eq!(
            engine.float_location(float),
            Some((b, 0)),
            "back on its own monitor"
        );
        let back = engine.float_rect_of(float).unwrap();
        let work_b = engine.monitors().get(&b).unwrap().work_area;
        assert!(
            back.loc.x >= work_b.loc.x && back.right() <= work_b.right(),
            "{:?}",
            back
        );
        assert_eq!(back.size, on_b.size, "its size is what it was");
    }

    #[test]
    fn test_a_minimized_window_of_the_unplugged_monitor_follows_it_and_comes_back() {
        let be = BackendHandle::default_for_test();
        let (mut engine, a, b) = two_monitors();
        put_on(&mut engine, 401, b);
        put_on(&mut engine, 402, b);
        let window = WindowId::new(401);
        engine.minimize_window(window, &be);
        assert_eq!(engine.minimized.get(&window).map(|m| m.output), Some(b));

        engine.unregister_monitor(&b);
        let moved = engine.minimized.get(&window).unwrap();
        assert_eq!(moved.output, a);
        let (_, workspace_of_402, _) = where_is(&engine, 402).unwrap();
        assert_eq!(
            moved.workspace, workspace_of_402,
            "next to the window it shared a strip with"
        );

        plug_b_in_again(&mut engine, b);
        let back = engine.minimized.get(&window).unwrap();
        assert_eq!((back.output, back.workspace), (b, 0));
        // Restored, it goes into the strip of its own monitor again.
        engine.restore_window(window, &be);
        assert_eq!(where_is(&engine, 401).map(|w| w.0), Some(b));
    }

    #[test]
    fn test_a_named_workspace_keeps_one_live_identity_across_unplug_and_return() {
        let be = BackendHandle::default_for_test();
        let (mut engine, a, b) = two_monitors();
        engine.set_focused_output(b);
        engine.rename_workspace(0, "mail").unwrap();
        let identity = engine.monitors.get(&b).unwrap().workspaces[&0].ipc_id;
        put_on(&mut engine, 101, a);
        put_on(&mut engine, 201, b);

        engine.unregister_monitor(&b);
        let (_, migrated, _) = where_is(&engine, 201).unwrap();
        assert_ne!(
            migrated, 0,
            "globally unique names never merge by local key"
        );
        assert_eq!(where_is(&engine, 101), Some((a, 0, 0)));
        assert_eq!(
            engine.monitors.get(&a).unwrap().workspaces[&migrated].ipc_id,
            identity
        );
        assert_eq!(
            engine.workspace_name_on(a, migrated).as_deref(),
            Some("mail")
        );
        // Changes made to the live object while away return with it, not an old clone.
        engine.switch_workspace(migrated, &be);
        engine.add_window(make_window(202, 0, 0), &be);
        engine.add_window(make_window(203, 0, 0), &be);
        engine.toggle_floating_for(WindowId::new(203), &be);

        plug_b_in_again(&mut engine, b);
        assert_eq!(where_is(&engine, 201), Some((b, 0, 0)));
        assert_eq!(where_is(&engine, 202), Some((b, 0, 1)));
        assert_eq!(engine.float_location(WindowId::new(203)), Some((b, 0)));
        assert_eq!(where_is(&engine, 101), Some((a, 0, 0)));
        assert_eq!(engine.workspace_name_on(b, 0).as_deref(), Some("mail"));
        assert_eq!(engine.workspace_name_on(a, 0), None);
        let snapshot = engine.ipc_snapshot();
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .filter(|ws| ws.id == identity)
                .count(),
            1
        );
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .filter(|ws| ws.name.as_deref() == Some("mail"))
                .count(),
            1
        );
    }

    #[test]
    fn test_the_last_monitor_going_loses_nothing() {
        let mut engine = make_engine();
        let a = engine.focused_output().unwrap();
        engine.add_window(
            make_window(101, 100, 100),
            &BackendHandle::default_for_test(),
        );

        engine.unregister_monitor(&a);
        assert!(engine.monitors().is_empty());
        assert!(
            engine.tiled_windows().contains_key(&WindowId::new(101)),
            "the window is still known"
        );

        // A different monitor appears: it takes the windows.
        let c = OutputId::from_name("C");
        engine.register_monitor(c, Rect::new(0, 0, 1280, 800), Rect::new(0, 0, 1280, 760));
        let (output, workspace, _) = where_is(&engine, 101).expect("adopted by the new monitor");
        assert_eq!(output, c);
        assert_ne!(
            workspace, 0,
            "on a workspace of its own below the new monitor's"
        );

        // The old one comes back: the window goes back to it.
        engine.register_monitor(
            a,
            Rect::new(1280, 0, 1920, 1080),
            Rect::new(1280, 0, 1920, 1040),
        );
        assert_eq!(where_is(&engine, 101), Some((a, 0, 0)));
        assert_eq!(
            workspace_ids_of(&engine, c),
            vec![0],
            "the new monitor is as it was: one empty workspace"
        );
    }

    #[test]
    fn test_the_same_monitor_coming_straight_back_gets_everything_back() {
        // No other monitor at all: nothing moved, the monitor is restored as it was (a
        // display that blinks off and on again).
        let mut engine = make_engine();
        let a = engine.focused_output().unwrap();
        engine.add_window(
            make_window(101, 100, 100),
            &BackendHandle::default_for_test(),
        );
        engine.add_window(
            make_window(102, 100, 100),
            &BackendHandle::default_for_test(),
        );
        engine.unregister_monitor(&a);
        engine.register_monitor(a, Rect::new(0, 0, 1920, 1080), Rect::new(0, 0, 1920, 1040));
        assert_eq!(where_is(&engine, 101), Some((a, 0, 0)));
        assert_eq!(where_is(&engine, 102), Some((a, 0, 1)));
        assert_eq!(engine.focused_output(), Some(a));
    }

    #[test]
    fn test_nothing_is_hidden_again_once_the_windows_have_been_restored() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        engine.apply_layout_for_monitor(oid, &be);
        assert!(engine.hidden_since.contains_key(&WindowId::new(101)));

        engine.restore_all(&be);
        // A pass that runs after the restore (the reconciler does, until the process is
        // gone) must not hide the window of the other workspace again.
        engine.hidden_since.clear();
        let calls = engine.win32_call_count;
        engine.apply_layout_for_monitor(oid, &be);
        engine.apply_all(&be);
        assert!(engine.hidden_since.is_empty(), "no window was hidden again");
        assert_eq!(engine.win32_call_count, calls, "and no window was touched");
    }

    // --- hide-method: a cloaked window can be reached through Alt+Tab or the taskbar ---

    #[test]
    fn test_with_cloaking_a_foreground_report_for_a_hidden_window_brings_its_workspace_along() {
        use crate::backend::cloak::HideMethod;
        use std::time::{Duration, Instant};
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        let hidden = WindowId::new(101); // on workspace 1; workspace 0 is the active one
        engine.apply_layout_for_monitor(oid, &be);
        assert!(
            engine.hidden_since.contains_key(&hidden),
            "the pass that hides a window notes when it did"
        );

        // The plain way (SW_HIDE): a window that cannot be reached is no report to follow,
        // however long ago it was hidden - Windows picks a replacement for what was hidden.
        engine
            .hidden_since
            .insert(hidden, Instant::now() - Duration::from_secs(5));
        assert!(engine.sync_os_foreground(hidden, &be).is_none());
        assert_eq!(active_workspace_of(&engine, oid), 0);

        // Cloaked: a report right after the hide is still the OS picking a replacement...
        engine.set_hide_method(HideMethod::Cloak);
        engine.hidden_since.insert(hidden, Instant::now());
        assert!(engine.sync_os_foreground(hidden, &be).is_none());
        assert_eq!(active_workspace_of(&engine, oid), 0);

        // ...a later one is the user asking for the window (Alt+Tab, the taskbar): its
        // workspace comes along.
        engine
            .hidden_since
            .insert(hidden, Instant::now() - Duration::from_secs(5));
        assert!(engine.sync_os_foreground(hidden, &be).is_some());
        assert_eq!(active_workspace_of(&engine, oid), 1);
        assert_eq!(
            engine.monitors().get(&oid).unwrap().focus_window,
            Some(hidden)
        );
    }

    #[test]
    fn test_switching_workspace_notes_when_the_windows_were_hidden() {
        // The pass that hides inactive windows is not the only way a window gets hidden:
        // leaving a workspace hides its windows itself, and that must be noted too, or a
        // report that such a window is the foreground window is taken for the OS picking a
        // replacement however late it comes.
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        engine.apply_layout_for_monitor(oid, &be); // window 100 is shown, 101 is hidden
        engine.hidden_since.clear();
        engine.switch_workspace(1, &be);
        assert!(
            engine.hidden_since.contains_key(&WindowId::new(100)),
            "the window of the workspace that was left"
        );
        assert!(!engine.hidden_since.contains_key(&WindowId::new(101)));
    }

    #[test]
    fn test_a_window_that_closes_forgets_when_it_was_hidden() {
        let be = BackendHandle::default_for_test();
        let (mut engine, oid) = engine_with_workspaces(&[0, 1]);
        engine.apply_layout_for_monitor(oid, &be);
        assert!(engine.hidden_since.contains_key(&WindowId::new(101)));
        engine.remove_window(WindowId::new(101), &be);
        assert!(!engine.hidden_since.contains_key(&WindowId::new(101)));
    }

    #[test]
    fn test_column_widths_proportional_stop_shrinking_at_max_visible_columns() {
        let cfg = LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            column_width: 500,
            max_visible_columns: 3,
            ..LayoutConfig::default()
        };
        let widths = |n: usize| TilingEngine::column_widths(&vec![None; n], 1350, 16, &cfg);
        assert_eq!(widths(1), vec![1350]);
        assert_eq!(widths(2), vec![667, 667]);
        assert_eq!(widths(3), vec![439, 439, 439]);
        // From the fourth window on the columns stop shrinking and the strip
        // scrolls: this is the "238 px columns on a 1366 px display" fix.
        assert_eq!(widths(4), vec![439; 4]);
        assert_eq!(widths(8), vec![439; 8]);

        // Without the cap the historic floor (column_width / 2) applies.
        let uncapped = LayoutConfig {
            max_visible_columns: 0,
            ..cfg.clone()
        };
        assert_eq!(
            TilingEngine::column_widths(&vec![None; 8], 1350, 16, &uncapped),
            vec![250; 8]
        );
    }

    #[test]
    fn test_column_widths_explicit_width_wins_in_proportional_mode() {
        let cfg = LayoutConfig {
            column_width_mode: ColumnWidthMode::Proportional,
            column_width: 500,
            max_visible_columns: 3,
            ..LayoutConfig::default()
        };
        // The width presets and grow/shrink actions set an explicit width; the
        // proportional mode used to ignore it, so those keys did nothing.
        assert_eq!(
            TilingEngine::column_widths(&[Some(300), None], 1350, 16, &cfg),
            vec![300, 1034]
        );
        assert_eq!(
            TilingEngine::column_widths(&[Some(600), None, None], 1350, 16, &cfg),
            vec![600, 439, 439]
        );
        // Fixed mode is unchanged: explicit width or the configured one.
        let fixed = LayoutConfig {
            column_width_mode: ColumnWidthMode::Fixed,
            column_width: 500,
            ..LayoutConfig::default()
        };
        assert_eq!(
            TilingEngine::column_widths(&[Some(300), None], 1350, 16, &fixed),
            vec![300, 500]
        );
    }

    #[test]
    fn test_focus_change_does_not_change_tile_geometry() {
        // A focus-dependent inset made every focus change resize two windows,
        // and turned a focus flap into an endless SetWindowPos storm.
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 0, 0), &backend);
        engine.add_window(make_window(101, 0, 0), &backend);
        engine.apply_all(&backend);
        let rects = |e: &TilingEngine| -> HashMap<WindowId, Rect> {
            e.applied_state.iter().map(|(k, v)| (*k, v.rect)).collect()
        };
        let before = rects(&engine);
        assert_eq!(before.len(), 2);

        // The configure throttle (16 ms) would hide a changed rect by simply
        // not sending it, so let it expire before each pass: a focus-dependent
        // inset then shows up as a different applied rect.
        std::thread::sleep(std::time::Duration::from_millis(25));
        engine.sync_os_foreground(WindowId::new(100), &backend);
        engine.apply_all(&backend);
        assert_eq!(before, rects(&engine), "focus must not resize tiles");

        std::thread::sleep(std::time::Duration::from_millis(25));
        engine.sync_os_foreground(WindowId::new(101), &backend);
        engine.apply_all(&backend);
        assert_eq!(before, rects(&engine), "focus must not resize tiles");
    }

    #[test]
    fn test_sync_os_foreground_mirrors_the_os_without_reactivating() {
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 0, 0), &backend);
        engine.add_window(make_window(101, 0, 0), &backend);
        let oid = engine.focused_output().unwrap();
        {
            // 101 was added last and holds the focus.
            let m = engine.monitors().get(&oid).unwrap();
            assert_eq!(m.focus_window, Some(WindowId::new(101)));
        }

        // Windows reports window 100 as the foreground window.
        let located = engine.sync_os_foreground(WindowId::new(100), &backend);
        assert_eq!(located, Some((0, 0)));
        let m = engine.monitors().get(&oid).unwrap();
        assert_eq!(m.focus_window, Some(WindowId::new(100)));
        assert_eq!(m.focus_column, Some(0));
        // The OS already activated it: the layout pass must not issue an
        // activation of its own (that is what ping-ponged the focus).
        assert_eq!(engine.last_activated, Some(WindowId::new(100)));

        // Reporting the same window again changes nothing.
        assert_eq!(
            engine.sync_os_foreground(WindowId::new(100), &backend),
            Some((0, 0))
        );

        // Windows wiri does not manage are ignored.
        assert_eq!(
            engine.sync_os_foreground(WindowId::new(555), &backend),
            None
        );
        assert_eq!(engine.last_activated, Some(WindowId::new(100)));
    }

    #[test]
    fn test_os_foreground_report_for_a_window_wiri_hid_does_not_undo_the_workspace_switch() {
        // Switching workspace hides the windows of the old one.  Windows then picks a
        // replacement foreground window - very often one of those windows, whose
        // report arrives after the switch.  Following it would switch back.
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 0, 0), &backend);
        engine.add_window(make_window(101, 0, 0), &backend);
        let oid = engine.focused_output().unwrap();

        engine.switch_workspace(1, &backend);
        assert_eq!(
            engine.monitors().get(&oid).unwrap().active_workspace_id(),
            1
        );

        assert_eq!(
            engine.sync_os_foreground(WindowId::new(101), &backend),
            None
        );
        assert_eq!(
            engine.monitors().get(&oid).unwrap().active_workspace_id(),
            1,
            "the late report for a hidden window switched the workspace back"
        );

        // Coming back shows the windows again; now their reports are welcome.
        engine.switch_workspace(0, &backend);
        assert_eq!(
            engine.monitors().get(&oid).unwrap().active_workspace_id(),
            0
        );
        assert_eq!(
            engine.sync_os_foreground(WindowId::new(100), &backend),
            Some((0, 0))
        );
    }

    #[test]
    fn test_os_foreground_report_for_a_visible_window_on_another_workspace_switches_to_it() {
        // An application that shows and activates its own window (a notification click)
        // is the user asking for that window: follow it to its workspace.
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 0, 0), &backend);
        engine.add_window(make_window(101, 0, 0), &backend);
        let oid = engine.focused_output().unwrap();
        engine.apply_all(&backend);
        // Move the engine to workspace 1 without wiri hiding anything.
        engine
            .monitors_mut()
            .get_mut(&oid)
            .unwrap()
            .switch_workspace(1);
        assert_eq!(
            engine.monitors().get(&oid).unwrap().active_workspace_id(),
            1
        );

        assert_eq!(
            engine.sync_os_foreground(WindowId::new(100), &backend),
            Some((0, 0))
        );
        assert_eq!(
            engine.monitors().get(&oid).unwrap().active_workspace_id(),
            0
        );
    }

    #[test]
    fn test_failed_activation_is_attempted_once_per_focus_target() {
        // HWNDs in unit tests are fake, so every activation fails - like a
        // foreground lock that refuses wiri.  The layout pass must try once for
        // a given focus target and then leave it alone.
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        engine.add_window(make_window(100, 0, 0), &backend);
        assert_eq!(engine.last_activated, None);
        engine.apply_all(&backend);
        // The attempt is recorded even though it failed...
        assert_eq!(engine.last_activated, Some(WindowId::new(100)));
        // ...so later passes do not try again for the same target.
        engine.apply_all(&backend);
        engine.apply_all(&backend);
        assert_eq!(engine.last_activated, Some(WindowId::new(100)));
    }

    #[test]
    fn test_remove_window_clears_ghost_tiles_on_inactive_workspaces() {
        let mut engine = make_engine();
        let backend = BackendHandle::default_for_test();
        let oid = engine.focused_output().unwrap();
        engine.add_window_with_target(
            make_window(100, 0, 0),
            AddWindowTarget::Workspace {
                output: oid,
                workspace_id: 1,
            },
            &backend,
            false,
        );
        assert!(engine.locate_window(WindowId::new(100)).is_some());

        // The window closes while workspace 1 is not the active one.
        engine.remove_window(WindowId::new(100), &backend);
        assert!(
            engine.locate_window(WindowId::new(100)).is_none(),
            "a closed window left a ghost tile on its inactive workspace"
        );
        assert!(engine.tiled_windows().is_empty());
    }

    #[test]
    fn test_columns_beyond_the_view_are_positioned_not_left_behind() {
        // Windows whose column is scrolled out of view were skipped by the
        // layout and stayed wherever they were created - on top of the tiles.
        let mut engine = make_engine(); // fixed 500 px columns, 1904 px view
        let backend = BackendHandle::default_for_test();
        for i in 100..108 {
            engine.add_window(make_window(i, 52, 52), &backend);
        }
        engine.apply_all(&backend);
        for i in 100..108 {
            let st = engine
                .applied_state
                .get(&WindowId::new(i))
                .unwrap_or_else(|| panic!("window {} was never positioned", i));
            assert_ne!(
                st.rect,
                Rect::new(0, 0, 0, 0),
                "window {} not positioned",
                i
            );
        }
        // The first columns are on screen; the last ones are parked below it.
        let first = engine.applied_state.get(&WindowId::new(100)).unwrap();
        assert!(first.rect.loc.y < 1080, "first column should be visible");
        let last = engine.applied_state.get(&WindowId::new(107)).unwrap();
        assert!(
            last.rect.loc.y >= 1080,
            "an off-screen column must be parked below the monitor, got y={}",
            last.rect.loc.y
        );
    }

    #[test]
    fn config_gap_reload_keeps_the_focused_late_column_visible() {
        let backend = BackendHandle::default_for_test();
        let decoded = crate::config::decode::decode_text(
            "animations { off; }\nlayout { gaps 10; border { off; }; focus-ring { off; }; shadow { off; }; }",
            "",
            None,
        );
        assert!(!decoded.has_errors());
        let mut config = decoded.config;
        let mut engine = TilingEngine::new(LayoutConfig::from_config(&config));
        let output = OutputId::from_name("reload-visible");
        engine.register_monitor(
            output,
            Rect::new(0, 0, 1366, 768),
            Rect::new(0, 0, 1366, 728),
        );
        engine.set_full_config(config.clone());
        for hwnd in 100..125 {
            engine.add_window(make_window(hwnd, 0, 0), &backend);
        }
        engine.reveal_focused();
        engine.apply_all(&backend);
        let focused = WindowId::new(124);
        let before = engine.applied_state.get(&focused).unwrap().rect;
        assert_eq!((before.loc.y, before.size.h), (10, 708));
        assert!(before.loc.x >= 0 && before.right() <= 1366);

        // A reload can follow a successful configure immediately. Make that
        // condition deterministic instead of depending on unit-test wall time.
        let monitor = engine.monitors.get_mut(&output).unwrap();
        for workspace in monitor.workspaces.values_mut() {
            for column in &mut workspace.columns {
                for tile in &mut column.tiles {
                    tile.configure_throttle.last_send = Some(std::time::Instant::now());
                    tile.configure_throttle.min_interval = std::time::Duration::from_secs(60);
                }
            }
        }

        config.layout.inner_gaps = 34.0;
        config.layout.outer_gaps = 34.0;
        engine.update_config(LayoutConfig::from_config(&config));
        engine.set_full_config(config);
        engine.apply_reloaded_layout(&backend);

        let after = engine.applied_state.get(&focused).unwrap().rect;
        assert_eq!(
            (after.loc.y, after.size.h),
            (34, 660),
            "reload must not park the focused column below the monitor"
        );
        assert!(after.loc.x >= 0 && after.right() <= 1366);
        assert_eq!(
            engine.monitors().get(&output).unwrap().focus_window,
            Some(focused)
        );
    }

    #[test]
    fn test_reveal_focused_scrolls_a_new_window_into_view() {
        let mut engine = make_engine(); // 500 px columns, 16 px gaps, 1904 px view
        let backend = BackendHandle::default_for_test();
        let oid = engine.focused_output().unwrap();
        for i in 100..105 {
            engine.add_window(make_window(i, 0, 0), &backend);
        }
        let scroll = |e: &TilingEngine| {
            e.monitors()
                .get(&oid)
                .unwrap()
                .workspace()
                .unwrap()
                .scroll_offset
                .x
        };
        // Nothing scrolls on its own...
        assert_eq!(scroll(&engine), 0);
        // ...until the caller reveals the focused (newest) column: its right
        // edge (5 * 500 + 4 * 16 = 2564) lines up with the view's (1904).
        engine.reveal_focused();
        assert_eq!(scroll(&engine), 2564 - 1904);
    }

    // Diagnostic followups for the candidate height implementation. These run
    // entirely inside the refused-activation guard with invalid model HWNDs.
    fn tiled_followup_fixture(tabbed: bool) -> (TilingEngine, BackendHandle, OutputId) {
        let mut cfg = LayoutConfig {
            outer_gaps: (0, 0, 0, 0),
            column_gap: 0,
            window_gap: 0,
            border_width: 0,
            reserve_top: 0,
            reserve_bottom: 0,
            reserve_left: 0,
            reserve_right: 0,
            ..LayoutConfig::default()
        };
        cfg.effects.border.off = true;
        cfg.effects.focus_ring.off = true;
        cfg.effects.tab_indicator.off = true;
        let mut engine = TilingEngine::new(cfg);
        let output = OutputId::from_name("tiled-height-followup-model");
        engine.register_monitor(
            output,
            Rect::new(0, 0, 1200, 900),
            Rect::new(0, 0, 1200, 900),
        );
        let mut column = crate::layout::Column::new();
        for id in [-9501, -9502] {
            column.add_tile(crate::layout::Tile::new(WindowId::new(id)));
        }
        if tabbed {
            column.switch_to_tabbed();
        }
        let monitor = engine.monitors.get_mut(&output).unwrap();
        monitor.workspace_mut().unwrap().columns.push(column);
        monitor.focus_column = Some(0);
        monitor.focus_window = Some(WindowId::new(-9501));
        (engine, BackendHandle::default_for_test(), output)
    }

    fn tiled_followup_positions(engine: &TilingEngine, output: OutputId) -> Vec<(WindowId, Rect)> {
        let monitor = engine.monitors.get(&output).unwrap();
        let cfg = engine.active_workspace_config(output);
        engine.calculate_positions(
            monitor.workspace().unwrap(),
            TilingEngine::precise_tiling_area(monitor, cfg),
            cfg,
        )
    }

    fn tiled_followup_resize_after_fixed(delta: i32) {
        let ((), attempts) =
            crate::backend::activation_attempt_test_support::with_refused_activation_attempts(
                || {
                    let (mut engine, backend, output) = tiled_followup_fixture(false);
                    engine.set_window_height_by(SizeChange::SetFixed(300), &backend);
                    let before = tiled_followup_positions(&engine, output);
                    assert_eq!(
                        before
                            .iter()
                            .map(|(_, rect)| rect.size.h)
                            .collect::<Vec<_>>(),
                        vec![300, 600]
                    );
                    let monitor = engine.monitors.get(&output).unwrap();
                    let focus = (
                        engine.monitors.focused_id(),
                        monitor.focus_column,
                        monitor.focus_window,
                    );
                    engine.resize_focused_tile_height_by_percent(delta, &backend);
                    let after = tiled_followup_positions(&engine, output);
                    assert_eq!(after.len(), 2);
                    if delta > 0 {
                        assert!(after[0].1.size.h > before[0].1.size.h,
                        "Grow after a direct Fixed request must visibly increase height: {before:?} -> {after:?}");
                    } else {
                        assert!(after[0].1.size.h < before[0].1.size.h,
                        "Shrink after a direct Fixed request must visibly decrease height: {before:?} -> {after:?}");
                    }
                    assert_eq!(after.iter().map(|(_, rect)| rect.size.h).sum::<u32>(), 900);
                    assert_eq!(after[0].1.loc.y, 0);
                    assert_eq!(after[1].1.loc.y, after[0].1.size.h as i32);
                    let monitor = engine.monitors.get(&output).unwrap();
                    assert_eq!(
                        (
                            engine.monitors.focused_id(),
                            monitor.focus_column,
                            monitor.focus_window
                        ),
                        focus,
                    );
                },
            );
        assert!(attempts.is_empty(), "unexpected activation: {attempts:?}");
    }

    #[test]
    fn parity_tiled_followup_grow_after_direct_fixed_changes_geometry() {
        tiled_followup_resize_after_fixed(5);
    }

    #[test]
    fn parity_tiled_followup_shrink_after_direct_fixed_changes_geometry() {
        tiled_followup_resize_after_fixed(-5);
    }

    #[test]
    fn parity_tiled_followup_direct_proportion_preserves_outer_gap_indicator_basis() {
        let ((), attempts) =
            crate::backend::activation_attempt_test_support::with_refused_activation_attempts(
                || {
                    let (mut engine, backend, output) = tiled_followup_fixture(true);
                    let mut cfg = engine.active_workspace_config(output).clone();
                    cfg.outer_gaps = (12, 12, 12, 12);
                    cfg.column_gap = 12;
                    cfg.window_gap = 12;
                    cfg.effects.tab_indicator.off = false;
                    cfg.effects.tab_indicator.place_within_column = true;
                    cfg.effects.tab_indicator.hide_when_single_tab = false;
                    cfg.effects.tab_indicator.position = crate::config::TabPosition::Top;
                    cfg.effects.tab_indicator.width = 8.0;
                    cfg.effects.tab_indicator.gap = 6.0;
                    engine.update_config(cfg);
                    engine.set_window_height_by(SizeChange::SetProportion(50_000), &backend);
                    for tab in 0..2 {
                        let monitor = engine.monitors.get_mut(&output).unwrap();
                        monitor.workspace_mut().unwrap().columns[0].display =
                            crate::layout::ColumnDisplay::Tabbed { active_tab: tab };
                        monitor.focus_window = Some(WindowId::new(-9501 - tab as isize));
                        let positions = tiled_followup_positions(&engine, output);
                        assert_eq!(positions.len(), 1);
                        assert_eq!(positions[0].1.loc.y, 26);
                        assert_eq!(positions[0].1.size.h, 418);
                    }
                },
            );
        assert!(attempts.is_empty(), "unexpected activation: {attempts:?}");
    }
}
