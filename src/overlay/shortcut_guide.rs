//! The shortcut guide: every bound key, grouped by what it does, in plain words.
//!
//! One model feeds the on-screen guide (`show-hotkey-overlay`, Mod+Shift+/ by default)
//! and Wiri Settings, so both always describe the same keys.  Rows come only from
//! bindings the manager really uses.  A pair that shares its modifiers (focus left and
//! right) becomes one row with both keys, and a run of numbered workspaces becomes one
//! `1–9` key.  `hotkey-overlay-title` still works as in niri: a title replaces the row's
//! words and `null` hides the bind.
use crate::input::{
    Action, FocusAction, MonitorAction, MonitorTarget, SizeChange, WorkspaceAction, WorkspaceRef,
    MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN,
};

/// One bound key as the guide sees it.
#[derive(Debug, Clone)]
pub struct Binding {
    pub modifiers: u32,
    pub vk: u32,
    pub action: Action,
    /// niri's `hotkey-overlay-title`: `Some(Some(text))` replaces the words, `Some(None)`
    /// hides the bind.
    pub title: Option<Option<String>>,
}

/// The keys of one chord: modifier caps (`Mod`, `Shift`, ...) and one or more
/// alternative main keys (`←` and `→` for a pair, `1–9` for a workspace run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub mods: Vec<&'static str>,
    pub keys: Vec<String>,
}

impl Chord {
    /// Plain text for logs, screen readers and text-only views: `Mod+Shift+← / →`.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for m in &self.mods {
            out.push_str(m);
            out.push('+');
        }
        out.push_str(&self.keys.join(" / "));
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    /// A custom title's Pango markup as styled runs (bold, italic, colour...), painted
    /// in place of `label`; `None` for plain words.  `label` is the same text unstyled.
    pub runs: Option<Vec<crate::overlay::pango_markup::Run>>,
    /// Usually one chord; two when the same thing has two key sets (for example
    /// Mod+Shift+H / L and Mod+- / =).
    pub chords: Vec<Chord>,
}

impl Row {
    pub fn keys_text(&self) -> String {
        self.chords
            .iter()
            .map(Chord::text)
            .collect::<Vec<_>>()
            .join("  or  ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    pub rows: Vec<Row>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guide {
    /// What `Mod` stands for, as key caps (`["Ctrl", "Alt"]`); empty when no bind uses it.
    pub mod_keys: Vec<&'static str>,
    pub sections: Vec<Section>,
}

impl Guide {
    pub fn row_count(&self) -> usize {
        self.sections.iter().map(|s| s.rows.len()).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.row_count() == 0
    }
    /// The first row whose label starts with `label`, for tests and Home's short list.
    pub fn find(&self, label: &str) -> Option<&Row> {
        self.sections
            .iter()
            .flat_map(|s| &s.rows)
            .find(|r| r.label.starts_with(label))
    }
    /// The whole guide as text, one row per line (screen readers, logs, Settings fallback).
    pub fn text(&self) -> String {
        let mut out = String::new();
        if !self.mod_keys.is_empty() {
            out.push_str(&format!("Mod is {}\n", self.mod_keys.join(" + ")));
        }
        for section in &self.sections {
            out.push_str(&format!("\n{}\n", section.title));
            for row in &section.rows {
                out.push_str(&format!("{}  {}\n", row.label, row.keys_text()));
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Focus,
    Workspaces,
    Move,
    Size,
    Window,
    Launch,
    Wiri,
    More,
}

impl Group {
    const ALL: [Group; 8] = [
        Group::Focus,
        Group::Workspaces,
        Group::Move,
        Group::Size,
        Group::Window,
        Group::Launch,
        Group::Wiri,
        Group::More,
    ];
    fn title(self) -> &'static str {
        match self {
            Group::Focus => "Focus",
            Group::Workspaces => "Workspaces",
            Group::Move => "Move",
            Group::Size => "Size",
            Group::Window => "Window",
            Group::Launch => "Launch and capture",
            Group::Wiri => "Wiri",
            Group::More => "More",
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    /// One action; several keys for it are alternatives.
    One(&'static str),
    /// Two directions: the words for both, then for each alone.
    Pair(&'static str, [&'static str; 2]),
    /// A numbered family (workspace 1, 2, ...): the words for the run and for one
    /// (`{}` is the number).
    Numbered(&'static str, &'static str),
}

struct Entry {
    group: Group,
    kind: Kind,
}

/// The guide's catalogue, in display order inside each section.  `slot` maps an
/// action to its entry and variant (direction, or the workspace number).
const ENTRIES: &[Entry] = &[
    // Focus
    e(
        Group::Focus,
        Kind::Pair("Focus left / right", ["Focus left", "Focus right"]),
    ),
    e(
        Group::Focus,
        Kind::Pair("Focus up / down", ["Focus up", "Focus down"]),
    ),
    e(
        Group::Focus,
        Kind::Pair("First / last column", ["First column", "Last column"]),
    ),
    e(Group::Focus, Kind::One("Previous window")),
    e(
        Group::Focus,
        Kind::Pair("Scroll left / right", ["Scroll left", "Scroll right"]),
    ),
    e(
        Group::Focus,
        Kind::Pair(
            "Focus display left / right",
            ["Focus display left", "Focus display right"],
        ),
    ),
    e(Group::Focus, Kind::One("Switch floating / tiled focus")),
    // Workspaces
    e(
        Group::Workspaces,
        Kind::Numbered("Go to workspace", "Go to workspace {}"),
    ),
    e(
        Group::Workspaces,
        Kind::Pair("Workspace up / down", ["Workspace up", "Workspace down"]),
    ),
    e(Group::Workspaces, Kind::One("Last used workspace")),
    e(
        Group::Workspaces,
        Kind::Numbered("Send window to workspace", "Send window to workspace {}"),
    ),
    e(
        Group::Workspaces,
        Kind::Pair(
            "Column to workspace up / down",
            ["Column to workspace up", "Column to workspace down"],
        ),
    ),
    e(
        Group::Workspaces,
        Kind::Pair(
            "Window to workspace up / down",
            ["Window to workspace up", "Window to workspace down"],
        ),
    ),
    e(
        Group::Workspaces,
        Kind::Pair(
            "Reorder workspace up / down",
            ["Reorder workspace up", "Reorder workspace down"],
        ),
    ),
    e(Group::Workspaces, Kind::One("Overview")),
    e(Group::Workspaces, Kind::One("Open the overview selection")),
    // Move
    e(
        Group::Move,
        Kind::Pair(
            "Move column left / right",
            ["Move column left", "Move column right"],
        ),
    ),
    e(
        Group::Move,
        Kind::Pair(
            "Move window up / down",
            ["Move window up", "Move window down"],
        ),
    ),
    e(
        Group::Move,
        Kind::Pair(
            "Column to start / end",
            ["Column to start", "Column to end"],
        ),
    ),
    e(
        Group::Move,
        Kind::Pair(
            "Pull window in / push out",
            ["Pull next window into column", "Push window out of column"],
        ),
    ),
    e(
        Group::Move,
        Kind::Pair(
            "Window into column left / right",
            ["Window into column left", "Window into column right"],
        ),
    ),
    e(
        Group::Move,
        Kind::Pair(
            "Swap window left / right",
            ["Swap window left", "Swap window right"],
        ),
    ),
    e(Group::Move, Kind::One("Center column")),
    e(Group::Move, Kind::One("Center visible columns")),
    e(
        Group::Move,
        Kind::Pair(
            "Column to display left / right",
            ["Column to display left", "Column to display right"],
        ),
    ),
    e(
        Group::Move,
        Kind::Pair(
            "Window to display left / right",
            ["Window to display left", "Window to display right"],
        ),
    ),
    // Size
    e(Group::Size, Kind::One("Resize with arrow keys")),
    e(Group::Size, Kind::One("Cycle column widths")),
    e(
        Group::Size,
        Kind::Numbered("Column width", "Column width {}"),
    ),
    e(
        Group::Size,
        Kind::Pair("Narrower / wider", ["Narrower", "Wider"]),
    ),
    e(
        Group::Size,
        Kind::Pair("Shorter / taller", ["Shorter", "Taller"]),
    ),
    e(Group::Size, Kind::One("Fill the free width")),
    e(Group::Size, Kind::One("Full-width column")),
    e(Group::Size, Kind::One("Maximize window")),
    e(Group::Size, Kind::One("Fullscreen")),
    e(Group::Size, Kind::One("Cycle window heights")),
    e(Group::Size, Kind::One("Reset window height")),
    // Window
    e(Group::Window, Kind::One("Close window")),
    e(Group::Window, Kind::One("Float or tile")),
    e(Group::Window, Kind::One("Tabbed column")),
    e(
        Group::Window,
        Kind::Pair("Previous / next tab", ["Previous tab", "Next tab"]),
    ),
    e(Group::Window, Kind::One("Always on top")),
    e(Group::Window, Kind::One("Show on every workspace")),
    e(Group::Window, Kind::One("Minimize")),
    e(Group::Window, Kind::One("Rule opacity on / off")),
    e(Group::Window, Kind::One("Cycle window backdrop")),
    // Launch and capture (spawns are added one row each, before these)
    e(Group::Launch, Kind::One("Screenshot")),
    e(Group::Launch, Kind::One("Window screenshot")),
    // Wiri
    e(Group::Wiri, Kind::One("Show shortcut guide")),
    e(Group::Wiri, Kind::One("Open Settings")),
    e(Group::Wiri, Kind::One("Pause Wiri shortcuts")),
    e(Group::Wiri, Kind::One("Reload config")),
    e(Group::Wiri, Kind::One("Quit Wiri")),
];

const fn e(group: Group, kind: Kind) -> Entry {
    Entry { group, kind }
}

/// Index into [`ENTRIES`] by its words, so `slot` reads like the catalogue.
fn entry(words: &str) -> usize {
    ENTRIES
        .iter()
        .position(|e| match e.kind {
            Kind::One(w) | Kind::Pair(w, _) | Kind::Numbered(w, _) => w == words,
        })
        .unwrap_or_else(|| panic!("no guide entry {words}"))
}

/// Which catalogue entry and variant an action is.  Variant 0 / 1 are the two
/// directions of a pair (left before right, up before down); numbered entries use
/// the number (a column width uses its per-mille value).
fn slot(action: &Action) -> Option<(usize, u32)> {
    use Action as A;
    let pair = |words: &str, second: bool| Some((entry(words), u32::from(second)));
    let one = |words: &str| Some((entry(words), 0));
    match action {
        A::FocusColumnLeft => pair("Focus left / right", false),
        A::FocusColumnRight => pair("Focus left / right", true),
        A::FocusUp => pair("Focus up / down", false),
        A::FocusDown => pair("Focus up / down", true),
        A::FocusColumnFirst => pair("First / last column", false),
        A::FocusColumnLast => pair("First / last column", true),
        A::FocusPrevious | A::LayoutFocus(FocusAction::Previous { .. }) => one("Previous window"),
        A::ScrollLeft => pair("Scroll left / right", false),
        A::ScrollRight => pair("Scroll left / right", true),
        A::FocusMonitorLeft | A::MonitorAction(MonitorAction::Focus(MonitorTarget::Left)) => {
            pair("Focus display left / right", false)
        }
        A::FocusMonitorRight | A::MonitorAction(MonitorAction::Focus(MonitorTarget::Right)) => {
            pair("Focus display left / right", true)
        }
        A::SwitchFocusBetweenFloatingAndTiling => one("Switch floating / tiled focus"),

        A::FocusWorkspace(n) if *n > 0 => Some((entry("Go to workspace"), *n as u32)),
        A::WorkspaceAction(WorkspaceAction::Focus {
            reference: WorkspaceRef::Index(n),
        }) if *n > 0 => Some((entry("Go to workspace"), *n)),
        A::FocusWorkspacePrevious => pair("Workspace up / down", false),
        A::FocusWorkspaceNext => pair("Workspace up / down", true),
        A::FocusWorkspaceLast => one("Last used workspace"),
        A::MoveToWorkspace(n) if *n > 0 => Some((entry("Send window to workspace"), *n as u32)),
        A::WorkspaceAction(WorkspaceAction::MoveWindow {
            reference: WorkspaceRef::Index(n),
            ..
        })
        | A::WorkspaceAction(WorkspaceAction::MoveColumn {
            reference: WorkspaceRef::Index(n),
            ..
        }) if *n > 0 => Some((entry("Send window to workspace"), *n)),
        A::MoveColumnToWorkspaceUp
        | A::WorkspaceAction(WorkspaceAction::MoveColumnRelative { down: false, .. }) => {
            pair("Column to workspace up / down", false)
        }
        A::MoveColumnToWorkspaceDown
        | A::WorkspaceAction(WorkspaceAction::MoveColumnRelative { down: true, .. }) => {
            pair("Column to workspace up / down", true)
        }
        A::MoveWindowUpOrToWorkspaceUp
        | A::WorkspaceAction(WorkspaceAction::MoveWindowRelative { down: false, .. }) => {
            pair("Window to workspace up / down", false)
        }
        A::MoveWindowDownOrToWorkspaceDown
        | A::WorkspaceAction(WorkspaceAction::MoveWindowRelative { down: true, .. }) => {
            pair("Window to workspace up / down", true)
        }
        A::MoveWorkspaceUp => pair("Reorder workspace up / down", false),
        A::MoveWorkspaceDown => pair("Reorder workspace up / down", true),
        A::OverviewToggle | A::OverviewOpen => one("Overview"),
        A::OverviewSelect => one("Open the overview selection"),

        A::MoveColumnLeft | A::MoveColumnLeftOrToMonitorLeft => {
            pair("Move column left / right", false)
        }
        A::MoveColumnRight | A::MoveColumnRightOrToMonitorRight => {
            pair("Move column left / right", true)
        }
        A::MoveWindowUp => pair("Move window up / down", false),
        A::MoveWindowDown => pair("Move window up / down", true),
        A::MoveColumnToFirst => pair("Column to start / end", false),
        A::MoveColumnToLast => pair("Column to start / end", true),
        A::ConsumeWindowIntoColumn => pair("Pull window in / push out", false),
        A::ExpelWindowFromColumn => pair("Pull window in / push out", true),
        A::ConsumeOrExpelWindowLeft => pair("Window into column left / right", false),
        A::ConsumeOrExpelWindowRight => pair("Window into column left / right", true),
        A::SwapWindowLeft => pair("Swap window left / right", false),
        A::SwapWindowRight => pair("Swap window left / right", true),
        A::CenterColumn => one("Center column"),
        A::CenterVisibleColumns => one("Center visible columns"),
        A::MoveColumnToMonitorLeft
        | A::MonitorAction(MonitorAction::MoveColumn(MonitorTarget::Left)) => {
            pair("Column to display left / right", false)
        }
        A::MoveColumnToMonitorRight
        | A::MonitorAction(MonitorAction::MoveColumn(MonitorTarget::Right)) => {
            pair("Column to display left / right", true)
        }
        A::MoveToMonitorLeft
        | A::MonitorAction(MonitorAction::MoveWindow {
            target: MonitorTarget::Left,
            ..
        }) => pair("Window to display left / right", false),
        A::MoveToMonitorRight
        | A::MonitorAction(MonitorAction::MoveWindow {
            target: MonitorTarget::Right,
            ..
        }) => pair("Window to display left / right", true),

        A::EnterResizeMode => one("Resize with arrow keys"),
        A::ColumnWidthPresetCycle | A::WindowWidthPresetCycle => one("Cycle column widths"),
        A::SetColumnWidth(SizeChange::SetProportion(p)) if *p > 0 => {
            Some((entry("Column width"), (*p as u32 + 50) / 100))
        }
        A::ColumnWidthPresetQuarter => Some((entry("Column width"), 250)),
        A::ColumnWidthPresetThird => Some((entry("Column width"), 333)),
        A::ColumnWidthPresetHalf => Some((entry("Column width"), 500)),
        A::ColumnWidthPresetTwoThirds => Some((entry("Column width"), 667)),
        A::ColumnWidthPresetThreeQuarters => Some((entry("Column width"), 750)),
        A::ColumnWidthPresetFull => Some((entry("Column width"), 1000)),
        A::ShrinkColumnWidth | A::ResizeColumnLeft => pair("Narrower / wider", false),
        A::GrowColumnWidth | A::ResizeColumnRight => pair("Narrower / wider", true),
        A::SetColumnWidth(SizeChange::AdjustProportion(d) | SizeChange::AdjustFixed(d)) => {
            pair("Narrower / wider", *d > 0)
        }
        A::ShrinkTileHeight => pair("Shorter / taller", false),
        A::GrowTileHeight => pair("Shorter / taller", true),
        A::SetWindowHeight(SizeChange::AdjustProportion(d) | SizeChange::AdjustFixed(d)) => {
            pair("Shorter / taller", *d > 0)
        }
        A::ExpandColumnToAvailable => one("Fill the free width"),
        A::MaximizeColumn => one("Full-width column"),
        A::MaximizeWindowToEdges | A::Maximize => one("Maximize window"),
        A::ToggleFullscreen => one("Fullscreen"),
        A::WindowHeightPresetCycle => one("Cycle window heights"),
        A::ResetWindowHeight => one("Reset window height"),

        A::CloseWindow => one("Close window"),
        A::ToggleFloating => one("Float or tile"),
        A::ColumnToggleTabbed => one("Tabbed column"),
        A::TabPrev => pair("Previous / next tab", false),
        A::TabNext => pair("Previous / next tab", true),
        A::ToggleAlwaysOnTop => one("Always on top"),
        A::ToggleSticky => one("Show on every workspace"),
        A::Minimize => one("Minimize"),
        A::ToggleWindowRuleOpacity => one("Rule opacity on / off"),
        A::ToggleBackdrop => one("Cycle window backdrop"),

        A::Screenshot | A::ScreenshotScreen | A::ScreenshotUi(_) | A::Capture(_) => {
            one("Screenshot")
        }
        A::ScreenshotWindow | A::WindowScreenshot => one("Window screenshot"),

        A::ShowKeyBindings => one("Show shortcut guide"),
        A::OpenSettings(_) => one("Open Settings"),
        A::ToggleKeyboardShortcutsInhibit => one("Pause Wiri shortcuts"),
        A::System(crate::input::system_actions::SystemAction::LoadConfigFile(_)) => {
            one("Reload config")
        }
        A::Quit | A::System(crate::input::system_actions::SystemAction::Quit { .. }) => {
            one("Quit Wiri")
        }
        _ => None,
    }
}

/// The name a key cap shows for a Win32 virtual key.
/// Pointer triggers ride through [`build`] as codes above every virtual key, so wheel
/// binds group into rows exactly like keys do ([`pointer_section`]).
const POINTER_CODE: u32 = 0x1_0000;

fn pointer_code(trigger: crate::input::pointer::Trigger) -> u32 {
    use crate::input::pointer::Trigger;
    POINTER_CODE
        + match trigger {
            Trigger::Wheel(false, true) => 1,
            Trigger::Wheel(false, false) => 2,
            Trigger::Wheel(true, false) => 3,
            Trigger::Wheel(true, true) => 4,
            Trigger::Button(n) => 0x10 + u32::from(n),
            Trigger::Stylus(n) => 0x20 + u32::from(n),
        }
}

pub fn key_name(vk: u32) -> String {
    match vk {
        v if v == POINTER_CODE + 1 => "Wheel ↑".into(),
        v if v == POINTER_CODE + 2 => "Wheel ↓".into(),
        v if v == POINTER_CODE + 3 => "Wheel ←".into(),
        v if v == POINTER_CODE + 4 => "Wheel →".into(),
        v if (POINTER_CODE + 0x10..POINTER_CODE + 0x20).contains(&v) => {
            match v - POINTER_CODE - 0x10 {
                0 => "Left click",
                1 => "Right click",
                2 => "Middle click",
                3 => "Back button",
                _ => "Forward button",
            }
            .into()
        }
        v if v > POINTER_CODE + 0x20 => format!("Pen button {}", v - POINTER_CODE - 0x20),
        0x25 => "←".into(),
        0x26 => "↑".into(),
        0x27 => "→".into(),
        0x28 => "↓".into(),
        0x0D => "Enter".into(),
        0x20 => "Space".into(),
        0x09 => "Tab".into(),
        0x1B => "Esc".into(),
        0x08 => "Backspace".into(),
        0x2E => "Del".into(),
        0x2D => "Ins".into(),
        0x21 => "PgUp".into(),
        0x22 => "PgDn".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x2C => "PrtSc".into(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        _ => crate::ipc::server::format_chord(0, vk),
    }
}

fn mod_caps(mask: u32) -> Vec<&'static str> {
    let mut caps = Vec::new();
    for (bit, name) in [
        (MOD_CTRL, "Ctrl"),
        (MOD_ALT, "Alt"),
        (MOD_SHIFT, "Shift"),
        (MOD_WIN, "Win"),
    ] {
        if mask & bit != 0 {
            caps.push(name);
        }
    }
    caps
}

/// Modifier caps for a chord: `Mod` for the configured prefix, then whatever is extra.
fn chord_mods(modifiers: u32, mod_mask: u32) -> Vec<&'static str> {
    if mod_mask != 0 && modifiers & mod_mask == mod_mask {
        let mut caps = vec!["Mod"];
        caps.extend(mod_caps(modifiers & !mod_mask));
        caps
    } else {
        mod_caps(modifiers)
    }
}

/// The words of a numbered variant: a workspace number, or a width in per-mille.
fn numbered_word(entry: usize, variant: u32) -> String {
    if ENTRIES[entry].group == Group::Size {
        match variant {
            333 => "⅓".into(),
            667 => "⅔".into(),
            500 => "½".into(),
            250 => "¼".into(),
            750 => "¾".into(),
            1000 => "100%".into(),
            v if v % 10 == 0 => format!("{}%", v / 10),
            v => format!("{:.1}%", v as f64 / 10.0),
        }
    } else {
        variant.to_string()
    }
}

/// Humanize an action we have no words for: `MoveColumnToIndex(3)` -> "Move column to index 3".
fn humanize(action: &Action) -> String {
    let debug = format!("{action:?}");
    let (name, arg) = match debug.split_once('(') {
        Some((n, rest)) => (n.to_string(), rest.trim_end_matches(')').replace('"', "")),
        None => (
            debug.split_whitespace().next().unwrap_or("").to_string(),
            String::new(),
        ),
    };
    let mut words = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            words.push(' ');
            words.extend(c.to_lowercase());
        } else {
            words.push(c);
        }
    }
    if !arg.is_empty() && arg.len() <= 24 && !arg.contains('{') {
        words.push(' ');
        words.push_str(&arg);
    }
    words
}

/// The program a spawn starts, for "Open ..." rows: `wt.exe` -> "Wt", `"start wt.exe || ..."` -> "Wt".
fn program_name(action: &Action) -> Option<String> {
    let head = match action {
        Action::Spawn(argv) => argv.first()?.clone(),
        Action::SpawnCmd(command) => {
            let mut parts = command.split_whitespace();
            let first = parts.next()?;
            if first.eq_ignore_ascii_case("start") {
                parts.next().unwrap_or(first).to_string()
            } else {
                first.to_string()
            }
        }
        _ => return None,
    };
    let file = head.rsplit(['\\', '/']).next().unwrap_or(&head);
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file);
    let known = match stem.to_ascii_lowercase().as_str() {
        "wt" => "Windows Terminal",
        "powershell" | "pwsh" => "PowerShell",
        "cmd" => "Command Prompt",
        "explorer" => "File Explorer",
        "notepad" => "Notepad",
        "code" => "VS Code",
        _ => "",
    };
    Some(if known.is_empty() {
        let mut c = stem.chars();
        match c.next() {
            Some(f) => f.to_uppercase().chain(c).collect(),
            None => return None,
        }
    } else {
        known.to_string()
    })
}

/// The style of a guide row's words: Segoe UI at the guide's 14 px label size.
pub fn label_style() -> crate::overlay::pango_markup::Style {
    crate::overlay::pango_markup::Style {
        size: 10_752, // 10.5 pt, 14 px at 96 dpi
        ..crate::overlay::pango_markup::Style::overlay_body()
    }
}

/// A custom title's words, and its styled runs when it uses markup.
fn parse_title(title: &str) -> (String, Option<Vec<crate::overlay::pango_markup::Run>>) {
    let parsed = crate::overlay::pango_markup::title(title, &label_style());
    let text = parsed.text();
    (text, parsed.markup.then_some(parsed.runs))
}

/// A bare Escape bound to the overview only fires inside the overview, so it is not
/// a shortcut to list.
fn is_state_gated(b: &Binding) -> bool {
    b.modifiers == 0
        && b.vk == 0x1B
        && matches!(b.action, Action::OverviewToggle | Action::OverviewExit)
}

/// Build the guide from the effective bindings.  `mod_mask` is what `Mod` stands for.
pub fn build(bindings: &[Binding], mod_mask: u32) -> Guide {
    let visible: Vec<&Binding> = bindings
        .iter()
        .filter(|b| !matches!(b.title, Some(None)) && !is_state_gated(b))
        .collect();

    // (group, row) in catalogue order; custom-titled and uncatalogued rows go after
    // the catalogue rows of their group.
    let mut rows: Vec<(Group, usize, Row)> = Vec::new();
    let mut seen_chords: std::collections::HashSet<(u32, u32)> = Default::default();

    // Custom titles: each titled bind is its own row with its own words.
    for b in &visible {
        if let Some(Some(title)) = &b.title {
            if !seen_chords.insert((b.modifiers, b.vk)) {
                continue;
            }
            let group = slot(&b.action).map(|(i, _)| ENTRIES[i].group).unwrap_or(
                if program_name(&b.action).is_some() {
                    Group::Launch
                } else {
                    Group::More
                },
            );
            let order = slot(&b.action).map(|(i, _)| i).unwrap_or(usize::MAX - 1);
            let (label, runs) = parse_title(title);
            rows.push((
                group,
                order,
                Row {
                    label,
                    runs,
                    chords: vec![Chord {
                        mods: chord_mods(b.modifiers, mod_mask),
                        keys: vec![key_name(b.vk)],
                    }],
                },
            ));
        }
    }

    // Catalogue rows.
    for (index, entry) in ENTRIES.iter().enumerate() {
        // (variant, binding) for this entry, in table order.
        let members: Vec<(u32, &Binding)> = visible
            .iter()
            .filter(|b| !seen_chords.contains(&(b.modifiers, b.vk)))
            .filter_map(|b| match slot(&b.action) {
                Some((i, v)) if i == index => Some((v, *b)),
                _ => None,
            })
            .collect();
        if members.is_empty() {
            continue;
        }
        // Group by modifiers, keeping first-seen order.
        let mut groups: Vec<(u32, Vec<(u32, &Binding)>)> = Vec::new();
        for (variant, b) in members {
            match groups.iter_mut().find(|(m, _)| *m == b.modifiers) {
                Some((_, list)) => list.push((variant, b)),
                None => groups.push((b.modifiers, vec![(variant, b)])),
            }
        }
        let mut chords_by_variants: Vec<(Vec<u32>, Chord)> = Vec::new();
        for (mods, mut list) in groups {
            let caps = chord_mods(mods, mod_mask);
            match entry.kind {
                Kind::One(_) => {
                    let mut keys: Vec<String> = Vec::new();
                    for (_, b) in &list {
                        let name = key_name(b.vk);
                        if !keys.contains(&name) && keys.len() < 3 {
                            keys.push(name);
                        }
                    }
                    chords_by_variants.push((vec![0], Chord { mods: caps, keys }));
                }
                Kind::Pair(..) => {
                    list.sort_by_key(|(v, _)| *v);
                    list.dedup_by_key(|(v, _)| *v);
                    let variants = list.iter().map(|(v, _)| *v).collect();
                    let keys = list.iter().map(|(_, b)| key_name(b.vk)).collect();
                    chords_by_variants.push((variants, Chord { mods: caps, keys }));
                }
                Kind::Numbered(..) => {
                    list.sort_by_key(|(v, _)| *v);
                    list.dedup_by_key(|(v, _)| *v);
                    let variants: Vec<u32> = list.iter().map(|(v, _)| *v).collect();
                    let digits_run = entry.group == Group::Workspaces
                        && list.len() >= 3
                        && list
                            .iter()
                            .enumerate()
                            .all(|(i, (v, b))| *v == i as u32 + 1 && b.vk == 0x31 + i as u32);
                    let keys = if digits_run {
                        vec![format!("1–{}", list.len())]
                    } else {
                        list.iter().map(|(_, b)| key_name(b.vk)).collect()
                    };
                    chords_by_variants.push((variants, Chord { mods: caps, keys }));
                }
            }
        }
        // Chords that cover the same variants share a row ("or"); others get their own.
        let mut merged: Vec<(Vec<u32>, Vec<Chord>)> = Vec::new();
        for (variants, chord) in chords_by_variants {
            match merged.iter_mut().find(|(v, _)| *v == variants) {
                Some((_, chords)) => chords.push(chord),
                None => merged.push((variants, vec![chord])),
            }
        }
        for (variants, chords) in merged {
            let label = match entry.kind {
                Kind::One(words) => words.to_string(),
                Kind::Pair(both, single) => {
                    if variants.len() >= 2 {
                        both.to_string()
                    } else {
                        single[variants[0].min(1) as usize].to_string()
                    }
                }
                Kind::Numbered(run, one) => {
                    if entry.group == Group::Size {
                        let words: Vec<String> =
                            variants.iter().map(|v| numbered_word(index, *v)).collect();
                        format!("{run} {}", words.join(" / "))
                    } else if variants.len() >= 2 {
                        run.to_string()
                    } else {
                        one.replace("{}", &numbered_word(index, variants[0]))
                    }
                }
            };
            rows.push((
                entry.group,
                index,
                Row {
                    label,
                    runs: None,
                    chords,
                },
            ));
        }
    }

    // Spawns without a title: "Open <program>".
    for b in &visible {
        if matches!(b.title, Some(Some(_))) || seen_chords.contains(&(b.modifiers, b.vk)) {
            continue;
        }
        if let Some(program) = program_name(&b.action) {
            rows.push((
                Group::Launch,
                0,
                Row {
                    label: format!("Open {program}"),
                    runs: None,
                    chords: vec![Chord {
                        mods: chord_mods(b.modifiers, mod_mask),
                        keys: vec![key_name(b.vk)],
                    }],
                },
            ));
        }
    }

    // Anything else, so the guide really lists every key.
    for b in &visible {
        if matches!(b.title, Some(Some(_)))
            || seen_chords.contains(&(b.modifiers, b.vk))
            || slot(&b.action).is_some()
            || program_name(&b.action).is_some()
        {
            continue;
        }
        rows.push((
            Group::More,
            usize::MAX,
            Row {
                label: humanize(&b.action),
                runs: None,
                chords: vec![Chord {
                    mods: chord_mods(b.modifiers, mod_mask),
                    keys: vec![key_name(b.vk)],
                }],
            },
        ));
    }

    // Stable sort keeps insertion order inside one catalogue position.
    rows.sort_by_key(|(group, order, _)| (*group, *order));
    let mut sections: Vec<Section> = Vec::new();
    for group in Group::ALL {
        let group_rows: Vec<Row> = rows
            .iter()
            .filter(|(g, _, _)| *g == group)
            .map(|(_, _, r)| r.clone())
            .collect();
        if !group_rows.is_empty() {
            sections.push(Section {
                title: group.title(),
                rows: group_rows,
            });
        }
    }
    let uses_mod = visible
        .iter()
        .any(|b| mod_mask != 0 && b.modifiers & mod_mask == mod_mask);
    Guide {
        mod_keys: if uses_mod {
            mod_caps(mod_mask)
        } else {
            Vec::new()
        },
        sections,
    }
}

/// The "Mouse and touchpad" section: the pointer binds in force (the built-in wheel
/// defaults and the config's own, grouped like keys), the touchpad swipes when they are
/// on, Mod+middle-drag and the overview hot corners.  `None` when there is nothing.
pub fn pointer_section(config: &crate::config::Config) -> Option<Section> {
    let mod_mask =
        crate::input::mod_key_flags(&config.input.mod_key).unwrap_or(crate::input::DEFAULT_MOD_KEY);
    let bindings: Vec<Binding> = crate::input::pointer::effective_binds(config)
        .into_iter()
        .map(|b| Binding {
            modifiers: b.modifiers,
            vk: pointer_code(b.trigger),
            action: b.action,
            title: b.title,
        })
        .collect();
    let mut rows: Vec<Row> = build(&bindings, mod_mask)
        .sections
        .into_iter()
        .flat_map(|s| s.rows)
        .collect();
    let gesture = |label: &str, mods: Vec<&'static str>, keys: &[&str]| Row {
        label: label.to_string(),
        runs: None,
        chords: vec![Chord {
            mods,
            keys: keys.iter().map(|k| k.to_string()).collect(),
        }],
    };
    // A gesture doing what a wheel row does joins that row ("or").
    let add = |rows: &mut Vec<Row>, row: Row| match rows.iter_mut().find(|r| r.label == row.label) {
        Some(existing) => existing.chords.extend(row.chords),
        None => rows.push(row),
    };
    if config.input.touchpad_enabled {
        add(
            &mut rows,
            gesture("Scroll the view", vec!["3 fingers"], &["←", "→"]),
        );
        add(
            &mut rows,
            gesture("Workspace up / down", vec!["3 fingers"], &["↑", "↓"]),
        );
        add(
            &mut rows,
            gesture("Overview", vec!["4 fingers"], &["↑", "↓"]),
        );
    }
    // Mod+middle-drag always moves the view (niri's interactive view move).
    rows.push(gesture(
        "Drag the view",
        chord_mods(mod_mask, mod_mask),
        &["Middle drag"],
    ));
    let corners = config.gestures.hot_corners.enabled();
    let names = ["Top-left", "Top-right", "Bottom-left", "Bottom-right"];
    let corner_keys: Vec<&str> = corners
        .iter()
        .zip(names)
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    if !corner_keys.is_empty() {
        let mut row = gesture("Overview (hot corner)", Vec::new(), &corner_keys);
        row.chords[0].keys = corner_keys.iter().map(|k| format!("{k} corner")).collect();
        rows.push(row);
    }
    (!rows.is_empty()).then_some(Section {
        title: "Mouse and touchpad",
        rows,
    })
}

/// `guide` with the [`pointer_section`] of `config` after its key sections.
pub fn with_pointer_section(mut guide: Guide, config: &crate::config::Config) -> Guide {
    if let Some(section) = pointer_section(config) {
        if guide.mod_keys.is_empty() {
            let mod_mask = crate::input::mod_key_flags(&config.input.mod_key)
                .unwrap_or(crate::input::DEFAULT_MOD_KEY);
            if section
                .rows
                .iter()
                .any(|r| r.chords.iter().any(|c| c.mods.contains(&"Mod")))
            {
                guide.mod_keys = mod_caps(mod_mask);
            }
        }
        guide.sections.push(section);
    }
    guide
}

/// The few rows Home shows first: what people reach for most.
pub fn essentials(guide: &Guide) -> Vec<Row> {
    [
        "Focus left / right",
        "Go to workspace",
        "Move column left / right",
        "Overview",
        "Resize with arrow keys",
        "Fullscreen",
        "Close window",
        "Show shortcut guide",
    ]
    .iter()
    .filter_map(|label| guide.find(label).cloned())
    .collect()
}

/// Plain words for one action on its own ("Focus left", "Go to workspace 3"), or
/// `None` when the guide has no words for it.
pub fn describe(action: &Action) -> Option<String> {
    let (index, variant) = slot(action)?;
    Some(match ENTRIES[index].kind {
        Kind::One(words) => words.to_string(),
        Kind::Pair(_, single) => single[variant.min(1) as usize].to_string(),
        Kind::Numbered(_, one) => one.replace("{}", &numbered_word(index, variant)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mouse_and_touchpad_section_lists_wheel_swipes_drag_and_corner() {
        let config = crate::config::parse_kdl_config(
            "binds { extend-defaults true; }\ninput { touchpad { } }",
        )
        .unwrap();
        let section = pointer_section(&config).expect("a section");
        assert_eq!(section.title, "Mouse and touchpad");
        let row = |label: &str| {
            section
                .rows
                .iter()
                .find(|r| r.label == label)
                .unwrap_or_else(|| panic!("no row {label}: {:?}", section.rows))
        };
        assert_eq!(
            row("Workspace up / down").keys_text(),
            "Mod+Wheel ↑ / Wheel ↓  or  3 fingers+↑ / ↓"
        );
        assert!(row("Focus left / right").keys_text().contains("Wheel ←"));
        assert_eq!(row("Scroll the view").keys_text(), "3 fingers+← / →");
        assert_eq!(row("Overview").keys_text(), "4 fingers+↑ / ↓");
        assert_eq!(row("Drag the view").keys_text(), "Mod+Middle drag");
        assert_eq!(row("Overview (hot corner)").keys_text(), "Top-left corner");
        // Without the defaults or the touchpad only the always-on rows remain.
        let bare = crate::config::parse_kdl_config(
            "binds { extend-defaults false; }\ngestures { hot-corners { off; } }",
        )
        .unwrap();
        let rows: Vec<String> = pointer_section(&bare)
            .unwrap()
            .rows
            .iter()
            .map(|r| r.label.clone())
            .collect();
        assert_eq!(rows, ["Drag the view"]);
    }

    #[test]
    fn single_actions_have_their_own_words() {
        assert_eq!(
            describe(&Action::FocusColumnLeft).as_deref(),
            Some("Focus left")
        );
        assert_eq!(
            describe(&Action::FocusWorkspace(3)).as_deref(),
            Some("Go to workspace 3")
        );
        assert_eq!(
            describe(&Action::ShowKeyBindings).as_deref(),
            Some("Show shortcut guide")
        );
        assert_eq!(describe(&Action::MoveColumnToIndex(2)), None);
    }
    const MOD: u32 = MOD_CTRL | MOD_ALT;

    fn b(modifiers: u32, vk: u32, action: Action) -> Binding {
        Binding {
            modifiers,
            vk,
            action,
            title: None,
        }
    }

    fn defaults() -> Vec<Binding> {
        crate::backend::message_loop::default_hotkeys(
            MOD,
            MOD | MOD_SHIFT,
            Action::Spawn(vec!["wt.exe".into()]),
        )
        .into_iter()
        .map(|(m, v, a)| b(m, v, a))
        .collect()
    }

    #[test]
    fn every_catalogue_word_is_unique_and_resolvable() {
        for (i, e) in ENTRIES.iter().enumerate() {
            let words = match e.kind {
                Kind::One(w) | Kind::Pair(w, _) | Kind::Numbered(w, _) => w,
            };
            assert_eq!(entry(words), i, "{words} is listed twice");
        }
    }

    #[test]
    fn pairs_share_one_row_with_both_keys() {
        let g = build(
            &[
                b(MOD, 0x25, Action::FocusColumnLeft),
                b(MOD, 0x27, Action::FocusColumnRight),
            ],
            MOD,
        );
        let row = g.find("Focus left / right").expect("pair row");
        assert_eq!(row.chords.len(), 1);
        assert_eq!(row.chords[0].mods, vec!["Mod"]);
        assert_eq!(row.chords[0].keys, vec!["←", "→"]);
        assert_eq!(g.mod_keys, vec!["Ctrl", "Alt"]);
    }

    #[test]
    fn a_lone_direction_keeps_its_own_words() {
        let g = build(&[b(MOD, 0x27, Action::FocusColumnRight)], MOD);
        assert!(g.find("Focus right").is_some());
        assert!(g.find("Focus left / right").is_none());
    }

    #[test]
    fn numbered_workspaces_collapse_to_a_run() {
        let binds: Vec<_> = (1..=9)
            .map(|n| b(MOD, 0x30 + n as u32, Action::FocusWorkspace(n)))
            .collect();
        let g = build(&binds, MOD);
        let row = g.find("Go to workspace").unwrap();
        assert_eq!(row.chords[0].keys, vec!["1–9"]);
        assert_eq!(row.chords[0].text(), "Mod+1–9");
    }

    #[test]
    fn extra_modifiers_follow_mod() {
        let g = build(&[b(MOD | MOD_SHIFT, 0x25, Action::MoveColumnLeft)], MOD);
        let row = g.find("Move column left").unwrap();
        assert_eq!(row.chords[0].mods, vec!["Mod", "Shift"]);
    }

    #[test]
    fn two_key_sets_for_one_thing_share_a_row() {
        let g = build(
            &[
                b(MOD | MOD_SHIFT, 0x48, Action::ShrinkColumnWidth),
                b(MOD | MOD_SHIFT, 0x4C, Action::GrowColumnWidth),
                b(MOD, 0xBD, Action::ResizeColumnLeft),
                b(MOD, 0xBB, Action::ResizeColumnRight),
            ],
            MOD,
        );
        let row = g.find("Narrower / wider").unwrap();
        assert_eq!(row.chords.len(), 2);
        assert_eq!(row.keys_text(), "Mod+Shift+H / L  or  Mod+- / =");
    }

    #[test]
    fn titles_replace_words_and_null_hides() {
        let mut titled = b(MOD, 0x0D, Action::SpawnCmd("start wt.exe".into()));
        titled.title = Some(Some("Open a <b>Terminal</b>".into()));
        let mut hidden = b(MOD, 0x51, Action::CloseWindow);
        hidden.title = Some(None);
        let g = build(&[titled, hidden], MOD);
        assert!(g.find("Open a Terminal").is_some());
        assert!(g.find("Close window").is_none());
        // The markup stays as styled runs for the painter: the tag is a bold run.
        let runs = g
            .find("Open a Terminal")
            .unwrap()
            .runs
            .clone()
            .expect("styled runs");
        let bold = runs
            .iter()
            .find(|r| r.text == "Terminal")
            .expect("bold run");
        assert!(bold.style.weight > label_style().weight, "{runs:?}");
        assert_eq!(bold.style.size, label_style().size);
    }

    #[test]
    fn plain_titles_and_catalogue_rows_have_no_runs() {
        let mut titled = b(MOD, 0x0D, Action::SpawnCmd("start wt.exe".into()));
        titled.title = Some(Some("Terminal".into()));
        let g = build(&[titled, b(MOD, 0x51, Action::CloseWindow)], MOD);
        assert!(g.find("Terminal").unwrap().runs.is_none());
        assert!(g.find("Close window").unwrap().runs.is_none());
    }

    #[test]
    fn untitled_spawns_name_their_program() {
        let g = build(
            &[b(
                MOD,
                0x0D,
                Action::SpawnCmd("start wt.exe || start powershell.exe".into()),
            )],
            MOD,
        );
        assert!(g.find("Open Windows Terminal").is_some());
    }

    #[test]
    fn overview_escape_is_not_a_shortcut() {
        let g = build(&[b(0, 0x1B, Action::OverviewToggle)], MOD);
        assert!(g.is_empty());
    }

    #[test]
    fn unknown_actions_still_appear_in_plain_words() {
        let g = build(&[b(MOD, 0x49, Action::MoveColumnToIndex(3))], MOD);
        assert!(g.find("Move column to index 3").is_some(), "{}", g.text());
    }

    #[test]
    fn width_presets_read_as_fractions() {
        let g = build(
            &[
                b(
                    MOD,
                    0xDB,
                    Action::SetColumnWidth(SizeChange::SetProportion(33333)),
                ),
                b(
                    MOD,
                    0xDD,
                    Action::SetColumnWidth(SizeChange::SetProportion(66667)),
                ),
            ],
            MOD,
        );
        let row = g.find("Column width").unwrap();
        assert_eq!(row.label, "Column width ⅓ / ⅔");
        assert_eq!(row.chords[0].keys, vec!["[", "]"]);
    }

    #[test]
    fn the_default_keymap_is_fully_described() {
        let g = build(&defaults(), MOD);
        for label in [
            "Focus left / right",
            "Go to workspace",
            "Send window to workspace",
            "Workspace up / down",
            "Move column left / right",
            "Overview",
            "Resize with arrow keys",
            "Fullscreen",
            "Close window",
            "Show shortcut guide",
            "Quit Wiri",
            "Open Windows Terminal",
        ] {
            assert!(g.find(label).is_some(), "missing {label}:\n{}", g.text());
        }
        assert!(
            g.sections.iter().all(|s| s.title != "More"),
            "a default action has no words:\n{}",
            g.text()
        );
        assert_eq!(essentials(&g).len(), 8);
    }

    #[test]
    fn non_mod_chords_spell_their_modifiers() {
        let g = build(&[b(MOD_WIN, 0x55, Action::CloseWindow)], MOD);
        assert_eq!(g.find("Close window").unwrap().chords[0].mods, vec!["Win"]);
        assert!(g.mod_keys.is_empty());
    }
}
