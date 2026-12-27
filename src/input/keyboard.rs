//! Primary keyboard binding state machine, independent of Win32. Modifiers always pass
//! through. A bound key's down/repeats/up are consumed as a pair, even across reloads,
//! inhibition, or releasing its modifiers first. Unbound downs are never captured later.
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use super::Action;

#[derive(Debug, Clone)]
pub struct BindOptions {
    pub no_repeat: bool,
    pub release: bool,
    pub allow_inhibiting: bool,
    pub cooldown: Option<Duration>,
    pub title: Option<Option<String>>,
    /// The config chord contained literal `Mod`, before resolving its Win32 mask.
    pub overlay_uses_compositor_mod: bool,
}
impl Default for BindOptions {
    fn default() -> Self {
        Self {
            no_repeat: false,
            release: false,
            allow_inhibiting: true,
            cooldown: None,
            title: None,
            overlay_uses_compositor_mod: false,
        }
    }
}
pub fn bind_may_fire(
    options: &BindOptions,
    repeat: bool,
    last: Option<Instant>,
    now: Instant,
) -> bool {
    !(options.no_repeat && repeat)
        && !matches!((options.cooldown, last), (Some(d), Some(t)) if now.saturating_duration_since(t) < d)
}

#[derive(Clone)]
struct Binding {
    action: Action,
    options: BindOptions,
    last_fire: Option<Instant>,
}
impl Binding {
    fn fire(&mut self, repeat: bool, now: Instant) -> Option<Action> {
        if !bind_may_fire(&self.options, repeat, self.last_fire, now) {
            return None;
        }
        self.last_fire = Some(now);
        Some(self.action.clone())
    }
}
#[derive(Default)]
pub struct Decision {
    pub consume: bool,
    pub mask_menu: bool,
    pub action: Option<Action>,
    /// The action is the second half of a wiri `unified-grid` arrow chord: the pair was
    /// merged into one diagonal grid action, so the engine continues from the state the
    /// first arrow started on instead of from where it already moved the focus.
    pub chorded: bool,
}

/// The vertical arrow that opened a `unified-grid` chord, and what it needs to be
/// continued by the perpendicular arrow of the same family.
#[derive(Clone)]
struct ChordPending {
    /// `true` when the vertical leg moves a window (`move-*`), `false` for focus arrows.
    move_window: bool,
    /// `true` for a row-up step.
    up: bool,
    /// The virtual key of the vertical arrow, so the pair needs it still held.
    vk: u32,
    /// The vertical arrow's own input-event timestamp, in milliseconds.
    event_ms: u32,
}

/// `Some((move_window, up))` for the vertical arrows a `unified-grid` chord can start
/// from: focus arrows merge with focus arrows, move arrows with move arrows.
fn chord_vertical(action: &Action) -> Option<(bool, bool)> {
    use super::FocusAction as F;
    use super::WorkspaceAction as W;
    match action {
        Action::LayoutFocus(F::WindowOrWorkspaceUp) => Some((false, true)),
        Action::LayoutFocus(F::WindowOrWorkspaceDown) => Some((false, false)),
        Action::FocusWorkspacePrevious => Some((false, true)),
        Action::FocusWorkspaceNext => Some((false, false)),
        Action::WorkspaceAction(W::MoveWindowRelative { down, .. }) => Some((true, !*down)),
        Action::MoveColumnToWorkspaceUp | Action::MoveWindowUpOrToWorkspaceUp => Some((true, true)),
        Action::MoveColumnToWorkspaceDown | Action::MoveWindowDownOrToWorkspaceDown => {
            Some((true, false))
        }
        _ => None,
    }
}

/// `Some(right)` for the horizontal arrows a chord can be continued with, per family.
fn chord_horizontal(action: &Action, move_window: bool) -> Option<bool> {
    match (move_window, action) {
        (false, Action::FocusColumnLeft) => Some(false),
        (false, Action::FocusColumnRight) => Some(true),
        (true, Action::MoveColumnLeft) => Some(false),
        (true, Action::MoveColumnRight) => Some(true),
        _ => None,
    }
}

pub fn modifier(vk: u32) -> u32 {
    match vk {
        0x12 | 0xA4 | 0xA5 => 1,
        0x11 | 0xA2 | 0xA3 => 2,
        0x10 | 0xA0 | 0xA1 => 4,
        0x5B | 0x5C => 8,
        _ => 0,
    }
}
/// Security/system chords stay with Windows in both the primary hook and fallback.
pub fn system_critical(mods: u32, vk: u32) -> bool {
    matches!((mods, vk), (8, 0x4C | 0x44) | (12, 0x53))
}

/// A remapper can deliver both copies of the same down before either up.
/// Only a currently captured shortcut can have a mirror. Never debounce
/// separate taps, same-source typematic input or unrelated shortcuts.
const MIRROR_WINDOW: Duration = Duration::from_millis(5);

#[derive(Clone, Copy)]
struct ShortcutDown {
    injected: bool,
    mods: u32,
    received: Instant,
    event_ms: u32,
}

impl ShortcutDown {
    fn mirrors(self, first: Self) -> bool {
        // A busy hook can receive older, distinct events back to back. Check
        // the coarser Windows timestamps too, allowing a tick and wraparound.
        self.injected != first.injected
            && self.mods == first.mods
            && self.received.saturating_duration_since(first.received) <= MIRROR_WINDOW
            && (self.event_ms.wrapping_sub(first.event_ms) as i32).unsigned_abs() <= 16
    }
}

struct Captured {
    key: Option<(u32, u32)>,
    binding: Binding,
    last_down: Option<ShortcutDown>,
    mirrored: bool,
}

impl Captured {
    fn new(key: Option<(u32, u32)>, binding: Binding) -> Self {
        Self {
            key,
            binding,
            last_down: None,
            mirrored: false,
        }
    }
}

pub struct KeyboardEngine {
    bindings: HashMap<(u32, u32), Binding>,
    down: [bool; 256],
    // Snapshot on the first down: release binds don't depend on modifiers still held.
    // Overview bindings have no configuration key.
    captured: HashMap<u32, Captured>,
    // The first up retires the capture even if the remapper only sends one.
    // Consume its counterpart if it arrives before the next down.
    mirrored_up: [Option<bool>; 256],
    inhibited: bool,
    overview_open: bool,
    /// niri's Latin-key fallback, consulted only when the observed key names no bind.
    latin: Option<std::sync::Arc<dyn super::keylayout::LatinFallback>>,
    /// wiri `unified-grid`: the vertical arrow the next perpendicular arrow can merge
    /// with, if it comes soon enough and its key is still held.
    chord: Option<ChordPending>,
    /// `layout { unified-grid-chord-ms }`; `0` disables merging.
    chord_ms: u32,
}
impl Default for KeyboardEngine {
    fn default() -> Self {
        Self {
            bindings: HashMap::new(),
            down: [false; 256],
            captured: HashMap::new(),
            mirrored_up: [None; 256],
            inhibited: false,
            overview_open: false,
            latin: None,
            chord: None,
            chord_ms: 0,
        }
    }
}
impl KeyboardEngine {
    pub(crate) fn set_overview_open(&mut self, open: bool) {
        self.overview_open = open;
    }

    /// Install (or clear) the Latin-key fallback.  Called at startup and on every hotkey
    /// reload; never per keystroke.
    pub fn set_latin_fallback(
        &mut self,
        fallback: Option<std::sync::Arc<dyn super::keylayout::LatinFallback>>,
    ) {
        self.latin = fallback;
    }

    /// `layout { unified-grid-chord-ms }`: how long two arrow presses count as one
    /// diagonal chord. Called at startup and on every reload, never per keystroke.
    pub fn set_unified_grid_chord_ms(&mut self, ms: u32) {
        self.chord_ms = ms.min(1000);
        if self.chord_ms == 0 {
            self.chord = None;
        }
    }

    /// Whether a physical key is still down. The chord window needs the first arrow of
    /// the pair to still be held when the second one fires.
    pub fn is_down(&self, vk: u32) -> bool {
        self.down.get(vk as usize).copied().unwrap_or(false)
    }

    /// Merge a perpendicular arrow into the diagonal action when the vertical arrow that
    /// opened the chord is still held and fired within `unified-grid-chord-ms`, measured
    /// from the two input events' own timestamps.
    fn merge_chord(&mut self, action: Action, vk: u32, event_ms: u32) -> (Action, bool) {
        let pending = self.chord.take();
        if let Some(pending) = pending {
            let in_window = self.chord_ms > 0
                && event_ms.wrapping_sub(pending.event_ms) <= self.chord_ms
                && pending.vk != vk
                && self.is_down(pending.vk);
            if in_window {
                if let Some(right) = chord_horizontal(&action, pending.move_window) {
                    return (
                        Action::Grid(super::GridAction::new(
                            pending.up,
                            right,
                            pending.move_window,
                        )),
                        true,
                    );
                }
            }
        }
        if let Some((move_window, up)) = chord_vertical(&action) {
            self.chord = Some(ChordPending {
                move_window,
                up,
                vk,
                event_ms,
            });
        }
        (action, false)
    }

    /// The bind an observed `(modifiers, virtual key)` names.
    ///
    /// Windows virtual keys are layout-independent for the letters on almost every layout,
    /// so the key itself usually matches.  When it does not, the same physical key's Latin
    /// (US) virtual key is tried — niri's Latin-key fallback (wiki:Configuration:-Key-Bindings).
    fn bound_key(&self, mods: u32, vk: u32) -> Option<(u32, u32)> {
        if self.bindings.contains_key(&(mods, vk)) {
            return Some((mods, vk));
        }
        let latin = self.latin.as_ref()?.latin_key(vk)?;
        (latin != vk && self.bindings.contains_key(&(mods, latin))).then_some((mods, latin))
    }
    pub fn configure(
        &mut self,
        rows: &[(u32, u32, Action)],
        options: &HashMap<(u32, u32), BindOptions>,
    ) {
        self.bindings = rows
            .iter()
            .filter(|(m, v, a)| {
                !system_critical(*m, *v)
                    && !(*m == 0
                        && *v == 0x1B
                        && matches!(a, Action::OverviewToggle | Action::OverviewExit))
            })
            .map(|(m, v, a)| {
                (
                    (*m, *v),
                    Binding {
                        action: a.clone(),
                        options: options.get(&(*m, *v)).cloned().unwrap_or_default(),
                        last_fire: None,
                    },
                )
            })
            .collect();
        // Keep down/captured: reloading with a held key must never leak an unmatched up.
    }
    pub fn modifiers(&self) -> u32 {
        super::keynames::modifiers_from_pressed(&self.down)
    }
    pub fn inhibited(&self) -> bool {
        self.inhibited
    }
    pub fn toggle_inhibit(&mut self) {
        self.inhibited = !self.inhibited;
    }
    pub fn active(&self, key: (u32, u32)) -> bool {
        self.bindings.get(&key).is_some_and(|b| {
            !self.inhibited
                || !b.options.allow_inhibiting
                || b.action == Action::ToggleKeyboardShortcutsInhibit
        })
    }
    pub fn fallback_allowed(&self, key: (u32, u32)) -> bool {
        self.fallback_registration_modifiers(key).is_some()
    }
    pub(crate) fn fallback_registration_modifiers(&self, key: (u32, u32)) -> Option<u32> {
        use windows::Win32::UI::Input::KeyboardAndMouse::MOD_NOREPEAT;

        let mods = super::keynames::register_hotkey_modifiers(key.0)?;
        let binding = self.bindings.get(&key)?;
        if binding.options.release || !self.active(key) {
            return None;
        }
        Some(if binding.options.no_repeat {
            mods | MOD_NOREPEAT.0
        } else {
            mods
        })
    }
    /// A higher-priority modal surface owns dispatch, but physical state must
    /// still advance. Retire captured releases without firing release binds.
    /// Returns whether this engine already owns the key's down/up pair.
    pub fn modal_event(&mut self, vk: u32, pressed: bool) -> bool {
        let Some(slot) = self.down.get_mut(vk as usize) else {
            return false;
        };
        *slot = pressed;
        self.mirrored_up[vk as usize] = None;
        if pressed {
            self.captured.contains_key(&vk)
        } else {
            self.captured.remove(&vk).is_some()
        }
    }
    pub fn event(&mut self, vk: u32, pressed: bool, now: Instant) -> Decision {
        self.event_at(vk, pressed, now, 0)
    }

    /// [`Self::event`] with the input event's own timestamp in milliseconds, which is what
    /// the `unified-grid` chord window is measured from.
    pub fn event_at(&mut self, vk: u32, pressed: bool, now: Instant, event_ms: u32) -> Decision {
        let mut decision = self.event_inner(vk, pressed, now);
        if let Some(action) = decision.action.take() {
            let (action, chorded) = self.merge_chord(action, vk, event_ms);
            decision.action = Some(action);
            decision.chorded = chorded;
        }
        decision
    }

    pub fn event_for_surface(
        &mut self,
        vk: u32,
        pressed: bool,
        now: Instant,
        event_ms: u32,
        settings: bool,
    ) -> Decision {
        self.hook_event(vk, pressed, now, event_ms, settings, false)
    }

    pub(crate) fn hook_event(
        &mut self,
        vk: u32,
        pressed: bool,
        now: Instant,
        event_ms: u32,
        settings: bool,
        injected: bool,
    ) -> Decision {
        if settings {
            return Decision {
                consume: self.modal_event(vk, pressed),
                ..Decision::default()
            };
        }
        let Some(extra_up) = self.mirrored_up.get_mut(vk as usize) else {
            return Decision::default();
        };
        let consume_up = extra_up.take() == Some(injected) && !pressed;
        if !pressed {
            if self.captured.get(&vk).is_some_and(|c| c.mirrored) {
                *extra_up = Some(!injected);
            }
            let mut result = self.event_at(vk, false, now, event_ms);
            result.consume |= consume_up;
            return result;
        }
        let down = ShortcutDown {
            injected,
            mods: self.modifiers(),
            received: now,
            event_ms,
        };
        if let Some(held) = self.captured.get_mut(&vk) {
            if held
                .last_down
                .take()
                .is_some_and(|first| down.mirrors(first))
            {
                held.mirrored = true;
                return Decision {
                    consume: true,
                    ..Decision::default()
                };
            }
        }
        let decision = self.event_at(vk, true, now, event_ms);
        if let Some(held) = self.captured.get_mut(&vk) {
            held.last_down = Some(down);
        }
        decision
    }

    pub fn fallback_for_surface(
        &mut self,
        key: (u32, u32),
        repeat: bool,
        now: Instant,
        settings: bool,
    ) -> Option<Action> {
        if settings {
            None
        } else {
            self.fallback(key, repeat, now)
        }
    }

    fn event_inner(&mut self, vk: u32, pressed: bool, now: Instant) -> Decision {
        let Some(slot) = self.down.get_mut(vk as usize) else {
            return Decision::default();
        };
        let repeat = *slot;
        *slot = pressed;
        if modifier(vk) != 0 {
            return Decision::default();
        }
        if !pressed {
            if let Some(Captured {
                key,
                binding: mut b,
                ..
            }) = self.captured.remove(&vk)
            {
                let action = if b.options.release
                    && (!self.inhibited
                        || !b.options.allow_inhibiting
                        || b.action == Action::ToggleKeyboardShortcutsInhibit)
                {
                    b.fire(false, now)
                } else {
                    None
                };
                if let Some(current) = key.and_then(|key| self.bindings.get_mut(&key)) {
                    current.last_fire = b.last_fire;
                }
                return Decision {
                    consume: true,
                    action,
                    mask_menu: false,
                    chorded: false,
                };
            }
            return Decision::default();
        }
        if let Some(Captured {
            key, binding: b, ..
        }) = self.captured.get_mut(&vk)
        {
            let action = if !b.options.release
                && (key.is_some() || self.overview_open)
                && (!self.inhibited
                    || !b.options.allow_inhibiting
                    || b.action == Action::ToggleKeyboardShortcutsInhibit)
            {
                b.fire(true, now)
            } else {
                None
            };
            return Decision {
                consume: true,
                action,
                mask_menu: false,
                chorded: false,
            };
        }
        // Do not steal an auto-repeat whose first down reached the application.
        if repeat {
            return Decision::default();
        }
        let mods = self.modifiers();
        if self.overview_open && mods == 0 {
            let action = match vk {
                0x25 => Some(Action::FocusColumnLeft),
                0x26 => Some(Action::FocusWorkspacePrevious),
                0x27 => Some(Action::FocusColumnRight),
                0x28 => Some(Action::FocusWorkspaceNext),
                0x0D => Some(Action::OverviewSelect),
                0x1B => Some(Action::OverviewExit),
                _ => None,
            };
            if let Some(action) = action {
                let binding = Binding {
                    options: BindOptions {
                        no_repeat: matches!(action, Action::OverviewSelect | Action::OverviewExit),
                        allow_inhibiting: false,
                        ..Default::default()
                    },
                    action: action.clone(),
                    last_fire: Some(now),
                };
                self.captured.insert(vk, Captured::new(None, binding));
                return Decision {
                    consume: true,
                    action: Some(action),
                    ..Decision::default()
                };
            }
        }
        let Some(key) = self.bound_key(mods, vk) else {
            return Decision::default();
        };
        if !self.active(key) {
            return Decision::default();
        }
        let Some(b) = self.bindings.get_mut(&key) else {
            return Decision::default();
        };
        let action = if b.options.release {
            None
        } else {
            b.fire(false, now)
        };
        self.captured
            .insert(vk, Captured::new(Some(key), b.clone()));
        Decision {
            consume: true,
            action,
            mask_menu: mods & (1 | 8) != 0,
            chorded: false,
        }
    }
    /// RegisterHotKey is only a down fallback when the LL hook cannot observe input.
    pub fn fallback(&mut self, key: (u32, u32), repeat: bool, now: Instant) -> Option<Action> {
        if !self.fallback_allowed(key) {
            return None;
        }
        self.bindings.get_mut(&key)?.fire(repeat, now)
    }
}
pub static ENGINE: LazyLock<Mutex<KeyboardEngine>> =
    LazyLock::new(|| Mutex::new(KeyboardEngine::default()));

/// Install the Latin-key fallback for the layout that is active now.
///
/// Called at startup and on every hotkey reload — never per keystroke — so the hook only
/// ever sees a cached virtual-key mapping.
pub fn configure_latin_fallback() {
    ENGINE
        .lock()
        .set_latin_fallback(super::keylayout::system_fallback());
}

#[cfg(test)]
mod tests {
    use super::super::MOD_CTRL;
    use super::*;
    fn engine(options: BindOptions) -> KeyboardEngine {
        let mut e = KeyboardEngine::default();
        e.configure(
            &[(8, 0x54, Action::Refresh)],
            &HashMap::from([((8, 0x54), options)]),
        );
        e
    }

    #[test]
    fn a_physical_and_injected_copy_of_one_held_bind_fire_once_in_either_order() {
        const LEFT: u32 = 0x25;
        for injected in [false, true] {
            for gap in [Duration::from_micros(200), Duration::from_millis(4)] {
                let mut e = KeyboardEngine::default();
                e.configure(&[(8, LEFT, Action::FocusColumnLeft)], &HashMap::new());
                let t = Instant::now();
                e.event(0x5B, true, t);
                let first = e.hook_event(LEFT, true, t, 10, false, injected);
                assert_eq!(first.action, Some(Action::FocusColumnLeft));
                let copy = e.hook_event(LEFT, true, t + gap, 14, false, !injected);
                assert!(first.consume && copy.consume && copy.action.is_none());
                assert!(!copy.mask_menu);
                for source in [!injected, injected] {
                    let up = e.hook_event(LEFT, false, t + gap, 20, false, source);
                    assert!(up.consume && up.action.is_none());
                }
                assert!(!e.is_down(LEFT));
                assert!(
                    !e.hook_event(LEFT, false, t + gap, 21, false, injected)
                        .consume
                );
            }
        }
    }

    #[test]
    fn injected_only_repeats_quick_taps_and_later_source_changes_still_fire() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        e.event(0x5B, true, t);
        for (ms, pressed, injected) in [
            (0, true, true),
            (1, true, true),
            (2, false, true),
            (3, true, false),
            (4, true, false),
            (35, true, true),
        ] {
            let d = e.hook_event(
                0x54,
                pressed,
                t + Duration::from_millis(ms),
                ms as u32,
                false,
                injected,
            );
            assert!(d.consume);
            assert_eq!(d.action, pressed.then_some(Action::Refresh));
        }
    }

    #[test]
    fn one_up_is_enough_for_a_mirrored_release_bind_and_the_next_press() {
        let mut e = engine(BindOptions {
            release: true,
            ..Default::default()
        });
        let t = Instant::now();
        e.event(0x5B, true, t);
        for source in [false, true] {
            assert!(e
                .hook_event(0x54, true, t, 8, false, source)
                .action
                .is_none());
        }
        assert_eq!(
            e.hook_event(0x54, false, t, 8, false, false).action,
            Some(Action::Refresh)
        );
        assert!(!e.is_down(0x54));
        assert!(e.hook_event(0x54, true, t, 9, false, true).consume);
        assert_eq!(
            e.hook_event(0x54, false, t, 9, false, true).action,
            Some(Action::Refresh)
        );
    }

    #[test]
    fn a_backlog_or_a_modifier_change_cannot_pair_unrelated_downs() {
        let t = Instant::now();
        let mut e = engine(BindOptions::default());
        e.event(0x5B, true, t);
        assert!(e.hook_event(0x54, true, t, 1, false, true).action.is_some());
        assert!(e
            .hook_event(0x54, true, t, 65, false, false)
            .action
            .is_some());
        e.event(0x10, true, t);
        assert!(e
            .hook_event(0x54, true, t, 66, false, true)
            .action
            .is_some());
        e.event(0x54, false, t);
        e.event(0x10, false, t);
        assert!(e
            .hook_event(0x54, true, t, u32::MAX, false, false)
            .action
            .is_some());
        assert!(e.hook_event(0x54, true, t, 0, false, true).action.is_none());
    }

    #[test]
    fn mirrored_unbound_keys_and_settings_input_pass_through() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        e.event(0x5B, true, t);
        for (key, settings) in [(0x55, false), (0x54, true)] {
            for (down, injected) in [(true, false), (true, true), (false, false), (false, true)] {
                let d = e.hook_event(key, down, t, 10, settings, injected);
                assert!(!d.consume && d.action.is_none());
            }
        }
    }

    #[test]
    fn fallback_registration_preserves_repeat_false_without_keyboard_hook_samples() {
        use super::super::{MOD_ALT, MOD_SHIFT};
        use windows::Win32::UI::Input::KeyboardAndMouse::MOD_NOREPEAT;
        let base = MOD_CTRL | MOD_ALT;
        let chord = (base | MOD_SHIFT, 0x57);
        let mut keys = KeyboardEngine::default();
        let rows = [
            (chord.0, chord.1, Action::Spawn(vec!["toggle.exe".into()])),
            (base, 0x57, Action::ColumnWidthPresetCycle),
        ];
        let options = BindOptions {
            no_repeat: true,
            ..Default::default()
        };
        keys.configure(&rows, &HashMap::from([(chord, options)]));
        assert_eq!(
            keys.fallback_registration_modifiers(chord),
            Some(chord.0 | MOD_NOREPEAT.0)
        );
        assert_eq!(
            keys.fallback_registration_modifiers((base, 0x57)),
            Some(base)
        );
        keys.configure(&rows, &HashMap::new());
        assert_eq!(keys.fallback_registration_modifiers(chord), Some(chord.0));
    }
    #[test]
    fn altgr_matches_ctrl_right_alt_but_not_ctrl_left_alt_or_right_alt_alone() {
        use super::super::{keynames::MOD_ALTGR, MOD_ALT, MOD_CTRL};
        let t = Instant::now();
        for (ctrl, alt, expected_mods, expected_action) in [
            (Some(0xA2), 0xA5, MOD_ALTGR, Some(Action::Refresh)),
            (Some(0xA3), 0xA5, MOD_ALTGR, Some(Action::Refresh)),
            (Some(0xA2), 0xA4, MOD_CTRL | MOD_ALT, Some(Action::Quit)),
            (None, 0xA5, MOD_ALT, None),
        ] {
            let mut e = KeyboardEngine::default();
            e.configure(
                &[
                    (MOD_ALTGR, 0x54, Action::Refresh),
                    (MOD_CTRL | MOD_ALT, 0x54, Action::Quit),
                ],
                &HashMap::new(),
            );
            if let Some(ctrl) = ctrl {
                assert!(!e.event(ctrl, true, t).consume);
            }
            assert!(!e.event(alt, true, t).consume);
            assert_eq!(e.modifiers(), expected_mods);
            let d = e.event(0x54, true, t);
            assert_eq!(d.consume, expected_action.is_some());
            assert_eq!(d.action, expected_action);
            assert!(!e.event(alt, false, t).consume);
            if let Some(ctrl) = ctrl {
                assert!(!e.event(ctrl, false, t).consume);
            }
            assert_eq!(e.event(0x54, false, t).consume, expected_action.is_some());
            assert_eq!(e.modifiers(), 0);
        }
    }
    #[test]
    fn altgr_capture_survives_modifier_release_reload_and_inhibition() {
        use super::super::keynames::MOD_ALTGR;
        let t = Instant::now();
        for release in [false, true] {
            let mut e = KeyboardEngine::default();
            e.configure(
                &[(MOD_ALTGR, 0x54, Action::Refresh)],
                &HashMap::from([(
                    (MOD_ALTGR, 0x54),
                    BindOptions {
                        release,
                        ..Default::default()
                    },
                )]),
            );
            e.event(0xA2, true, t);
            e.event(0xA5, true, t);
            let d = e.event(0x54, true, t);
            assert!(d.consume);
            assert_eq!(d.action, (!release).then_some(Action::Refresh));
            e.event(0xA2, false, t);
            e.event(0xA5, false, t);
            e.configure(&[], &HashMap::new());
            let d = e.event(0x54, true, t);
            assert!(d.consume);
            assert_eq!(d.action, (!release).then_some(Action::Refresh));
            e.toggle_inhibit();
            let d = e.event(0x54, true, t);
            assert!(d.consume && d.action.is_none());
            e.toggle_inhibit();
            let d = e.event(0x54, false, t);
            assert!(d.consume);
            assert_eq!(d.action, release.then_some(Action::Refresh));
            assert!(!e.event(0x54, false, t).consume);
        }
    }
    #[test]
    fn hook_only_and_unknown_modifiers_never_reach_hotkey_fallback() {
        use super::super::{keynames::MOD_ALTGR, MOD_ALT, MOD_CTRL, MOD_SHIFT};
        let t = Instant::now();
        let mut e = KeyboardEngine::default();
        for mods in [MOD_ALTGR, MOD_ALTGR | MOD_SHIFT, 0x100, MOD_CTRL | 0x100] {
            e.configure(&[(mods, 0x54, Action::Refresh)], &HashMap::new());
            assert!(e.active((mods, 0x54)));
            assert!(!e.fallback_allowed((mods, 0x54)));
            assert!(e.fallback((mods, 0x54), false, t).is_none());
        }
        let mods = MOD_CTRL | MOD_ALT;
        e.configure(&[(mods, 0x54, Action::Refresh)], &HashMap::new());
        assert!(e.fallback_allowed((mods, 0x54)));
        assert_eq!(e.fallback((mods, 0x54), false, t), Some(Action::Refresh));
    }
    #[test]
    fn modal_input_tracks_modifiers_without_firing_release_bindings() {
        let mut e = engine(BindOptions {
            release: true,
            ..Default::default()
        });
        let t = Instant::now();
        e.event(0x5B, true, t);
        assert!(e.event(0x54, true, t).consume);
        assert!(!e.modal_event(0x5B, false));
        assert_eq!(e.modifiers(), 0);
        assert!(e.modal_event(0x54, false));
        assert!(!e.event(0x54, false, t).consume);
        assert!(!e.modal_event(0xA0, true));
        assert_eq!(e.modifiers(), 4);
        e.modal_event(0xA0, false);
        assert_eq!(e.modifiers(), 0);
    }

    #[test]
    fn settings_input_passes_bound_shortcuts_and_retires_preexisting_capture() {
        let mut e = engine(BindOptions {
            allow_inhibiting: false,
            ..Default::default()
        });
        let t = Instant::now();
        e.event_for_surface(0x5b, true, t, 0, true);
        let d = e.event_for_surface(0x54, true, t, 0, true);
        assert!(!d.consume && d.action.is_none());
        assert!(e.fallback_for_surface((8, 0x54), false, t, true).is_none());
        e.event_for_surface(0x54, false, t, 0, true);
        e.event_for_surface(0x5b, false, t, 0, true);
        e.event(0x5b, true, t);
        assert!(e.event(0x54, true, t).consume);
        let release = e.event_for_surface(0x54, false, t, 0, true);
        assert!(release.consume && release.action.is_none());
        assert!(!e.event_for_surface(0x54, false, t, 0, true).consume);
    }
    #[test]
    fn modal_unbound_down_cannot_turn_into_a_binding_on_repeat() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        e.modal_event(0x54, true);
        e.event(0x5B, true, t);
        assert!(e.event(0x54, true, t).action.is_none());
        e.event(0x54, false, t);
        assert_eq!(e.event(0x54, true, t).action, Some(Action::Refresh));
    }
    #[test]
    fn unbound_keys_and_every_modifier_pass_in_both_directions() {
        for vk in [
            0x10, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C, 0x41, 0x1B, 0x70,
        ] {
            let mut e = engine(BindOptions::default());
            assert!(!e.event(vk, true, Instant::now()).consume);
            assert!(!e.event(vk, false, Instant::now()).consume);
            assert_eq!(e.modifiers(), 0);
        }
    }
    #[test]
    fn win_chord_consumes_only_key_and_pairs_up_after_modifier_release() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        assert!(!e.event(0x5B, true, t).consume);
        let d = e.event(0x54, true, t);
        assert!(d.consume && d.mask_menu);
        assert_eq!(d.action, Some(Action::Refresh));
        assert!(!e.event(0x5B, false, t).consume);
        assert!(e.event(0x54, false, t).consume);
        assert_eq!(e.modifiers(), 0);
    }
    #[test]
    fn repeat_false_consumes_repeats_but_fires_once_per_press() {
        let mut e = engine(BindOptions {
            no_repeat: true,
            ..Default::default()
        });
        let t = Instant::now();
        e.event(0x5B, true, t);
        assert!(e.event(0x54, true, t).action.is_some());
        let d = e.event(0x54, true, t);
        assert!(d.consume);
        assert!(d.action.is_none());
        e.event(0x54, false, t);
        assert!(e.event(0x54, true, t).action.is_some());
    }
    fn grid_engine() -> KeyboardEngine {
        use crate::input::{FocusAction, WorkspaceAction};
        let mut e = KeyboardEngine::default();
        e.configure(
            &[
                (
                    0,
                    0x26,
                    Action::LayoutFocus(FocusAction::WindowOrWorkspaceUp),
                ),
                (
                    0,
                    0x28,
                    Action::LayoutFocus(FocusAction::WindowOrWorkspaceDown),
                ),
                (0, 0x27, Action::FocusColumnRight),
                (0, 0x25, Action::FocusColumnLeft),
                (0, 0x22, Action::MoveColumnRight),
                (
                    0,
                    0x21,
                    Action::WorkspaceAction(WorkspaceAction::MoveWindowRelative {
                        window: None,
                        down: false,
                        focus: true,
                    }),
                ),
            ],
            &HashMap::new(),
        );
        e.set_unified_grid_chord_ms(150);
        e
    }

    /// A single arrow press is dispatched on the key-down that observed it: nothing waits
    /// for a possible second arrow, so the hotkey path costs what it always did.
    #[test]
    fn a_single_vertical_arrow_dispatches_on_the_first_down() {
        use crate::input::FocusAction;
        let mut e = grid_engine();
        let t = Instant::now();
        let d = e.event_at(0x26, true, t, 1_000);
        assert!(d.consume);
        assert_eq!(
            d.action,
            Some(Action::LayoutFocus(FocusAction::WindowOrWorkspaceUp))
        );
        assert!(!d.chorded);
    }

    /// Rule 5: the perpendicular arrow of the same family, within the window and with the
    /// first key still held, becomes the diagonal action.
    #[test]
    fn two_arrows_together_merge_into_the_diagonal_action() {
        use crate::input::{FocusAction, GridAction};
        let mut e = grid_engine();
        let t = Instant::now();
        assert_eq!(
            e.event_at(0x26, true, t, 1_000).action,
            Some(Action::LayoutFocus(FocusAction::WindowOrWorkspaceUp))
        );
        let d = e.event_at(0x27, true, t, 1_080);
        assert!(d.chorded);
        assert_eq!(
            d.action,
            Some(Action::Grid(GridAction::new(true, true, false)))
        );
        // A merge consumes the pair: the next horizontal press is plain again.
        e.event_at(0x26, false, t, 1_090);
        e.event_at(0x27, false, t, 1_091);
        let plain = e.event_at(0x27, true, t, 1_100);
        assert!(!plain.chorded);
        assert_eq!(plain.action, Some(Action::FocusColumnRight));
    }

    #[test]
    fn a_released_first_arrow_does_not_merge() {
        let mut e = grid_engine();
        let t = Instant::now();
        e.event_at(0x26, true, t, 1_000);
        e.event_at(0x26, false, t, 1_050);
        let d = e.event_at(0x27, true, t, 1_080);
        assert!(!d.chorded);
        assert_eq!(d.action, Some(Action::FocusColumnRight));
    }

    #[test]
    fn a_second_arrow_outside_the_window_does_not_merge() {
        let mut e = grid_engine();
        let t = Instant::now();
        e.event_at(0x26, true, t, 1_000);
        let d = e.event_at(0x27, true, t, 1_151);
        assert!(!d.chorded);
        assert_eq!(d.action, Some(Action::FocusColumnRight));
    }

    #[test]
    fn arrows_of_different_families_do_not_merge() {
        let mut e = grid_engine();
        let t = Instant::now();
        e.event_at(0x26, true, t, 1_000);
        // A move arrow after a focus arrow is not a chord.
        let d = e.event_at(0x22, true, t, 1_050);
        assert!(!d.chorded);
        assert_eq!(d.action, Some(Action::MoveColumnRight));
    }

    #[test]
    fn the_move_family_merges_into_the_diagonal_window_move() {
        use crate::input::{GridAction, WorkspaceAction};
        let mut e = grid_engine();
        let t = Instant::now();
        assert_eq!(
            e.event_at(0x21, true, t, 1_000).action,
            Some(Action::WorkspaceAction(
                WorkspaceAction::MoveWindowRelative {
                    window: None,
                    down: false,
                    focus: true,
                }
            ))
        );
        let d = e.event_at(0x22, true, t, 1_060);
        assert!(d.chorded);
        assert_eq!(
            d.action,
            Some(Action::Grid(GridAction::new(true, true, true)))
        );
    }

    #[test]
    fn a_chord_window_of_zero_disables_merging() {
        let mut e = grid_engine();
        e.set_unified_grid_chord_ms(0);
        let t = Instant::now();
        e.event_at(0x26, true, t, 1_000);
        let d = e.event_at(0x27, true, t, 1_001);
        assert!(!d.chorded);
        assert_eq!(d.action, Some(Action::FocusColumnRight));
    }

    #[test]
    fn cooldown_is_per_bind_and_covers_separate_presses() {
        let mut e = engine(BindOptions {
            cooldown: Some(Duration::from_millis(500)),
            ..Default::default()
        });
        let t = Instant::now();
        e.event(0x5B, true, t);
        assert!(e.event(0x54, true, t).action.is_some());
        e.event(0x54, false, t);
        let d = e.event(0x54, true, t + Duration::from_millis(499));
        assert!(d.consume);
        assert!(d.action.is_none());
        e.event(0x54, false, t);
        assert!(e
            .event(0x54, true, t + Duration::from_millis(500))
            .action
            .is_some());
    }
    #[test]
    fn inhibition_passes_bind_and_escape_hatch_always_works() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        e.toggle_inhibit();
        e.event(0x5B, true, t);
        assert!(!e.event(0x54, true, t).consume);
        e.event(0x54, false, t);
        e.configure(
            &[(8, 0x54, Action::ToggleKeyboardShortcutsInhibit)],
            &HashMap::new(),
        );
        assert!(e.event(0x54, true, t).action.is_some());
    }
    #[test]
    fn allow_inhibiting_false_still_fires() {
        let mut e = engine(BindOptions {
            allow_inhibiting: false,
            ..Default::default()
        });
        let t = Instant::now();
        e.toggle_inhibit();
        e.event(0x5B, true, t);
        assert!(e.event(0x54, true, t).action.is_some());
    }
    #[test]
    fn release_binds_capture_down_and_fire_on_up_without_modifier() {
        let mut e = engine(BindOptions {
            release: true,
            ..Default::default()
        });
        let t = Instant::now();
        e.event(0x5B, true, t);
        let d = e.event(0x54, true, t);
        assert!(d.consume && d.action.is_none());
        e.event(0x5B, false, t);
        assert_eq!(e.event(0x54, false, t).action, Some(Action::Refresh));
    }
    #[test]
    fn reload_keeps_consumed_key_pair() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        e.event(0x5B, true, t);
        e.event(0x54, true, t);
        e.configure(&[], &HashMap::new());
        assert!(e.event(0x54, false, t).consume);
    }
    #[test]
    fn unbound_first_down_is_not_stolen_after_reload_or_modifier_change() {
        let mut e = engine(BindOptions::default());
        let t = Instant::now();
        assert!(!e.event(0x54, true, t).consume);
        e.event(0x5B, true, t);
        assert!(!e.event(0x54, true, t).consume);
        assert!(!e.event(0x54, false, t).consume);
    }
    #[test]
    fn all_denylisted_chords_are_unbound_even_in_hook() {
        for (m, v) in [(8, 0x4C), (8, 0x44), (12, 0x53)] {
            let mut e = KeyboardEngine::default();
            e.configure(&[(m, v, Action::Quit)], &HashMap::new());
            assert!(!e.active((m, v)));
        }
    }
    #[test]
    fn release_and_inhibit_config_reaches_the_binding() {
        let decoded = crate::config::decode::decode_text("binds { Super+T on-release=true allow-inhibiting=false { toggle-keyboard-shortcuts-inhibit; } }", "", None);
        assert!(!decoded.has_errors(), "{:?}", decoded.issues);
        assert!(decoded.issues.is_empty(), "{:?}", decoded.issues);
        let bind = &decoded.config.binds.hotkeys[0];
        assert!(bind.release);
        assert!(!bind.allow_inhibiting);
        assert_eq!(
            bind.parse_action(),
            Some(Action::ToggleKeyboardShortcutsInhibit)
        );
    }
    #[test]
    fn bare_overview_escape_is_never_swallowed() {
        let mut e = KeyboardEngine::default();
        let t = Instant::now();
        e.configure(&[(0, 0x1B, Action::OverviewToggle)], &HashMap::new());
        assert!(!e.event(0x1B, true, t).consume);
        assert!(!e.event(0x1B, false, t).consume);
    }

    #[test]
    fn overview_keys_capture_only_presses_started_in_overview() {
        let mut e = KeyboardEngine::default();
        let t = Instant::now();
        assert!(!e.event(0x27, true, t).consume);
        e.set_overview_open(true);
        assert!(!e.event(0x27, true, t).consume);
        assert!(!e.event(0x27, false, t).consume);
        for (vk, action) in [
            (0x25, Action::FocusColumnLeft),
            (0x26, Action::FocusWorkspacePrevious),
            (0x27, Action::FocusColumnRight),
            (0x28, Action::FocusWorkspaceNext),
            (0x1B, Action::OverviewExit),
        ] {
            assert_eq!(e.event(vk, true, t).action, Some(action));
            assert!(e.event(vk, false, t).consume);
        }
        assert_eq!(e.event(0x0D, true, t).action, Some(Action::OverviewSelect));
        assert!(e.event(0x0D, true, t).action.is_none());
        assert_eq!(
            e.event(0x27, true, t).action,
            Some(Action::FocusColumnRight)
        );
        e.set_overview_open(false);
        let repeat = e.event(0x27, true, t);
        assert!(repeat.consume && repeat.action.is_none());
        assert!(e.event(0x27, false, t).consume);
        assert!(e.event(0x0D, false, t).consume);
        assert!(!e.event(0x0D, true, t).consume);
    }
    #[test]
    fn fallback_obeys_cooldown_and_never_fires_release_bind() {
        let t = Instant::now();
        let mut e = engine(BindOptions {
            cooldown: Some(Duration::from_millis(500)),
            ..Default::default()
        });
        assert!(e.fallback((8, 0x54), false, t).is_some());
        assert!(e.fallback((8, 0x54), false, t).is_none());
        let mut e = engine(BindOptions {
            release: true,
            ..Default::default()
        });
        assert!(e.fallback((8, 0x54), false, t).is_none());
    }

    // ── niri's Latin-key fallback, with fake layouts ──────────────────────────────────

    /// A layout whose observed virtual keys are not the Latin ones: `key` is what the hook
    /// reports, `latin` the virtual key the same physical key has in the Latin (US) layout.
    struct FakeLayout {
        pairs: Vec<(u32, Option<u32>)>,
    }

    impl FakeLayout {
        fn new(
            pairs: &[(u32, Option<u32>)],
        ) -> std::sync::Arc<dyn super::super::keylayout::LatinFallback> {
            std::sync::Arc::new(Self {
                pairs: pairs.to_vec(),
            })
        }
    }

    impl super::super::keylayout::LatinFallback for FakeLayout {
        fn latin_key(&self, vk: u32) -> Option<u32> {
            self.pairs
                .iter()
                .find(|(observed, _)| *observed == vk)
                .and_then(|(_, latin)| *latin)
        }
    }

    #[test]
    fn a_latin_bind_fires_on_a_layout_that_reports_another_virtual_key() {
        // The fake "Cyrillic" layout reports the extra key 0xE2 for the physical T key;
        // en-US would say 0x54.
        let t = Instant::now();
        let mut e = KeyboardEngine::default();
        e.configure(&[(MOD_CTRL, 0x54, Action::Refresh)], &HashMap::new());
        e.set_latin_fallback(Some(FakeLayout::new(&[(0xE2, Some(0x54))])));
        e.event(0x11, true, t); // Ctrl
        let d = e.event(0xE2, true, t);
        assert!(d.consume);
        assert_eq!(d.action, Some(Action::Refresh));
        // The pair still owns the key-up, so nothing leaks to the application.
        assert!(e.event(0xE2, false, t).consume);
        assert!(!e.event(0x11, false, t).consume);

        // Without the fallback that layout's key names no bind at all.
        let mut plain = KeyboardEngine::default();
        plain.configure(&[(MOD_CTRL, 0x54, Action::Refresh)], &HashMap::new());
        plain.event(0x11, true, t);
        assert!(!plain.event(0xE2, true, t).consume);
        assert!(!plain.event(0xE2, false, t).consume);
    }

    #[test]
    fn the_latin_fallback_is_installed_and_cleared_like_a_reload() {
        let t = Instant::now();
        let mut e = KeyboardEngine::default();
        e.configure(&[(MOD_CTRL, 0x54, Action::Refresh)], &HashMap::new());
        e.set_latin_fallback(Some(FakeLayout::new(&[(0xE2, Some(0x54))])));
        e.event(0x11, true, t);
        assert_eq!(e.event(0xE2, true, t).action, Some(Action::Refresh));
        e.event(0xE2, false, t);
        // A reload that installs no fallback (Windows could not name the layout) matches
        // the plain virtual keys only.
        e.set_latin_fallback(None);
        assert!(e.event(0xE2, true, t).action.is_none());
        e.event(0xE2, false, t);
        assert_eq!(e.event(0x54, true, t).action, Some(Action::Refresh));
    }

    #[test]
    fn the_observed_key_wins_over_its_latin_twin_and_unmapped_keys_never_match() {
        let t = Instant::now();
        let mut e = KeyboardEngine::default();
        // The "layout" maps the observed key onto a *different* bind than the key itself.
        e.configure(
            &[
                (MOD_CTRL, 0xE2, Action::Quit),
                (MOD_CTRL, 0x54, Action::Refresh),
            ],
            &HashMap::new(),
        );
        e.set_latin_fallback(Some(FakeLayout::new(&[(0xE2, Some(0x54)), (0xE3, None)])));
        e.event(0x11, true, t);
        // The layout-specific bind is what fires; the Latin twin is only a fallback.
        assert_eq!(e.event(0xE2, true, t).action, Some(Action::Quit));
        e.event(0xE2, false, t);
        // A key the layout does not map, and a Latin twin that no bind names.
        assert!(e.event(0xE3, true, t).action.is_none());
        assert!(!e.event(0xE3, true, t).consume);
        assert!(e.event(0xE4, true, t).action.is_none());
        assert!(!e.event(0xE4, true, t).consume);
    }

    #[test]
    fn a_latin_twin_that_is_the_same_key_is_not_tried_twice() {
        let t = Instant::now();
        let mut e = KeyboardEngine::default();
        e.configure(&[(MOD_CTRL, 0x54, Action::Refresh)], &HashMap::new());
        // Every Latin layout maps the key onto itself; the fallback must not change
        // anything (and, in particular, must not fire a bind twice).
        e.set_latin_fallback(Some(FakeLayout::new(&[(0x54, Some(0x54))])));
        e.event(0x11, true, t);
        let d = e.event(0x54, true, t);
        assert!(d.consume);
        assert_eq!(d.action, Some(Action::Refresh));
        // A key that no bind names stays unbound.
        assert!(!e.event(0x41, true, t).consume);
    }

    #[test]
    fn a_release_bind_fires_through_the_latin_fallback_too() {
        let t = Instant::now();
        let mut e = KeyboardEngine::default();
        e.configure(
            &[(MOD_CTRL, 0x54, Action::Refresh)],
            &HashMap::from([(
                (MOD_CTRL, 0x54),
                BindOptions {
                    release: true,
                    ..Default::default()
                },
            )]),
        );
        e.set_latin_fallback(Some(FakeLayout::new(&[(0xE2, Some(0x54))])));
        e.event(0x11, true, t);
        let down = e.event(0xE2, true, t);
        assert!(down.consume && down.action.is_none());
        e.event(0x11, false, t);
        assert_eq!(e.event(0xE2, false, t).action, Some(Action::Refresh));
    }
}
