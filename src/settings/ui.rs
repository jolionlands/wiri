//! On-demand Win32 settings. All IPC runs on a bounded worker.
//!
//! Every interactive element is a standard control, so keyboard, focus and UI
//! Automation stay native.  Cards, input frames, buttons, switches and the shortcut
//! guide are owner-drawn through `guide_paint::Surface`: antialiased shapes and
//! text painted offscreen and copied in one step, so corners stay smooth at any
//! scale and nothing flickers.
use super::{
    controller::{self, RuntimeSnapshot},
    document::SettingsDocument,
    fields::{self, FieldKind, Values},
    theme::{Appearance, Theme},
};
use crate::overlay::guide_paint::{self, blend, rgb, Palette, Surface};
use crate::overlay::shortcut_guide::{self, Guide, Section};
use crate::utils::icon::app_icon;
use anyhow::{ensure, Context, Result};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::mpsc,
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::*,
            HiDpi::*,
            Input::KeyboardAndMouse::{EnableWindow, GetFocus, IsWindowEnabled, SetFocus},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, ShellExecuteW},
            WindowsAndMessaging::*,
        },
    },
};

pub struct Options {
    pub config: PathBuf,
    pub render: Option<PathBuf>,
    pub page: usize,
    pub dpi: u32,
    pub width: i32,
    pub height: i32,
    pub appearance: Appearance,
}
const PAGES: [&str; 6] = [
    "Home",
    "Layout",
    "Input & shortcuts",
    "Applications",
    "Displays & workspaces",
    "Diagnostics",
];
const DESCRIPTIONS: [&str; 6] = [
    "Your windows, arranged your way.",
    "Spacing, column sizes and the details around each window.",
    "How you move between windows, and every shortcut Wiri knows.",
    "Decide where applications open and how they are arranged.",
    "Workspace defaults and the displays Wiri can see.",
    "Configuration health, installed build and useful locations.",
];
const NAV: usize = 100;
const SAVE: usize = 101;
const REVERT: usize = 102;
const REFRESH: usize = 103;
const START: usize = 104;
const STOP: usize = 105;
const STARTUP: usize = 106;
const OPEN_CONFIG: usize = 107;
const OPEN_FOLDER: usize = 108;
const OPEN_LOG: usize = 109;
const RELEASES: usize = 110;
const CHORD: usize = 111;
const ACTION: usize = 112;
const REPLACE: usize = 113;
const STAGE: usize = 114;
/// The words beside the Replace checkbox; clicking them toggles it.
const REPLACE_LABEL: usize = 115;
const RULE_LIST: usize = 120;
const RULE_EDIT: usize = 121;
const APP_ID: usize = 122;
const FLOATING: usize = 123;
const WORKSPACE: usize = 124;
const RULE_WIDTH: usize = 125;
const ADD_RULE: usize = 126;
const PREVIEW_RULE: usize = 127;
const EDIT_COMMON: usize = 128;
const NEW_RULE: usize = 129;
const HOME_SURFACE: usize = 130;
const GUIDE_HOME: usize = 131;
const GUIDE_FULL: usize = 132;
/// The guide's `[Mod] = [Ctrl] + [Alt]` keycaps beside a shortcuts heading.
const MOD_LEGEND: usize = 133;
const ALL_SHORTCUTS: usize = 143;
const FIELD_BASE: usize = 200;
/// Owner-drawn frame around the edit control whose id is added.
const FRAME_BASE: usize = 1000;
/// Color swatch inside the frame of the edit control whose id is added.
const SWATCH_BASE: usize = 2000;
/// Card backgrounds, numbered per page.
const CARD_BASE: usize = 3000;
const WORKER_REPLY: u32 = WM_APP + 31;
/// Rebuild the page (the shortcut guide needs a different number of columns).
const REBUILD: u32 = WM_APP + 32;
const SS_OWNERDRAW_STYLE: WINDOW_STYLE = WINDOW_STYLE(0x0d);
const SS_RIGHT_STYLE: WINDOW_STYLE = WINDOW_STYLE(0x02);
const SS_NOTIFY_STYLE: WINDOW_STYLE = WINDOW_STYLE(0x100);
/// Window geometry in 96-dpi units: the content column and the footer band.
const CONTENT_X: i32 = 228;
const RIGHT: i32 = 28;
const PANEL_Y: i32 = 108;
const FOOTER_H: i32 = 64;
/// Right inset of controls on a card, measured from the panel's right edge.
const INSET: i32 = 26;
/// Segoe Fluent Icons (or MDL2 Assets) glyphs for the navigation.
const NAV_ICONS: [&str; 6] = [
    "\u{E80F}", "\u{E8A9}", "\u{E765}", "\u{E71D}", "\u{E7F4}", "\u{E9D9}",
];
const CHEVRON_DOWN: &str = "\u{E70D}";

/// Settings grouped under headings, page by page (page, heading, field keys).
const GROUPS: &[(usize, &str, &[&str])] = &[
    (1, "Spacing", &["inner_gaps", "outer_gaps"]),
    (
        1,
        "Columns",
        &["column_width_mode", "column_width", "default_column_width"],
    ),
    (1, "Border", &["border_width", "border_color_focused"]),
    (1, "Focus ring", &["focus_ring_width", "focus_ring_color"]),
    (1, "Depth", &["depth_enabled", "depth_lift"]),
    (1, "Motion", &["animations_enabled", "animation_slowdown"]),
    (2, "Keyboard", &["mod_key", "show_startup_help"]),
    (
        2,
        "Mouse",
        &["focus_follows_mouse", "focus_delay_ms", "warp_on_focus"],
    ),
    (
        2,
        "Touchpad and gestures",
        &["touchpad_gestures", "hot_corner"],
    ),
    (
        4,
        "Workspaces",
        &[
            "max_visible_columns",
            "center_focused_column",
            "empty_workspace_above_first",
            "unified_grid",
        ],
    ),
];

/// Settings that only matter while a switch is on: (setting, the switch).  They
/// are hidden while the switch is off; their saved values are kept.
const DEPENDS_ON: &[(&str, &str)] = &[
    ("focus_delay_ms", "focus_follows_mouse"),
    ("depth_lift", "depth_enabled"),
    ("animation_slowdown", "animations_enabled"),
];

/// How much taller a setting row gets when its name and hint wrap to
/// (name lines, hint lines).
fn wrap_extra((label_lines, hint_lines): (i32, i32)) -> i32 {
    (label_lines - 1) * 22 + (hint_lines - 1).max(0) * 20
}

/// The words a choice shows; the stored value stays the config's own word.
fn choice_label(value: &str) -> String {
    match value {
        "proportional" => "Proportional",
        "fixed" => "Fixed width",
        "ctrl-alt" => "Ctrl + Alt",
        "alt" => "Alt",
        "ctrl" => "Ctrl",
        "super" => "Windows key",
        "win-alt" => "Windows + Alt",
        "ctrl-shift" => "Ctrl + Shift",
        "never" => "Never",
        "always" => "Always",
        "on-overflow" => "When columns overflow",
        other => other,
    }
    .to_string()
}

/// Plain words for a bind action name (`focus-column-left` -> "Focus left").
fn action_label(name: &str) -> String {
    crate::input::parse_action_name(name, &[])
        .and_then(|action| shortcut_guide::describe(&action))
        .unwrap_or_else(|| name.to_string())
}

fn is_color_field(key: &str) -> bool {
    key.contains("color")
}

/// `#RRGGBB` or `#RRGGBBAA` as 0xRRGGBB.
fn parse_hex(value: &str) -> Option<u32> {
    let hex = value.trim().strip_prefix('#')?;
    if !(hex.len() == 6 || hex.len() == 8) || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(&hex[..6], 16).ok()
}

fn crlf(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\n', "\r\n")
}

fn cref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xff) << 16) | (rgb & 0xff00) | ((rgb >> 16) & 0xff))
}

fn luminance(rgb: u32) -> f64 {
    let lin = |c: u32| {
        let v = c as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin((rgb >> 16) & 0xff) + 0.7152 * lin((rgb >> 8) & 0xff) + 0.0722 * lin(rgb & 0xff)
}

fn contrast(a: u32, b: u32) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The page's colors as 0xRRGGBB, derived from the Windows theme.
#[derive(Clone, Copy)]
struct Colors {
    canvas: u32,
    surface: u32,
    field: u32,
    text: u32,
    muted: u32,
    accent: u32,
    accent_text: u32,
    selection: u32,
    selection_text: u32,
    /// Card edges and dividers (decorative).
    line: u32,
    /// The soft outline of a text box or choice.
    frame: u32,
    /// Boundaries that must stay visible (3:1): switch tracks, field underlines.
    strong: u32,
    /// The selected navigation item.
    nav: u32,
    link: u32,
    ok: u32,
    warn: u32,
    dark: bool,
    hc: bool,
}

impl Colors {
    fn new(t: &Theme) -> Self {
        let (canvas, surface, field) = (rgb(t.canvas), rgb(t.surface), rgb(t.raised));
        let (text, muted, accent) = (rgb(t.text), rgb(t.muted), rgb(t.accent));
        let strong = rgb(t.border);
        if t.high_contrast {
            return Self {
                canvas,
                surface,
                field,
                text,
                muted,
                accent,
                accent_text: rgb(t.accent_text),
                selection: rgb(t.selection),
                selection_text: rgb(t.selection_text),
                line: strong,
                frame: strong,
                strong,
                nav: rgb(t.selection),
                link: accent,
                ok: text,
                warn: text,
                dark: t.dark,
                hc: true,
            };
        }
        // Links stay readable whatever the accent: step toward the text color.
        let mut link = if t.dark {
            blend(accent, 0xff_ff_ff, 0.45)
        } else {
            blend(accent, 0, 0.15)
        };
        for _ in 0..10 {
            if contrast(link, surface) >= 4.5 && contrast(link, canvas) >= 4.5 {
                break;
            }
            link = blend(link, text, 0.2);
        }
        Self {
            canvas,
            surface,
            field,
            text,
            muted,
            accent,
            accent_text: rgb(t.accent_text),
            selection: rgb(t.selection),
            selection_text: rgb(t.selection_text),
            line: if t.dark {
                blend(surface, 0, 0.32)
            } else {
                blend(surface, text, 0.10)
            },
            frame: blend(field, text, if t.dark { 0.12 } else { 0.14 }),
            strong,
            nav: blend(canvas, text, if t.dark { 0.075 } else { 0.06 }),
            link,
            ok: if t.dark { 0x6c_cb_5f } else { 0x10_7c_10 },
            warn: if t.dark { 0xf7_b9_55 } else { 0x9d_5d_00 },
            dark: t.dark,
            hc: false,
        }
    }
    /// Fill of a secondary button drawn on `bg`.
    fn button(&self, bg: u32) -> u32 {
        if self.hc {
            bg
        } else if self.dark {
            blend(bg, 0xff_ff_ff, 0.065)
        } else {
            blend(0xff_ff_ff, self.text, 0.012)
        }
    }
    fn button_border(&self, fill: u32) -> u32 {
        if self.hc {
            self.text
        } else if self.dark {
            blend(fill, 0xff_ff_ff, 0.09)
        } else {
            blend(fill, self.text, 0.15)
        }
    }
}

/// Short summaries of the manager's outputs reply ("DISPLAY1  1440 × 900 at 200%").
fn describe_outputs(raw: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    let value = value.get("result").unwrap_or(&value);
    let map = value.get("outputs").unwrap_or(value);
    let mut lines = Vec::new();
    if let Some(outputs) = map.as_object() {
        for (name, output) in outputs {
            let logical = &output["logical"];
            let size = match (logical["width"].as_u64(), logical["height"].as_u64()) {
                (Some(w), Some(h)) => format!("{w} × {h}"),
                _ => "size unknown".into(),
            };
            let scale = logical["scale"]
                .as_f64()
                .map(|s| format!(" at {}%", (s * 100.0).round()))
                .unwrap_or_default();
            let model = [output["make"].as_str(), output["model"].as_str()]
                .into_iter()
                .flatten()
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let model = if model.is_empty() {
                String::new()
            } else {
                format!("   {model}")
            };
            lines.push(format!("{name}   {size}{scale}{model}"));
        }
    }
    if lines.is_empty() {
        raw.to_string()
    } else {
        lines.join("\n")
    }
}

/// Short summaries of the workspaces reply ("Workspace 2 on DISPLAY1, active").
fn describe_workspaces(raw: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    let value = value.get("result").unwrap_or(&value);
    let Some(list) = value.get("workspaces").and_then(|w| w.as_array()) else {
        return raw.to_string();
    };
    let lines: Vec<String> = list
        .iter()
        .map(|w| {
            let number = w["idx"]
                .as_u64()
                .map(|i| i.to_string())
                .unwrap_or_else(|| "?".into());
            let name = w["name"]
                .as_str()
                .map(|n| format!(" “{n}”"))
                .unwrap_or_default();
            let output = w["output"].as_str().unwrap_or("an unknown display");
            let state = if w["is_focused"].as_bool() == Some(true) {
                ", focused"
            } else if w["is_active"].as_bool() == Some(true) {
                ", active"
            } else {
                ""
            };
            format!("Workspace {number}{name} on {output}{state}")
        })
        .collect();
    if lines.is_empty() {
        "No workspaces reported.".into()
    } else {
        lines.join("\n")
    }
}

enum Work {
    Refresh,
    Start,
    Stop(u32),
    Reload(u32),
}
struct Reply {
    status: String,
    snapshot: RuntimeSnapshot,
}
struct Worker {
    tx: mpsc::Sender<Work>,
    rx: mpsc::Receiver<Reply>,
    thread: std::thread::JoinHandle<()>,
}
impl Worker {
    fn new(hwnd: HWND, config: PathBuf) -> Result<Self> {
        let (tx, commands) = mpsc::channel();
        let (answers, rx) = mpsc::channel();
        let raw = hwnd.0 as isize;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let thread = std::thread::Builder::new()
            .name("wiri-settings-ipc".into())
            .spawn(move || {
                while let Ok(command) = commands.recv() {
                    let (status, snapshot) = runtime.block_on(async {
                        let result = match command {
                            Work::Refresh => Ok(String::new()),
                            Work::Start => controller::start(&config).await,
                            Work::Stop(pid) => controller::control(&config, pid, false).await,
                            Work::Reload(pid) => controller::control(&config, pid, true).await,
                        };
                        (
                            result.unwrap_or_else(|e| format!("{e:#}")),
                            controller::inspect_runtime(&config).await,
                        )
                    });
                    if answers.send(Reply { status, snapshot }).is_err() {
                        break;
                    }
                    // No pointer payload can leak if the window closes during IPC.
                    unsafe {
                        let _ = PostMessageW(HWND(raw as _), WORKER_REPLY, WPARAM(0), LPARAM(0));
                    }
                }
            })?;
        Ok(Self { tx, rx, thread })
    }
}
#[derive(Clone, Copy)]
struct Child {
    hwnd: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    combo: bool,
    /// Sits on a card, so its background is the card surface.
    card: bool,
    /// `x` is the margin from the panel's right edge.
    right: bool,
}
struct Brush(HBRUSH);
impl Brush {
    unsafe fn new(color: COLORREF) -> Self {
        Self(CreateSolidBrush(color))
    }
}
impl Drop for Brush {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0);
        }
    }
}
struct Paint {
    canvas: Brush,
    surface: Brush,
    field: Brush,
}
impl Paint {
    unsafe fn new(theme: Theme) -> Self {
        Self {
            canvas: Brush::new(theme.canvas),
            surface: Brush::new(theme.surface),
            field: Brush::new(theme.raised),
        }
    }
}
#[derive(Clone, Default, PartialEq, Eq)]
struct RuleForm {
    app_id: String,
    floating: Option<bool>,
    workspace: String,
    width: String,
}
struct App {
    hwnd: HWND,
    panel: HWND,
    nav: HWND,
    title: HWND,
    subtitle: HWND,
    status_label: HWND,
    save_button: HWND,
    revert_button: HWND,
    refresh_button: HWND,
    font: HFONT,
    heading_font: HFONT,
    small_font: HFONT,
    title_font: HFONT,
    section_font: HFONT,
    mono_font: HFONT,
    /// Navigation icons and the choice chevron; `has_icons` is false when neither
    /// icon font is installed (the navigation then shows words only).
    icon_font: HFONT,
    glyph_font: HFONT,
    has_icons: bool,
    brand: HWND,
    byline: HWND,
    dpi: u32,
    forced_dpi: bool,
    page: usize,
    scroll: i32,
    content_height: i32,
    children: Vec<Child>,
    controls: BTreeMap<usize, HWND>,
    path: PathBuf,
    document: Option<SettingsDocument>,
    load_error: String,
    baseline: Values,
    draft: Values,
    startup: bool,
    saved_startup: bool,
    startup_error: String,
    shortcuts: BTreeMap<String, (String, bool)>,
    chord: String,
    action: String,
    replace: bool,
    rule_edits: BTreeMap<usize, String>,
    selected_rule: Option<usize>,
    new_rules: Vec<String>,
    app_id: String,
    floating: Option<bool>,
    editing_rule: Option<usize>,
    workspace: String,
    rule_width: String,
    rule_form_baseline: RuleForm,
    snapshot: RuntimeSnapshot,
    worker: Option<Worker>,
    busy: bool,
    offline: bool,
    status: String,
    rebuilding: bool,
    appearance: Appearance,
    theme: Theme,
    paint: Option<Paint>,
    /// On/off state of the owner-drawn switches on this page, by control id.
    switches: BTreeMap<usize, bool>,
    /// Buttons on this page drawn as text links.
    links: BTreeSet<usize>,
    /// The guide for the saved configuration (what the manager registers).
    guide: Option<Guide>,
    /// The sections the page's guide card paints, and in how many columns.
    guide_sections: Vec<Section>,
    guide_cols: usize,
    /// Where "All shortcuts" and the rule form start, for the jump links.
    guide_y: i32,
    form_y: i32,
    cards: usize,
    /// The panel had room for notes beside headings when the page was built.
    wide: bool,
    /// The Mod key the page's shortcut lists were built with.
    guide_mod: String,
    /// Each setting card's words and how many lines they wrapped to when the page
    /// was built; a resize that changes the wrapping rebuilds the page.
    wrap_texts: Vec<(String, String)>,
    wrap_key: Vec<(i32, i32)>,
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
unsafe fn text(hwnd: HWND) -> String {
    let mut b = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
    let n = GetWindowTextW(hwnd, &mut b);
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}
unsafe fn set_text(hwnd: HWND, s: &str) {
    let _ = SetWindowTextW(hwnd, PCWSTR(wide(s).as_ptr()));
}
unsafe fn checked(hwnd: HWND) -> bool {
    SendMessageW(hwnd, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == BST_CHECKED.0 as isize
}
unsafe fn set_checked(hwnd: HWND, b: bool) {
    SendMessageW(
        hwnd,
        BM_SETCHECK,
        WPARAM(if b {
            BST_CHECKED.0 as usize
        } else {
            BST_UNCHECKED.0 as usize
        }),
        LPARAM(0),
    );
}
unsafe fn class_name(hwnd: HWND) -> String {
    let mut name = [0u16; 32];
    let n = GetClassNameW(hwnd, &mut name);
    String::from_utf16_lossy(&name[..n.max(0) as usize])
}
fn switch_text(name: &str, on: bool) -> String {
    format!("{name}: {}", if on { "On" } else { "Off" })
}
impl App {
    fn new(o: &Options, offline: bool) -> Self {
        let (document, load_error) = match SettingsDocument::load(&o.config) {
            Ok(d) => (Some(d), String::new()),
            Err(e) => (None, format!("{e:#}")),
        };
        let baseline = document
            .as_ref()
            .map(|d| fields::initial_values(&d.config))
            .unwrap_or_default();
        let (startup, startup_error) = if offline {
            (false, String::new())
        } else {
            match controller::startup_enabled(&o.config) {
                Ok(value) => (value, String::new()),
                Err(error) => (false, format!("{error:#}")),
            }
        };
        Self {
            hwnd: HWND::default(),
            panel: HWND::default(),
            nav: HWND::default(),
            title: HWND::default(),
            subtitle: HWND::default(),
            status_label: HWND::default(),
            save_button: HWND::default(),
            revert_button: HWND::default(),
            refresh_button: HWND::default(),
            brand: HWND::default(),
            byline: HWND::default(),
            font: HFONT::default(),
            heading_font: HFONT::default(),
            small_font: HFONT::default(),
            title_font: HFONT::default(),
            section_font: HFONT::default(),
            mono_font: HFONT::default(),
            icon_font: HFONT::default(),
            glyph_font: HFONT::default(),
            has_icons: false,
            dpi: o.dpi.max(96),
            forced_dpi: o.dpi != 0,
            page: o.page.min(5),
            scroll: 0,
            content_height: 0,
            children: Vec::new(),
            controls: BTreeMap::new(),
            path: o.config.clone(),
            document,
            load_error,
            draft: baseline.clone(),
            baseline,
            startup,
            saved_startup: startup,
            startup_error,
            shortcuts: BTreeMap::new(),
            chord: String::new(),
            action: fields::COMMON_ACTIONS[0].into(),
            replace: false,
            rule_edits: BTreeMap::new(),
            selected_rule: None,
            new_rules: Vec::new(),
            app_id: String::new(),
            floating: None,
            editing_rule: None,
            workspace: String::new(),
            rule_width: String::new(),
            rule_form_baseline: RuleForm::default(),
            snapshot: RuntimeSnapshot {
                stopped: offline,
                message: if offline {
                    "Preview only. The window manager was not started.".into()
                } else {
                    "Checking Wiri…".into()
                },
                ..Default::default()
            },
            worker: None,
            busy: false,
            offline,
            status: String::new(),
            rebuilding: false,
            appearance: o.appearance,
            theme: Theme::load(o.appearance),
            paint: None,
            switches: BTreeMap::new(),
            links: BTreeSet::new(),
            guide: None,
            guide_sections: Vec::new(),
            guide_cols: 1,
            guide_y: 0,
            wrap_texts: Vec::new(),
            wrap_key: Vec::new(),
            guide_mod: String::new(),
            form_y: 0,
            cards: 0,
            wide: true,
        }
    }
    fn scale(&self, n: i32) -> i32 {
        (n * self.dpi as i32 + 48) / 96
    }
    fn px(&self, n: f64) -> f64 {
        n * self.dpi as f64 / 96.0
    }
    fn line_width(&self) -> f64 {
        (self.dpi as f64 / 96.0).round().max(1.0)
    }
    unsafe fn make_face(&self, pixels: i32, weight: i32, face: PCWSTR) -> HFONT {
        CreateFontW(
            -self.scale(pixels),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            DEFAULT_PITCH.0 as u32,
            face,
        )
    }
    unsafe fn make_font(&self, pixels: i32, weight: i32) -> HFONT {
        self.make_face(pixels, weight, w!("Segoe UI"))
    }
    /// An icon font when one is installed: Segoe Fluent Icons (Windows 11) or
    /// Segoe MDL2 Assets (Windows 10).  GDI silently substitutes a missing face,
    /// so the face actually selected is compared.
    unsafe fn make_icon_font(&self, pixels: i32) -> (HFONT, bool) {
        for (face, name) in [
            (w!("Segoe Fluent Icons"), "Segoe Fluent Icons"),
            (w!("Segoe MDL2 Assets"), "Segoe MDL2 Assets"),
        ] {
            let font = self.make_face(pixels, 400, face);
            let dc = CreateCompatibleDC(HDC::default());
            let old = SelectObject(dc, font);
            let mut buffer = [0u16; 64];
            let n = GetTextFaceW(dc, Some(&mut buffer)).max(0) as usize;
            SelectObject(dc, old);
            let _ = DeleteDC(dc);
            let got: String = String::from_utf16_lossy(&buffer[..n.min(64)])
                .trim_end_matches('\0')
                .to_string();
            if got.eq_ignore_ascii_case(name) {
                return (font, true);
            }
            let _ = DeleteObject(font);
        }
        (self.make_font(pixels, 400), false)
    }
    /// Create the page fonts for the current DPI; returns the previous ones.
    unsafe fn make_fonts(&mut self) -> [HFONT; 8] {
        let old = self.fonts();
        self.font = self.make_font(14, 400);
        self.heading_font = self.make_font(28, 600);
        self.small_font = self.make_font(12, 400);
        self.title_font = self.make_font(20, 600);
        self.section_font = self.make_font(15, 600);
        self.mono_font = self.make_face(13, 400, w!("Consolas"));
        let (icons, has_icons) = self.make_icon_font(16);
        let (glyphs, _) = self.make_icon_font(11);
        self.icon_font = icons;
        self.glyph_font = glyphs;
        self.has_icons = has_icons;
        old
    }
    fn fonts(&self) -> [HFONT; 8] {
        [
            self.font,
            self.heading_font,
            self.small_font,
            self.title_font,
            self.section_font,
            self.mono_font,
            self.icon_font,
            self.glyph_font,
        ]
    }
    unsafe fn control(
        &self,
        parent: HWND,
        class: PCWSTR,
        value: &str,
        style: WINDOW_STYLE,
        id: usize,
    ) -> Result<HWND> {
        // SS_NOPREFIX (0x80): page headings display literal ampersands.
        let name = class.to_string().unwrap_or_default();
        let style = match name.as_str() {
            "STATIC" => style | WINDOW_STYLE(0x80),
            "BUTTON" if style.0 & 0xf <= BS_DEFPUSHBUTTON as u32 => {
                WINDOW_STYLE((style.0 & !0xf) | BS_OWNERDRAW as u32)
            }
            "LISTBOX" => style | WINDOW_STYLE((LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32),
            "COMBOBOX" => style | WINDOW_STYLE((CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32),
            _ => style,
        };
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(wide(value).as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            1,
            1,
            parent,
            HMENU(id as _),
            GetModuleHandleW(None)?,
            None,
        )?;
        SendMessageW(hwnd, WM_SETFONT, WPARAM(self.font.0 as usize), LPARAM(0));
        self.theme_control(hwnd);
        if name == "LISTBOX" {
            SendMessageW(
                hwnd,
                LB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(self.scale(30) as isize),
            );
        } else if name == "COMBOBOX" {
            SendMessageW(
                hwnd,
                CB_SETITEMHEIGHT,
                WPARAM(usize::MAX),
                LPARAM(self.scale(26) as isize),
            );
            SendMessageW(
                hwnd,
                CB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(self.scale(28) as isize),
            );
            SetWindowSubclass(hwnd, Some(combo_proc), 1, self.hwnd.0 as usize).ok()?;
        }
        Ok(hwnd)
    }
    unsafe fn theme_control(&self, hwnd: HWND) {
        let name = if self.theme.high_contrast {
            PCWSTR::null()
        } else if self.theme.dark {
            w!("DarkMode_Explorer")
        } else {
            w!("Explorer")
        };
        // Standard controls retain native interaction and accessibility. The
        // palette below also paints their client areas if this theme is absent.
        let _ = SetWindowTheme(hwnd, name, PCWSTR::null());
    }
    unsafe fn refresh_theme(&mut self) -> Result<()> {
        let next = Theme::load(self.appearance);
        if next == self.theme {
            return Ok(());
        }
        self.capture();
        let scroll = self.scroll;
        self.theme = next;
        self.paint = Some(Paint::new(next));
        next.apply_titlebar(self.hwnd);
        for control in [
            self.nav,
            self.save_button,
            self.revert_button,
            self.refresh_button,
            self.panel,
        ] {
            self.theme_control(control);
        }
        self.build_page()?;
        self.scroll = scroll;
        self.layout()?;
        for hwnd in [
            self.hwnd,
            self.panel,
            self.nav,
            self.brand,
            self.byline,
            self.title,
            self.subtitle,
            self.status_label,
            self.save_button,
            self.revert_button,
        ]
        .into_iter()
        .chain(self.children.iter().map(|c| c.hwnd))
        {
            let _ = InvalidateRect(hwnd, None, true);
        }
        Ok(())
    }
    unsafe fn init(&mut self) -> Result<()> {
        if !self.forced_dpi {
            self.dpi = GetDpiForWindow(self.hwnd).max(96);
        }
        self.make_fonts();
        self.paint = Some(Paint::new(self.theme));
        self.theme.apply_titlebar(self.hwnd);
        self.brand = self.control(self.hwnd, w!("STATIC"), "Wiri", WINDOW_STYLE(0), 0)?;
        self.byline = self.control(
            self.hwnd,
            w!("STATIC"),
            "Window manager",
            WINDOW_STYLE(0),
            0,
        )?;
        SendMessageW(
            self.brand,
            WM_SETFONT,
            WPARAM(self.title_font.0 as usize),
            LPARAM(0),
        );
        SendMessageW(
            self.byline,
            WM_SETFONT,
            WPARAM(self.small_font.0 as usize),
            LPARAM(0),
        );
        self.nav = self.control(
            self.hwnd,
            w!("LISTBOX"),
            "",
            WS_TABSTOP | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
            NAV,
        )?;
        for page in PAGES {
            SendMessageW(
                self.nav,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(page).as_ptr() as isize),
            );
        }
        SendMessageW(
            self.nav,
            LB_SETITEMHEIGHT,
            WPARAM(0),
            LPARAM(self.scale(36) as isize),
        );
        SendMessageW(self.nav, LB_SETCURSEL, WPARAM(self.page), LPARAM(0));
        self.title = self.control(
            self.hwnd,
            w!("STATIC"),
            PAGES[self.page],
            WINDOW_STYLE(0),
            0,
        )?;
        SendMessageW(
            self.title,
            WM_SETFONT,
            WPARAM(self.heading_font.0 as usize),
            LPARAM(0),
        );
        self.subtitle = self.control(
            self.hwnd,
            w!("STATIC"),
            DESCRIPTIONS[self.page],
            WINDOW_STYLE(0),
            0,
        )?;
        self.panel = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            w!("WiriSettingsPanel"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_VSCROLL | WS_CLIPCHILDREN,
            0,
            0,
            1,
            1,
            self.hwnd,
            None,
            GetModuleHandleW(None)?,
            None,
        )?;
        self.theme_control(self.panel);
        self.status_label =
            self.control(self.hwnd, w!("STATIC"), &self.status, WINDOW_STYLE(0), 0)?;
        SendMessageW(
            self.status_label,
            WM_SETFONT,
            WPARAM(self.small_font.0 as usize),
            LPARAM(0),
        );
        self.save_button = self.control(
            self.hwnd,
            w!("BUTTON"),
            "&Save changes",
            WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            SAVE,
        )?;
        self.revert_button =
            self.control(self.hwnd, w!("BUTTON"), "&Revert", WS_TABSTOP, REVERT)?;
        // Refresh sits in the page header on the pages that show live state
        // (Home, Displays, Diagnostics). It stays a direct child of this window
        // with id 103: the desktop CI test clicks it through GetDlgItem.
        self.refresh_button =
            self.control(self.hwnd, w!("BUTTON"), "Re&fresh", WS_TABSTOP, REFRESH)?;
        self.build_page()?;
        if !self.offline {
            self.worker = Some(Worker::new(self.hwnd, self.path.clone())?);
            self.queue(Work::Refresh);
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn child_ex(
        &mut self,
        class: PCWSTR,
        value: &str,
        style: WINDOW_STYLE,
        id: usize,
        r: (i32, i32, i32, i32),
        card: bool,
        right: bool,
    ) -> Result<HWND> {
        let hwnd = self.control(self.panel, class, value, style, id)?;
        if id != 0 {
            self.controls.insert(id, hwnd);
        }
        let combo = class.to_string().unwrap_or_default() == "COMBOBOX";
        let height = if combo { 32 } else { r.3 };
        self.children.push(Child {
            hwnd,
            x: r.0,
            y: r.1,
            width: r.2,
            height,
            combo,
            card,
            right,
        });
        self.content_height = self.content_height.max(r.1 + height + 16);
        Ok(hwnd)
    }
    unsafe fn child(
        &mut self,
        class: PCWSTR,
        value: &str,
        style: WINDOW_STYLE,
        id: usize,
        r: (i32, i32, i32, i32),
    ) -> Result<HWND> {
        self.child_ex(class, value, style, id, r, false, false)
    }
    /// A rounded card behind the controls created after it.
    unsafe fn card(&mut self, y: i32, height: i32) -> Result<()> {
        self.cards += 1;
        self.child(
            w!("STATIC"),
            "",
            SS_OWNERDRAW_STYLE | WS_CLIPSIBLINGS,
            CARD_BASE + self.cards,
            (0, y, -8, height),
        )?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn label(
        &mut self,
        value: &str,
        r: (i32, i32, i32, i32),
        font: HFONT,
        card: bool,
        right: bool,
        align_right: bool,
    ) -> Result<HWND> {
        let style = if align_right {
            SS_RIGHT_STYLE
        } else {
            WINDOW_STYLE(0)
        };
        let hwnd = self.child_ex(w!("STATIC"), value, style, 0, r, card, right)?;
        SendMessageW(hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(0));
        Ok(hwnd)
    }
    unsafe fn heading(&mut self, value: &str, y: i32) -> Result<()> {
        self.heading_beside(value, y, 8)
    }
    /// A heading that leaves `reserve` units at the right of its row for a link
    /// or note.  Statics paint opaquely, so overlapping siblings would hide
    /// whichever painted first.
    unsafe fn heading_beside(&mut self, value: &str, y: i32, reserve: i32) -> Result<()> {
        self.label(
            value,
            (2, y, -reserve, 26),
            self.section_font,
            false,
            false,
            false,
        )?;
        Ok(())
    }
    unsafe fn note(&mut self, value: &str, y: i32, height: i32) -> Result<()> {
        self.label(
            value,
            (2, y, -8, height),
            self.small_font,
            false,
            false,
            false,
        )?;
        Ok(())
    }
    unsafe fn button(&mut self, value: &str, id: usize, x: i32, y: i32, width: i32) -> Result<()> {
        self.child(w!("BUTTON"), value, WS_TABSTOP, id, (x, y, width, 32))?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn button_right(
        &mut self,
        value: &str,
        id: usize,
        margin: i32,
        y: i32,
        width: i32,
        card: bool,
    ) -> Result<HWND> {
        self.child_ex(
            w!("BUTTON"),
            value,
            WS_TABSTOP,
            id,
            (margin, y, width, 32),
            card,
            true,
        )
    }
    /// A text link at the right end of a heading row.
    unsafe fn link_right(&mut self, value: &str, id: usize, y: i32, width: i32) -> Result<HWND> {
        self.links.insert(id);
        self.button_right(value, id, 8, y, width, false)
    }
    /// A framed single-line text box, right-aligned on its card.
    #[allow(clippy::too_many_arguments)]
    unsafe fn text_input(
        &mut self,
        id: usize,
        value: &str,
        margin: i32,
        y: i32,
        width: i32,
        swatch: bool,
        card: bool,
    ) -> Result<()> {
        self.child_ex(
            w!("STATIC"),
            "",
            SS_OWNERDRAW_STYLE | WS_CLIPSIBLINGS,
            FRAME_BASE + id,
            (margin, y, width, 32),
            card,
            true,
        )?;
        let mut edit_width = width - 22;
        if swatch {
            self.child_ex(
                w!("STATIC"),
                "",
                SS_OWNERDRAW_STYLE | WS_CLIPSIBLINGS,
                SWATCH_BASE + id,
                (margin + width - 10 - 18, y + 7, 18, 18),
                card,
                true,
            )?;
            edit_width -= 26;
        }
        self.child_ex(
            w!("EDIT"),
            value,
            WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            id,
            (margin + 11, y + 7, edit_width, 19),
            card,
            true,
        )?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn switch(
        &mut self,
        id: usize,
        on: bool,
        name: &str,
        margin: i32,
        y: i32,
        card: bool,
    ) -> Result<HWND> {
        self.switches.insert(id, on);
        self.child_ex(
            w!("BUTTON"),
            &switch_text(name, on),
            WS_TABSTOP,
            id,
            (margin, y, 104, 32),
            card,
            true,
        )
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn combo(
        &mut self,
        id: usize,
        items: &[String],
        selected: usize,
        margin: i32,
        y: i32,
        width: i32,
        card: bool,
    ) -> Result<HWND> {
        let hwnd = self.child_ex(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            id,
            (margin, y, width, 240),
            card,
            true,
        )?;
        for item in items {
            SendMessageW(
                hwnd,
                CB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(item).as_ptr() as isize),
            );
        }
        SendMessageW(hwnd, CB_SETCURSEL, WPARAM(selected), LPARAM(0));
        Ok(hwnd)
    }
    /// Lines `text` takes in `font` when wrapped to `width` device pixels, at most `max`.
    unsafe fn wrapped_lines(&self, text: &str, font: HFONT, width: i32, max: i32) -> i32 {
        if text.is_empty() {
            return 1;
        }
        let dc = CreateCompatibleDC(HDC::default());
        let old = SelectObject(dc, font);
        let mut metrics = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut metrics);
        let mut r = RECT {
            left: 0,
            top: 0,
            right: width.max(1),
            bottom: 0,
        };
        let mut buffer: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            dc,
            &mut buffer,
            &mut r,
            DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL,
        );
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let line = metrics.tmHeight.max(1);
        ((r.bottom + line - 1) / line).clamp(1, max)
    }
    /// How many lines a setting card's name and hint need at the current width,
    /// leaving `reserve` units at the right for its control.
    unsafe fn row_lines(&self, label: &str, hint: &str, reserve: i32) -> (i32, i32) {
        let width = self.panel_width_px() - self.scale(18 + reserve);
        (
            self.wrapped_lines(label, self.font, width, 2),
            if hint.is_empty() {
                0
            } else {
                self.wrapped_lines(hint, self.small_font, width, 3)
            },
        )
    }
    /// A setting card: the words on the left, room for a control on the right.
    /// Words that do not fit beside the control wrap, and the card grows to hold
    /// them; returns how much taller than `height` it became.
    unsafe fn setting_row(&mut self, label: &str, hint: &str, y: i32, height: i32) -> Result<i32> {
        let (label_lines, hint_lines) = self.row_lines(label, hint, 262);
        self.wrap_key.push((label_lines, hint_lines));
        self.wrap_texts.push((label.to_owned(), hint.to_owned()));
        let extra = wrap_extra((label_lines, hint_lines));
        self.card(y, height + extra)?;
        self.label(
            label,
            (18, y + 12, -262, 22 * label_lines),
            self.font,
            true,
            false,
            false,
        )?;
        if !hint.is_empty() {
            self.label(
                hint,
                (18, y + 12 + 22 * label_lines, -262, 20 * hint_lines),
                self.small_font,
                true,
                false,
                false,
            )?;
        }
        Ok(extra)
    }
    /// Whether the page's setting cards would wrap differently at the current width.
    unsafe fn wrapping_changed(&self) -> bool {
        self.wrap_texts
            .iter()
            .map(|(label, hint)| self.row_lines(label, hint, 262))
            .ne(self.wrap_key.iter().copied())
    }
    unsafe fn field(&mut self, index: usize, y: i32) -> Result<i32> {
        let f = fields::FIELDS[index];
        let id = FIELD_BASE + index;
        let extra = self.setting_row(f.label, f.hint, y, 64)?;
        // The control stays centered on a card that grew for wrapped words.
        let top = y;
        let y = y + extra / 2;
        let value = self.draft.get(f.key).cloned().unwrap_or_default();
        match f.kind {
            FieldKind::Text => {
                self.text_input(id, &value, INSET, y + 16, 220, is_color_field(f.key), true)?;
            }
            FieldKind::Boolean => {
                self.switch(id, value == "true", f.label, INSET, y + 16, true)?;
            }
            FieldKind::Choice(choices) => {
                let mut items: Vec<String> = choices.iter().map(|c| choice_label(c)).collect();
                // A valid alias the list does not name keeps its own word, and the saved
                // one stays in the list while another is picked, so it can be picked back.
                let saved = self.baseline.get(f.key).cloned().unwrap_or_default();
                let mut extra: Vec<String> = Vec::new();
                for word in [saved, value.clone()] {
                    if !word.is_empty()
                        && !choices.contains(&word.as_str())
                        && !extra.contains(&word)
                    {
                        extra.push(word);
                    }
                }
                let selected = choices
                    .iter()
                    .position(|v| *v == value)
                    .or_else(|| {
                        extra
                            .iter()
                            .position(|w| *w == value)
                            .map(|i| choices.len() + i)
                    })
                    .unwrap_or(0);
                items.extend(extra);
                self.combo(id, &items, selected, INSET, y + 16, 220, true)?;
            }
        }
        Ok(top + 68 + extra)
    }
    /// The Mod key as it will be saved: the draft when it is a valid choice.
    fn preview_mod_key(&self) -> Option<String> {
        let saved = &self.document.as_ref()?.config.input.mod_key;
        Some(
            self.draft
                .get("mod_key")
                .filter(|key| crate::input::mod_key_flags(key).is_some())
                .unwrap_or(saved)
                .clone(),
        )
    }
    /// The config as it will be once the drafts are saved, for everything that shows
    /// shortcuts: the saved config with the draft Mod key and the added shortcuts.
    fn preview_config(&self) -> Option<crate::config::Config> {
        use crate::input::keynames::ChordIdentity;
        let mut config = self.document.as_ref()?.config.clone();
        config.input.mod_key = self.preview_mod_key()?;
        if !self.shortcuts.is_empty() {
            // The same text Save writes, decoded the way the manager will read it.
            let mut text = String::from("binds {\n");
            for (chord, (action, _)) in &self.shortcuts {
                text.push_str(&format!("{} {{ {action}; }}\n", fields::quoted(chord)));
            }
            text.push_str("}\n");
            let prefix = crate::input::mod_key_flags(&config.input.mod_key)
                .unwrap_or(crate::input::DEFAULT_MOD_KEY);
            let identity = |b: &crate::config::HotkeyBinding| {
                ChordIdentity::new(&b.modifiers, &b.key, prefix).ok()
            };
            for bind in crate::config::decode::decode_text(&text, "", None)
                .config
                .binds
                .hotkeys
            {
                let id = identity(&bind);
                config.binds.hotkeys.retain(|b| identity(b) != id);
                config.binds.hotkeys.push(bind);
            }
        }
        Some(config)
    }
    /// Whether the shortcut lists show another Mod key than the one now picked.
    fn shortcuts_stale(&self) -> bool {
        self.preview_mod_key()
            .is_some_and(|key| key != self.guide_mod)
    }
    /// Whether a setting is shown: one that depends on a switch needs it on.
    fn shown(&self, key: &str) -> bool {
        DEPENDS_ON
            .iter()
            .find(|(setting, _)| *setting == key)
            .is_none_or(|(_, switch)| self.draft.get(*switch).is_some_and(|v| v == "true"))
    }
    /// Whether toggling the field control `id` shows or hides other settings.
    fn has_dependents(&self, id: usize) -> bool {
        id.checked_sub(FIELD_BASE)
            .and_then(|index| fields::FIELDS.get(index))
            .is_some_and(|f| DEPENDS_ON.iter().any(|(_, switch)| *switch == f.key))
    }
    /// The page's settings, one card each, under their group headings.
    unsafe fn grouped_fields(&mut self, page: usize, mut y: i32) -> Result<i32> {
        for (_, title, keys) in GROUPS.iter().filter(|g| g.0 == page) {
            self.heading(title, y)?;
            y += 34;
            for key in keys.iter() {
                if !self.shown(key) {
                    continue;
                }
                if let Some(index) = fields::FIELDS.iter().position(|f| f.key == *key) {
                    y = self.field(index, y)?;
                }
            }
            y += 18;
        }
        Ok(y)
    }
    /// The width, in device pixels, that the page's controls are laid out in.  It
    /// reaches 8 px into the right margin (cards keep an 8 px right inset), so cards
    /// end on the header's right edge.  It never changes with the scroll bar: the
    /// panel window is wider by `scrollbar_px`, and the bar sits in that gutter, so
    /// every page has the same card width whether it scrolls or not.
    fn panel_width_px(&self) -> i32 {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
        }
        (r.right - self.scale(CONTENT_X) - self.scale(RIGHT) + self.scale(8)).max(self.scale(200))
    }
    /// The vertical scroll bar's width at this DPI: the gutter right of the cards.
    fn scrollbar_px(&self) -> i32 {
        unsafe { GetSystemMetricsForDpi(SM_CXVSCROLL, self.dpi) }
    }
    /// Whether the panel has room for the notes beside section headings.
    fn is_wide(&self) -> bool {
        self.panel_width_px() * 96 / self.dpi.max(96) as i32 >= 640
    }
    /// Inner width of a guide card in device pixels.
    fn guide_inner_px(&self) -> i32 {
        (self.panel_width_px() - self.scale(8) - self.scale(36)).max(self.scale(120))
    }
    fn guide_columns(&self, sections: &[Section], home: bool) -> usize {
        let scale = self.dpi as f64 / 96.0;
        let inner = self.guide_inner_px();
        if home {
            // Home's short list always reads best in two columns when they fit at all.
            if inner >= self.scale(600) {
                2
            } else {
                1
            }
        } else {
            guide_paint::block_columns(sections, scale, inner, 2)
        }
    }
    /// A card that paints `sections` with the shortcut guide's painter; returns its bottom.
    unsafe fn guide_card(&mut self, id: usize, sections: Vec<Section>, y: i32) -> Result<i32> {
        let home = id == GUIDE_HOME;
        let cols = self.guide_columns(&sections, home);
        let scale = self.dpi as f64 / 96.0;
        let height_px = guide_paint::block_height(&sections, scale, cols);
        let height = (height_px * 96 + self.dpi as i32 - 1) / self.dpi as i32 + 32;
        self.guide_sections = sections;
        self.guide_cols = cols;
        self.child(
            w!("STATIC"),
            "",
            SS_OWNERDRAW_STYLE | WS_CLIPSIBLINGS,
            id,
            (0, y, -8, height),
        )?;
        Ok(y + height)
    }
    /// The guide's `[Mod] = [Ctrl] + [Alt]` keycaps at the right of a heading row at `y`,
    /// `margin` units from the panel's right edge; its text gives screen readers the same
    /// words.  Returns the width it takes in units (0 when no shortcut uses Mod).
    unsafe fn mod_legend(&mut self, y: i32, margin: i32) -> Result<i32> {
        let keys = self
            .guide
            .as_ref()
            .map(|g| g.mod_keys.clone())
            .unwrap_or_default();
        if keys.is_empty() {
            return Ok(0);
        }
        let dpi = self.dpi.max(96) as i32;
        let (width_px, _) = guide_paint::legend_size(&keys, dpi as f64 / 96.0);
        let width = (width_px * 96 + dpi - 1) / dpi + 2;
        let words = self.mod_line();
        self.child_ex(
            w!("STATIC"),
            &words,
            SS_OWNERDRAW_STYLE,
            MOD_LEGEND,
            (margin, y - 3, width, 30),
            false,
            true,
        )?;
        Ok(width)
    }
    fn mod_line(&self) -> String {
        match self.guide.as_ref() {
            Some(g) if !g.mod_keys.is_empty() => format!("Mod is {}", g.mod_keys.join(" + ")),
            _ => String::new(),
        }
    }
    unsafe fn build_page(&mut self) -> Result<()> {
        self.rebuilding = true;
        for c in self.children.drain(..) {
            let _ = DestroyWindow(c.hwnd);
        }
        self.controls.clear();
        self.switches.clear();
        self.links.clear();
        self.guide_sections.clear();
        self.wrap_texts.clear();
        self.wrap_key.clear();
        self.content_height = 0;
        self.scroll = 0;
        self.cards = 0;
        self.wide = self.is_wide();
        // Every shortcut list shows the config as it will be saved: the Mod key just
        // picked and the shortcuts just added count before Save.
        let preview = self.preview_config();
        self.guide_mod = preview
            .as_ref()
            .map(|c| c.input.mod_key.clone())
            .unwrap_or_default();
        self.guide = preview.map(|config| {
            let prefix = crate::input::mod_key_flags(&config.input.mod_key)
                .unwrap_or(crate::input::DEFAULT_MOD_KEY);
            shortcut_guide::with_pointer_section(
                shortcut_guide::build(
                    &crate::backend::message_loop::config_bindings(&config),
                    prefix,
                ),
                &config,
            )
        });
        set_text(self.title, PAGES[self.page]);
        set_text(self.subtitle, DESCRIPTIONS[self.page]);
        let _ = ShowWindow(
            self.refresh_button,
            if matches!(self.page, 0 | 4 | 5) {
                SW_SHOW
            } else {
                SW_HIDE
            },
        );
        let result = self.page_contents();
        self.order_decorations();
        self.rebuilding = false;
        result?;
        self.layout()
    }
    /// Cards at the bottom of the z-order, input frames just above them, every
    /// other control above both.  The decorations clip their siblings
    /// (WS_CLIPSIBLINGS excludes siblings higher in the z-order), so each paints
    /// only around the controls that sit on it.  Tab order is unchanged: only
    /// controls without a tab stop move.
    unsafe fn order_decorations(&self) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW;
        let is_frame = |id: usize| (FRAME_BASE..SWATCH_BASE).contains(&id);
        let is_card =
            |id: usize| id > CARD_BASE || matches!(id, HOME_SURFACE | GUIDE_HOME | GUIDE_FULL);
        for (id, hwnd) in &self.controls {
            if is_frame(*id) {
                let _ = SetWindowPos(*hwnd, HWND_BOTTOM, 0, 0, 0, 0, flags);
            }
        }
        for (id, hwnd) in &self.controls {
            if is_card(*id) {
                let _ = SetWindowPos(*hwnd, HWND_BOTTOM, 0, 0, 0, 0, flags);
            }
        }
    }
    unsafe fn page_contents(&mut self) -> Result<()> {
        if self.document.is_none() && self.page != 5 && self.page != 0 {
            self.setting_row(
                "The configuration needs attention",
                "Open Diagnostics for the validation error and the file location.",
                0,
                72,
            )?;
            self.button_right("Open config file", OPEN_CONFIG, INSET, 20, 170, true)?;
            return Ok(());
        }
        match self.page {
            0 => self.build_home(),
            1 => {
                self.grouped_fields(1, 0)?;
                Ok(())
            }
            2 => {
                let y = self.grouped_fields(2, 0)?;
                self.build_shortcuts(y)
            }
            3 => self.build_applications(),
            4 => self.build_displays(),
            _ => self.build_diagnostics(),
        }
    }
    /// The Home status card's headline, detail line and state color.
    fn runtime_line(&self) -> (String, String, u32) {
        let c = Colors::new(&self.theme);
        let s = &self.snapshot;
        if s.compatible && !s.stopped {
            let detail = s
                .identity
                .as_ref()
                .map(|id| format!("{}, process {}", id.version, id.pid))
                .unwrap_or_else(|| s.message.clone());
            ("Wiri is running".into(), detail, c.ok)
        } else if s.stopped {
            let detail = if self.offline {
                s.message.clone()
            } else {
                "Your windows stay where they are until you start it.".into()
            };
            ("Wiri is stopped".into(), detail, c.muted)
        } else if self.busy {
            ("Checking Wiri".into(), s.message.clone(), c.muted)
        } else {
            ("Wiri needs attention".into(), s.message.clone(), c.warn)
        }
    }
    unsafe fn build_home(&mut self) -> Result<()> {
        let (headline, detail, _) = self.runtime_line();
        // The status is painted, and also the card's text for screen readers.
        self.child(
            w!("STATIC"),
            &format!("{headline}. {detail}"),
            SS_OWNERDRAW_STYLE | WS_CLIPSIBLINGS,
            HOME_SURFACE,
            (0, 0, -8, 140),
        )?;
        let running = self.snapshot.compatible && !self.snapshot.stopped;
        self.button_right("&Start Wiri", START, INSET, 24, 128, true)?;
        self.button_right("S&top Wiri", STOP, INSET, 24, 128, true)?;
        // One lifecycle button at a time: the one that makes sense now.
        let _ = ShowWindow(
            self.controls[&(if running { START } else { STOP })],
            SW_HIDE,
        );
        let _ = EnableWindow(
            self.controls[&START],
            !self.busy && self.snapshot.stopped && !self.offline && self.document.is_some(),
        );
        let _ = EnableWindow(
            self.controls[&STOP],
            !self.busy && self.snapshot.compatible && !self.offline,
        );
        self.label(
            "Start with Windows",
            (20, 100, -160, 22),
            self.font,
            true,
            false,
            false,
        )?;
        let startup = self.switch(STARTUP, self.startup, "Start with Windows", INSET, 95, true)?;
        let _ = EnableWindow(
            startup,
            self.startup_error.is_empty() && self.document.is_some(),
        );

        let mut y = 164;
        // The "Mod is ..." note only when the row has room for it beside the heading.
        let mod_line = self.mod_line();
        let show_mod = !mod_line.is_empty() && self.wide;
        self.heading_beside("Everyday shortcuts", y, if show_mod { 356 } else { 146 })?;
        self.link_right("See all shortcuts", ALL_SHORTCUTS, y - 4, 130)?;
        if show_mod {
            self.mod_legend(y, 152)?;
        }
        let rows = self
            .guide
            .as_ref()
            .map(shortcut_guide::essentials)
            .unwrap_or_default();
        y += 34;
        if rows.is_empty() {
            let any = self.guide.as_ref().is_some_and(|g| !g.is_empty());
            self.note(
                if any {
                    "None of the everyday actions has a shortcut. See all shortcuts lists yours."
                } else {
                    "No shortcuts are configured yet. Add them on Input & shortcuts."
                },
                y,
                22,
            )?;
        } else {
            self.guide_card(GUIDE_HOME, vec![Section { title: "", rows }], y)?;
        }
        if !self.startup_error.is_empty() || self.document.is_none() {
            self.status =
                "Configuration or startup needs attention. Open Diagnostics for details.".into();
        }
        Ok(())
    }
    unsafe fn build_shortcuts(&mut self, mut y: i32) -> Result<()> {
        self.guide_y = y;
        // What Mod stands for, as keycaps that follow the Mod key picked above.
        let legend = self.mod_legend(y, 8)?;
        self.heading_beside("All shortcuts", y, 16 + legend)?;
        y += 36;
        let sections = self
            .guide
            .as_ref()
            .map(|g| g.sections.clone())
            .unwrap_or_default();
        if sections.is_empty() {
            self.note("No shortcuts are configured yet.", y, 22)?;
            y += 30;
        } else {
            y = self.guide_card(GUIDE_FULL, sections, y)?;
        }

        y += 24;
        self.heading("Add or change a shortcut", y)?;
        y += 34;
        self.card(y, 192)?;
        self.label(
            "Keys",
            (18, y + 12, -262, 22),
            self.font,
            true,
            false,
            false,
        )?;
        self.label(
            "For example Mod+Shift+H",
            (18, y + 34, -262, 20),
            self.small_font,
            true,
            false,
            false,
        )?;
        let chord = self.chord.clone();
        self.text_input(CHORD, &chord, INSET, y + 16, 220, false, true)?;
        self.label(
            "Action",
            (18, y + 76, -262, 22),
            self.font,
            true,
            false,
            false,
        )?;
        self.label(
            "What the keys do",
            (18, y + 98, -262, 20),
            self.small_font,
            true,
            false,
            false,
        )?;
        let items: Vec<String> = fields::COMMON_ACTIONS
            .iter()
            .map(|a| action_label(a))
            .collect();
        let selected = fields::COMMON_ACTIONS
            .iter()
            .position(|v| *v == self.action)
            .unwrap_or(0);
        self.combo(ACTION, &items, selected, INSET, y + 80, 220, true)?;
        // A real checkbox (keyboard, UIA and BM_GETCHECK stay native). Its own
        // caption is clipped to the glyph because themed checkboxes ignore the
        // dark palette's text color; the words beside it are a label that
        // toggles it too.
        let replace_text = "Replace the shortcut already on these keys";
        let hwnd = self.child_ex(
            w!("BUTTON"),
            replace_text,
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            REPLACE,
            (18, y + 146, 20, 24),
            true,
            false,
        )?;
        set_checked(hwnd, self.replace);
        let label = self.child_ex(
            w!("STATIC"),
            replace_text,
            SS_NOTIFY_STYLE,
            REPLACE_LABEL,
            (42, y + 148, -214, 22),
            true,
            false,
        )?;
        SendMessageW(label, WM_SETFONT, WPARAM(self.font.0 as usize), LPARAM(0));
        self.button_right("&Add shortcut", STAGE, INSET, y + 142, 160, true)?;
        y += 192 + 12;
        let staged = self.shortcuts.len();
        self.note(
            &match staged {
                0 => "Added shortcuts take effect when you save.".to_string(),
                1 => "1 shortcut change added. Save changes applies it.".to_string(),
                n => format!("{n} shortcut changes added. Save changes applies them."),
            },
            y,
            22,
        )
    }
    unsafe fn build_applications(&mut self) -> Result<()> {
        let rules = self.document.as_ref().unwrap().root_rules()?;
        let mut y = 0;
        self.heading_beside("Rules in your config", y, 186)?;
        self.link_right("Open config file", OPEN_CONFIG, y - 4, 140)?;
        y += 30;
        self.note(
            "Order is kept. Rules in included files stay in those files.",
            y,
            22,
        )?;
        y += 32;
        if rules.is_empty() {
            let extra = self.setting_row(
                "No application rules yet",
                "Rules decide where an app opens and how wide it starts. Add one below.",
                y,
                64,
            )?;
            y += 64 + extra;
        } else {
            // The list, the selected rule's KDL and its edit action share one card.
            let card_h = 16 + 124 + 12 + 168 + 12 + 32 + 16;
            self.card(y, card_h)?;
            let list = self.child_ex(
                w!("LISTBOX"),
                "",
                WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
                RULE_LIST,
                (18, y + 16, -INSET, 124),
                true,
                false,
            )?;
            for rule in &rules {
                SendMessageW(
                    list,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(wide(&rule.summary).as_ptr() as isize),
                );
            }
            if self.selected_rule.is_none() {
                self.selected_rule = rules.first().map(|r| r.ordinal);
            }
            if let Some(i) = self
                .selected_rule
                .and_then(|i| rules.iter().position(|r| r.ordinal == i))
            {
                SendMessageW(list, LB_SETCURSEL, WPARAM(i), LPARAM(0));
            }
            let raw =
                self.selected_rule
                    .and_then(|i| {
                        self.rule_edits.get(&i).cloned().or_else(|| {
                            rules.iter().find(|r| r.ordinal == i).map(|r| r.raw.clone())
                        })
                    })
                    .unwrap_or_default();
            let editor_y = y + 16 + 124 + 12;
            self.child_ex(
                w!("STATIC"),
                "",
                SS_OWNERDRAW_STYLE | WS_CLIPSIBLINGS,
                FRAME_BASE + RULE_EDIT,
                (18, editor_y, -INSET, 168),
                true,
                false,
            )?;
            let editor = self.child_ex(
                w!("EDIT"),
                &crlf(&raw),
                WS_TABSTOP
                    | WS_VSCROLL
                    | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32),
                RULE_EDIT,
                (28, editor_y + 8, -(INSET + 4), 152),
                true,
                false,
            )?;
            SendMessageW(
                editor,
                WM_SETFONT,
                WPARAM(self.mono_font.0 as usize),
                LPARAM(0),
            );
            let edit = self.button_right(
                "Edit selected rule",
                EDIT_COMMON,
                INSET,
                editor_y + 168 + 12,
                168,
                true,
            )?;
            let _ = EnableWindow(edit, self.selected_rule.is_some());
            self.label(
                "Edit the KDL directly, or load the rule into the form below.",
                (18, editor_y + 168 + 18, -210, 20),
                self.small_font,
                true,
                false,
                false,
            )?;
            y += card_h;
        }

        y += 28;
        self.form_y = y;
        let editing = self.editing_rule.is_some();
        self.heading_beside(
            if editing {
                "Edit the selected rule"
            } else {
                "Add a rule"
            },
            y,
            106,
        )?;
        self.link_right("New rule", NEW_RULE, y - 4, 90)?;
        y += 30;
        self.note(
            if editing {
                "Its match and any advanced settings stay as they are."
            } else {
                "Match an app by its executable name, then choose how it opens."
            },
            y,
            22,
        )?;
        y += 32;
        // (control, name, hint, value); the opening mode's control is a choice.
        let rows = [
            (
                Some(APP_ID),
                "Executable name",
                "For example notepad.exe",
                self.app_id.clone(),
            ),
            (
                Some(WORKSPACE),
                "Workspace",
                "A named workspace, or blank to inherit",
                self.workspace.clone(),
            ),
            (
                Some(RULE_WIDTH),
                "Column width",
                "Pixels, a percentage, app, or blank to inherit",
                self.rule_width.clone(),
            ),
            (
                None,
                "Opening mode",
                "Floating windows sit above the columns",
                String::new(),
            ),
        ];
        // Words that do not fit beside a control wrap; the card grows to hold them.
        let lines: Vec<(i32, i32)> = rows
            .iter()
            .map(|(_, label, hint, _)| self.row_lines(label, hint, 262))
            .collect();
        let rows_h = 4 * 60 + 8 + lines.iter().copied().map(wrap_extra).sum::<i32>();
        self.card(y, rows_h)?;
        let modes: Vec<String> = ["Use default", "Floating", "Tiled"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let selected = match self.floating {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        let mut row_y = y + 4;
        for ((id, label, hint, value), (label_lines, hint_lines)) in rows.into_iter().zip(lines) {
            self.wrap_texts.push((label.to_owned(), hint.to_owned()));
            self.wrap_key.push((label_lines, hint_lines));
            let extra = wrap_extra((label_lines, hint_lines));
            self.label(
                label,
                (18, row_y + 10, -262, 22 * label_lines),
                self.font,
                true,
                false,
                false,
            )?;
            self.label(
                hint,
                (18, row_y + 10 + 22 * label_lines, -262, 20 * hint_lines),
                self.small_font,
                true,
                false,
                false,
            )?;
            let control_y = row_y + 14 + extra / 2;
            match id {
                Some(id) => self.text_input(id, &value, INSET, control_y, 220, false, true)?,
                None => {
                    self.combo(FLOATING, &modes, selected, INSET, control_y, 220, true)?;
                }
            }
            row_y += 60 + extra;
        }
        let _ = EnableWindow(self.controls[&APP_ID], !editing);
        y += rows_h + 14;
        self.button(
            if editing { "Update rule" } else { "Add rule" },
            ADD_RULE,
            0,
            y,
            200,
        )?;
        self.button("Preview matches", PREVIEW_RULE, 210, y, 160)?;
        let _ = EnableWindow(self.controls[&PREVIEW_RULE], !editing);
        let staged = self.new_rules.len();
        self.note(
            &match staged {
                0 => "Preview matches checks the windows Wiri saw last.".to_string(),
                1 => "1 new rule added. Save changes applies it.".to_string(),
                n => format!("{n} new rules added. Save changes applies them."),
            },
            y + 44,
            22,
        )
    }
    unsafe fn build_displays(&mut self) -> Result<()> {
        let mut y = self.grouped_fields(4, 0)?;
        self.heading("What Wiri sees now", y)?;
        y += 34;
        let observed = if self.snapshot.compatible {
            format!(
                "{}\n\n{}",
                describe_outputs(&self.snapshot.outputs),
                describe_workspaces(&self.snapshot.workspaces)
            )
        } else {
            format!(
                "{}\nStart Wiri, then refresh to see your displays and workspaces.",
                self.snapshot.message
            )
        };
        let lines = observed.lines().count().max(2) as i32;
        let height = lines * 20 + 28;
        self.card(y, height)?;
        self.child_ex(
            w!("EDIT"),
            &crlf(&observed),
            WS_TABSTOP | WINDOW_STYLE((ES_MULTILINE | ES_READONLY) as u32),
            0,
            (18, y + 14, -26, height - 24),
            true,
            false,
        )?;
        y += height + 14;
        self.note(
            "Named workspaces and per-display settings are in the config file. Resolution and refresh rate are in Windows Settings.",
            y,
            40,
        )?;
        self.button("Open config file", OPEN_CONFIG, 0, y + 50, 180)?;
        Ok(())
    }
    unsafe fn build_diagnostics(&mut self) -> Result<()> {
        let health = if !self.load_error.is_empty() {
            self.load_error.clone()
        } else if let Some(document) = self.document.as_ref().filter(|d| !d.warnings.is_empty()) {
            format!(
                "Valid configuration with {} warning(s):\n{}",
                document.warnings.len(),
                document.warnings.join("\n")
            )
        } else {
            "Valid. The root and included files passed Wiri’s decoder.".into()
        };
        let running = self
            .snapshot
            .identity
            .as_ref()
            .map(|id| {
                format!(
                    "{}\n{}\n{}\nProcess {}",
                    id.version,
                    id.executable.display(),
                    id.config_path.display(),
                    id.pid
                )
            })
            .unwrap_or_else(|| self.snapshot.message.clone());
        let backup = self
            .document
            .as_ref()
            .and_then(|d| d.last_backup_path())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "No changes saved in this session.".into());
        let startup = if self.startup_error.is_empty() {
            if self.saved_startup {
                "On for this config.".to_string()
            } else {
                "Off.".to_string()
            }
        } else {
            self.startup_error.clone()
        };
        let rows = [
            ("Configuration", health),
            (
                "Settings build",
                format!(
                    "{}\n{}",
                    crate::version_string(),
                    std::env::current_exe()?.display()
                ),
            ),
            ("Config file", self.path.display().to_string()),
            ("Running manager", running),
            ("Start with Windows", startup),
            ("Last backup", backup),
        ];
        let heights: Vec<i32> = rows
            .iter()
            .map(|(_, value)| {
                let lines: i32 = value
                    .lines()
                    .map(|l| 1 + l.chars().count() as i32 / 80)
                    .sum::<i32>()
                    .max(1);
                lines * 20 + 4
            })
            .collect();
        let total: i32 = heights.iter().map(|h| h + 20).sum::<i32>() + 8;
        self.card(0, total)?;
        let mut y = 12;
        for ((label, value), height) in rows.iter().zip(&heights) {
            self.label(
                label,
                (18, y + 2, 170, 20),
                self.small_font,
                true,
                false,
                false,
            )?;
            self.child_ex(
                w!("EDIT"),
                &crlf(value),
                WS_TABSTOP | WINDOW_STYLE((ES_MULTILINE | ES_READONLY) as u32),
                0,
                (196, y, -24, *height),
                true,
                false,
            )?;
            y += height + 20;
        }
        y = total + 18;
        self.button("Open config file", OPEN_CONFIG, 0, y, 180)?;
        self.button("Open config folder", OPEN_FOLDER, 192, y, 180)?;
        self.button("Open log folder", OPEN_LOG, 0, y + 44, 180)?;
        self.button("Releases on GitHub", RELEASES, 192, y + 44, 180)?;
        self.note(
            "Settings saves its changes in small files next to your config, with backups, so keep them together. Your comments and hand-written settings are never removed.",
            y + 98,
            40,
        )?;
        Ok(())
    }
    unsafe fn capture(&mut self) {
        if self.rebuilding {
            return;
        }
        for (i, f) in fields::FIELDS.iter().enumerate() {
            let id = FIELD_BASE + i;
            if let Some(hwnd) = self.controls.get(&id) {
                let value = match f.kind {
                    FieldKind::Boolean => {
                        self.switches.get(&id).copied().unwrap_or(false).to_string()
                    }
                    FieldKind::Choice(choices) => {
                        let selected = SendMessageW(*hwnd, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        if selected >= 0 && (selected as usize) < choices.len() {
                            choices[selected as usize].to_string()
                        } else {
                            text(*hwnd)
                        }
                    }
                    FieldKind::Text => text(*hwnd),
                };
                self.draft.insert(f.key.into(), value);
            }
        }
        if let Some(on) = self.switches.get(&STARTUP) {
            self.startup = *on;
        }
        if let Some(hwnd) = self.controls.get(&CHORD) {
            self.chord = text(*hwnd);
            let selected =
                SendMessageW(self.controls[&ACTION], CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
            self.action = fields::COMMON_ACTIONS
                .get(selected.max(0) as usize)
                .unwrap_or(&fields::COMMON_ACTIONS[0])
                .to_string();
            self.replace = checked(self.controls[&REPLACE]);
        }
        if let Some(hwnd) = self.controls.get(&APP_ID) {
            self.app_id = text(*hwnd);
            self.workspace = text(self.controls[&WORKSPACE]);
            self.rule_width = text(self.controls[&RULE_WIDTH]);
            self.floating = match SendMessageW(
                self.controls[&FLOATING],
                CB_GETCURSEL,
                WPARAM(0),
                LPARAM(0),
            )
            .0
            {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            };
        }
        self.capture_rule();
    }
    unsafe fn capture_rule(&mut self) {
        if let (Some(i), Some(hwnd), Some(d)) = (
            self.selected_rule,
            self.controls.get(&RULE_EDIT),
            self.document.as_ref(),
        ) {
            let value = text(*hwnd).replace("\r\n", "\n");
            if let Ok(rules) = d.root_rules() {
                if let Some(r) = rules.iter().find(|r| r.ordinal == i) {
                    if value != r.raw.replace("\r\n", "\n") {
                        self.rule_edits.insert(i, value);
                    } else {
                        self.rule_edits.remove(&i);
                    }
                }
            }
        }
    }
    fn dirty(&self) -> bool {
        self.draft != self.baseline
            || self.startup != self.saved_startup
            || !self.shortcuts.is_empty()
            || !self.rule_edits.is_empty()
            || !self.new_rules.is_empty()
            || self.unstaged_forms()
    }
    fn rule_form(&self) -> RuleForm {
        RuleForm {
            app_id: self.app_id.clone(),
            floating: self.floating,
            workspace: self.workspace.clone(),
            width: self.rule_width.clone(),
        }
    }
    fn unstaged_rule(&self) -> bool {
        self.rule_form() != self.rule_form_baseline
    }
    fn unstaged_forms(&self) -> bool {
        !self.chord.is_empty()
            || self.action != fields::COMMON_ACTIONS[0]
            || self.replace
            || self.unstaged_rule()
    }
    fn reset_rule_form(&mut self) {
        self.editing_rule = None;
        self.app_id.clear();
        self.floating = None;
        self.workspace.clear();
        self.rule_width.clear();
        self.rule_form_baseline = RuleForm::default();
    }
    fn reset_forms(&mut self) {
        self.chord.clear();
        self.action = fields::COMMON_ACTIONS[0].into();
        self.replace = false;
        self.reset_rule_form();
    }
    fn rule_text(&self, index: usize) -> Result<String> {
        if let Some(raw) = self.rule_edits.get(&index) {
            return Ok(raw.clone());
        }
        self.document
            .as_ref()
            .context("No config")?
            .root_rules()?
            .into_iter()
            .find(|rule| rule.ordinal == index)
            .map(|rule| rule.raw)
            .context("The selected rule is no longer available")
    }
    unsafe fn begin_common_edit(&mut self) -> Result<()> {
        self.capture();
        ensure!(
            !self.unstaged_rule(),
            "Choose Update rule, or Revert, before editing another rule."
        );
        let index = self.selected_rule.context("Select a rule first.")?;
        let raw = self.rule_text(index)?;
        let decoded = crate::config::decode::decode_text(&raw, "selected rule", None);
        ensure!(
            !decoded.has_errors(),
            "Fix this rule’s KDL before using its common controls."
        );
        let rule = decoded
            .config
            .window_rules
            .first()
            .context("No window rule found")?;
        self.editing_rule = Some(index);
        self.app_id = "Existing match (unchanged)".into();
        self.floating = rule.open_floating;
        self.workspace = rule.open_on_workspace.clone().unwrap_or_default();
        self.rule_width = match rule.default_column_width {
            Some(Some(crate::config::SizeSpec::Fixed(v))) => v.to_string(),
            Some(Some(crate::config::SizeSpec::Proportion(v))) => format!("{}%", v * 100.0),
            Some(None) => "app".into(),
            None => String::new(),
        };
        self.rule_form_baseline = self.rule_form();
        self.build_page()?;
        self.scroll = self.scale(self.form_y);
        self.layout()
    }
    fn validate_workspace(&self) -> Result<()> {
        let name = self.workspace.trim();
        if name.is_empty() {
            return Ok(());
        }
        let configured = self
            .document
            .as_ref()
            .is_some_and(|d| d.config.workspace.iter().any(|w| w.name == name));
        let observed = serde_json::from_str::<serde_json::Value>(&self.snapshot.workspaces)
            .ok()
            .and_then(|v| {
                v.get("workspaces").and_then(|v| v.as_array()).map(|a| {
                    a.iter()
                        .any(|w| w.get("name").and_then(|n| n.as_str()) == Some(name))
                })
            })
            .unwrap_or(false);
        let unchanged = self
            .editing_rule
            .and_then(|i| self.rule_text(i).ok())
            .map(|raw| {
                crate::config::decode::decode_text(&raw, "rule", None)
                    .config
                    .window_rules
                    .first()
                    .and_then(|r| r.open_on_workspace.as_deref())
                    .map(|n| n == name)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        ensure!(
            configured || observed || unchanged,
            "Use an existing named workspace. Numbers are not workspace indices here; configure a name in the advanced config first."
        );
        Ok(())
    }
    unsafe fn update_status(&self) {
        let dirty = self.dirty();
        let status = if self.status.is_empty() && dirty {
            "Unsaved changes."
        } else {
            self.status.as_str()
        };
        set_text(self.status_label, status);
        let _ = EnableWindow(
            self.save_button,
            self.document.is_some() && !self.busy && dirty,
        );
        let _ = EnableWindow(self.refresh_button, !self.busy && !self.offline);
        for (id, enabled) in [
            (
                START,
                !self.busy && self.snapshot.stopped && !self.offline && self.document.is_some(),
            ),
            (
                STOP,
                !self.busy && self.snapshot.compatible && !self.offline,
            ),
        ] {
            if let Some(control) = self.controls.get(&id) {
                let _ = EnableWindow(*control, enabled);
                // Enabling owner-drawn controls can paint synchronously while
                // state is borrowed. Always queue a paint after dispatch too.
                let _ = InvalidateRect(*control, None, false);
            }
        }
        set_text(
            self.hwnd,
            if dirty {
                "Wiri Settings (unsaved changes)"
            } else {
                "Wiri Settings"
            },
        );
        for button in [self.save_button, self.revert_button, self.refresh_button] {
            let _ = InvalidateRect(button, None, false);
        }
    }
    /// The color (0xRRGGBB) behind a control: canvas, card surface or text field.
    unsafe fn background_of(&self, hwnd: HWND) -> u32 {
        let c = Colors::new(&self.theme);
        if hwnd == self.nav {
            return c.canvas;
        }
        let class = class_name(hwnd);
        if class.eq_ignore_ascii_case("ComboLBox") {
            return c.field;
        }
        let id = GetDlgCtrlID(hwnd).max(0) as usize;
        if id != 0
            && class.eq_ignore_ascii_case("Edit")
            && self.controls.get(&id) == Some(&hwnd)
            && self.controls.contains_key(&(FRAME_BASE + id))
        {
            return c.field;
        }
        match self.children.iter().find(|child| child.hwnd == hwnd) {
            Some(child) if child.card => c.surface,
            _ => c.canvas,
        }
    }
    fn brush_for(&self, paint: &Paint, color: u32) -> isize {
        let c = Colors::new(&self.theme);
        let brush = if color == c.surface {
            &paint.surface
        } else if color == c.field {
            &paint.field
        } else {
            &paint.canvas
        };
        brush.0 .0 as isize
    }
    unsafe fn draw_item(&self, item: &DRAWITEMSTRUCT) {
        let r = item.rcItem;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return;
        }
        let c = Colors::new(&self.theme);
        let id = item.CtlID as usize;
        let bg = if item.CtlType == ODT_LISTBOX || item.CtlType == ODT_COMBOBOX {
            if id == NAV {
                c.canvas
            } else if item.CtlType == ODT_COMBOBOX {
                c.field
            } else {
                c.surface
            }
        } else {
            self.background_of(item.hwndItem)
        };
        let Some(mut s) = Surface::new(w, h, bg) else {
            return;
        };
        if item.CtlType == ODT_BUTTON {
            self.paint_button(&mut s, item, &c, bg);
        } else if item.CtlType == ODT_STATIC {
            self.paint_static(&mut s, item, &c);
        } else {
            self.paint_list_item(&mut s, item, &c);
        }
        s.blit(item.hDC, r.left, r.top);
    }
    unsafe fn paint_button(&self, s: &mut Surface, item: &DRAWITEMSTRUCT, c: &Colors, bg: u32) {
        let (w, h) = (s.width() as f64, s.height() as f64);
        let id = item.CtlID as usize;
        let state = item.itemState.0;
        let pressed = state & ODS_SELECTED.0 != 0;
        let focused = state & ODS_FOCUS.0 != 0 && state & ODS_NOFOCUSRECT.0 == 0;
        let disabled = state & ODS_DISABLED.0 != 0 || !IsWindowEnabled(item.hwndItem).as_bool();
        let accel = if state & ODS_NOACCEL.0 != 0 {
            DT_HIDEPREFIX
        } else {
            DRAW_TEXT_FORMAT(0)
        };
        let lw = self.line_width();
        if let Some(&on) = self.switches.get(&id) {
            // A Windows-style toggle: the state word, then the track and knob.
            let (tw, th) = (self.px(40.0).round(), self.px(20.0).round());
            let x1 = w - self.px(2.0).round();
            let x0 = x1 - tw;
            let y0 = ((h - th) / 2.0).round();
            let y1 = y0 + th;
            if focused {
                let g = self.px(3.0);
                s.ring(
                    x0 - g,
                    y0 - g,
                    x1 + g,
                    y1 + g,
                    th / 2.0 + g,
                    c.text,
                    2.0 * lw,
                );
            }
            let knob = if on && !disabled {
                s.round_rect(x0, y0, x1, y1, th / 2.0, c.accent, None);
                c.accent_text
            } else {
                let edge = if disabled {
                    blend(bg, c.muted, 0.55)
                } else {
                    c.strong
                };
                s.round_rect(x0, y0, x1, y1, th / 2.0, bg, Some((edge, lw)));
                edge
            };
            let kr = self.px(if on { 6.0 } else { 5.0 });
            let kx = if on { x1 - th / 2.0 } else { x0 + th / 2.0 };
            let ky = (y0 + y1) / 2.0;
            s.round_rect(kx - kr, ky - kr, kx + kr, ky + kr, kr, knob, None);
            let words = RECT {
                left: 0,
                top: 0,
                right: (x0 - self.px(12.0)) as i32,
                bottom: s.height(),
            };
            s.text(
                self.font,
                if on { "On" } else { "Off" },
                words,
                if disabled { c.muted } else { c.text },
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            return;
        }
        let label = text(item.hwndItem);
        if self.links.contains(&id) {
            if focused {
                s.ring(0.0, 0.0, w, h, self.px(4.0), c.text, 2.0 * lw);
            }
            let color = if disabled {
                c.muted
            } else if pressed {
                blend(c.link, bg, 0.3)
            } else {
                c.link
            };
            let area = RECT {
                left: self.scale(4),
                top: 0,
                right: s.width() - self.scale(4),
                bottom: s.height(),
            };
            s.text(
                self.font,
                &label,
                area,
                color,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | accel,
            );
            return;
        }
        let primary = !disabled && ((id == SAVE && self.dirty()) || id == START);
        let radius = self.px(5.0);
        let (fill, edge, fg) = if primary {
            let fill = if pressed {
                blend(c.accent, bg, 0.18)
            } else {
                c.accent
            };
            (fill, fill, c.accent_text)
        } else {
            let base = c.button(bg);
            if disabled {
                (
                    blend(base, bg, 0.5),
                    blend(c.button_border(base), bg, 0.45),
                    c.muted,
                )
            } else {
                let fill = if pressed {
                    blend(base, c.text, 0.05)
                } else {
                    base
                };
                (fill, c.button_border(base), c.text)
            }
        };
        s.round_rect(0.0, 0.0, w, h, radius, fill, Some((edge, lw)));
        if focused {
            s.ring(0.0, 0.0, w, h, radius, c.text, 2.0 * lw);
        }
        let area = RECT {
            left: self.scale(8),
            top: 0,
            right: s.width() - self.scale(8),
            bottom: s.height(),
        };
        s.text(
            self.font,
            &label,
            area,
            fg,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | accel,
        );
    }
    /// A text box or closed choice: a soft outline, and an underline that turns
    /// into a thicker accent line while the control has focus.
    unsafe fn paint_field_box(&self, s: &mut Surface, c: &Colors, focused: bool, enabled: bool) {
        let (w, h) = (s.width() as f64, s.height() as f64);
        let lw = self.line_width();
        let r = self.px(4.0);
        s.round_rect(0.0, 0.0, w, h, r, c.field, Some((c.frame, lw)));
        if c.hc {
            if focused {
                s.ring(0.0, 0.0, w, h, r, c.accent, 2.0 * lw);
            }
            return;
        }
        if enabled {
            let (color, thick) = if focused {
                (c.accent, 2.0 * lw)
            } else {
                (c.strong, lw)
            };
            let inset = r.round() as i32;
            s.rect(
                inset,
                s.height() - thick as i32,
                s.width() - inset,
                s.height(),
                color,
            );
        }
    }
    unsafe fn paint_static(&self, s: &mut Surface, item: &DRAWITEMSTRUCT, c: &Colors) {
        let id = item.CtlID as usize;
        let (w, h) = (s.width() as f64, s.height() as f64);
        let lw = self.line_width();
        let card_radius = self.px(8.0);
        if (FRAME_BASE..SWATCH_BASE).contains(&id) {
            let edit = self.controls.get(&(id - FRAME_BASE)).copied();
            let focused = edit.is_some_and(|e| GetFocus() == e);
            let enabled = edit.map_or(true, |e| IsWindowEnabled(e).as_bool());
            self.paint_field_box(s, c, focused, enabled);
            return;
        }
        if (SWATCH_BASE..CARD_BASE).contains(&id) {
            let value = self
                .controls
                .get(&(id - SWATCH_BASE))
                .map(|e| text(*e))
                .unwrap_or_default();
            let r = self.px(3.0);
            match parse_hex(&value) {
                Some(color) => s.round_rect(
                    0.0,
                    0.0,
                    w,
                    h,
                    r,
                    color,
                    Some((blend(color, c.text, 0.35), lw)),
                ),
                None => s.ring(0.0, 0.0, w, h, r, c.frame, lw),
            }
            return;
        }
        s.round_rect(0.0, 0.0, w, h, card_radius, c.surface, Some((c.line, lw)));
        if id == HOME_SURFACE {
            let (headline, detail, dot) = self.runtime_line();
            let d = self.px(10.0);
            let (cx, cy) = (self.px(25.0), self.px(31.0));
            s.round_rect(
                cx - d / 2.0,
                cy - d / 2.0,
                cx + d / 2.0,
                cy + d / 2.0,
                d / 2.0,
                dot,
                None,
            );
            let right = s.width() - self.scale(INSET + 128 + 16);
            let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
            s.text(
                self.title_font,
                &headline,
                RECT {
                    left: self.scale(40),
                    top: self.scale(15),
                    right,
                    bottom: self.scale(47),
                },
                c.text,
                flags,
            );
            s.text(
                self.small_font,
                &detail,
                RECT {
                    left: self.scale(40),
                    top: self.scale(47),
                    right,
                    bottom: self.scale(67),
                },
                c.muted,
                flags,
            );
            let y = self.scale(82);
            s.rect(lw as i32, y, s.width() - lw as i32, y + lw as i32, c.line);
        } else if id == MOD_LEGEND {
            let keys = self
                .guide
                .as_ref()
                .map(|g| g.mod_keys.clone())
                .unwrap_or_default();
            let full = RECT {
                left: 0,
                top: 0,
                right: s.width(),
                bottom: s.height(),
            };
            guide_paint::paint_legend(
                s.dc(),
                full,
                &keys,
                &Palette::on(&self.theme, c.canvas),
                self.dpi as f64 / 96.0,
            );
        } else if id == GUIDE_HOME || id == GUIDE_FULL {
            let p = Palette::on(&self.theme, c.surface);
            let inner = RECT {
                left: self.scale(18),
                top: self.scale(16),
                right: s.width() - self.scale(18),
                bottom: s.height() - self.scale(16),
            };
            if inner.right > inner.left && inner.bottom > inner.top {
                guide_paint::paint_block(
                    s.dc(),
                    inner,
                    &self.guide_sections,
                    &p,
                    self.dpi as f64 / 96.0,
                    self.guide_cols,
                );
            }
        }
    }
    unsafe fn item_text(item: &DRAWITEMSTRUCT) -> String {
        let (len_message, text_message) = if item.CtlType == ODT_COMBOBOX {
            (CB_GETLBTEXTLEN, CB_GETLBTEXT)
        } else {
            (LB_GETTEXTLEN, LB_GETTEXT)
        };
        let len = SendMessageW(
            item.hwndItem,
            len_message,
            WPARAM(item.itemID as usize),
            LPARAM(0),
        )
        .0;
        if len < 0 {
            return String::new();
        }
        let mut b = vec![0u16; len as usize + 1];
        let n = SendMessageW(
            item.hwndItem,
            text_message,
            WPARAM(item.itemID as usize),
            LPARAM(b.as_mut_ptr() as isize),
        )
        .0;
        if n < 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&b[..(n as usize).min(len as usize)])
        }
    }
    unsafe fn paint_list_item(&self, s: &mut Surface, item: &DRAWITEMSTRUCT, c: &Colors) {
        if item.itemID == u32::MAX {
            return;
        }
        let id = item.CtlID as usize;
        let state = item.itemState.0;
        let selected = state & ODS_SELECTED.0 != 0;
        let focused = state & ODS_FOCUS.0 != 0 && state & ODS_NOFOCUSRECT.0 == 0;
        let disabled = state & ODS_DISABLED.0 != 0;
        let label = Self::item_text(item);
        let (w, h) = (s.width() as f64, s.height() as f64);
        let lw = self.line_width();
        let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
        if id == NAV {
            let pad = self.px(2.0);
            let radius = self.px(5.0);
            if selected {
                s.round_rect(0.0, pad, w, h - pad, radius, c.nav, None);
                if !c.hc {
                    let (bh, bw) = (self.px(16.0), self.px(3.0));
                    let cy = h / 2.0;
                    s.round_rect(
                        0.0,
                        cy - bh / 2.0,
                        bw,
                        cy + bh / 2.0,
                        bw / 2.0,
                        c.accent,
                        None,
                    );
                }
            }
            if focused {
                s.ring(0.0, pad, w, h - pad, radius, c.text, 2.0 * lw);
            }
            let fg = if selected && c.hc {
                c.selection_text
            } else {
                c.text
            };
            let mut x = self.scale(14);
            if self.has_icons {
                if let Some(glyph) = NAV_ICONS.get(item.itemID as usize) {
                    s.text(
                        self.icon_font,
                        glyph,
                        RECT {
                            left: x,
                            top: 0,
                            right: x + self.scale(18),
                            bottom: s.height(),
                        },
                        fg,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }
                x += self.scale(30);
            }
            s.text(
                self.font,
                &label,
                RECT {
                    left: x,
                    top: 0,
                    right: s.width() - self.scale(8),
                    bottom: s.height(),
                },
                fg,
                flags,
            );
            return;
        }
        let inset = self.px(4.0);
        let radius = self.px(4.0);
        if selected {
            s.round_rect(
                inset,
                self.px(2.0),
                w - inset,
                h - self.px(2.0),
                radius,
                c.selection,
                None,
            );
        }
        if focused && item.CtlType == ODT_LISTBOX {
            s.ring(
                inset,
                self.px(2.0),
                w - inset,
                h - self.px(2.0),
                radius,
                c.text,
                lw,
            );
        }
        let fg = if disabled {
            c.muted
        } else if selected {
            c.selection_text
        } else {
            c.text
        };
        s.text(
            self.font,
            &label,
            RECT {
                left: self.scale(12),
                top: 0,
                right: s.width() - self.scale(10),
                bottom: s.height(),
            },
            fg,
            flags,
        );
    }
    /// The closed face of a choice, painted like a text box with a chevron.
    unsafe fn paint_combo(&self, hwnd: HWND, dc: HDC) {
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_err() || rc.right <= 0 || rc.bottom <= 0 {
            return;
        }
        let c = Colors::new(&self.theme);
        let bg = self.background_of(hwnd);
        let Some(mut s) = Surface::new(rc.right, rc.bottom, bg) else {
            return;
        };
        let enabled = IsWindowEnabled(hwnd).as_bool();
        let open = SendMessageW(hwnd, CB_GETDROPPEDSTATE, WPARAM(0), LPARAM(0)).0 != 0;
        self.paint_field_box(&mut s, &c, GetFocus() == hwnd || open, enabled);
        let fg = if enabled { c.text } else { c.muted };
        s.text(
            self.font,
            &text(hwnd),
            RECT {
                left: self.scale(11),
                top: 0,
                right: rc.right - self.scale(34),
                bottom: rc.bottom,
            },
            fg,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let arrow = RECT {
            left: rc.right - self.scale(34),
            top: 0,
            right: rc.right - self.scale(8),
            bottom: rc.bottom,
        };
        let (font, glyph) = if self.has_icons {
            (self.glyph_font, CHEVRON_DOWN)
        } else {
            (self.font, "\u{25BE}")
        };
        s.text(
            font,
            glyph,
            arrow,
            if enabled {
                c.muted
            } else {
                blend(c.muted, bg, 0.4)
            },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        s.blit(dc, 0, 0);
    }
    /// The divider above the footer, drawn on the window's own background.
    unsafe fn paint_footer_line(&self, dc: HDC) {
        let mut r = RECT::default();
        if GetClientRect(self.hwnd, &mut r).is_err() {
            return;
        }
        let c = Colors::new(&self.theme);
        let color = if c.hc {
            c.strong
        } else {
            blend(c.canvas, c.text, if c.dark { 0.13 } else { 0.12 })
        };
        let y = r.bottom - self.scale(FOOTER_H);
        let line = RECT {
            left: self.scale(CONTENT_X),
            top: y,
            right: r.right - self.scale(RIGHT),
            bottom: y + self.line_width() as i32,
        };
        let brush = Brush::new(cref(color));
        FillRect(dc, &line, brush.0);
    }
    /// A resize that changes what the page shows (the guide's columns, or whether
    /// notes fit beside headings) needs the page built again.
    fn guide_needs_rebuild(&self) -> bool {
        if self.wide != self.is_wide() && matches!(self.page, 0 | 2) {
            return true;
        }
        if self.guide_sections.is_empty() {
            return false;
        }
        let home = self.controls.contains_key(&GUIDE_HOME);
        self.guide_columns(&self.guide_sections, home) != self.guide_cols
    }
    unsafe fn layout(&mut self) -> Result<()> {
        let mut r = RECT::default();
        GetClientRect(self.hwnd, &mut r)?;
        let (w, h) = (r.right, r.bottom);
        let x = self.scale(CONTENT_X);
        let right = self.scale(RIGHT);
        let content_w = (w - x - right).max(1);
        MoveWindow(
            self.brand,
            self.scale(24),
            self.scale(22),
            self.scale(170),
            self.scale(30),
            false,
        )?;
        MoveWindow(
            self.byline,
            self.scale(24),
            self.scale(52),
            self.scale(170),
            self.scale(20),
            false,
        )?;
        MoveWindow(
            self.nav,
            self.scale(12),
            self.scale(92),
            self.scale(196),
            (h - self.scale(108)).max(self.scale(100)),
            false,
        )?;
        let refresh_w = self.scale(104);
        let header_w = if matches!(self.page, 0 | 4 | 5) {
            content_w - refresh_w - self.scale(12)
        } else {
            content_w
        };
        MoveWindow(
            self.title,
            x,
            self.scale(22),
            header_w.max(1),
            self.scale(42),
            false,
        )?;
        MoveWindow(
            self.subtitle,
            x,
            self.scale(66),
            header_w.max(1),
            self.scale(22),
            false,
        )?;
        MoveWindow(
            self.refresh_button,
            w - right - refresh_w,
            self.scale(30),
            refresh_w,
            self.scale(32),
            false,
        )?;
        let panel_top = self.scale(PANEL_Y);
        let footer_top = h - self.scale(FOOTER_H);
        // The panel window adds the scroll bar's gutter in the right margin;
        // controls are laid out in `inner` either way (see `panel_width_px`).
        let inner = self.panel_width_px();
        MoveWindow(
            self.panel,
            x,
            panel_top,
            (inner + self.scrollbar_px()).min((w - x).max(inner)),
            (footer_top - panel_top - self.scale(8)).max(self.scale(90)),
            false,
        )?;
        let (save_w, revert_w) = (self.scale(136), self.scale(100));
        let button_y = footer_top + self.scale(16);
        MoveWindow(
            self.save_button,
            w - right - save_w,
            button_y,
            save_w,
            self.scale(32),
            false,
        )?;
        MoveWindow(
            self.revert_button,
            w - right - save_w - self.scale(8) - revert_w,
            button_y,
            revert_w,
            self.scale(32),
            false,
        )?;
        MoveWindow(
            self.status_label,
            x,
            button_y + self.scale(6),
            (content_w - save_w - revert_w - self.scale(24)).max(1),
            self.scale(20),
            false,
        )?;
        let mut panel = RECT::default();
        GetClientRect(self.panel, &mut panel)?;
        self.scroll = self
            .scroll
            .clamp(0, (self.scale(self.content_height) - panel.bottom).max(0));
        SetScrollInfo(
            self.panel,
            SB_VERT,
            &SCROLLINFO {
                cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nMin: 0,
                nMax: self.scale(self.content_height).max(1) - 1,
                nPage: panel.bottom.max(1) as u32,
                nPos: self.scroll,
                ..Default::default()
            },
            false,
        );
        // Showing or hiding the scroll bar changes the panel's client width, but
        // not the width the controls use: the bar has its own gutter.
        GetClientRect(self.panel, &mut panel)?;
        let inner = inner.min(panel.right.max(1));
        for c in &self.children {
            let width = if c.width < 0 {
                (inner - self.scale(c.x + c.width.abs())).max(1)
            } else if c.right {
                self.scale(c.width).min((inner - self.scale(c.x)).max(1))
            } else {
                self.scale(c.width)
                    .min((inner - self.scale(c.x + 8)).max(1))
            };
            let left = if c.right {
                (inner - self.scale(c.x) - width).max(0)
            } else {
                self.scale(c.x)
            };
            MoveWindow(
                c.hwnd,
                left,
                self.scale(c.y) - self.scroll,
                width,
                self.scale(if c.combo { 260 } else { c.height }),
                false,
            )?;
        }
        let _ = RedrawWindow(
            self.hwnd,
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
        );
        self.update_status();
        Ok(())
    }
    unsafe fn queue(&mut self, work: Work) {
        if self.busy {
            return;
        }
        if let Some(worker) = &self.worker {
            if worker.tx.send(work).is_ok() {
                self.busy = true;
                self.status = "Contacting Wiri… Your drafts are kept.".into();
                self.update_status();
            }
        }
    }
    unsafe fn reveal_focus(&mut self) -> Result<()> {
        self.reveal_control(GetFocus())
    }
    /// Scroll so a focused control is visible; lays out again only on a change.
    unsafe fn reveal_control(&mut self, focus: HWND) -> Result<()> {
        if let Some(c) = self.children.iter().find(|c| c.hwnd == focus) {
            let mut r = RECT::default();
            GetClientRect(self.panel, &mut r)?;
            let top = self.scale(c.y - 8);
            let bottom = self.scale(c.y + c.height + 8);
            let before = self.scroll;
            if top < self.scroll {
                self.scroll = top.max(0);
            } else if bottom > self.scroll + r.bottom {
                self.scroll = bottom - r.bottom;
            }
            if self.scroll != before {
                self.layout()?;
            }
        }
        Ok(())
    }
    unsafe fn save(&mut self) -> Result<()> {
        self.capture();
        ensure!(
            !self.unstaged_forms(),
            "Add the unfinished shortcut or rule first, or choose Revert to discard drafts. Your other edits are kept."
        );
        let mut fragment = fields::changed_fragment(&self.baseline, &self.draft)?;
        if !self.shortcuts.is_empty() {
            let mut config = self.document.as_ref().context("No config")?.config.clone();
            config.input.mod_key = self
                .draft
                .get("mod_key")
                .cloned()
                .unwrap_or(config.input.mod_key);
            fragment.push_str("binds {\n");
            for (chord, (action, replace)) in &self.shortcuts {
                fields::shortcut_fragment(chord, action, &config, *replace)?;
                fragment.push_str(&format!("{} {{ {action}; }}\n", fields::quoted(chord)));
            }
            fragment.push_str("}\n");
        }
        for rule in &self.new_rules {
            fragment.push_str(rule);
        }
        let updates = self
            .rule_edits
            .iter()
            .map(|(i, s)| (*i, s.clone()))
            .collect::<Vec<_>>();
        let startup_changed = self.startup != self.saved_startup;
        ensure!(
            !self.offline || !startup_changed,
            "Startup changes are disabled in an isolated UI test."
        );
        let d = self
            .document
            .as_mut()
            .context("Fix the configuration errors first.")?;
        d.save_changes(&fragment, &updates)?;
        self.baseline = fields::initial_values(&d.config);
        self.draft = self.baseline.clone();
        self.shortcuts.clear();
        self.rule_edits.clear();
        self.new_rules.clear();
        self.selected_rule = None;
        self.reset_forms();
        if startup_changed {
            if let Err(e) = controller::set_startup(&self.path, self.startup) {
                self.status = format!("Configuration saved on disk. Startup was not changed and the running manager was not reloaded: {e:#}");
                self.build_page()?;
                return Ok(());
            }
            self.saved_startup = self.startup;
        }
        self.status = "Saved. Wiri will use these settings the next time it starts.".into();
        if self.snapshot.compatible && !self.busy {
            if let Some(id) = &self.snapshot.identity {
                self.queue(Work::Reload(id.pid));
            }
        }
        let scroll = self.scroll;
        self.build_page()?;
        self.scroll = scroll;
        self.layout()
    }
    unsafe fn revert(&mut self) -> Result<()> {
        self.reload_document()?;
        self.status = "Reloaded the saved configuration. Unsaved changes were discarded.".into();
        self.build_page()
    }
    /// Pick up the config files when Settings comes back to the front and they changed
    /// outside it (an editor, another tool), so every page shows the current config.
    /// Unsaved changes are never thrown away: then the status says how to load it.
    unsafe fn refresh_from_disk(&mut self) -> Result<()> {
        let changed = self.document.as_ref().is_none_or(|d| d.changed_on_disk());
        if !changed || self.busy {
            return Ok(());
        }
        if self.dirty() {
            self.status = "The config file changed outside Settings. Revert loads it; until then your unsaved changes are kept.".into();
            self.update_status();
            return Ok(());
        }
        let had_document = self.document.is_some();
        if let Err(error) = self.reload_document() {
            if had_document {
                self.status = format!(
                    "The config file changed outside Settings and no longer loads: {error:#}"
                );
                self.update_status();
            }
            return Ok(());
        }
        self.status = "Updated from the config file.".into();
        let scroll = self.scroll;
        self.build_page()?;
        self.scroll = scroll;
        self.layout()
    }
    /// Load the config files again and drop every draft.
    unsafe fn reload_document(&mut self) -> Result<()> {
        let d = SettingsDocument::load(&self.path)?;
        self.baseline = fields::initial_values(&d.config);
        self.draft = self.baseline.clone();
        self.document = Some(d);
        self.load_error.clear();
        self.shortcuts.clear();
        self.rule_edits.clear();
        self.new_rules.clear();
        self.selected_rule = None;
        self.reset_forms();
        if !self.offline {
            match controller::startup_enabled(&self.path) {
                Ok(value) => {
                    self.saved_startup = value;
                    self.startup_error.clear();
                }
                Err(error) => self.startup_error = format!("{error:#}"),
            }
        }
        self.startup = self.saved_startup;
        Ok(())
    }
    unsafe fn command(&mut self, id: usize, n: u16) -> Result<()> {
        if self.rebuilding {
            return Ok(());
        }
        if id == NAV && n == LBN_SELCHANGE as u16 {
            self.capture();
            let page = SendMessageW(self.nav, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
            if (0..6).contains(&page) {
                self.page = page as usize;
                self.build_page()?;
            }
        } else if id == RULE_LIST && n == LBN_SELCHANGE as u16 {
            self.capture();
            let rules = self.document.as_ref().context("No config")?.root_rules()?;
            if self.editing_rule.is_some() && self.unstaged_rule() {
                if let Some(index) = self
                    .selected_rule
                    .and_then(|selected| rules.iter().position(|rule| rule.ordinal == selected))
                {
                    SendMessageW(
                        self.controls[&RULE_LIST],
                        LB_SETCURSEL,
                        WPARAM(index),
                        LPARAM(0),
                    );
                }
                anyhow::bail!("Choose Update rule, or Revert, before selecting another rule.");
            }
            let i = SendMessageW(
                self.controls[&RULE_LIST],
                LB_GETCURSEL,
                WPARAM(0),
                LPARAM(0),
            )
            .0;
            if let Some(rule) = rules.get(i.max(0) as usize) {
                self.selected_rule = Some(rule.ordinal);
                set_text(
                    self.controls[&RULE_EDIT],
                    &crlf(self.rule_edits.get(&rule.ordinal).unwrap_or(&rule.raw)),
                );
                if self.editing_rule.is_some() {
                    self.begin_common_edit()?;
                }
            }
        } else if n == BN_CLICKED as u16 && self.switches.contains_key(&id) {
            let on = !self.switches[&id];
            self.switches.insert(id, on);
            if let Some(hwnd) = self.controls.get(&id).copied() {
                let name = text(hwnd)
                    .rsplit_once(": ")
                    .map(|(name, _)| name.to_string())
                    .unwrap_or_default();
                set_text(hwnd, &switch_text(&name, on));
                let _ = InvalidateRect(hwnd, None, false);
            }
            self.capture();
            if self.has_dependents(id) {
                // The settings that need this switch appear or go with it.  Posted:
                // the switch is still inside its own click notification.
                let _ = PostMessageW(self.hwnd, REBUILD, WPARAM(0), LPARAM(0));
            }
        } else if n == BN_CLICKED as u16 {
            match id {
                ALL_SHORTCUTS => {
                    self.capture();
                    self.page = 2;
                    SendMessageW(self.nav, LB_SETCURSEL, WPARAM(self.page), LPARAM(0));
                    self.build_page()?;
                    // The guide follows the input settings; reveal it without
                    // changing any draft values.
                    self.scroll = self.scale(self.guide_y);
                    self.layout()?;
                }
                REPLACE_LABEL => {
                    if let Some(hwnd) = self.controls.get(&REPLACE).copied() {
                        set_checked(hwnd, !checked(hwnd));
                    }
                    self.capture();
                }
                SAVE => self.save()?,
                REVERT => self.revert()?,
                REFRESH => self.queue(Work::Refresh),
                START => self.queue(Work::Start),
                STOP => {
                    if let Some(id) = &self.snapshot.identity {
                        self.queue(Work::Stop(id.pid));
                    }
                }
                OPEN_CONFIG => self.open(&self.path.to_string_lossy())?,
                OPEN_FOLDER => self.open(
                    &self
                        .path
                        .parent()
                        .context("No config folder")?
                        .to_string_lossy(),
                )?,
                OPEN_LOG => {
                    self.open(
                        &std::env::var_os("LOCALAPPDATA")
                            .map(PathBuf::from)
                            .context("Local AppData is unavailable")?
                            .join("wiri")
                            .to_string_lossy(),
                    )?;
                }
                RELEASES => self.open("https://github.com/jolionlands/wiri/releases")?,
                STAGE => {
                    self.capture();
                    let mut config = self.document.as_ref().context("No config")?.config.clone();
                    config.input.mod_key = self
                        .draft
                        .get("mod_key")
                        .cloned()
                        .unwrap_or(config.input.mod_key);
                    fields::shortcut_fragment(&self.chord, &self.action, &config, self.replace)?;
                    let prefix = crate::input::mod_key_flags(&config.input.mod_key)
                        .unwrap_or(crate::input::DEFAULT_MOD_KEY);
                    let identity =
                        crate::input::keynames::ChordIdentity::parse(self.chord.trim(), prefix)
                            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    let previous = self
                        .shortcuts
                        .keys()
                        .find(|chord| {
                            crate::input::keynames::ChordIdentity::parse(chord, prefix).ok()
                                == Some(identity)
                        })
                        .cloned();
                    ensure!(
                        self.replace || previous.is_none(),
                        "These keys already have an unsaved change. Tick Replace to change it again."
                    );
                    if let Some(key) = previous {
                        self.shortcuts.remove(&key);
                    }
                    self.shortcuts.insert(
                        self.chord.trim().into(),
                        (self.action.clone(), self.replace),
                    );
                    self.chord.clear();
                    self.action = fields::COMMON_ACTIONS[0].into();
                    self.replace = false;
                    self.status =
                        "Shortcut added. Save changes applies it with your other edits.".into();
                    let scroll = self.scroll;
                    self.build_page()?;
                    self.scroll = scroll;
                    self.layout()?;
                }
                ADD_RULE => {
                    self.capture();
                    self.validate_workspace()?;
                    if let Some(index) = self.editing_rule {
                        let raw = self.rule_text(index)?;
                        let properties = fields::rule_properties(
                            self.floating,
                            &self.workspace,
                            &self.rule_width,
                        )?;
                        self.rule_edits.insert(
                            index,
                            super::document::update_rule_properties(&raw, &properties)?,
                        );
                        self.rule_form_baseline = self.rule_form();
                    } else {
                        self.new_rules.push(fields::application_rule_with_defaults(
                            &self.app_id,
                            self.floating,
                            &self.workspace,
                            &self.rule_width,
                        )?);
                        self.reset_rule_form();
                    }
                    self.status =
                        "Rule added. Save changes applies it with your other edits.".into();
                    let scroll = self.scroll;
                    self.build_page()?;
                    self.scroll = scroll;
                    self.layout()?;
                }
                EDIT_COMMON => self.begin_common_edit()?,
                NEW_RULE => {
                    self.capture();
                    ensure!(
                        !self.unstaged_rule(),
                        "Choose Update rule, or Revert, before starting a new rule."
                    );
                    self.reset_rule_form();
                    self.build_page()?;
                    self.scroll = self.scale(self.form_y);
                    self.layout()?;
                }
                PREVIEW_RULE => {
                    self.capture();
                    ensure!(
                        self.snapshot.compatible,
                        "Start the matching Wiri manager and refresh to preview observed windows."
                    );
                    ensure!(
                        !self.app_id.trim().is_empty(),
                        "Enter an executable name first."
                    );
                    self.status = observed_matches(&self.snapshot.windows, &self.app_id);
                }
                _ => self.capture(),
            }
        } else if n == EN_SETFOCUS as u16 || n == EN_KILLFOCUS as u16 {
            if let Some(frame) = self.controls.get(&(FRAME_BASE + id)) {
                let _ = InvalidateRect(*frame, None, false);
            }
        } else if n == EN_CHANGE as u16 || n == CBN_SELCHANGE as u16 || n == CBN_CLOSEUP as u16 {
            self.capture();
            if let Some(swatch) = self.controls.get(&(SWATCH_BASE + id)) {
                let _ = InvalidateRect(*swatch, None, false);
            }
            // The shortcut lists follow a newly picked Mod key at once (once its list
            // has closed: the rebuild replaces the control).  Posted, because the
            // control is still inside its own notification.
            let open = self.controls.get(&id).is_some_and(|control| {
                SendMessageW(*control, CB_GETDROPPEDSTATE, WPARAM(0), LPARAM(0)).0 != 0
            });
            if !open && self.shortcuts_stale() {
                let _ = PostMessageW(self.hwnd, REBUILD, WPARAM(0), LPARAM(0));
            }
        }
        self.update_status();
        Ok(())
    }
    unsafe fn open(&self, target: &str) -> Result<()> {
        ensure!(
            !self.offline,
            "External applications are disabled in a UI test."
        );
        ensure!(
            (ShellExecuteW(
                self.hwnd,
                w!("open"),
                PCWSTR(wide(target).as_ptr()),
                None,
                None,
                SW_SHOWNORMAL
            )
            .0 as isize)
                > 32,
            "Windows could not open {target}."
        );
        Ok(())
    }
}

fn observed_matches(value: &serde_json::Value, app: &str) -> String {
    let names = value
        .get("windows")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter(|v| {
            v.get("app_id")
                .or_else(|| v.get("process_name"))
                .and_then(|v| v.as_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(app.trim()))
        })
        .map(|v| {
            v.get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled window")
        })
        .collect::<Vec<_>>();
    if names.is_empty() {
        format!("No observed matches for {app} in the latest snapshot.")
    } else {
        format!("Matches: {}", names.join(", "))
    }
}

// A standard combo keeps its native dropdown, keyboard handling and UIA
// identity; only its closed face is painted here, like a text box.
unsafe extern "system" fn combo_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    root: usize,
) -> LRESULT {
    match msg {
        WM_NCDESTROY => {
            let _ = RemoveWindowSubclass(hwnd, Some(combo_proc), id);
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT | WM_PRINTCLIENT => {
            let ptr = GetWindowLongPtrW(HWND(root as _), GWLP_USERDATA) as *const RefCell<App>;
            if !ptr.is_null() {
                if let Ok(app) = (*ptr).try_borrow() {
                    if msg == WM_PAINT {
                        let mut ps = PAINTSTRUCT::default();
                        let dc = BeginPaint(hwnd, &mut ps);
                        if !dc.is_invalid() {
                            app.paint_combo(hwnd, dc);
                        }
                        let _ = EndPaint(hwnd, &ps);
                    } else {
                        app.paint_combo(hwnd, HDC(wp.0 as _));
                    }
                    return LRESULT(0);
                }
            }
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE | CB_SETCURSEL | WM_SETTEXT => {
            let result = DefSubclassProc(hwnd, msg, wp, lp);
            let _ = InvalidateRect(hwnd, None, false);
            result
        }
        _ => DefSubclassProc(hwnd, msg, wp, lp),
    }
}
unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if matches!(
        msg,
        WM_COMMAND
            | WM_VSCROLL
            | WM_MOUSEWHEEL
            | WM_CTLCOLORSTATIC
            | WM_CTLCOLOREDIT
            | WM_CTLCOLORLISTBOX
            | WM_CTLCOLORBTN
            | WM_DRAWITEM
            | WM_ERASEBKGND
    ) {
        if let Ok(parent) = GetParent(hwnd) {
            return SendMessageW(parent, msg, wp, lp);
        }
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}
unsafe fn close_with_prompt(
    hwnd: HWND,
    state: &RefCell<App>,
    prompt: impl FnOnce(&str) -> MESSAGEBOX_RESULT,
) -> Result<()> {
    let (dirty, unfinished) = {
        let mut app = state
            .try_borrow_mut()
            .context("Settings is handling another message")?;
        app.capture();
        (app.dirty(), app.unstaged_forms())
    };
    // MessageBox runs a nested message loop. No state borrow may span it:
    // the IPC worker can finish and notify this window while it is open.
    let answer = if dirty {
        prompt(if unfinished {
            "Save your changes before closing?\n\nUnfinished shortcut or rule forms are saved only after you add them. Choose Cancel to add them, or No to discard all changes."
        } else {
            "Save your changes before closing?"
        })
    } else {
        IDNO
    };
    if answer == IDYES {
        let mut app = state
            .try_borrow_mut()
            .context("Settings is handling another message")?;
        app.save()?;
        if app.dirty() {
            return Ok(());
        }
    }
    // DestroyWindow synchronously sends WM_DESTROY; release state first.
    if answer != IDCANCEL {
        DestroyWindow(hwnd)?;
    }
    Ok(())
}
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Destruction needs no App state, including cleanup after state detachment.
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if msg == WM_CLOSE {
        if let Err(error) = close_with_prompt(hwnd, &*ptr, |question| {
            MessageBoxW(
                hwnd,
                PCWSTR(wide(question).as_ptr()),
                w!("Wiri Settings"),
                MB_YESNOCANCEL | MB_ICONQUESTION,
            )
        }) {
            if let Ok(mut app) = (*ptr).try_borrow_mut() {
                app.status = format!("{error:#}");
                app.update_status();
            }
        }
        return LRESULT(0);
    }
    // Child controls send synchronous notifications while they are built. A
    // guarded borrow prevents mutable aliasing when Windows re-enters this code.
    let Ok(mut app) = (*ptr).try_borrow_mut() else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    let result: Result<()> = match msg {
        WM_ERASEBKGND => {
            let dc = HDC(wp.0 as _);
            // The panel forwards its own erase here; fill whichever window owns the DC.
            let target = WindowFromDC(dc);
            let owner = if target.0.is_null() { hwnd } else { target };
            let mut rect = RECT::default();
            let _ = GetClientRect(owner, &mut rect);
            if let Some(paint) = &app.paint {
                FillRect(dc, &rect, paint.canvas.0);
            }
            if owner == hwnd {
                app.paint_footer_line(dc);
            }
            return LRESULT(1);
        }
        WM_DRAWITEM => {
            app.draw_item(&*(lp.0 as *const DRAWITEMSTRUCT));
            return LRESULT(1);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN => {
            let dc = HDC(wp.0 as _);
            let child = HWND(lp.0 as _);
            let c = Colors::new(&app.theme);
            let background = app.background_of(child);
            SetBkMode(dc, OPAQUE);
            SetBkColor(dc, cref(background));
            let small = SendMessageW(child, WM_GETFONT, WPARAM(0), LPARAM(0)).0
                == app.small_font.0 as isize;
            let quiet = small || child == app.subtitle || !IsWindowEnabled(child).as_bool();
            SetTextColor(dc, cref(if quiet { c.muted } else { c.text }));
            if let Some(paint) = &app.paint {
                return LRESULT(app.brush_for(paint, background));
            }
            return LRESULT(0);
        }
        WM_THEMECHANGED | WM_SETTINGCHANGE | WM_DWMCOLORIZATIONCOLORCHANGED => app.refresh_theme(),
        WM_SYSCOLORCHANGE => app.refresh_theme().map(|()| {
            for control in [
                app.nav,
                app.save_button,
                app.revert_button,
                app.refresh_button,
            ]
            .into_iter()
            .chain(app.children.iter().map(|c| c.hwnd))
            {
                SendMessageW(control, WM_SYSCOLORCHANGE, WPARAM(0), LPARAM(0));
            }
        }),
        WM_COMMAND => app.command(wp.0 & 0xffff, ((wp.0 >> 16) & 0xffff) as u16),
        WM_SIZE => {
            let result = app.layout();
            if app.guide_needs_rebuild() || app.wrapping_changed() {
                let _ = PostMessageW(hwnd, REBUILD, WPARAM(0), LPARAM(0));
            }
            result
        }
        REBUILD => {
            app.capture();
            let scroll = app.scroll;
            // Keyboard focus stays on the same control across the rebuild.
            let focus = GetFocus();
            let focused = app
                .children
                .iter()
                .any(|c| c.hwnd == focus)
                .then(|| GetDlgCtrlID(focus).max(0) as usize)
                .filter(|id| *id != 0);
            app.build_page()
                .and_then(|()| {
                    app.scroll = scroll;
                    app.layout()
                })
                .map(|()| {
                    if let Some(control) = focused.and_then(|id| app.controls.get(&id)) {
                        let _ = SetFocus(*control);
                    }
                })
        }
        // The manager asks an open Settings to show a page (the shortcut guide's
        // "Open Wiri Settings", the `open-settings` action); draft values are kept.
        super::launch::SHOW_PAGE => {
            let page = wp.0;
            if page < PAGES.len() && page != app.page {
                app.capture();
                app.page = page;
                SendMessageW(app.nav, LB_SETCURSEL, WPARAM(page), LPARAM(0));
                app.build_page()
            } else {
                Ok(())
            }
        }
        WM_VSCROLL => {
            let mut info = SCROLLINFO {
                cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                fMask: SIF_ALL,
                ..Default::default()
            };
            let _ = GetScrollInfo(app.panel, SB_VERT, &mut info);
            let delta = match (wp.0 & 0xffff) as u32 {
                0 => -app.scale(35),
                1 => app.scale(35),
                2 => -(info.nPage as i32 - app.scale(35)),
                3 => info.nPage as i32 - app.scale(35),
                4 | 5 => info.nTrackPos - app.scroll,
                6 => -app.scroll,
                7 => info.nMax - app.scroll,
                _ => 0,
            };
            app.scroll += delta;
            app.layout()
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) as u16 as i16) as i32;
            app.scroll -= delta * app.scale(90) / 120;
            app.layout()
        }
        WORKER_REPLY => {
            let replies = app
                .worker
                .as_ref()
                .map(|w| w.rx.try_iter().collect::<Vec<_>>())
                .unwrap_or_default();
            for reply in replies {
                app.snapshot = reply.snapshot;
                app.status = if reply.status.is_empty() {
                    app.snapshot.message.clone()
                } else {
                    reply.status
                };
                app.busy = false;
            }
            app.capture();
            let scroll = app.scroll;
            app.build_page().and_then(|()| {
                app.scroll = scroll;
                app.layout()
            })
        }
        WM_DPICHANGED if !app.forced_dpi => {
            app.capture();
            app.dpi = (wp.0 & 0xffff) as u32;
            let old = app.make_fonts();
            for child in [
                app.nav,
                app.subtitle,
                app.save_button,
                app.revert_button,
                app.refresh_button,
            ] {
                SendMessageW(child, WM_SETFONT, WPARAM(app.font.0 as usize), LPARAM(1));
            }
            SendMessageW(
                app.title,
                WM_SETFONT,
                WPARAM(app.heading_font.0 as usize),
                LPARAM(1),
            );
            SendMessageW(
                app.brand,
                WM_SETFONT,
                WPARAM(app.title_font.0 as usize),
                LPARAM(1),
            );
            for child in [app.status_label, app.byline] {
                SendMessageW(
                    child,
                    WM_SETFONT,
                    WPARAM(app.small_font.0 as usize),
                    LPARAM(1),
                );
            }
            SendMessageW(
                app.nav,
                LB_SETITEMHEIGHT,
                WPARAM(0),
                LPARAM(app.scale(36) as isize),
            );
            let r = *(lp.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let result = app.build_page();
            for font in old {
                let _ = DeleteObject(font);
            }
            result
        }
        // Back to the front from another application: show the config as it is now.
        WM_ACTIVATEAPP if wp.0 != 0 => app.refresh_from_disk(),
        WM_GETMINMAXINFO => {
            let m = &mut *(lp.0 as *mut MINMAXINFO);
            m.ptMinTrackSize.x = app.scale(720);
            m.ptMinTrackSize.y = app.scale(540);
            Ok(())
        }
        _ => {
            // Default processing can synchronously reenter this procedure
            // (SC_CLOSE -> WM_CLOSE, WINDOWPOSCHANGED -> WM_SIZE).
            drop(app);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
    };
    if let Err(e) = result {
        app.status = format!("{e:#}");
        app.update_status();
    }
    LRESULT(0)
}
struct Window {
    state: Box<RefCell<App>>,
}
impl Window {
    unsafe fn create(o: &Options, offline: bool) -> Result<Self> {
        let instance = GetModuleHandleW(None)?;
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        })
        .ok()?;
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: cursor,
            hIcon: app_icon(GetSystemMetrics(SM_CXICON)),
            hIconSm: app_icon(GetSystemMetrics(SM_CXSMICON)),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("WiriSettingsWindow"),
            ..Default::default()
        });
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(panel_proc),
            hInstance: instance.into(),
            hCursor: cursor,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("WiriSettingsPanel"),
            ..Default::default()
        });
        let state = Box::new(RefCell::new(App::new(o, offline)));
        let scale = o.dpi.max(96) as i32;
        let hwnd = CreateWindowExW(
            WS_EX_CONTROLPARENT,
            w!("WiriSettingsWindow"),
            w!("Wiri Settings"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            if offline { -30000 } else { CW_USEDEFAULT },
            if offline { -30000 } else { CW_USEDEFAULT },
            o.width * scale / 96,
            o.height * scale / 96,
            None,
            None,
            instance,
            None,
        )?;
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            (&*state as *const RefCell<App>) as isize,
        );
        state.borrow_mut().hwnd = hwnd;
        // Own cleanup before any initialization or sizing can fail, so no
        // live HWND can outlast the Box stored in GWLP_USERDATA.
        let window = Self { state };
        let result = window.state.borrow_mut().init();
        result?;
        if o.dpi == 0 {
            let dpi = window.state.borrow().dpi as i32;
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                o.width * dpi / 96,
                o.height * dpi / 96,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        if !offline {
            // Fit inside the work area of the monitor Windows chose, centered,
            // so the footer never starts under the taskbar on a small screen.
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let work = info.rcWork;
                let mut r = RECT::default();
                GetWindowRect(hwnd, &mut r)?;
                let margin = window.state.borrow().scale(24);
                let (work_w, work_h) = (work.right - work.left, work.bottom - work.top);
                let w = (r.right - r.left).min(work_w - 2 * margin);
                let h = (r.bottom - r.top).min(work_h - 2 * margin);
                SetWindowPos(
                    hwnd,
                    None,
                    work.left + (work_w - w) / 2,
                    work.top + (work_h - h) / 2,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
        }
        // The page was built before the window had its final size.  Rebuild it now
        // if the width changes what it shows (notes beside headings, guide columns,
        // wrapped words), so the first frame is already right.
        {
            let mut app = window.state.borrow_mut();
            if app.guide_needs_rebuild() || app.wrapping_changed() {
                app.build_page()?;
            }
        }
        let _ = ShowWindow(hwnd, if offline { SW_SHOWNOACTIVATE } else { SW_SHOW });
        let _ = UpdateWindow(hwnd);
        Ok(window)
    }
    fn hwnd(&self) -> HWND {
        self.state.borrow().hwnd
    }
    unsafe fn send(&self, id: usize, n: u16) {
        SendMessageW(
            self.hwnd(),
            WM_COMMAND,
            WPARAM(id | ((n as usize) << 16)),
            LPARAM(0),
        );
    }
    unsafe fn page(&self, index: usize) {
        let nav = self.state.borrow().nav;
        SendMessageW(nav, LB_SETCURSEL, WPARAM(index), LPARAM(0));
        self.send(NAV, LBN_SELCHANGE as u16);
    }
    unsafe fn set(&self, id: usize, value: &str) -> Result<()> {
        let hwnd = *self
            .state
            .borrow()
            .controls
            .get(&id)
            .context("Control is missing")?;
        set_text(hwnd, value);
        Ok(())
    }
    unsafe fn field(&self, key: &str, value: &str) -> Result<()> {
        self.set(
            FIELD_BASE
                + fields::FIELDS
                    .iter()
                    .position(|f| f.key == key)
                    .context("Field is missing")?,
            value,
        )
    }
    unsafe fn capture(&self, path: &Path) -> Result<()> {
        // Paint every child now: a rebuilt page's new controls have not
        // painted yet, and the composed frame would still show the old page.
        let _ = RedrawWindow(
            self.hwnd(),
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
        capture_owned_window(self.hwnd(), path)
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let hwnd = self.hwnd();
            let owned_state = (&*self.state as *const RefCell<App>) as isize;
            if IsWindow(hwnd).as_bool() && GetWindowLongPtrW(hwnd, GWLP_USERDATA) == owned_state {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
            }
            let mut app = self.state.borrow_mut();
            for font in app.fonts() {
                if !font.is_invalid() {
                    let _ = DeleteObject(font);
                }
            }
            if let Some(w) = app.worker.take() {
                drop(w.tx);
                drop(w.rx);
                let _ = w.thread.join();
            }
        }
    }
}
pub fn run(options: Options) -> Result<()> {
    unsafe {
        ensure!(
            (720..=3000).contains(&options.width) && (540..=2000).contains(&options.height),
            "Window size must be between 720×540 and 3000×2000."
        );
        ensure!(
            options.dpi == 0 || (96..=288).contains(&options.dpi),
            "Preview DPI must be 96–288."
        );
        let window = Window::create(&options, options.render.is_some())?;
        if let Some(path) = &options.render {
            return window.capture(path);
        }
        let mut msg = MSG::default();
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0).0;
            ensure!(result != -1, "Windows message dispatch failed.");
            if result == 0 {
                break;
            }
            if !IsDialogMessageW(window.hwnd(), &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if let Ok(mut app) = window.state.try_borrow_mut() {
                let _ = app.reveal_focus();
            }
        }
        Ok(())
    }
}
/// Real controls, an owned config and own-window captures. Never starts the WM.
pub fn self_test(out: &Path) -> Result<()> {
    unsafe {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir(out).context("Use a new directory for an isolated native UI test")?;
        let config = out.join("config.kdl");
        ensure!(!config.exists(), "Use a fresh self-test directory.");
        std::fs::write(&config,"// Keep this comment.\nlayout { gaps { inner 12; outer 8; }; }\ninclude \"extra.kdl\"\nworkspace \"Work\"\nbinds { Ctrl+Alt+H { focus-column-left; }; }\nwindow-rule { match app-id=\"old.exe\"; opacity 0.8; /* preserve advanced */ open-floating true; }\n")?;
        std::fs::write(
            out.join("extra.kdl"),
            "input { mod-key \"Meta\"; focus-delay-ms 75; }\n",
        )?;
        let options = Options {
            config: config.clone(),
            render: None,
            page: 0,
            dpi: 96,
            width: 1000,
            height: 760,
            appearance: Appearance::System,
        };
        let window = Window::create(&options, true)?;
        ensure!(
            window.state.borrow().controls.contains_key(&ALL_SHORTCUTS)
                && window.state.borrow().content_height <= 470,
            "Home is missing its See all shortcuts link or exceeds its normal viewport"
        );
        ensure!(
            !window
                .state
                .borrow()
                .children
                .iter()
                .any(|c| text(c.hwnd).contains(&config.display().to_string())),
            "Home exposes the full technical configuration path"
        );
        let busy_probe = Window::create(&options, true)?;
        let (commands, _received) = mpsc::channel();
        let (answers, replies) = mpsc::channel();
        {
            let mut app = busy_probe.state.borrow_mut();
            app.offline = false;
            app.snapshot.compatible = true;
            app.snapshot.stopped = false;
            app.worker = Some(Worker {
                tx: commands,
                rx: replies,
                thread: std::thread::spawn(|| {}),
            });
            app.build_page()?;
            app.queue(Work::Refresh);
        }
        ensure!(
            !IsWindowEnabled(busy_probe.state.borrow().controls[&STOP]).as_bool(),
            "Stop appears enabled while a pending refresh would silently ignore its click"
        );
        answers.send(Reply {
            status: String::new(),
            snapshot: RuntimeSnapshot {
                compatible: true,
                ..Default::default()
            },
        })?;
        SendMessageW(busy_probe.hwnd(), WORKER_REPLY, WPARAM(0), LPARAM(0));
        ensure!(
            IsWindowEnabled(busy_probe.state.borrow().controls[&STOP]).as_bool(),
            "Stop did not become available after the matching refresh completed"
        );
        drop(busy_probe);
        window.page(0);
        let button = window.state.borrow().controls[&ALL_SHORTCUTS];
        SendMessageW(button, BM_CLICK, WPARAM(0), LPARAM(0));
        ensure!(
            window.state.borrow().page == 2,
            "Home's See all shortcuts link did not navigate"
        );
        // A setting that needs a switch appears with it and goes with it, and its
        // configured value survives while it is hidden.
        let index_of = |key: &str| {
            fields::FIELDS
                .iter()
                .position(|f| f.key == key)
                .map(|index| FIELD_BASE + index)
        };
        let (follow, delay) = (
            index_of("focus_follows_mouse").context("No focus-follows-mouse field")?,
            index_of("focus_delay_ms").context("No focus delay field")?,
        );
        ensure!(
            !window.state.borrow().controls.contains_key(&delay),
            "The focus delay shows while focus follows mouse is off"
        );
        for on in [true, false] {
            let switch = window.state.borrow().controls[&follow];
            SendMessageW(switch, BM_CLICK, WPARAM(0), LPARAM(0));
            SendMessageW(window.hwnd(), REBUILD, WPARAM(0), LPARAM(0));
            let shown = window
                .state
                .borrow()
                .controls
                .get(&delay)
                .map(|hwnd| text(*hwnd));
            ensure!(
                shown == on.then(|| "75".to_string()),
                "The focus delay did not follow its switch (on={on}, shown={shown:?})"
            );
        }
        ensure!(
            !window.state.borrow().dirty(),
            "Turning a switch on and off again left unsaved changes"
        );
        // The shortcut lists follow a Mod key picked in the list at once, before Save,
        // and go back with it.
        let mod_field = index_of("mod_key").context("No Mod key field")?;
        let alt = match fields::FIELDS[mod_field - FIELD_BASE].kind {
            FieldKind::Choice(choices) => choices.iter().position(|v| *v == "alt"),
            _ => None,
        }
        .context("No Alt choice")?;
        let combo = window.state.borrow().controls[&mod_field];
        let original = SendMessageW(combo, CB_GETCURSEL, WPARAM(0), LPARAM(0))
            .0
            .max(0) as usize;
        for (index, line) in [(alt, "Mod is Alt"), (original, "Mod is Win")] {
            let combo = window.state.borrow().controls[&mod_field];
            SendMessageW(combo, CB_SETCURSEL, WPARAM(index), LPARAM(0));
            window.send(mod_field, CBN_SELCHANGE as u16);
            SendMessageW(window.hwnd(), REBUILD, WPARAM(0), LPARAM(0));
            let shown = window.state.borrow().mod_line();
            let legend = window
                .state
                .borrow()
                .controls
                .get(&MOD_LEGEND)
                .map(|hwnd| text(*hwnd));
            ensure!(
                shown == line && legend.as_deref() == Some(line),
                "The shortcut lists did not follow the picked Mod key: {shown:?} {legend:?}, wanted {line:?}"
            );
        }
        ensure!(
            !window.state.borrow().dirty(),
            "Picking the Mod key and picking it back left unsaved changes"
        );
        // A change made outside Settings shows when Settings comes back to the front...
        let outside = |mark: &str| -> Result<()> {
            let text = std::fs::read_to_string(&config)?;
            std::fs::write(&config, format!("{text}// {mark}\n"))?;
            Ok(())
        };
        let on_disk = |mark: &str| {
            window
                .state
                .borrow()
                .document
                .as_ref()
                .is_some_and(|d| d.text().contains(mark))
        };
        outside("Edited outside Settings.")?;
        SendMessageW(window.hwnd(), WM_ACTIVATEAPP, WPARAM(1), LPARAM(0));
        ensure!(
            on_disk("Edited outside Settings.") && !window.state.borrow().dirty(),
            "Settings did not pick up a config change made outside it"
        );
        // ...but never at the cost of unsaved changes; Revert then loads it.
        window.page(1);
        window.field("inner_gaps", "13")?;
        outside("Edited again.")?;
        SendMessageW(window.hwnd(), WM_ACTIVATEAPP, WPARAM(1), LPARAM(0));
        ensure!(
            !on_disk("Edited again.")
                && window.state.borrow().draft["inner_gaps"] == "13"
                && window
                    .state
                    .borrow()
                    .status
                    .contains("changed outside Settings"),
            "An outside change discarded unsaved changes or went unannounced"
        );
        window.send(REVERT, BN_CLICKED as u16);
        ensure!(
            on_disk("Edited again.") && !window.state.borrow().dirty(),
            "Revert did not load the config changed outside Settings"
        );
        window.page(2);
        window.page(1);
        window.field("inner_gaps", "27.5")?;
        for (appearance, name) in [(Appearance::Light, "light"), (Appearance::Dark, "dark")] {
            window.state.borrow_mut().appearance = appearance;
            SendMessageW(window.hwnd(), WM_SETTINGCHANGE, WPARAM(0), LPARAM(0));
            ensure!(
                window.state.borrow().theme == Theme::load(appearance)
                    && text(window.state.borrow().controls[&FIELD_BASE]) == "27.5"
                    && window.state.borrow().dirty(),
                "A live theme change lost an unsaved field"
            );
            for page in 0..6 {
                window.page(page);
                window.capture(&out.join(format!("{name}-page-{page}-96.bmp")))?;
            }
            window.page(1);
        }
        window.state.borrow_mut().appearance = Appearance::System;
        SendMessageW(window.hwnd(), WM_THEMECHANGED, WPARAM(0), LPARAM(0));
        window.page(2);
        let modifier_index = fields::FIELDS
            .iter()
            .position(|field| field.key == "mod_key")
            .context("No modifier control")?;
        ensure!(
            text(window.state.borrow().controls[&(FIELD_BASE + modifier_index)]) == "meta",
            "A valid configured modifier alias was lost from the choice control"
        );
        window.page(1);
        ensure!(
            text(window.state.borrow().controls[&FIELD_BASE]) == "27.5",
            "Page navigation lost a draft"
        );
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            crate::config::decode::decode_file(&config)
                .config
                .layout
                .inner_gaps
                == 27.5,
            "Save did not apply control value: {}",
            window.state.borrow().status
        );
        ensure!(
            std::fs::read_to_string(&config)?.starts_with("// Keep this comment."),
            "Save removed a comment"
        );
        let saved = std::fs::read(&config)?;
        window.field("inner_gaps", "not a number")?;
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            std::fs::read(&config)? == saved
                && text(window.state.borrow().controls[&FIELD_BASE]) == "not a number",
            "Invalid Save changed bytes or lost the draft"
        );
        window.send(REVERT, BN_CLICKED as u16);
        ensure!(
            text(window.state.borrow().controls[&FIELD_BASE]) == "27.5",
            "Revert did not reload saved values"
        );
        window.field("inner_gaps", "31")?;
        std::fs::write(
            out.join("extra.kdl"),
            "input { mod-key \"Meta\"; focus-delay-ms 99; }\n",
        )?;
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            std::fs::read(&config)? == saved
                && text(window.state.borrow().controls[&FIELD_BASE]) == "31",
            "Include conflict changed bytes or lost the draft"
        );
        window.send(REVERT, BN_CLICKED as u16);
        window.page(2);
        window.set(CHORD, "Ctrl+Alt+H")?;
        let before_shortcut_form = std::fs::read(&config)?;
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            window.state.borrow().dirty() && std::fs::read(&config)? == before_shortcut_form,
            "An unstaged shortcut was silently discarded by Save"
        );
        window.send(STAGE, BN_CLICKED as u16);
        ensure!(
            window.state.borrow().shortcuts.is_empty(),
            "Shortcut collision needs explicit replacement"
        );
        let replace = window.state.borrow().controls[&REPLACE];
        set_checked(replace, true);
        window.send(STAGE, BN_CLICKED as u16);
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            !window.state.borrow().dirty(),
            "Shortcut Save failed: {}",
            window.state.borrow().status
        );
        window.page(3);
        window.set(APP_ID, "notepad.exe")?;
        window.set(WORKSPACE, "Work")?;
        window.send(ADD_RULE, BN_CLICKED as u16);
        window.send(SAVE, BN_CLICKED as u16);
        let decoded = crate::config::decode::decode_file(&config);
        ensure!(
            !decoded.has_errors() && decoded.config.window_rules.len() == 2,
            "App rule Save failed: {}",
            window.state.borrow().status
        );
        window.send(EDIT_COMMON, BN_CLICKED as u16);
        ensure!(
            window.state.borrow().editing_rule.is_some(),
            "Friendly rule editor did not load the selection"
        );
        window.capture(&out.join("applications-common-96.bmp"))?;
        window.set(RULE_WIDTH, "840")?;
        let before_unstaged = std::fs::read(&config)?;
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            std::fs::read(&config)? == before_unstaged && window.state.borrow().dirty(),
            "Save silently ignored an unstaged common-rule draft"
        );
        let selected_before = window.state.borrow().selected_rule;
        let rule_list = window.state.borrow().controls[&RULE_LIST];
        SendMessageW(rule_list, LB_SETCURSEL, WPARAM(1), LPARAM(0));
        window.send(RULE_LIST, LBN_SELCHANGE as u16);
        ensure!(
            window.state.borrow().selected_rule == selected_before,
            "Selecting another rule silently changed the common-editor target"
        );
        window.send(ADD_RULE, BN_CLICKED as u16);
        let rule_list = window.state.borrow().controls[&RULE_LIST];
        SendMessageW(rule_list, LB_SETCURSEL, WPARAM(1), LPARAM(0));
        window.send(RULE_LIST, LBN_SELCHANGE as u16);
        ensure!(
            window.state.borrow().selected_rule != selected_before
                && window.state.borrow().editing_rule == window.state.borrow().selected_rule,
            "Selecting another rule did not reload the common-editor target after staging"
        );
        window.page(1);
        window.field("outer_gaps", "15")?;
        window.send(SAVE, BN_CLICKED as u16);
        let decoded = crate::config::decode::decode_file(&config);
        ensure!(
            !decoded.has_errors()
                && decoded.config.window_rules[0].opacity == Some(0.8)
                && decoded.config.window_rules[0].default_column_width
                    == Some(Some(crate::config::SizeSpec::Fixed(840))),
            "Friendly edit lost an advanced property or did not save: {}",
            window.state.borrow().status
        );
        ensure!(
            std::fs::read_to_string(&config)?.contains("/* preserve advanced */"),
            "Friendly edit lost a neighboring comment"
        );
        window.page(3);
        window.send(NEW_RULE, BN_CLICKED as u16);
        window.set(APP_ID, "second.exe")?;
        window.send(ADD_RULE, BN_CLICKED as u16);
        window.page(1);
        window.field("outer_gaps", "16")?;
        window.send(SAVE, BN_CLICKED as u16);
        ensure!(
            window
                .state
                .borrow()
                .document
                .as_ref()
                .context("No config after Save")?
                .root_rules()?
                .len()
                == 3,
            "An app rule disappeared into an include after a mixed-page Save"
        );
        for page in 0..6 {
            window.page(page);
            window.capture(&out.join(format!("page-{page}-96.bmp")))?;
        }
        window.page(3);
        window.set(APP_ID, "unfinished.exe")?;
        window.page(1);
        ensure!(
            window.state.borrow().dirty(),
            "Navigation lost an unstaged rule"
        );
        window.send(REVERT, BN_CLICKED as u16);
        ensure!(
            !window.state.borrow().dirty() && !window.state.borrow().unstaged_forms(),
            "Revert did not discard unstaged forms"
        );
        drop(window);
        for (dpi, width, height, name) in [(192, 1000, 760, "192"), (96, 720, 540, "compact")] {
            let o = Options {
                config: config.clone(),
                render: None,
                page: 1,
                dpi,
                width,
                height,
                appearance: Appearance::System,
            };
            let preview = Window::create(&o, true)?;
            preview.capture(&out.join(format!("layout-{name}.bmp")))?;
            let last = preview
                .state
                .borrow()
                .children
                .last()
                .context("No native controls")?
                .hwnd;
            preview.state.borrow_mut().reveal_control(last)?;
            let s = preview.state.borrow();
            let mut panel = RECT::default();
            GetClientRect(s.panel, &mut panel)?;
            for c in &s.children {
                ensure!(
                    c.x == 0 || s.scale(c.x) < panel.right,
                    "A control begins outside its panel"
                );
            }
            ensure!(
                s.scroll > 0,
                "Keyboard focus cannot reveal controls below the compact fold"
            );
            drop(s);
            preview.page(0);
            preview.capture(&out.join(format!("home-{name}.bmp")))?;
        }
        let invalid = out.join("invalid.kdl");
        std::fs::write(&invalid, "layout { gaps { inner broken; } }")?;
        let bad = Window::create(
            &Options {
                config: invalid,
                render: None,
                page: 0,
                dpi: 96,
                width: 720,
                height: 540,
                appearance: Appearance::System,
            },
            true,
        )?;
        ensure!(
            bad.state.borrow().controls.contains_key(&STOP),
            "Invalid configuration hid the lifecycle controls"
        );
        bad.page(5);
        bad.capture(&out.join("diagnostics-invalid-96.bmp"))?;
        let warning_config = out.join("warning.kdl");
        std::fs::write(&warning_config, "input { mouse { scroll-button 99; } }")?;
        let warning = Window::create(
            &Options {
                config: warning_config,
                render: None,
                page: 5,
                dpi: 96,
                width: 1000,
                height: 760,
                appearance: Appearance::System,
            },
            true,
        )?;
        let warning_text = warning
            .state
            .borrow()
            .children
            .iter()
            .map(|child| text(child.hwnd))
            .collect::<Vec<_>>()
            .join("\n");
        ensure!(
            warning_text.contains("1 warning(s)") && warning_text.contains("left unapplied"),
            "Diagnostics hid a valid-but-unapplied setting warning"
        );
        warning.capture(&out.join("diagnostics-warning-96.bmp"))?;
        let modal_probe = Window::create(&options, true)?;
        modal_probe.page(1);
        modal_probe.field("inner_gaps", "53")?;
        modal_probe.page(0);
        let (tx, _commands) = mpsc::channel::<Work>();
        let (answers, rx) = mpsc::channel();
        answers.send(Reply {
            status: "Reply received while close question was open".into(),
            snapshot: RuntimeSnapshot {
                stopped: true,
                ..Default::default()
            },
        })?;
        {
            let mut app = modal_probe.state.borrow_mut();
            app.busy = true;
            app.worker = Some(Worker {
                tx,
                rx,
                thread: std::thread::spawn(|| {}),
            });
        }
        close_with_prompt(modal_probe.hwnd(), &modal_probe.state, |_| {
            // Exercise the same reentry as a modal dialog's nested loop,
            // without displaying a test question on the owner's desktop.
            SendMessageW(modal_probe.hwnd(), WORKER_REPLY, WPARAM(0), LPARAM(0));
            IDCANCEL
        })?;
        ensure!(
            !modal_probe.state.borrow().busy
                && modal_probe.state.borrow().draft["inner_gaps"] == "53"
                && IsWindow(modal_probe.hwnd()).as_bool(),
            "Canceling the close question lost a worker reply or the unsaved draft"
        );
        drop(modal_probe);
        let drain_messages = || {
            let mut message = MSG::default();
            let mut quit = false;
            for _ in 0..2048 {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if message.message == WM_QUIT {
                    quit = true;
                } else {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            quit
        };
        for system_close in [false, true] {
            let close_probe = Window::create(&options, true)?;
            ensure!(
                IsWindow(close_probe.hwnd()).as_bool()
                    && GetWindowLongPtrW(close_probe.hwnd(), GWLP_USERDATA)
                        == (&*close_probe.state as *const RefCell<App>) as isize,
                "The close probe did not own a live native window"
            );
            // WM_QUIT is generated at queue idle. Process ordinary messages
            // as the real run loop does rather than filtering out their paint.
            drain_messages();
            SendMessageW(
                close_probe.hwnd(),
                if system_close {
                    WM_SYSCOMMAND
                } else {
                    WM_CLOSE
                },
                WPARAM(if system_close { SC_CLOSE as usize } else { 0 }),
                LPARAM(0),
            );
            let window_exists = IsWindow(close_probe.hwnd()).as_bool();
            let quit_posted = drain_messages();
            ensure!(
                !window_exists && quit_posted,
                "Closing the native window did not end its message loop (system_close={system_close}, window_exists={window_exists}, quit_posted={quit_posted})"
            );
        }
        std::fs::write(
            out.join("result.json"),
            serde_json::to_vec_pretty(
                &serde_json::json!({"passed":true,"native_controls":true,"checks":["lifecycle buttons disable during refresh and recover after reply","compact Home configuration links and concise content","live light/dark/system themes preserve draft fields","captionless ownerdraw surfaces render without callback exceptions","draft navigation and configured modifier aliases","save/decoder readback","invalid draft retention","revert including unstaged forms","included-file conflict","explicit shortcut replacement","application rule save","friendly selected rule edit preserving advanced content","common-editor selection target and unstaged-form protection","unstaged shortcut protection","mixed-page save keeps new rule editable","own-window captures","compact bounds and keyboard reveal","invalid config retains lifecycle controls","located decoder warnings shown in Diagnostics","direct and caption closing end message loop","worker reply during close question retains draft"],"preview_scales":[96,192],"scale_note":"Authored preview scales; not a physical monitor DPI transition test.","daemon_started":false,"startup_written":false}),
            )?,
        )?;
        Ok(())
    }
}
unsafe fn capture_owned_window(hwnd: HWND, path: &Path) -> Result<()> {
    use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
    let mut r = RECT::default();
    GetWindowRect(hwnd, &mut r)?;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    ensure!(
        w > 0 && h > 0 && w < 10000 && h < 10000,
        "Invalid preview bounds"
    );
    let dc = GetDC(hwnd);
    ensure!(!dc.is_invalid(), "GetDC failed");
    let mem = CreateCompatibleDC(dc);
    let bitmap = CreateCompatibleBitmap(dc, w, h);
    let old = SelectObject(mem, bitmap);
    let rendered = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(2)).as_bool();
    SelectObject(mem, old);
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: 40,
            biWidth: w,
            biHeight: h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; w as usize * h as usize * 4];
    let lines = if rendered {
        GetDIBits(
            mem,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as _),
            &mut info,
            DIB_RGB_COLORS,
        )
    } else {
        0
    };
    let _ = DeleteObject(bitmap);
    let _ = DeleteDC(mem);
    ReleaseDC(hwnd, dc);
    ensure!(lines == h, "Own-window PrintWindow capture failed");
    // A locked or headless desktop has no composed content: the client area
    // comes back black. Paint the window tree directly instead.
    let mut origin = windows::Win32::Foundation::POINT::default();
    let _ = ClientToScreen(hwnd, &mut origin);
    let mut client = RECT::default();
    GetClientRect(hwnd, &mut client)?;
    let (cx, cy) = (origin.x - r.left, origin.y - r.top);
    let black = (cy..(cy + client.bottom).min(h)).step_by(4).all(|y| {
        let row = (h - 1 - y) as usize * w as usize * 4;
        (cx..(cx + client.right).min(w))
            .step_by(4)
            .all(|x| pixels[row + x as usize * 4..row + x as usize * 4 + 3] == [0, 0, 0])
    });
    if black {
        return capture_by_printing(hwnd, path);
    }
    write_bmp(path, w, h, &pixels)
}

fn write_bmp(path: &Path, w: i32, h: i32, pixels: &[u8]) -> Result<()> {
    let mut b = Vec::with_capacity(pixels.len() + 54);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&((pixels.len() + 54) as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&54u32.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&w.to_le_bytes());
    b.extend_from_slice(&h.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(&[0; 24]);
    b.extend_from_slice(pixels);
    std::fs::write(path, b).with_context(|| format!("Could not write {}", path.display()))
}

/// The client area painted without DWM: the window's background, then every
/// visible descendant through WM_PRINT from the bottom of the z-order up (so
/// controls on a card paint over it), each clipped to its parent's client area.
unsafe fn capture_by_printing(hwnd: HWND, path: &Path) -> Result<()> {
    use windows::Win32::Foundation::POINT;
    const PRINT: isize = 0x2 | 0x4 | 0x8; // PRF_NONCLIENT | PRF_CLIENT | PRF_ERASEBKGND
    unsafe fn children(parent: HWND, dc: HDC, root: POINT, clip: RECT) {
        let mut list = Vec::new();
        let mut child = GetWindow(parent, GW_CHILD).unwrap_or_default();
        while !child.0.is_null() {
            list.push(child);
            child = GetWindow(child, GW_HWNDNEXT).unwrap_or_default();
        }
        for child in list.into_iter().rev() {
            if !IsWindowVisible(child).as_bool() {
                continue;
            }
            let mut r = RECT::default();
            if GetWindowRect(child, &mut r).is_err() {
                continue;
            }
            let (x, y) = (r.left - root.x, r.top - root.y);
            let saved = SaveDC(dc);
            let _ = SetViewportOrgEx(dc, x, y, None);
            let _ = IntersectClipRect(
                dc,
                clip.left - x,
                clip.top - y,
                clip.right - x,
                clip.bottom - y,
            );
            SendMessageW(child, WM_PRINT, WPARAM(dc.0 as usize), LPARAM(PRINT));
            let _ = RestoreDC(dc, saved);
            // Grandchildren stay inside this child's client area.
            let mut origin = POINT::default();
            let _ = ClientToScreen(child, &mut origin);
            let mut own = RECT::default();
            let _ = GetClientRect(child, &mut own);
            let inner = RECT {
                left: (origin.x - root.x).max(clip.left),
                top: (origin.y - root.y).max(clip.top),
                right: (origin.x - root.x + own.right).min(clip.right),
                bottom: (origin.y - root.y + own.bottom).min(clip.bottom),
            };
            if inner.right > inner.left && inner.bottom > inner.top {
                children(child, dc, root, inner);
            }
        }
    }
    let mut client = RECT::default();
    GetClientRect(hwnd, &mut client)?;
    let (w, h) = (client.right, client.bottom);
    ensure!(w > 0 && h > 0, "Invalid preview bounds");
    let dc = GetDC(hwnd);
    ensure!(!dc.is_invalid(), "GetDC failed");
    let mem = CreateCompatibleDC(dc);
    let bitmap = CreateCompatibleBitmap(dc, w, h);
    let old = SelectObject(mem, bitmap);
    let mut root = POINT::default();
    let _ = ClientToScreen(hwnd, &mut root);
    SendMessageW(hwnd, WM_ERASEBKGND, WPARAM(mem.0 as usize), LPARAM(0));
    children(hwnd, mem, root, client);
    SelectObject(mem, old);
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: 40,
            biWidth: w,
            biHeight: h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; w as usize * h as usize * 4];
    let lines = GetDIBits(
        mem,
        bitmap,
        0,
        h as u32,
        Some(pixels.as_mut_ptr() as _),
        &mut info,
        DIB_RGB_COLORS,
    );
    let _ = DeleteObject(bitmap);
    let _ = DeleteDC(mem);
    ReleaseDC(hwnd, dc);
    ensure!(lines == h, "Own-window print capture failed");
    write_bmp(path, w, h, &pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dependent_setting_follows_a_switch_in_its_own_group() {
        let group = |key: &str| GROUPS.iter().position(|g| g.2.contains(&key));
        for (setting, switch) in DEPENDS_ON {
            assert!(
                matches!(
                    fields::FIELDS
                        .iter()
                        .find(|f| f.key == *switch)
                        .map(|f| &f.kind),
                    Some(FieldKind::Boolean)
                ),
                "{switch} is not a switch"
            );
            assert!(
                fields::FIELDS.iter().any(|f| f.key == *setting),
                "{setting} is not a setting"
            );
            // Same page and heading, right below the switch, so it appears in place.
            let (at, keys) = (group(setting), group(switch));
            assert!(
                at.is_some() && at == keys,
                "{setting} is not grouped with {switch}"
            );
            let keys = GROUPS[at.unwrap()].2;
            let position = |key: &str| keys.iter().position(|k| *k == key);
            assert!(
                position(switch) < position(setting),
                "{setting} comes before {switch}"
            );
        }
    }

    #[test]
    fn a_wrapped_row_grows_by_one_line_per_extra_line() {
        assert_eq!(wrap_extra((1, 0)), 0);
        assert_eq!(wrap_extra((1, 1)), 0);
        assert_eq!(wrap_extra((1, 2)), 20);
        assert_eq!(wrap_extra((2, 3)), 62);
    }
}
