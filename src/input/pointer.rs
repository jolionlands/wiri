//! Bindable pointer triggers. Windows reports precision-touchpad scrolling through the
//! same wheel stream, so TouchpadScroll names are aliases, not a device identity claim.
use super::{
    keyboard::{bind_may_fire, BindOptions},
    Action,
};
use crate::config::Config;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tracing::info;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trigger {
    Button(u8),
    Wheel(bool, bool),
    /// niri `TabletStylusButton1-3`: the pen's buttons, as far as Windows promotes them to
    /// mouse input (see [`super::touchpen::stylus_button`]).
    Stylus(u8),
} // horizontal, positive
pub fn parse_trigger(name: &str) -> Option<Trigger> {
    Some(match name.to_ascii_lowercase().as_str() {
        "mouseleft" => Trigger::Button(0),
        "mouseright" => Trigger::Button(1),
        "mousemiddle" => Trigger::Button(2),
        "mouseback" => Trigger::Button(3),
        "mouseforward" => Trigger::Button(4),
        "wheelscrollup" | "touchpadscrollup" => Trigger::Wheel(false, true),
        "wheelscrolldown" | "touchpadscrolldown" => Trigger::Wheel(false, false),
        "wheelscrollleft" | "touchpadscrollleft" => Trigger::Wheel(true, false),
        "wheelscrollright" | "touchpadscrollright" => Trigger::Wheel(true, true),
        "tabletstylusbutton1" => Trigger::Stylus(1),
        "tabletstylusbutton2" => Trigger::Stylus(2),
        "tabletstylusbutton3" => Trigger::Stylus(3),
        _ => return None,
    })
}
/// The pointer binds wiri adds when `binds { extend-defaults true }` (niri's default
/// config binds the same): Mod+wheel switches workspace (with a cooldown so one flick is
/// one step) and Mod+Shift+wheel or a sideways wheel moves the focus between columns.
/// A config bind on the same trigger replaces its default.
pub const DEFAULT_BINDS: &[(&str, &str, Option<u32>)] = &[
    ("Mod+WheelScrollDown", "focus-workspace-down", Some(150)),
    ("Mod+WheelScrollUp", "focus-workspace-up", Some(150)),
    ("Mod+WheelScrollRight", "focus-column-right", None),
    ("Mod+WheelScrollLeft", "focus-column-left", None),
    ("Mod+Shift+WheelScrollDown", "focus-column-right", None),
    ("Mod+Shift+WheelScrollUp", "focus-column-left", None),
];

/// One pointer bind in force: modifiers, trigger, action and its options.
#[derive(Clone, Debug)]
pub struct EffectiveBind {
    pub modifiers: u32,
    pub trigger: Trigger,
    pub action: Action,
    pub cooldown_ms: Option<u32>,
    /// niri `hotkey-overlay-title` (`Some(None)` hides the bind from the guide).
    pub title: Option<Option<String>>,
    pub repeat: bool,
    pub release: bool,
    pub allow_inhibiting: bool,
}

/// The pointer binds `config` puts in force: the built-in [`DEFAULT_BINDS`] when the
/// binds extend the defaults, then the config's own pointer binds (which win).
pub fn effective_binds(config: &Config) -> Vec<EffectiveBind> {
    let mod_key = super::mod_key_flags(&config.input.mod_key).unwrap_or(super::DEFAULT_MOD_KEY);
    let mut out: Vec<EffectiveBind> = Vec::new();
    let mut push = |bind: EffectiveBind| {
        out.retain(|b| (b.modifiers, b.trigger) != (bind.modifiers, bind.trigger));
        out.push(bind);
    };
    if config.binds.extend_defaults {
        for (chord, action, cooldown_ms) in DEFAULT_BINDS {
            let Some((mods, key)) = chord.rsplit_once('+') else {
                continue;
            };
            let mut flags = 0;
            for m in mods.split('+') {
                flags |= match m {
                    "Mod" => mod_key,
                    "Shift" => super::MOD_SHIFT,
                    "Ctrl" => super::MOD_CTRL,
                    "Alt" => super::MOD_ALT,
                    _ => 0,
                };
            }
            let (Some(trigger), Some(action)) =
                (parse_trigger(key), super::parse_action_name(action, &[]))
            else {
                continue;
            };
            push(EffectiveBind {
                modifiers: flags,
                trigger,
                action,
                cooldown_ms: *cooldown_ms,
                title: None,
                repeat: true,
                release: false,
                allow_inhibiting: true,
            });
        }
    }
    for b in &config.binds.hotkeys {
        let (Some(trigger), Ok(modifiers), Some(action)) = (
            parse_trigger(&b.key),
            b.resolve_modifiers(mod_key),
            b.parse_action(),
        ) else {
            continue;
        };
        push(EffectiveBind {
            modifiers,
            trigger,
            action,
            cooldown_ms: b.cooldown_ms,
            title: b.hotkey_overlay_title.clone(),
            repeat: b.repeat,
            release: b.release,
            allow_inhibiting: b.allow_inhibiting,
        });
    }
    out
}

#[derive(Clone)]
struct Bind {
    action: Action,
    options: BindOptions,
    last: Option<Instant>,
}
impl Bind {
    fn fire(&mut self, now: Instant) -> Option<Action> {
        if !bind_may_fire(&self.options, false, self.last, now) {
            return None;
        }
        self.last = Some(now);
        Some(self.action.clone())
    }
}
#[derive(Default)]
pub struct PointerEngine {
    binds: HashMap<(u32, Trigger), Bind>,
    captured: HashMap<u8, ((u32, Trigger), Bind)>,
    down: [bool; 5],
    gesture: [bool; 5],
    residual: [i32; 2],
    residual_mods: Option<u32>,
    pub mod_key: u32,
    natural: bool,
}
impl PointerEngine {
    pub fn configure(&mut self, config: &Config) {
        self.mod_key =
            super::mod_key_flags(&config.input.mod_key).unwrap_or(super::DEFAULT_MOD_KEY);
        self.natural = config.input.mouse_scroll.natural;
        self.binds.clear();
        self.residual = [0; 2];
        self.residual_mods = None;
        let mut stylus = 0;
        for b in effective_binds(config) {
            if matches!(b.trigger, Trigger::Stylus(_)) {
                stylus += 1;
            }
            self.binds.insert(
                (b.modifiers, b.trigger),
                Bind {
                    action: b.action,
                    options: BindOptions {
                        no_repeat: !b.repeat,
                        release: b.release,
                        allow_inhibiting: b.allow_inhibiting,
                        cooldown: b.cooldown_ms.map(|ms| Duration::from_millis(ms as u64)),
                        title: b.title,
                        overlay_uses_compositor_mod: false,
                    },
                    last: None,
                },
            );
        }
        if stylus > 0 {
            // What the live harness looks for: the binds were decoded and registered.  Windows
            // only delivers promoted pen mouse events, so this is not a hardware claim.
            info!(
                "Tablet stylus binds: {} registered (promoted pen mouse events only; no raw WM_POINTER without UIAccess)",
                stylus
            );
        }
    }
    pub fn capture_gesture(&mut self, button: u8) {
        self.gesture[button as usize] = true;
    }
    /// Paired suppression survives modifier-first release and reload.
    pub fn button(
        &mut self,
        mods: u32,
        button: u8,
        pressed: bool,
        now: Instant,
    ) -> (bool, Vec<Action>) {
        self.button_with_stylus(mods, button, None, pressed, now)
    }

    /// The same, with the stylus button a promoted pen event stands for (if any).  Pairing is
    /// still keyed by the promoted mouse button, so a consumed stylus press also consumes its
    /// release even after the modifier is let go or the config is reloaded.
    pub fn button_with_stylus(
        &mut self,
        mods: u32,
        button: u8,
        stylus: Option<u8>,
        pressed: bool,
        now: Instant,
    ) -> (bool, Vec<Action>) {
        let Some(down) = self.down.get_mut(button as usize) else {
            return (false, vec![]);
        };
        let repeated = *down;
        *down = pressed;
        if !pressed {
            if std::mem::take(&mut self.gesture[button as usize]) {
                return (true, vec![]);
            }
            if let Some((key, mut b)) = self.captured.remove(&button) {
                let a = if b.options.release { b.fire(now) } else { None };
                if let Some(current) = self.binds.get_mut(&key) {
                    current.last = b.last;
                }
                return (true, a.into_iter().collect());
            }
        } else if self.captured.contains_key(&button) {
            return (true, vec![]);
        } else if !repeated {
            // A stylus bind wins over the plain mouse button the pen event was promoted to;
            // an unbound pen button keeps behaving like the mouse button it looks like.
            let stylus_key = stylus
                .map(|stylus| (mods, Trigger::Stylus(stylus)))
                .filter(|key| self.binds.contains_key(key));
            let key = stylus_key.unwrap_or((mods, Trigger::Button(button)));
            if let Some(b) = self.binds.get_mut(&key) {
                let a = if b.options.release { None } else { b.fire(now) };
                self.captured.insert(button, (key, b.clone()));
                return (true, a.into_iter().collect());
            }
        }
        (false, vec![])
    }
    /// Consume both directions only on a bound axis, including sub-tick deltas.
    pub fn wheel(
        &mut self,
        mods: u32,
        horizontal: bool,
        delta: i32,
        now: Instant,
    ) -> (bool, Vec<Action>) {
        let axis = horizontal as usize;
        if self.residual_mods != Some(mods) {
            self.residual = [0; 2];
            self.residual_mods = Some(mods);
        }
        if ![true, false].iter().any(|p| {
            self.binds
                .contains_key(&(mods, Trigger::Wheel(horizontal, *p)))
        }) {
            self.residual[axis] = 0;
            return (false, vec![]);
        }
        let delta = if self.natural { -delta } else { delta };
        self.residual[axis] = self.residual[axis].saturating_add(delta);
        let ticks = self.residual[axis] / 120;
        self.residual[axis] %= 120;
        let mut actions = Vec::new();
        if let Some(b) = self
            .binds
            .get_mut(&(mods, Trigger::Wheel(horizontal, ticks > 0)))
        {
            // Physical wheel packets are bounded by the Win32 signed 16-bit delta.
            for _ in 0..ticks.unsigned_abs().min(273) {
                if let Some(a) = b.fire(now) {
                    actions.push(a);
                }
            }
        }
        (true, actions)
    }
}
pub static ENGINE: LazyLock<Mutex<PointerEngine>> =
    LazyLock::new(|| Mutex::new(PointerEngine::default()));

#[cfg(test)]
mod natural_origin_parity_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_defaults_bind_the_wheel_and_config_binds_win() {
        let parse = |text: &str| crate::config::parse_kdl_config(text).unwrap();
        let none = effective_binds(&parse("binds { extend-defaults false; }"));
        assert!(none.is_empty());
        let defaults = effective_binds(&parse("binds { extend-defaults true; }"));
        assert_eq!(defaults.len(), DEFAULT_BINDS.len());
        let down = defaults
            .iter()
            .find(|b| {
                b.trigger == Trigger::Wheel(false, false)
                    && b.modifiers == super::super::DEFAULT_MOD_KEY
            })
            .unwrap();
        assert_eq!(down.action, Action::FocusWorkspaceNext);
        assert_eq!(down.cooldown_ms, Some(150));
        let mine = effective_binds(&parse(
            "binds { extend-defaults true; Mod+WheelScrollDown { close-window; } }",
        ));
        assert_eq!(mine.len(), DEFAULT_BINDS.len());
        let down = mine
            .iter()
            .find(|b| {
                b.trigger == Trigger::Wheel(false, false)
                    && b.modifiers == super::super::DEFAULT_MOD_KEY
            })
            .unwrap();
        assert_eq!(down.action, Action::CloseWindow);
    }
    fn engine(text: &str) -> PointerEngine {
        let d = crate::config::decode::decode_text(text, "", None);
        assert!(!d.has_errors(), "{:?}", d.issues);
        let mut e = PointerEngine::default();
        e.configure(&d.config);
        e
    }
    #[test]
    fn unbound_mod_wheel_always_passes() {
        let mut e = engine("");
        let t = Instant::now();
        for mods in [0, 1, 3, 8] {
            for axis in [false, true] {
                assert_eq!(e.wheel(mods, axis, 120, t), (false, vec![]));
            }
        }
    }
    #[test]
    fn gesture_up_stays_captured_after_cancel_reload_and_mod_release() {
        let mut e = engine("");
        let t = Instant::now();
        e.button(3, 0, true, t);
        e.capture_gesture(0);
        e.configure(&Config::default());
        assert_eq!(e.button(0, 0, false, t), (true, vec![]));
        assert_eq!(e.button(0, 0, true, t), (false, vec![]));
        assert_eq!(e.button(0, 0, false, t), (false, vec![]));
    }
    #[test]
    fn all_trigger_names_and_touchpad_aliases() {
        for name in [
            "MouseLeft",
            "MouseRight",
            "MouseMiddle",
            "MouseBack",
            "MouseForward",
            "WheelScrollUp",
            "WheelScrollDown",
            "WheelScrollLeft",
            "WheelScrollRight",
            "TouchpadScrollUp",
            "TouchpadScrollDown",
            "TouchpadScrollLeft",
            "TouchpadScrollRight",
        ] {
            assert!(parse_trigger(name).is_some(), "{name}");
        }
        assert_eq!(parse_trigger("F9"), None);
    }

    #[test]
    fn stylus_trigger_names_are_decoded_case_insensitively_and_only_for_one_to_three() {
        for (name, expected) in [
            ("TabletStylusButton1", Trigger::Stylus(1)),
            ("tabletstylusbutton2", Trigger::Stylus(2)),
            ("TABLETSTYLUSBUTTON3", Trigger::Stylus(3)),
        ] {
            assert_eq!(parse_trigger(name), Some(expected), "{name}");
        }
        assert_eq!(parse_trigger("TabletStylusButton0"), None);
        assert_eq!(parse_trigger("TabletStylusButton4"), None);
    }

    #[test]
    fn a_pen_barrel_button_runs_its_stylus_bind_and_pairs_the_release() {
        let mut e = engine(
            "binds {\n    extend-defaults false;\n    Mod+TabletStylusButton2 { refresh; }\n    Mod+MouseRight { close-window; }\n}\n",
        );
        let t = Instant::now();
        // Windows promotes the pen's barrel button to the right mouse button; the stylus bind
        // wins over the mouse bind and the press is consumed.
        assert_eq!(
            e.button_with_stylus(3, 1, Some(2), true, t),
            (true, vec![Action::Refresh])
        );
        // The release is still paired, even with the modifier already let go.
        assert_eq!(
            e.button_with_stylus(0, 1, Some(2), false, t),
            (true, vec![])
        );
        // An ordinary right click is the mouse bind again.
        assert_eq!(
            e.button_with_stylus(3, 1, None, true, t),
            (true, vec![Action::CloseWindow])
        );
        assert_eq!(e.button_with_stylus(3, 1, None, false, t), (true, vec![]));
    }

    #[test]
    fn an_unbound_pen_button_behaves_like_the_mouse_button_it_was_promoted_to() {
        let mut e = engine(
            "binds {\n    extend-defaults false;\n    Mod+MouseRight { close-window; }\n}\n",
        );
        let t = Instant::now();
        assert_eq!(
            e.button_with_stylus(3, 1, Some(2), true, t),
            (true, vec![Action::CloseWindow])
        );
        // A stylus bind that is configured but for another button leaves the mouse bind alone.
        let mut e = engine(
            "binds {\n    extend-defaults false;\n    Mod+TabletStylusButton3 { refresh; }\n    Mod+MouseLeft { close-window; }\n}\n",
        );
        assert_eq!(
            e.button_with_stylus(3, 0, Some(1), true, t),
            (true, vec![Action::CloseWindow])
        );
    }
    #[test]
    fn buttons_override_gestures_and_pair_release_after_modifier_up() {
        let mut e = engine("binds { Mod+MouseLeft { refresh; } }");
        let t = Instant::now();
        assert_eq!(e.button(3, 0, true, t), (true, vec![Action::Refresh]));
        assert_eq!(e.button(0, 0, false, t), (true, vec![]));
        assert_eq!(e.button(0, 0, true, t), (false, vec![]));
        assert_eq!(e.button(0, 0, false, t), (false, vec![]));
    }
    #[test]
    fn scroll_axis_consumption_and_fractional_accumulation() {
        let mut e = engine("binds { extend-defaults false; Ctrl+WheelScrollUp { refresh; } }");
        let t = Instant::now();
        assert_eq!(e.wheel(2, true, 120, t), (false, vec![]));
        assert_eq!(e.wheel(2, false, 40, t), (true, vec![]));
        assert_eq!(e.wheel(2, false, 40, t), (true, vec![]));
        assert_eq!(e.wheel(2, false, 40, t), (true, vec![Action::Refresh]));
        assert_eq!(e.wheel(2, false, -120, t), (true, vec![]));
        assert_eq!(e.wheel(0, false, 120, t), (false, vec![]));
    }
    #[test]
    fn wheel_cooldown_natural_direction_and_mod_reset() {
        let mut e=engine("input { mouse { natural-scroll; }; }\nbinds { extend-defaults false; Ctrl+WheelScrollUp cooldown-ms=500 { refresh; } }");
        let t = Instant::now();
        assert_eq!(e.wheel(2, false, -120, t), (true, vec![Action::Refresh]));
        assert_eq!(e.wheel(2, false, -120, t), (true, vec![]));
        assert_eq!(
            e.wheel(2, false, -120, t + Duration::from_millis(500)),
            (true, vec![Action::Refresh])
        );
        e.wheel(2, false, -60, t);
        e.wheel(0, false, -60, t);
        assert!(e.wheel(2, false, -60, t).1.is_empty());
    }
    #[test]
    fn button_release_binding_and_reload_pairing() {
        let mut e = engine("binds { Ctrl+MouseMiddle on-release=true { refresh; } }");
        let t = Instant::now();
        assert_eq!(e.button(2, 2, true, t), (true, vec![]));
        e.configure(&Config::default());
        assert_eq!(e.button(0, 2, false, t), (true, vec![Action::Refresh]));
    }
}
