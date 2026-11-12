//! On-demand Win32 settings. All IPC runs on a bounded worker.
use super::{
    controller::{self, RuntimeSnapshot},
    document::SettingsDocument,
    fields::{self, FieldKind, Values},
    theme::{Appearance, Theme},
};
use anyhow::{ensure, Context, Result};
use std::{
    cell::RefCell,
    collections::BTreeMap,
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
            Input::KeyboardAndMouse::{EnableWindow, GetFocus, IsWindowEnabled},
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
    "Choose how you move between windows.",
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
const GO_LAYOUT: usize = 140;
const GO_SHORTCUTS: usize = 141;
const GO_APPLICATIONS: usize = 142;
const ALL_SHORTCUTS: usize = 143;
const FIELD_BASE: usize = 200;
const WORKER_REPLY: u32 = WM_APP + 31;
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
}
impl Paint {
    unsafe fn new(theme: Theme) -> Self {
        Self {
            canvas: Brush::new(theme.canvas),
            surface: Brush::new(theme.surface),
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
                    "Offline preview · the window manager has not been started.".into()
                } else {
                    "Checking Wiri…".into()
                },
                ..Default::default()
            },
            worker: None,
            busy: false,
            offline,
            status: "Changes stay in this window until you save.".into(),
            rebuilding: false,
            appearance: o.appearance,
            theme: Theme::load(o.appearance),
            paint: None,
        }
    }
    fn scale(&self, n: i32) -> i32 {
        (n * self.dpi as i32 + 48) / 96
    }
    unsafe fn make_font(&self, pixels: i32, bold: bool) -> HFONT {
        CreateFontW(
            -self.scale(pixels),
            0,
            0,
            0,
            if bold { 600 } else { 400 },
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        )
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
            if class.to_string().unwrap_or_default() == "EDIT" {
                WS_EX_CLIENTEDGE
            } else {
                WINDOW_EX_STYLE(0)
            },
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
                LPARAM(self.scale(26) as isize),
            );
        } else if name == "COMBOBOX" {
            for index in [usize::MAX, 0] {
                SendMessageW(
                    hwnd,
                    CB_SETITEMHEIGHT,
                    WPARAM(index),
                    LPARAM(self.scale(24) as isize),
                );
            }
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
            self.refresh_button,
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
        self.font = self.make_font(14, false);
        self.heading_font = self.make_font(28, true);
        self.small_font = self.make_font(12, false);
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
            WPARAM(self.heading_font.0 as usize),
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
            LPARAM(self.scale(38) as isize),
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
        self.refresh_button = self.control(
            self.hwnd,
            w!("BUTTON"),
            "Re&fresh status",
            WS_TABSTOP,
            REFRESH,
        )?;
        self.build_page()?;
        if !self.offline {
            self.worker = Some(Worker::new(self.hwnd, self.path.clone())?);
            self.queue(Work::Refresh);
        }
        Ok(())
    }
    unsafe fn child(
        &mut self,
        class: PCWSTR,
        value: &str,
        style: WINDOW_STYLE,
        id: usize,
        r: (i32, i32, i32, i32),
    ) -> Result<HWND> {
        let hwnd = self.control(self.panel, class, value, style, id)?;
        if id != 0 {
            self.controls.insert(id, hwnd);
        }
        let combo = class.to_string().unwrap_or_default() == "COMBOBOX";
        let height = if combo { 28 } else { r.3 };
        self.children.push(Child {
            hwnd,
            x: r.0,
            y: r.1,
            width: r.2,
            height,
            combo,
        });
        self.content_height = self.content_height.max(r.1 + height + 16);
        Ok(hwnd)
    }
    unsafe fn note(&mut self, value: &str, y: i32, height: i32) -> Result<()> {
        self.child(w!("STATIC"), value, WINDOW_STYLE(0), 0, (0, y, -8, height))?;
        Ok(())
    }
    unsafe fn button(&mut self, value: &str, id: usize, x: i32, y: i32, width: i32) -> Result<()> {
        self.child(w!("BUTTON"), value, WS_TABSTOP, id, (x, y, width, 32))?;
        Ok(())
    }
    unsafe fn edit(
        &mut self,
        value: &str,
        id: usize,
        y: i32,
        height: i32,
        readonly: bool,
    ) -> Result<()> {
        self.child(
            w!("EDIT"),
            &value.replace('\n', "\r\n").replace("\r\r\n", "\r\n"),
            WS_TABSTOP
                | WS_VSCROLL
                | WINDOW_STYLE(
                    (ES_MULTILINE
                        | ES_AUTOVSCROLL
                        | ES_WANTRETURN
                        | if readonly { ES_READONLY } else { 0 }) as u32,
                ),
            id,
            (0, y, -8, height),
        )?;
        Ok(())
    }
    unsafe fn field(&mut self, index: usize, y: i32) -> Result<()> {
        let f = fields::FIELDS[index];
        let id = FIELD_BASE + index;
        self.child(w!("STATIC"), f.label, WINDOW_STYLE(0), 0, (0, y, 228, 23))?;
        let value = self.draft.get(f.key).cloned().unwrap_or_default();
        match f.kind {
            FieldKind::Text => {
                self.child(
                    w!("EDIT"),
                    &value,
                    WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    id,
                    (230, y, 208, 27),
                )?;
            }
            FieldKind::Boolean => {
                let hwnd = self.child(
                    w!("BUTTON"),
                    "Enabled",
                    WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                    id,
                    (230, y, 208, 27),
                )?;
                set_checked(hwnd, value == "true");
            }
            FieldKind::Choice(choices) => {
                let hwnd = self.child(
                    w!("COMBOBOX"),
                    "",
                    WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
                    id,
                    (230, y, 208, 240),
                )?;
                for c in choices {
                    SendMessageW(
                        hwnd,
                        CB_ADDSTRING,
                        WPARAM(0),
                        LPARAM(wide(c).as_ptr() as isize),
                    );
                }
                let selected = if let Some(i) = choices.iter().position(|v| *v == value) {
                    i
                } else {
                    SendMessageW(
                        hwnd,
                        CB_ADDSTRING,
                        WPARAM(0),
                        LPARAM(wide(&value).as_ptr() as isize),
                    );
                    choices.len()
                };
                SendMessageW(hwnd, CB_SETCURSEL, WPARAM(selected), LPARAM(0));
            }
        }
        let hint = self.child(
            w!("STATIC"),
            f.hint,
            WINDOW_STYLE(0),
            0,
            (0, y + 29, -8, 27),
        )?;
        SendMessageW(
            hint,
            WM_SETFONT,
            WPARAM(self.small_font.0 as usize),
            LPARAM(0),
        );
        Ok(())
    }
    unsafe fn build_page(&mut self) -> Result<()> {
        self.rebuilding = true;
        for c in self.children.drain(..) {
            let _ = DestroyWindow(c.hwnd);
        }
        self.controls.clear();
        self.content_height = 0;
        self.scroll = 0;
        set_text(self.title, PAGES[self.page]);
        set_text(self.subtitle, DESCRIPTIONS[self.page]);
        let result = self.page_contents();
        self.rebuilding = false;
        result?;
        self.layout()
    }
    unsafe fn page_contents(&mut self) -> Result<()> {
        if self.document.is_none() && self.page != 5 && self.page != 0 {
            self.note("The configuration needs attention before it can be edited. Open Diagnostics for the validation error and file location.",0,86)?;
            return self.button("Open config file", OPEN_CONFIG, 0, 102, 170);
        }
        match self.page {
            0 => {
                // SS_OWNERDRAW is 0x0d in the Win32 static-control contract.
                self.child(
                    w!("STATIC"),
                    "",
                    WINDOW_STYLE(0x0d),
                    HOME_SURFACE,
                    (0, 0, -8, 184),
                )?;
                let heading = if self.snapshot.stopped {
                    "Ready when you are"
                } else if self.snapshot.compatible {
                    "Your windows, in order"
                } else {
                    "Your workspace"
                };
                let heading =
                    self.child(w!("STATIC"), heading, WINDOW_STYLE(0), 0, (18, 15, -26, 38))?;
                SendMessageW(
                    heading,
                    WM_SETFONT,
                    WPARAM(self.heading_font.0 as usize),
                    LPARAM(0),
                );
                self.child(
                    w!("STATIC"),
                    &self.snapshot.message.clone(),
                    WINDOW_STYLE(0),
                    0,
                    (18, 59, -26, 38),
                )?;
                self.button("&Start Wiri", START, 18, 104, 136)?;
                self.button("S&top Wiri", STOP, 166, 104, 124)?;
                let _ = EnableWindow(
                    self.controls[&START],
                    !self.busy && self.snapshot.stopped && !self.offline,
                );
                let _ = EnableWindow(
                    self.controls[&STOP],
                    !self.busy && self.snapshot.compatible && !self.offline,
                );
                let hwnd = self.child(
                    w!("BUTTON"),
                    "Start with Windows",
                    WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                    STARTUP,
                    (18, 146, -26, 28),
                )?;
                set_checked(hwnd, self.startup);
                let _ = EnableWindow(
                    hwnd,
                    self.startup_error.is_empty() && self.document.is_some(),
                );
                let _ = EnableWindow(
                    self.controls[&START],
                    !self.busy && self.snapshot.stopped && !self.offline && self.document.is_some(),
                );
                self.note("Make it yours", 207, 24)?;
                self.button("Layout", GO_LAYOUT, 0, 239, 140)?;
                self.button("Shortcuts", GO_SHORTCUTS, 152, 239, 140)?;
                self.button("Application rules", GO_APPLICATIONS, 304, 239, 164)?;
                self.note("Your shortcuts", 294, 24)?;
                self.button("See all shortcuts", ALL_SHORTCUTS, 304, 287, 164)?;
                self.child(
                    w!("STATIC"),
                    &self.shortcut_reference(true),
                    WINDOW_STYLE(0),
                    0,
                    (0, 331, -8, 108),
                )?;
                if !self.startup_error.is_empty() || self.document.is_none() {
                    self.status =
                        "Configuration or startup needs attention. Open Diagnostics for details."
                            .into();
                }
            }
            1 | 2 | 4 => {
                let indices: Vec<_> = fields::FIELDS
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| f.page == self.page)
                    .map(|(i, _)| i)
                    .collect();
                let mut y = 0;
                for index in indices {
                    self.field(index, y)?;
                    y += 70;
                }
                if self.page == 2 {
                    self.build_shortcuts(y + 12)?;
                } else if self.page == 4 {
                    y += 16;
                    self.note("OBSERVED DISPLAYS & WORKSPACES", y, 25)?;
                    y += 36;
                    let observations = if self.snapshot.compatible {
                        format!(
                            "DISPLAYS\n{}\n\nWORKSPACES\n{}",
                            self.snapshot.outputs, self.snapshot.workspaces
                        )
                    } else {
                        format!("{}\n\nStart the matching manager, then refresh to see current displays and workspaces.",self.snapshot.message)
                    };
                    self.edit(&observations, 0, y, 250, true)?;
                    self.note("Gap and width defaults are on Layout. Named workspaces and per-display rules are available in the advanced config. Use Windows Settings for resolution and refresh rate.",y+266,85)?;
                    self.button("Open advanced config", OPEN_CONFIG, 0, y + 363, 205)?;
                }
            }
            3 => self.build_applications()?,
            _ => {
                let health = if !self.load_error.is_empty() {
                    self.load_error.clone()
                } else if let Some(document) =
                    self.document.as_ref().filter(|d| !d.warnings.is_empty())
                {
                    format!(
                        "Valid configuration with {} warning(s):\n{}",
                        document.warnings.len(),
                        document.warnings.join("\n")
                    )
                } else {
                    "Valid configuration. Root and included files passed Wiri’s decoder.".into()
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
                self.edit(&format!("CONFIGURATION\n{health}\n\nSETTINGS BUILD\n{}\n{}\n\nCONFIG FILE\n{}\n\nRUNNING MANAGER\n{running}\n\nSTARTUP REGISTRATION\n{}\n\nLAST PREIMAGE BACKUP\n{backup}",crate::version_string(),std::env::current_exe()?.display(),self.path.display(),if self.startup_error.is_empty(){if self.saved_startup{"Enabled for this config."}else{"Disabled."}}else{&self.startup_error}),0,0,350,true)?;
                self.button("Open config file", OPEN_CONFIG, 0, 370, 165)?;
                self.button("Config folder", OPEN_FOLDER, 177, 370, 150)?;
                self.button("Log folder", OPEN_LOG, 0, 414, 165)?;
                self.button("Official releases", RELEASES, 177, 414, 150)?;
                self.note("Saved settings use small include files and preimage backups beside your config. Keep these files with your config. Existing comments and advanced settings are retained; automatic compaction is not enabled.",474,92)?;
            }
        }
        Ok(())
    }
    unsafe fn build_shortcuts(&mut self, mut y: i32) -> Result<()> {
        self.note("COMMON SHORTCUTS", y, 24)?;
        y += 35;
        self.edit(&self.shortcut_reference(false), 0, y, 180, true)?;
        y += 198;
        self.note("Add a shortcut, or explicitly replace the action on an existing chord. Advanced actions stay in the config file.",y,52)?;
        y += 62;
        self.child(
            w!("STATIC"),
            "Shortcut chord",
            WINDOW_STYLE(0),
            0,
            (0, y, 200, 24),
        )?;
        self.child(
            w!("EDIT"),
            &self.chord.clone(),
            WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            CHORD,
            (230, y, 208, 28),
        )?;
        y += 42;
        self.child(w!("STATIC"), "Action", WINDOW_STYLE(0), 0, (0, y, 200, 24))?;
        let combo = self.child(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            ACTION,
            (230, y, 260, 300),
        )?;
        for item in fields::COMMON_ACTIONS {
            SendMessageW(
                combo,
                CB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(item).as_ptr() as isize),
            );
        }
        SendMessageW(
            combo,
            CB_SETCURSEL,
            WPARAM(
                fields::COMMON_ACTIONS
                    .iter()
                    .position(|v| *v == self.action)
                    .unwrap_or(0),
            ),
            LPARAM(0),
        );
        y += 43;
        let hwnd = self.child(
            w!("BUTTON"),
            "Replace existing shortcut",
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            REPLACE,
            (0, y, 300, 28),
        )?;
        set_checked(hwnd, self.replace);
        y += 41;
        self.button("&Stage shortcut", STAGE, 0, y, 175)?;
        self.note(
            &format!(
                "{} shortcut change(s) staged. Use Save changes to apply them.",
                self.shortcuts.len()
            ),
            y + 46,
            42,
        )
    }
    unsafe fn build_applications(&mut self) -> Result<()> {
        self.note("ROOT CONFIG RULES — order is preserved. Select a rule to edit its KDL. Included rules remain in their source files.",0,52)?;
        let list = self.child(
            w!("LISTBOX"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32),
            RULE_LIST,
            (0, 65, -8, 120),
        )?;
        let rules = self.document.as_ref().unwrap().root_rules()?;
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
        let raw = self
            .selected_rule
            .and_then(|i| {
                self.rule_edits
                    .get(&i)
                    .cloned()
                    .or_else(|| rules.iter().find(|r| r.ordinal == i).map(|r| r.raw.clone()))
            })
            .unwrap_or_default();
        self.edit(&raw, RULE_EDIT, 197, 170, false)?;
        if rules.is_empty() {
            let _ = EnableWindow(self.controls[&RULE_EDIT], false);
        }
        self.button("Open advanced config", OPEN_CONFIG, 0, 381, 205)?;
        self.button("Edit selected rule", EDIT_COMMON, 217, 381, 180)?;
        let _ = EnableWindow(self.controls[&EDIT_COMMON], self.selected_rule.is_some());
        self.note(
            if self.editing_rule.is_some() {
                "EDIT SELECTED RULE — its match and advanced properties are retained"
            } else {
                "ADD AN APPLICATION RULE"
            },
            440,
            38,
        )?;
        self.button("New rule", NEW_RULE, 0, 486, 100)?;
        let mut y = 536;
        for (id, label, value) in [
            (APP_ID, "Executable name", self.app_id.clone()),
            (WORKSPACE, "Existing workspace name", self.workspace.clone()),
            (
                RULE_WIDTH,
                "Column width (optional)",
                self.rule_width.clone(),
            ),
        ] {
            self.child(w!("STATIC"), label, WINDOW_STYLE(0), 0, (0, y, 228, 24))?;
            self.child(
                w!("EDIT"),
                &value,
                WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                id,
                (230, y, 208, 28),
            )?;
            y += 43;
        }
        let _ = EnableWindow(self.controls[&APP_ID], self.editing_rule.is_none());
        self.child(
            w!("STATIC"),
            "Opening mode",
            WINDOW_STYLE(0),
            0,
            (0, y, 228, 24),
        )?;
        let combo = self.child(
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            FLOATING,
            (230, y, 208, 240),
        )?;
        for choice in ["Use default", "Floating", "Tiled"] {
            SendMessageW(
                combo,
                CB_ADDSTRING,
                WPARAM(0),
                LPARAM(wide(choice).as_ptr() as isize),
            );
        }
        SendMessageW(
            combo,
            CB_SETCURSEL,
            WPARAM(match self.floating {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            }),
            LPARAM(0),
        );
        y += 43;
        self.button(
            if self.editing_rule.is_some() {
                "Stage rule changes"
            } else {
                "Stage application rule"
            },
            ADD_RULE,
            0,
            y,
            210,
        )?;
        self.button("Preview matches", PREVIEW_RULE, 222, y, 170)?;
        let _ = EnableWindow(self.controls[&PREVIEW_RULE], self.editing_rule.is_none());
        self.note(&format!("{} new rule(s) staged. Width: pixels, percentage, ‘app’ for the app’s own size, or blank to inherit. A workspace name must already exist; leave blank to inherit. Preview matches uses the latest manager snapshot.",self.new_rules.len()),y+48,92)
    }
    fn shortcut_reference(&self, quick: bool) -> String {
        let reference = self
            .document
            .as_ref()
            .map(|d| fields::shortcut_reference(&d.config))
            .unwrap_or_default();
        if quick {
            reference
                .lines()
                .filter(|line| !line.trim().is_empty())
                .take(6)
                .collect::<Vec<_>>()
                .join("\r\n")
        } else {
            reference
        }
    }
    unsafe fn capture(&mut self) {
        if self.rebuilding {
            return;
        }
        for (i, f) in fields::FIELDS.iter().enumerate() {
            if let Some(hwnd) = self.controls.get(&(FIELD_BASE + i)) {
                self.draft.insert(
                    f.key.into(),
                    match f.kind {
                        FieldKind::Boolean => checked(*hwnd).to_string(),
                        _ => text(*hwnd),
                    },
                );
            }
        }
        if let Some(hwnd) = self.controls.get(&STARTUP) {
            self.startup = checked(*hwnd);
        }
        if let Some(hwnd) = self.controls.get(&CHORD) {
            self.chord = text(*hwnd);
            self.action = text(self.controls[&ACTION]);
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
            "Stage the application rule changes or choose Revert before editing another rule."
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
        self.scroll = self.scale(440);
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
        ensure!(configured||observed||unchanged,"Use an existing named workspace. Numbers are not workspace indices here; configure a name in the advanced config first.");
        Ok(())
    }
    unsafe fn update_status(&self) {
        set_text(self.status_label, &self.status);
        let _ = EnableWindow(self.save_button, self.document.is_some() && !self.busy);
        let _ = EnableWindow(self.refresh_button, !self.busy);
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
                let _ = InvalidateRect(*control, None, true);
            }
        }
        set_text(
            self.hwnd,
            if self.dirty() {
                "Wiri Settings · unsaved changes"
            } else {
                "Wiri Settings"
            },
        );
        let _ = InvalidateRect(self.save_button, None, true);
    }
    unsafe fn control_background(&self, hwnd: HWND) -> bool {
        let mut name = [0u16; 32];
        let n = GetClassNameW(hwnd, &mut name);
        let name = String::from_utf16_lossy(&name[..n.max(0) as usize]);
        (hwnd != self.nav
            && matches!(
                name.as_str(),
                "Edit" | "EDIT" | "ComboBox" | "COMBOBOX" | "ListBox" | "LISTBOX" | "ComboLBox"
            ))
            || (self.page == 0 && self.children.iter().any(|c| c.hwnd == hwnd && c.y < 184))
    }
    unsafe fn draw_item(&self, item: &DRAWITEMSTRUCT) {
        let dc = item.hDC;
        let saved = SaveDC(dc);
        SetBkMode(dc, TRANSPARENT);
        let mut r = item.rcItem;
        let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
        let disabled =
            item.itemState.0 & ODS_DISABLED.0 != 0 || !IsWindowEnabled(item.hwndItem).as_bool();
        let parent_surface = self.control_background(item.hwndItem);
        let parent = if parent_surface {
            self.theme.surface
        } else {
            self.theme.canvas
        };
        let (background, foreground, border, label, centered) = if item.CtlType == ODT_BUTTON {
            let primary =
                (item.CtlID as usize == SAVE && self.dirty()) || item.CtlID as usize == START;
            let background = if disabled {
                parent
            } else if primary {
                self.theme.accent
            } else if selected {
                self.theme.selection
            } else {
                self.theme.raised
            };
            (
                background,
                if disabled {
                    self.theme.muted
                } else if primary {
                    self.theme.accent_text
                } else {
                    self.theme.text
                },
                if disabled {
                    self.theme.raised
                } else if primary {
                    self.theme.accent
                } else {
                    self.theme.border
                },
                text(item.hwndItem),
                true,
            )
        } else if item.CtlType == ODT_STATIC {
            (
                self.theme.surface,
                self.theme.text,
                self.theme.raised,
                String::new(),
                false,
            )
        } else {
            let nav = item.CtlID as usize == NAV;
            let background = if selected {
                self.theme.selection
            } else if nav {
                self.theme.canvas
            } else {
                self.theme.surface
            };
            let label = if item.itemID == u32::MAX {
                String::new()
            } else {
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
                    String::new()
                } else {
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
                        String::from_utf16_lossy(&b[..n as usize])
                    }
                }
            };
            (
                background,
                if disabled {
                    self.theme.muted
                } else if selected {
                    self.theme.selection_text
                } else {
                    self.theme.text
                },
                background,
                label,
                false,
            )
        };
        let parent_brush = Brush::new(parent);
        FillRect(dc, &r, parent_brush.0);
        if item.CtlType == ODT_BUTTON || item.CtlType == ODT_STATIC || item.CtlID as usize == NAV {
            let brush = Brush::new(background);
            let pen = CreatePen(PS_SOLID, 1, border);
            let old_brush = SelectObject(dc, brush.0);
            let old_pen = SelectObject(dc, pen);
            let radius = self.scale(8);
            let _ = RoundRect(dc, r.left, r.top, r.right - 1, r.bottom - 1, radius, radius);
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
            let _ = DeleteObject(pen);
        } else {
            let brush = Brush::new(background);
            FillRect(dc, &r, brush.0);
        }
        if item.CtlID as usize == NAV && selected {
            let brush = Brush::new(self.theme.accent);
            let indicator = RECT {
                left: r.left,
                top: r.top + self.scale(10),
                right: r.left + self.scale(3),
                bottom: r.bottom - self.scale(10),
            };
            FillRect(dc, &indicator, brush.0);
        }
        SelectObject(dc, self.font);
        SetTextColor(dc, foreground);
        r.left += self.scale(if centered { 8 } else { 12 });
        r.right -= self.scale(8);
        let mut label = label.encode_utf16().collect::<Vec<_>>();
        let mut flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
        if centered {
            flags |= DT_CENTER;
        } else {
            flags |= DT_NOPREFIX;
        }
        if item.itemState.0 & ODS_NOACCEL.0 != 0 {
            flags |= DT_HIDEPREFIX;
        }
        // An owner-drawn surface has no caption. Do not pass the dangling
        // pointer of an empty Rust slice to the native text renderer.
        if !label.is_empty() {
            DrawTextW(dc, &mut label, &mut r, flags);
        }
        if item.itemState.0 & ODS_FOCUS.0 != 0 && item.itemState.0 & ODS_NOFOCUSRECT.0 == 0 {
            let mut focus = item.rcItem;
            let _ = InflateRect(&mut focus, -self.scale(4), -self.scale(4));
            let _ = DrawFocusRect(dc, &focus);
        }
        let _ = RestoreDC(dc, saved);
    }
    unsafe fn layout(&mut self) -> Result<()> {
        let mut r = RECT::default();
        GetClientRect(self.hwnd, &mut r)?;
        let (w, h) = (r.right, r.bottom);
        let x = self.scale(204);
        let right = self.scale(22);
        MoveWindow(
            self.brand,
            self.scale(20),
            self.scale(23),
            self.scale(150),
            self.scale(38),
            false,
        )?;
        MoveWindow(
            self.byline,
            self.scale(21),
            self.scale(64),
            self.scale(150),
            self.scale(22),
            false,
        )?;
        MoveWindow(
            self.nav,
            self.scale(16),
            self.scale(109),
            self.scale(170),
            (h - self.scale(140)).max(self.scale(100)),
            false,
        )?;
        MoveWindow(
            self.title,
            x,
            self.scale(24),
            (w - x - right).max(1),
            self.scale(38),
            false,
        )?;
        MoveWindow(
            self.subtitle,
            x,
            self.scale(69),
            (w - x - right).max(1),
            self.scale(39),
            false,
        )?;
        MoveWindow(
            self.panel,
            x,
            self.scale(120),
            (w - x - right).max(1),
            (h - self.scale(218)).max(self.scale(90)),
            false,
        )?;
        MoveWindow(
            self.status_label,
            x,
            h - self.scale(87),
            (w - x - right).max(1),
            self.scale(38),
            false,
        )?;
        MoveWindow(
            self.refresh_button,
            x,
            h - self.scale(40),
            self.scale(136),
            self.scale(29),
            false,
        )?;
        MoveWindow(
            self.revert_button,
            w - self.scale(257),
            h - self.scale(40),
            self.scale(94),
            self.scale(29),
            false,
        )?;
        MoveWindow(
            self.save_button,
            w - self.scale(151),
            h - self.scale(40),
            self.scale(129),
            self.scale(29),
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
        for c in &self.children {
            let width = if c.width < 0 {
                (panel.right - self.scale(c.x + c.width.abs())).max(1)
            } else {
                self.scale(c.width)
                    .min((panel.right - self.scale(c.x + 8)).max(1))
            };
            MoveWindow(
                c.hwnd,
                self.scale(c.x),
                self.scale(c.y) - self.scroll,
                width,
                self.scale(if c.combo { 260 } else { c.height }),
                false,
            )?;
        }
        for hwnd in [
            self.hwnd,
            self.panel,
            self.brand,
            self.byline,
            self.nav,
            self.title,
            self.subtitle,
            self.status_label,
            self.save_button,
            self.revert_button,
            self.refresh_button,
        ]
        .into_iter()
        .chain(self.children.iter().map(|c| c.hwnd))
        {
            let _ = InvalidateRect(hwnd, None, true);
        }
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
                self.status = "Contacting Wiri… Your drafts are retained.".into();
                self.update_status();
            }
        }
    }
    unsafe fn reveal_focus(&mut self) -> Result<()> {
        self.reveal_control(GetFocus())
    }
    unsafe fn reveal_control(&mut self, focus: HWND) -> Result<()> {
        if let Some(c) = self.children.iter().find(|c| c.hwnd == focus) {
            let mut r = RECT::default();
            GetClientRect(self.panel, &mut r)?;
            let top = self.scale(c.y);
            let bottom = top + self.scale(c.height);
            if top < self.scroll {
                self.scroll = top;
            } else if bottom > self.scroll + r.bottom {
                self.scroll = bottom - r.bottom;
            }
            self.layout()?;
        }
        Ok(())
    }
    unsafe fn save(&mut self) -> Result<()> {
        self.capture();
        ensure!(
            !self.unstaged_forms(),
            "Stage the unfinished shortcut or application rule before saving, or choose Revert to discard drafts. Your other edits are retained."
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
        self.status = "Saved on disk. Wiri will use these settings the next time it starts.".into();
        if self.snapshot.compatible && !self.busy {
            if let Some(id) = &self.snapshot.identity {
                self.queue(Work::Reload(id.pid));
            }
        }
        self.build_page()
    }
    unsafe fn revert(&mut self) -> Result<()> {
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
        self.status = "Reloaded the saved configuration. Unsaved changes were discarded.".into();
        self.build_page()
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
                anyhow::bail!("Stage the current rule changes or choose Revert before selecting another rule.");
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
                    self.rule_edits.get(&rule.ordinal).unwrap_or(&rule.raw),
                );
                if self.editing_rule.is_some() {
                    self.begin_common_edit()?;
                }
            }
        } else if n == BN_CLICKED as u16 {
            match id {
                GO_LAYOUT | GO_SHORTCUTS | GO_APPLICATIONS | ALL_SHORTCUTS => {
                    self.capture();
                    self.page = match id {
                        GO_LAYOUT => 1,
                        GO_APPLICATIONS => 3,
                        _ => 2,
                    };
                    SendMessageW(self.nav, LB_SETCURSEL, WPARAM(self.page), LPARAM(0));
                    self.build_page()?;
                    if id == ALL_SHORTCUTS {
                        // The reference follows the input controls; reveal it
                        // without changing any draft values.
                        self.scroll = self.scale(300);
                        self.layout()?;
                    }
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
                    ensure!(self.replace||previous.is_none(),"This shortcut already has a staged change. Select Replace existing shortcut.");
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
                        "Shortcut staged. Save changes applies it with your other edits.".into();
                    self.build_page()?;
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
                        "Application rule staged. Save changes applies it with your other edits."
                            .into();
                    self.build_page()?;
                }
                EDIT_COMMON => self.begin_common_edit()?,
                NEW_RULE => {
                    self.capture();
                    ensure!(
                        !self.unstaged_rule(),
                        "Stage the current rule changes or choose Revert before starting a new rule."
                    );
                    self.reset_rule_form();
                    self.build_page()?;
                    self.scroll = self.scale(440);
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
        } else if n == EN_CHANGE as u16 || n == CBN_SELCHANGE as u16 {
            self.capture();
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

// A standard combo retains its native dropdown, keyboard handling and UIA
// identity. Paint the arrow too: its legacy theme otherwise stays white even
// when the owner-drawn choices and field follow the dark palette.
unsafe extern "system" fn combo_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    root: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        let _ = RemoveWindowSubclass(hwnd, Some(combo_proc), id);
        return DefSubclassProc(hwnd, msg, wp, lp);
    }
    let result = DefSubclassProc(hwnd, msg, wp, lp);
    if !matches!(msg, WM_PAINT | WM_PRINTCLIENT | WM_PRINT) {
        return result;
    }
    let ptr = GetWindowLongPtrW(HWND(root as _), GWLP_USERDATA) as *const RefCell<App>;
    if ptr.is_null() {
        return result;
    }
    let Ok(app) = (*ptr).try_borrow() else {
        return result;
    };
    let dc = if msg == WM_PAINT {
        GetDC(hwnd)
    } else {
        HDC(wp.0 as _)
    };
    if dc.is_invalid() {
        return result;
    }
    let saved = SaveDC(dc);
    let mut info = COMBOBOXINFO {
        cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
        ..Default::default()
    };
    if GetComboBoxInfo(hwnd, &mut info).is_ok() {
        let brush = Brush::new(app.theme.raised);
        FillRect(dc, &info.rcButton, brush.0);
        let x = (info.rcButton.left + info.rcButton.right) / 2;
        let y = (info.rcButton.top + info.rcButton.bottom) / 2;
        let pen = CreatePen(
            PS_SOLID,
            app.scale(1).max(1),
            if IsWindowEnabled(hwnd).as_bool() {
                app.theme.text
            } else {
                app.theme.muted
            },
        );
        let old = SelectObject(dc, pen);
        let _ = MoveToEx(dc, x - app.scale(4), y - app.scale(2), None);
        let _ = LineTo(dc, x, y + app.scale(2));
        let _ = LineTo(dc, x + app.scale(4), y - app.scale(2));
        SelectObject(dc, old);
        let _ = DeleteObject(pen);
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_ok() {
            let border = Brush::new(app.theme.border);
            FrameRect(dc, &rect, border.0);
        }
    }
    let _ = RestoreDC(dc, saved);
    if msg == WM_PAINT {
        ReleaseDC(hwnd, dc);
    }
    result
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
            "Save your changes before closing?\n\nUnfinished shortcut or rule forms must be staged first. Choose Cancel to stage them, or No to discard all changes."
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
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect).ok();
            if let Some(paint) = &app.paint {
                FillRect(HDC(wp.0 as _), &rect, paint.canvas.0);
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
            let surface = app.control_background(child);
            SetBkMode(dc, OPAQUE);
            SetBkColor(
                dc,
                if surface {
                    app.theme.surface
                } else {
                    app.theme.canvas
                },
            );
            let small = SendMessageW(child, WM_GETFONT, WPARAM(0), LPARAM(0)).0
                == app.small_font.0 as isize;
            SetTextColor(
                dc,
                if small || !IsWindowEnabled(child).as_bool() {
                    app.theme.muted
                } else {
                    app.theme.text
                },
            );
            if let Some(paint) = &app.paint {
                return LRESULT(if surface {
                    paint.surface.0 .0
                } else {
                    paint.canvas.0 .0
                } as isize);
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
        WM_SIZE => app.layout(),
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
            app.build_page()
        }
        WM_DPICHANGED if !app.forced_dpi => {
            app.capture();
            app.dpi = (wp.0 & 0xffff) as u32;
            let old = [app.font, app.heading_font, app.small_font];
            app.font = app.make_font(14, false);
            app.heading_font = app.make_font(28, true);
            app.small_font = app.make_font(12, false);
            for child in [
                app.nav,
                app.subtitle,
                app.save_button,
                app.revert_button,
                app.refresh_button,
            ] {
                SendMessageW(child, WM_SETFONT, WPARAM(app.font.0 as usize), LPARAM(1));
            }
            for child in [app.title, app.brand] {
                SendMessageW(
                    child,
                    WM_SETFONT,
                    WPARAM(app.heading_font.0 as usize),
                    LPARAM(1),
                );
            }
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
                LPARAM(app.scale(38) as isize),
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
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: cursor,
            hIcon: LoadIconW(None, IDI_APPLICATION)?,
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
        let _ = UpdateWindow(self.hwnd());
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
            for font in [app.font, app.heading_font, app.small_font] {
                let _ = DeleteObject(font);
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
            let _ = window.state.borrow_mut().reveal_focus();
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
            [140, 141, 142, 143]
                .iter()
                .all(|id| window.state.borrow().controls.contains_key(id))
                && window.state.borrow().content_height <= 470,
            "Home is missing compact configuration links or exceeds its normal viewport"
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
        for (id, page) in [
            (GO_LAYOUT, 1),
            (GO_SHORTCUTS, 2),
            (GO_APPLICATIONS, 3),
            (ALL_SHORTCUTS, 2),
        ] {
            window.page(0);
            let button = window.state.borrow().controls[&id];
            SendMessageW(button, BM_CLICK, WPARAM(0), LPARAM(0));
            ensure!(
                window.state.borrow().page == page,
                "Home configuration link did not navigate"
            );
        }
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
    b.extend_from_slice(&pixels);
    std::fs::write(path, b).with_context(|| format!("Could not write {}", path.display()))
}
