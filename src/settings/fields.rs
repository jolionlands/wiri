use std::collections::BTreeMap;

use crate::config::{Config, SizeSpec};
use anyhow::{anyhow, bail, ensure, Result};

pub type Values = BTreeMap<String, String>;

#[derive(Clone, Copy)]
pub enum FieldKind {
    Text,
    Boolean,
    Choice(&'static [&'static str]),
}

#[derive(Clone, Copy)]
pub struct FieldSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub page: usize,
    pub kind: FieldKind,
}

pub const FIELDS: &[FieldSpec] = &[
    FieldSpec {
        key: "inner_gaps",
        label: "Gap between windows",
        hint: "Logical pixels, 0–1000",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "outer_gaps",
        label: "Gap at screen edges",
        hint: "Logical pixels, 0–1000",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "column_width_mode",
        label: "Column sizing",
        hint: "Proportional shares the available width",
        page: 1,
        kind: FieldKind::Choice(&["proportional", "fixed"]),
    },
    FieldSpec {
        key: "column_width",
        label: "Column width",
        hint: "Pixels, 80–16384; also sets the proportional minimum",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "default_column_width",
        label: "New-column width",
        hint: "Pixels, percentage (50%), or blank for app default",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "border_width",
        label: "Border width",
        hint: "Pixels, 0–128; 0 hides borders",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "border_color_focused",
        label: "Active border color",
        hint: "Hex color, #RRGGBB or #RRGGBBAA",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "focus_ring_width",
        label: "Focus ring width",
        hint: "Pixels, 0–128; 0 hides the focus ring",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "focus_ring_color",
        label: "Focus ring color",
        hint: "Hex color, #RRGGBB or #RRGGBBAA",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "depth_enabled",
        label: "3D depth",
        hint: "Windows float on shadows, the focused one highest",
        page: 1,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "depth_lift",
        label: "Depth height",
        hint: "0.25–3; 1 is normal, 2 floats twice as high",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "animations_enabled",
        label: "Animate window movement",
        hint: "Switch off to reduce motion",
        page: 1,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "animation_slowdown",
        label: "Animation speed factor",
        hint: "0.1–10; 1 is normal, 2 is twice as slow",
        page: 1,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "mod_key",
        label: "Mod shortcut prefix",
        hint: "Changes shortcuts written with Mod in the config",
        page: 2,
        kind: FieldKind::Choice(&["ctrl-alt", "alt", "ctrl", "super", "win-alt", "ctrl-shift"]),
    },
    FieldSpec {
        key: "focus_follows_mouse",
        label: "Focus follows mouse",
        hint: "Focus the window under the pointer",
        page: 2,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "focus_delay_ms",
        label: "Mouse focus delay",
        hint: "Milliseconds, 0–60000",
        page: 2,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "warp_on_focus",
        label: "Move pointer to focused window",
        hint: "Applies when keyboard focus changes",
        page: 2,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "touchpad_gestures",
        label: "Touchpad swipes",
        hint: "3 and 4 fingers navigate; set Windows’ swipes to Nothing",
        page: 2,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "hot_corner",
        label: "Overview hot corner",
        hint: "Push the pointer into the top-left corner",
        page: 2,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "show_startup_help",
        label: "Show shortcut guide on start",
        hint: "The guide can also be opened with its shortcut",
        page: 2,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "max_visible_columns",
        label: "Columns before scrolling",
        hint: "0–32; 0 allows unlimited columns",
        page: 4,
        kind: FieldKind::Text,
    },
    FieldSpec {
        key: "center_focused_column",
        label: "Center the focused column",
        hint: "Controls the workspace camera",
        page: 4,
        kind: FieldKind::Choice(&["never", "always", "on-overflow"]),
    },
    FieldSpec {
        key: "empty_workspace_above_first",
        label: "Keep an empty workspace above first",
        hint: "Makes the upward workspace action available",
        page: 4,
        kind: FieldKind::Boolean,
    },
    FieldSpec {
        key: "unified_grid",
        label: "Share horizontal position across workspaces",
        hint: "Wiri’s unified-grid layout",
        page: 4,
        kind: FieldKind::Boolean,
    },
];

pub fn initial_values(c: &Config) -> Values {
    let width = match c.layout.default_column_width {
        Some(Some(SizeSpec::Fixed(v))) => v.to_string(),
        Some(Some(SizeSpec::Proportion(v))) => format!("{}%", v * 100.0),
        _ => String::new(),
    };
    [
        ("inner_gaps", c.layout.inner_gaps.to_string()),
        ("outer_gaps", c.layout.outer_gaps.to_string()),
        ("column_width_mode", c.layout.column_width_mode.clone()),
        ("column_width", c.layout.column_width.to_string()),
        ("default_column_width", width),
        ("border_width", c.layout.border_width.to_string()),
        (
            "border_color_focused",
            c.layout.border_color_focused.clone(),
        ),
        ("focus_ring_width", c.layout.focus_ring_width.to_string()),
        ("focus_ring_color", c.layout.focus_ring_color.clone()),
        ("depth_enabled", c.layout.effects.depth.on.to_string()),
        ("depth_lift", c.layout.effects.depth.lift.to_string()),
        ("touchpad_gestures", c.input.touchpad_enabled.to_string()),
        (
            "hot_corner",
            c.gestures.hot_corners.top_left_enabled().to_string(),
        ),
        ("animations_enabled", c.animations.enabled.to_string()),
        ("animation_slowdown", c.animations.slowdown.to_string()),
        ("mod_key", c.input.mod_key.clone()),
        (
            "focus_follows_mouse",
            c.input.focus_follows_mouse.to_string(),
        ),
        ("focus_delay_ms", c.input.focus_delay_ms.to_string()),
        ("warp_on_focus", c.input.warp_on_focus.to_string()),
        (
            "show_startup_help",
            (!c.hotkey_overlay.skip_at_startup).to_string(),
        ),
        (
            "max_visible_columns",
            c.layout.max_visible_columns.to_string(),
        ),
        (
            "center_focused_column",
            c.layout.center_focused_column.clone(),
        ),
        (
            "empty_workspace_above_first",
            c.layout.empty_workspace_above_first.to_string(),
        ),
        ("unified_grid", c.layout.unified_grid.to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

fn number(value: &str, min: f64, max: f64, integer: bool) -> Result<String> {
    let n: f64 = value
        .trim()
        .parse()
        .map_err(|_| anyhow!("Enter a number between {min} and {max}."))?;
    ensure!(
        n.is_finite() && (min..=max).contains(&n) && (!integer || n.fract() == 0.0),
        "Enter {} between {min} and {max}.",
        if integer {
            "a whole number"
        } else {
            "a number"
        }
    );
    Ok(n.to_string())
}

fn boolean(value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("Choose on or off."),
    }
}

pub fn quoted(value: &str) -> String {
    serde_json::to_string(value).expect("string serialization")
}

fn color(value: &str) -> Result<String> {
    let s = value.trim();
    ensure!(
        (s.len() == 7 || s.len() == 9)
            && s.starts_with('#')
            && s[1..].bytes().all(|b| b.is_ascii_hexdigit()),
        "Enter a hex color such as #3381D9."
    );
    Ok(quoted(s))
}

fn block(name: &str, contents: &str) -> String {
    if contents.is_empty() {
        String::new()
    } else {
        format!("{name} {{\n{contents}}}\n")
    }
}

pub fn changed_fragment(before: &Values, after: &Values) -> Result<String> {
    let (mut layout, mut gaps, mut border, mut ring, mut input, mut animations, mut overlay) = (
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
    );
    let (mut depth, mut touchpad, mut corners) = (String::new(), String::new(), String::new());
    for (key, value) in after {
        if before.get(key) == Some(value) {
            continue;
        }
        let field = FIELDS
            .iter()
            .find(|f| f.key == key)
            .ok_or_else(|| anyhow!("Unknown setting {key}"))?;
        let result: Result<()> = (|| {
            match key.as_str() {
                "inner_gaps" | "outer_gaps" => gaps.push_str(&format!(
                    "{} {};\n",
                    if key == "inner_gaps" {
                        "inner"
                    } else {
                        "outer"
                    },
                    number(value, 0.0, 1000.0, false)?
                )),
                "column_width" => layout.push_str(&format!(
                    "column-width {};\n",
                    number(value, 80.0, 16384.0, true)?
                )),
                "default_column_width" => layout.push_str(&format!(
                    "default-column-width {{ {} }}\n",
                    width_spec(value)?
                )),
                "column_width_mode" | "center_focused_column" => {
                    if let FieldKind::Choice(choices) = field.kind {
                        ensure!(choices.contains(&value.as_str()), "Choose a listed value.");
                    }
                    layout.push_str(&format!("{} {};\n", key.replace('_', "-"), quoted(value)));
                }
                "max_visible_columns" => layout.push_str(&format!(
                    "max-visible-columns {};\n",
                    number(value, 0.0, 32.0, true)?
                )),
                "empty_workspace_above_first" | "unified_grid" => {
                    layout.push_str(&format!("{} {};\n", key.replace('_', "-"), boolean(value)?))
                }
                "border_width" => {
                    let width = number(value, 0.0, 128.0, true)?;
                    border.push_str(&format!("width {width};\noff {};\n", width == "0"));
                }
                "border_color_focused" => {
                    border.push_str(&format!("active-color {};\n", color(value)?))
                }
                "focus_ring_width" => {
                    let width = number(value, 0.0, 128.0, true)?;
                    ring.push_str(&format!("width {width};\noff {};\n", width == "0"));
                }
                "focus_ring_color" => ring.push_str(&format!("active-color {};\n", color(value)?)),
                "animations_enabled" => {
                    animations.push_str(&format!("enabled {};\n", boolean(value)?))
                }
                "animation_slowdown" => animations
                    .push_str(&format!("slowdown {};\n", number(value, 0.1, 10.0, false)?)),
                "mod_key" => {
                    if let FieldKind::Choice(choices) = field.kind {
                        ensure!(
                            choices.contains(&value.as_str()),
                            "Choose a listed modifier."
                        );
                    }
                    input.push_str(&format!("mod-key {};\n", quoted(value)));
                }
                "focus_follows_mouse" => {
                    input.push_str(&format!("focus-follows-mouse {};\n", boolean(value)?))
                }
                "focus_delay_ms" => input.push_str(&format!(
                    "focus-delay-ms {};\n",
                    number(value, 0.0, 60000.0, true)?
                )),
                "warp_on_focus" => {
                    input.push_str(&format!("warp-mouse-to-focus {};\n", boolean(value)?))
                }
                "show_startup_help" => {
                    overlay.push_str(&format!("skip-at-startup {};\n", !boolean(value)?))
                }
                // A later `depth {}` block turns depth on unless it says otherwise, so both
                // keys are always written together.
                "depth_enabled" | "depth_lift" => {
                    if depth.is_empty() {
                        let on = boolean(after.get("depth_enabled").map_or("false", |v| v))?;
                        let lift = number(
                            after.get("depth_lift").map_or("1", |v| v.as_str()),
                            0.25,
                            3.0,
                            false,
                        )?;
                        depth.push_str(&format!("on {on};\nlift {lift};\n"));
                    }
                }
                // `touchpad { off }` only clears wiri's swipe opt-in; the device stays on.
                "touchpad_gestures" => {
                    touchpad.push_str(&format!("off {};\n", !boolean(value)?))
                }
                "hot_corner" => corners.push_str(&format!("off {};\n", !boolean(value)?)),
                _ => bail!("Unsupported setting"),
            }
            Ok(())
        })();
        result.map_err(|e| anyhow!("{}: {e}", field.label))?;
    }
    layout.push_str(&block("gaps", &gaps));
    layout.push_str(&block("border", &border));
    layout.push_str(&block("focus-ring", &ring));
    layout.push_str(&block("depth", &depth));
    input.push_str(&block("touchpad", &touchpad));
    let result = format!(
        "{}{}{}{}{}",
        block("layout", &layout),
        block("input", &input),
        block("animations", &animations),
        block("hotkey-overlay", &overlay),
        block("gestures", &block("hot-corners", &corners))
    );
    validate_fragment(&result)?;
    Ok(result)
}

pub fn validate_fragment(fragment: &str) -> Result<()> {
    let decoded = crate::config::decode::decode_text(fragment, "settings", None);
    ensure!(
        !decoded.has_errors(),
        "{}",
        decoded
            .issues
            .iter()
            .map(|i| i.located("settings"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    Ok(())
}

pub const COMMON_ACTIONS: &[&str] = &[
    "focus-column-left",
    "focus-column-right",
    "focus-window-up",
    "focus-window-down",
    "move-column-left",
    "move-column-right",
    "toggle-window-floating",
    "fullscreen-window",
    "maximize-column",
    "show-hotkey-overlay",
    "open-settings",
    "toggle-overview",
    "close-window",
];

/// The same built-in chord table used by the manager, with explicit config
/// chords replacing collisions. This reference also works while Wiri is stopped.
pub fn shortcut_reference(config: &Config) -> String {
    use crate::input::keynames::{ChordIdentity, ChordTrigger};
    let prefix =
        crate::input::mod_key_flags(&config.input.mod_key).unwrap_or(crate::input::DEFAULT_MOD_KEY);
    let mut rows = Vec::new();
    if config.binds.extend_defaults {
        for (mods, key, action) in crate::backend::message_loop::default_hotkeys(
            prefix,
            prefix | crate::input::MOD_SHIFT,
            crate::backend::message_loop::terminal_action_from_config(Some(config)),
        ) {
            rows.push((
                ChordIdentity {
                    modifiers: mods,
                    trigger: ChordTrigger::Key(key),
                },
                crate::ipc::server::format_chord(mods, key),
                format!("{action:?}"),
            ));
        }
    }
    for bind in &config.binds.hotkeys {
        if let Ok(id) = ChordIdentity::new(&bind.modifiers, &bind.key, prefix) {
            rows.retain(|(existing, _, _)| *existing != id);
            rows.push((
                id,
                bind.chord_text(),
                format!("{} {}", bind.command, bind.args.join(" ")),
            ));
        }
    }
    let mut result = format!("Mod = {}\n", config.input.mod_key);
    for (_, chord, action) in rows {
        result.push_str(&format!("{chord}   →   {action}\n"));
    }
    if config.binds.hotkeys.is_empty() && !config.binds.extend_defaults {
        result.push_str("No shortcuts configured. Add common shortcuts below.\n");
    }
    result
}

pub fn shortcut_fragment(
    chord: &str,
    action: &str,
    config: &Config,
    replace: bool,
) -> Result<String> {
    use crate::input::keynames::ChordIdentity;
    ensure!(
        COMMON_ACTIONS.contains(&action),
        "Choose an action from the list."
    );
    let prefix =
        crate::input::mod_key_flags(&config.input.mod_key).unwrap_or(crate::input::DEFAULT_MOD_KEY);
    let identity = ChordIdentity::parse(chord.trim(), prefix)
        .map_err(|e| anyhow!("Invalid shortcut: {e:?}"))?;
    let collision = config
        .binds
        .hotkeys
        .iter()
        .find(|b| ChordIdentity::new(&b.modifiers, &b.key, prefix).ok() == Some(identity));
    if let Some(existing) = collision {
        ensure!(
            replace,
            "{} already runs {}. Select Replace existing shortcut to change it.",
            existing.chord_text(),
            existing.command
        );
    }
    if config.binds.extend_defaults {
        let defaults = crate::backend::message_loop::default_hotkeys(
            prefix,
            prefix | crate::input::MOD_SHIFT,
            crate::input::Action::Spawn(Vec::new()),
        );
        if let crate::input::keynames::ChordTrigger::Key(key) = identity.trigger {
            ensure!(
                replace
                    || !defaults
                        .iter()
                        .any(|(mods, vk, _)| *mods == identity.modifiers && *vk == key),
                "This chord has a built-in action. Select Replace existing shortcut to change it."
            );
        }
    }
    let fragment = format!("binds {{ {} {{ {action}; }}; }}\n", quoted(chord.trim()));
    validate_fragment(&fragment)?;
    Ok(fragment)
}

fn width_spec(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    if let Some(percent) = value.strip_suffix('%') {
        let n = number(percent, 1.0, 100.0, false)?.parse::<f64>()? / 100.0;
        Ok(format!("proportion {n};"))
    } else {
        Ok(format!("fixed {};", number(value, 80.0, 16384.0, true)?))
    }
}

pub fn application_rule(app: &str, floating: bool, workspace: &str, width: &str) -> Result<String> {
    application_rule_with_defaults(app, Some(floating), workspace, width)
}

pub fn rule_properties(floating: Option<bool>, workspace: &str, width: &str) -> Result<String> {
    let mut body = String::new();
    if let Some(value) = floating {
        body.push_str(&format!("open-floating {value};\n"));
    }
    if !workspace.trim().is_empty() {
        body.push_str(&format!(
            "open-on-workspace {};\n",
            quoted(workspace.trim())
        ));
    }
    if !width.trim().is_empty() {
        let width = if width.trim().eq_ignore_ascii_case("app") {
            String::new()
        } else {
            width_spec(width)?
        };
        body.push_str(&format!("default-column-width {{ {width} }}\n"));
    }
    validate_fragment(&format!("window-rule {{ {body} }}"))?;
    Ok(body)
}

pub fn application_rule_with_defaults(
    app: &str,
    floating: Option<bool>,
    workspace: &str,
    width: &str,
) -> Result<String> {
    ensure!(
        !app.trim().is_empty(),
        "Enter an executable name, for example notepad.exe."
    );
    ensure!(
        !app.contains(['\r', '\n', '\0']),
        "Use an executable name on one line."
    );
    let mut body = format!(
        "match app-id={};\n",
        quoted(&format!("(?i)^{}$", regex::escape(app.trim())))
    );
    body.push_str(&rule_properties(floating, workspace, width)?);
    let result = block("window-rule", &body);
    validate_fragment(&result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::decode::decode_text;

    fn compose(source: &str, fragment: &str) -> crate::config::Decoded {
        let dir = std::env::temp_dir().join(format!(
            "wiri-field-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("part.kdl"), fragment).unwrap();
        std::fs::write(
            dir.join("config.kdl"),
            format!("{source}\ninclude \"part.kdl\"\n"),
        )
        .unwrap();
        let decoded = crate::config::decode::decode_file(&dir.join("config.kdl"));
        std::fs::remove_file(dir.join("config.kdl")).unwrap();
        std::fs::remove_file(dir.join("part.kdl")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        decoded
    }

    #[test]
    fn depth_touchpad_and_hot_corner_switches_write_what_they_say() {
        let source = "layout { depth { lift 2; off; } }\ninput { touchpad { off; } }\n";
        let decoded = decode_text(source, "fixture.kdl", None);
        assert!(!decoded.has_errors(), "{:?}", decoded.issues);
        let before = initial_values(&decoded.config);
        assert_eq!(before["depth_enabled"], "false");
        assert_eq!(before["depth_lift"], "2");
        assert_eq!(before["touchpad_gestures"], "false");
        assert_eq!(before["hot_corner"], "true");
        let mut after = before.clone();
        after.insert("depth_enabled".into(), "true".into());
        after.insert("touchpad_gestures".into(), "true".into());
        after.insert("hot_corner".into(), "false".into());
        let fragment = changed_fragment(&before, &after).unwrap();
        let result = compose(source, &fragment);
        assert!(!result.has_errors(), "{:?}", result.issues);
        let depth = &result.config.layout.effects.depth;
        assert!(depth.on);
        assert_eq!(depth.lift, 2.0, "the height is kept");
        assert!(result.config.input.touchpad_enabled);
        assert!(!result.config.gestures.hot_corners.top_left_enabled());
        assert!(!result.config.gestures.enabled, "no drag gestures as a side effect");
        // Changing only the height must not switch depth on.
        let mut height = before.clone();
        height.insert("depth_lift".into(), "1.5".into());
        let fragment = changed_fragment(&before, &height).unwrap();
        let result = compose(source, &fragment);
        assert!(!result.config.layout.effects.depth.on);
        assert_eq!(result.config.layout.effects.depth.lift, 1.5);
        let mut bad = before.clone();
        bad.insert("depth_lift".into(), "9".into());
        assert!(changed_fragment(&before, &bad).is_err());
    }

    #[test]
    fn settings_change_only_requested_layout_value() {
        let source = "layout { gaps { inner 12; outer 7; }; border { width 9; }; }\ninput { focus-delay-ms 53; }\n";
        let decoded = decode_text(source, "fixture.kdl", None);
        assert!(!decoded.has_errors());
        let before = initial_values(&decoded.config);
        let mut after = before.clone();
        after.insert("inner_gaps".into(), "24.5".into());
        let fragment = changed_fragment(&before, &after).unwrap();
        let result = compose(source, &fragment);
        assert!(!result.has_errors(), "{:?}", result.issues);
        assert_eq!(result.config.layout.inner_gaps, 24.5);
        assert_eq!(result.config.layout.outer_gaps, 7.0);
        assert_eq!(result.config.layout.border_width, 9);
        assert_eq!(result.config.input.focus_delay_ms, 53);
        assert!(!fragment.contains("focus-delay"));
    }

    #[test]
    fn settings_reject_invalid_numeric_colors_and_injected_values() {
        let base = initial_values(&Config::default_config());
        for (key, value) in [
            ("inner_gaps", "NaN"),
            ("inner_gaps", "-1"),
            ("inner_gaps", "inf"),
            ("focus_delay_ms", "60001"),
            ("focus_ring_color", "red; quit"),
            ("column_width", "1; input {}"),
            ("animation_slowdown", "0"),
        ] {
            let mut after = base.clone();
            after.insert(key.into(), value.into());
            assert!(changed_fragment(&base, &after).is_err(), "{key}={value}");
        }
        assert_eq!(changed_fragment(&base, &base).unwrap(), "");
    }

    #[test]
    fn settings_fragments_apply_supported_input_and_animation_values() {
        let base = initial_values(&Config::default_config());
        let mut after = base.clone();
        for (key, value) in [
            ("focus_follows_mouse", "true"),
            ("warp_on_focus", "true"),
            ("mod_key", "win-alt"),
            ("animations_enabled", "true"),
            ("animation_slowdown", "2.5"),
        ] {
            after.insert(key.into(), value.into());
        }
        let fragment = changed_fragment(&base, &after).unwrap();
        let result = decode_text(&fragment, "fixture.kdl", None);
        assert!(!result.has_errors(), "{:?}", result.issues);
        assert!(result.config.input.focus_follows_mouse);
        assert!(result.config.input.warp_on_focus);
        assert_eq!(result.config.input.mod_key, "win-alt");
        assert!(result.config.animations.enabled);
        assert_eq!(result.config.animations.slowdown, 2.5);
    }

    #[test]
    fn shortcut_collision_requires_explicit_replace_and_valid_production_chord() {
        let decoded = decode_text(
            "binds { Ctrl+Alt+H { focus-column-left; }; }",
            "fixture.kdl",
            None,
        );
        assert!(!decoded.has_errors());
        assert!(
            shortcut_fragment("Ctrl+Alt+H", "focus-column-right", &decoded.config, false).is_err()
        );
        let fragment =
            shortcut_fragment("Ctrl+Alt+H", "focus-column-right", &decoded.config, true).unwrap();
        let result = compose("binds { Ctrl+Alt+H { focus-column-left; }; }", &fragment);
        assert!(!result.has_errors(), "{:?}", result.issues);
        assert_eq!(result.config.binds.hotkeys.len(), 1);
        assert_eq!(result.config.binds.hotkeys[0].command, "focus-column-right");
        assert!(
            shortcut_fragment("NotAMod+H", "focus-column-left", &decoded.config, false).is_err()
        );
        assert!(
            shortcut_fragment("Ctrl+Alt+H", "quit; spawn hacked", &decoded.config, true).is_err()
        );
    }

    #[test]
    fn application_rule_quotes_literal_executable_and_validates_width() {
        let rule = application_rule("app+[1].exe", true, "Work space", "800").unwrap();
        let decoded = decode_text(&rule, "fixture.kdl", None);
        assert!(!decoded.has_errors(), "{:?}", decoded.issues);
        assert_eq!(decoded.config.window_rules.len(), 1);
        assert_eq!(decoded.config.window_rules[0].open_floating, Some(true));
        assert!(application_rule("", true, "", "").is_err());
        assert!(application_rule("notepad.exe", true, "", "NaN").is_err());
    }

    #[test]
    fn builtin_shortcut_collision_requires_explicit_replace() {
        let mut config = Config::default();
        config.binds.extend_defaults = true;
        assert!(shortcut_fragment("Mod+Left", "focus-column-right", &config, false).is_err());
        assert!(shortcut_fragment("Mod+Left", "focus-column-right", &config, true).is_ok());
    }

    #[test]
    fn width_changes_explicitly_control_visibility_for_disabled_rings() {
        let source = "layout { border { off; }; focus-ring { off; }; }";
        let decoded = decode_text(source, "fixture", None);
        assert!(!decoded.has_errors());
        let before = initial_values(&decoded.config);
        let mut after = before.clone();
        after.insert("border_width".into(), "6".into());
        after.insert("focus_ring_width".into(), "5".into());
        let result = compose(source, &changed_fragment(&before, &after).unwrap());
        assert!(!result.has_errors());
        assert!(!result.config.layout.effects.border.off);
        assert!(!result.config.layout.effects.focus_ring.off);
        assert_eq!(result.config.layout.effects.border.width, 6.0);
        let before = initial_values(&result.config);
        let mut after = before.clone();
        after.insert("border_width".into(), "0".into());
        after.insert("focus_ring_width".into(), "0".into());
        let fragment = changed_fragment(&before, &after).unwrap();
        let result = compose(
            "layout { border { width 6; }; focus-ring { width 5; }; }",
            &fragment,
        );
        assert!(result.config.layout.effects.border.off);
        assert!(result.config.layout.effects.focus_ring.off);
    }

    #[test]
    fn changing_border_color_preserves_advanced_width_and_inactive_paint() {
        let source = "layout { border { width 9; inactive-color \"#112233\"; }; }";
        let decoded = decode_text(source, "fixture", None);
        assert!(!decoded.has_errors());
        let before = initial_values(&decoded.config);
        let mut after = before.clone();
        after.insert("border_color_focused".into(), "#abcdef".into());
        let result = compose(source, &changed_fragment(&before, &after).unwrap());
        assert!(!result.has_errors(), "{:?}", result.issues);
        assert_eq!(result.config.layout.border_width, 9);
        assert_eq!(
            result.config.layout.effects.border.inactive,
            decoded.config.layout.effects.border.inactive
        );
    }
}
