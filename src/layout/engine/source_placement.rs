//! A Desktop Islands source stays alive while another process owns its native
//! placement. Reuse the same neighboring-slot bookkeeping as minimization, but
//! keep the original workspace and preserve the user's focus when it returns.
use super::*;

pub(super) struct HeldSource {
    owner: (u32, u32),
    saved_slot: bool,
}

fn owner(id: WindowId) -> Option<(u32, u32)> {
    let mut pid = 0;
    let thread = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
            windows::Win32::Foundation::HWND(id.as_isize() as *mut _),
            Some(&mut pid),
        )
    };
    (thread != 0).then_some((pid, thread))
}

impl TilingEngine {
    pub fn source_is_held(&self, id: WindowId) -> bool {
        self.held_sources.contains_key(&id) || crate::window::source_placement_bound(id.as_isize())
    }

    pub fn has_held_sources(&self) -> bool {
        !self.held_sources.is_empty()
    }

    pub fn released_source_placements(&self) -> Vec<WindowId> {
        self.held_sources
            .keys()
            .copied()
            .filter(|id| !crate::window::source_placement_bound(id.as_isize()))
            .collect()
    }

    pub fn note_source_placement(
        &mut self,
        id: WindowId,
        bound: bool,
        backend: &BackendHandle,
    ) -> bool {
        if let Some(held) = self.held_sources.get(&id) {
            if owner(id) != Some(held.owner) {
                self.remove_window(id, backend);
            }
        }
        if bound == self.held_sources.contains_key(&id) {
            return false;
        }
        if bound {
            let Some(owner) = owner(id) else { return false };
            let mut saved = false;
            if !self.minimized.contains_key(&id) {
                let tiled = self.locate_window(id).and_then(|(output, workspace, _)| {
                    let slot = self
                        .monitors
                        .get(&output)?
                        .workspaces
                        .get(&workspace)?
                        .slot_of(id)?;
                    Some((output, workspace, Some(slot)))
                });
                let location = tiled.or_else(|| self.float_location(id).map(|(o, w)| (o, w, None)));
                if let Some((output, workspace, mut slot)) = location {
                    if let Some(slot) = &mut slot {
                        for other in self
                            .minimized
                            .values()
                            .filter(|m| m.output == output && m.workspace == workspace)
                        {
                            if let Some(earlier) = &other.slot {
                                slot.learn_from(earlier);
                            }
                        }
                        let monitor = self.monitors.get_mut(&output).unwrap();
                        let selected = monitor.focus_window == Some(id);
                        monitor.remove_window(id);
                        if selected && self.monitors.focused_id() == Some(output) {
                            self.last_activated =
                                self.monitors.get(&output).and_then(|m| m.focus_window);
                        }
                    }
                    self.minimized.insert(
                        id,
                        MinimizedWindow {
                            output,
                            workspace,
                            slot,
                            was_fullscreen: false,
                        },
                    );
                    self.applied_state.remove(&id);
                    self.animating_rects.remove(&id);
                    saved = true;
                }
            }
            self.held_sources.insert(
                id,
                HeldSource {
                    owner,
                    saved_slot: saved,
                },
            );
            return saved;
        }
        // A native game can be between parents while returning from wallpaper.
        // Wait until screen-space placement again applies to the same HWND.
        if !crate::window::source_is_top_level(id.as_isize()) {
            return false;
        }
        if !self
            .held_sources
            .remove(&id)
            .is_some_and(|held| held.saved_slot)
        {
            return false;
        }
        let Some(saved) = self.minimized.remove(&id) else {
            return false;
        };
        self.applied_state.remove(&id);
        if let Some(slot) = saved.slot {
            let Some(monitor) = self.monitors.get_mut(&saved.output) else {
                return false;
            };
            let strip = monitor
                .workspaces
                .entry(saved.workspace)
                .or_insert_with(crate::layout::Workspace::new);
            let restored_column = strip.put_back(slot);
            if monitor.active_workspace == saved.workspace {
                if let Some(focus) = monitor.focus_window {
                    monitor.focus_column = strip.find_window_column(focus).or(monitor.focus_column);
                } else {
                    monitor.focus_window = Some(id);
                    monitor.focus_column = Some(restored_column);
                    strip.remember_focus(id);
                    self.last_activated = Some(id);
                }
            }
        }
        true
    }

    pub(super) fn refresh_source_placements(&mut self, backend: &BackendHandle) {
        let changed: Vec<_> = self
            .tiled_windows
            .keys()
            .filter_map(|id| {
                let bound = crate::window::source_placement_bound(id.as_isize());
                (bound != self.held_sources.contains_key(id)).then_some((*id, bound))
            })
            .collect();
        for (id, bound) in changed {
            self.note_source_placement(id, bound, backend);
        }
    }
}
