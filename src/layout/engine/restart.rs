//! Extra state for a single daemon handoff. Named snapshots keep their
//! existing on-disk format. Native window handles are only meaningful if
//! the replacement also sees the same owning process.

use super::{BackendHandle, OutputId, Rect, TilingEngine, WindowId, WorkspaceLayout};
use crate::layout::snapshot::{Snapshot, SnapshotColumn};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Serialize, Deserialize)]
pub struct Layout {
    snapshot: Snapshot,
    owners: HashMap<isize, u32>,
    focused: Option<u64>,
    workspaces: HashMap<u64, Vec<WorkspaceState>>,
    floats: Vec<Float>,
    sizing: Vec<Sizing>,
}

#[derive(Serialize, Deserialize)]
struct WorkspaceState {
    id: i32,
    name: Option<String>,
    mode: WorkspaceLayout,
    focus: Option<isize>,
    active_float: Option<isize>,
}

#[derive(Serialize, Deserialize)]
struct Float {
    hwnd: isize,
    output: u64,
    workspace: i32,
    bounds: (i32, i32, u32, u32),
}

#[derive(Serialize, Deserialize)]
struct Sizing {
    hwnd: isize,
    fullscreen: bool,
    by_app: bool,
    maximized: bool,
}

// The tab index is relative to the old tile list. Follow the selected
// window if a preceding tab closed while the new daemon was starting.
fn retain_tiles(column: &mut SnapshotColumn, mut keep: impl FnMut(isize) -> bool) {
    let selected = column
        .tabbed_active
        .and_then(|idx| column.tiles.get(idx))
        .map(|t| t.hwnd);
    column.tiles.retain(|tile| keep(tile.hwnd));
    if let Some(hwnd) = selected {
        if let Some(index) = column.tiles.iter().position(|tile| tile.hwnd == hwnd) {
            column.tabbed_active = Some(index);
        }
    }
}

impl Layout {
    pub fn capture(engine: &TilingEngine) -> Self {
        let mut snapshot = engine.snapshot();
        let mut workspaces = HashMap::new();
        for (output, monitor) in engine.monitors.iter() {
            // Fullscreen and edge maximization temporarily widen the column.
            // Reapply them to its original width so leaving either mode after
            // the restart restores the user's width.
            if let Some(saved) = snapshot
                .monitors
                .iter_mut()
                .find(|m| m.output_id == output.as_u64())
            {
                for ws in &mut saved.workspaces {
                    for (saved, column) in ws
                        .columns
                        .iter_mut()
                        .zip(&monitor.workspaces[&ws.id].columns)
                    {
                        if column.sizing_forced {
                            saved.width = column.pre_max_width.flatten();
                            saved.maximized = false;
                        }
                    }
                }
            }
            let mut ordered = Vec::new();
            for id in monitor.workspace_ids() {
                let ws = &monitor.workspaces[&id];
                let focus = monitor.focus_window.filter(|window| {
                    id == monitor.active_workspace && ws.find_window_column(*window).is_some()
                });
                ordered.push(WorkspaceState {
                    id,
                    name: ws.name.clone(),
                    mode: ws.layout_mode,
                    focus: focus.or(ws.active_window).map(WindowId::as_isize),
                    active_float: ws.active_float.map(WindowId::as_isize),
                });
            }
            workspaces.insert(output.as_u64(), ordered);
        }
        // register_float assigns sequential stack positions. Preserve the
        // previous order instead of iterating in hash table order.
        let mut homes: Vec<_> = engine.float_homes.iter().collect();
        homes.sort_unstable_by_key(|(_, home)| home.seq);
        let floats = homes
            .into_iter()
            .filter_map(|(&id, home)| {
                if !engine.is_floating(id) || engine.is_minimized(id) || engine.source_is_held(id) {
                    return None;
                }
                let rect = home.rect;
                Some(Float {
                    hwnd: id.as_isize(),
                    output: home.output.as_u64(),
                    workspace: home.workspace,
                    bounds: (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h),
                })
            })
            .collect();
        Self {
            snapshot,
            owners: engine
                .tiled_windows
                .iter()
                .map(|(id, info)| (id.as_isize(), info.process_id))
                .collect(),
            focused: engine.focused_output().map(OutputId::as_u64),
            workspaces,
            floats,
            sizing: engine
                .fullscreen_windows
                .union(&engine.maximized_edges)
                .map(|id| Sizing {
                    hwnd: id.as_isize(),
                    fullscreen: engine.fullscreen_windows.contains(id),
                    by_app: engine.app_fullscreen.contains(id),
                    maximized: engine.maximized_edges.contains(id),
                })
                .collect(),
        }
    }

    /// Run after ordinary startup admission, before applying the layout.
    /// Only restore placements for windows admitted by this daemon.
    pub fn restore(mut self, engine: &mut TilingEngine, backend: &BackendHandle) {
        let outputs: HashMap<_, _> = engine
            .monitors
            .keys()
            .map(|id| (id.as_u64(), *id))
            .collect();
        if outputs.len() != self.snapshot.monitors.len()
            || self
                .snapshot
                .monitors
                .iter()
                .any(|m| !outputs.contains_key(&m.output_id))
        {
            tracing::warn!("Displays changed during restart, keeping the new layout");
            return;
        }
        let surviving: HashSet<_> = engine
            .tiled_windows
            .iter()
            .filter(|(id, info)| {
                self.owners.get(&id.as_isize()) == Some(&info.process_id)
                    && !engine.is_minimized(**id)
                    && !engine.source_is_held(**id)
            })
            .map(|(id, _)| id.as_isize())
            .collect();

        // Rebuild floating homes first so apply_snapshot excludes these
        // windows even if initial enumeration put them in a column.
        for float in self.floats {
            let Some(&output) = outputs.get(&float.output) else {
                continue;
            };
            if !surviving.contains(&float.hwnd) {
                continue;
            }
            let id = WindowId::new(float.hwnd);
            let (x, y, w, h) = float.bounds;
            let rect = Rect::new(x, y, w, h);
            engine.leave_sizing_states(id, false, backend);
            engine.register_float(id, output, float.workspace, rect);
            engine.place_float_rect(id, rect, true, backend);
        }
        engine.refresh_float_presets();

        // A window may have opened since capture, or its HWND may now
        // belong to a different process. Never orphan it by replacing the
        // workspace map with one that has no slot for it.
        let mut placed = HashSet::new();
        for monitor in &mut self.snapshot.monitors {
            for ws in &mut monitor.workspaces {
                for column in &mut ws.columns {
                    retain_tiles(column, |hwnd| {
                        surviving.contains(&hwnd) && placed.insert(hwnd)
                    });
                }
            }
        }
        // A rule may have floated a window on admission that the user
        // subsequently tiled by hand. Restore that choice before rebuilding
        // the columns, otherwise apply_snapshot will skip the window.
        for id in placed.iter().copied().map(WindowId::new) {
            if engine.is_floating(id) {
                engine.unfloat_window_with(id, false, false, backend);
            }
        }
        for current in engine.snapshot().monitors {
            let Some(saved) = self
                .snapshot
                .monitors
                .iter_mut()
                .find(|m| m.output_id == current.output_id)
            else {
                continue;
            };
            for mut ws in current.workspaces {
                for column in &mut ws.columns {
                    retain_tiles(column, |hwnd| !placed.contains(&hwnd));
                }
                ws.columns.retain(|col| !col.tiles.is_empty());
                if ws.columns.is_empty() {
                    continue;
                }
                if let Some(existing) = saved.workspaces.iter_mut().find(|old| old.id == ws.id) {
                    existing.columns.extend(ws.columns);
                } else {
                    saved.workspaces.push(ws);
                }
            }
        }
        engine.apply_snapshot(&self.snapshot);
        for (output, ordered) in self.workspaces {
            let Some(&output) = outputs.get(&output) else {
                continue;
            };
            let Some(monitor) = engine.monitors.get_mut(&output) else {
                continue;
            };
            for (index, state) in ordered.into_iter().enumerate() {
                monitor.move_workspace_to_position(state.id, index);
                let Some(ws) = monitor.workspaces.get_mut(&state.id) else {
                    continue;
                };
                ws.name = state.name;
                ws.layout_mode = state.mode;
                let tile = state
                    .focus
                    .filter(|hwnd| surviving.contains(hwnd))
                    .map(WindowId::new)
                    .filter(|id| ws.find_window_column(*id).is_some());
                if let Some(id) = tile {
                    ws.remember_focus(id);
                }
                // A float is a separate selection. Keep the last tile so
                // switching back to tiling still lands in the same column.
                ws.active_float = state
                    .active_float
                    .filter(|hwnd| surviving.contains(hwnd))
                    .map(WindowId::new)
                    .filter(|id| {
                        engine
                            .float_homes
                            .get(id)
                            .is_some_and(|home| home.output == output && home.workspace == state.id)
                    });
                if state.id == monitor.active_workspace {
                    if let Some(id) = ws.active_float {
                        monitor.focus_column = None;
                        monitor.set_focus(id);
                    } else if let Some(id) = tile {
                        monitor.set_focus(id);
                    }
                }
            }
        }
        if let Some(&output) = self.focused.and_then(|id| outputs.get(&id)) {
            engine.set_focused_output(output);
        }
        for saved in self.sizing {
            let id = WindowId::new(saved.hwnd);
            if !placed.contains(&saved.hwnd) || engine.locate_window(id).is_none() {
                continue;
            }
            if saved.maximized && !engine.is_maximized_to_edges(id) {
                engine.set_maximized_to_edges(id, true, backend);
            }
            if saved.fullscreen && !engine.is_fullscreen(id) {
                engine.set_fullscreen(id, true, saved.by_app, backend);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{WindowInfo, WindowState};
    use crate::layout::{ColumnDisplay, LayoutConfig, Workspace};

    const A: isize = -170_001;
    const B: isize = -170_002;
    const C: isize = -170_003;
    const D: isize = -170_004;

    fn engine_with(windows: &[isize]) -> TilingEngine {
        let mut engine = TilingEngine::new(LayoutConfig::default());
        let output = OutputId::from_name("test-display");
        let bounds = Rect::new(0, 0, 1920, 1080);
        engine.register_monitor(output, bounds, bounds);
        for &hwnd in windows {
            let id = WindowId::new(hwnd);
            engine.tiled_windows.insert(
                id,
                WindowInfo {
                    hwnd,
                    title: String::new(),
                    class_name: String::new(),
                    process_id: 123,
                    bounds,
                    state: WindowState::Normal,
                    is_visible: true,
                },
            );
            engine
                .monitors
                .get_mut(&output)
                .unwrap()
                .workspace_mut()
                .unwrap()
                .add_window_to_new_column(id);
        }
        engine
    }

    fn handoff(before: &TilingEngine, after: &mut TilingEngine) {
        let json = serde_json::to_vec(&Layout::capture(before)).unwrap();
        let saved: Layout = serde_json::from_slice(&json).unwrap();
        saved.restore(after, &BackendHandle::default_for_test());
    }

    #[test]
    fn keeps_workspace_order_name_focus_and_tab_selection_across_enumeration_order() {
        let mut before = engine_with(&[A, B, C]);
        let monitor = before.monitors.focused_mut().unwrap();
        let ws = monitor.workspace_mut().unwrap();
        ws.name = Some("Tests".into());
        ws.columns[0].width = Some(470);
        ws.columns.pop();
        assert!(ws.add_window_to_column(1, WindowId::new(C)));
        ws.columns[1].display = ColumnDisplay::Tabbed { active_tab: 1 };
        monitor.set_focus(WindowId::new(C));
        monitor.insert_workspace(4, Workspace::with_layout(WorkspaceLayout::Spiral));
        monitor.move_workspace_to_position(4, 0);

        let mut after = engine_with(&[C, A, B]);
        handoff(&before, &mut after);
        let monitor = after.monitors.focused().unwrap();
        assert_eq!(monitor.workspace_ids(), [4, 0]);
        assert_eq!(monitor.workspaces[&4].layout_mode, WorkspaceLayout::Spiral);
        let ws = monitor.workspace().unwrap();
        assert_eq!(ws.name.as_deref(), Some("Tests"));
        assert_eq!(ws.columns[0].width, Some(470));
        assert_eq!(
            ws.columns[1].display,
            ColumnDisplay::Tabbed { active_tab: 1 }
        );
        assert_eq!(monitor.focus_column, Some(1));
        assert_eq!(after.focused_window_hwnd(), Some(C));
    }

    #[test]
    fn drops_closed_tiles_and_keeps_new_or_reused_handles_in_the_new_layout() {
        let mut before = engine_with(&[A, B, C]);
        let monitor = before.monitors.focused_mut().unwrap();
        let ws = monitor.workspaces.remove(&0).unwrap();
        monitor.insert_workspace(0, Workspace::new());
        monitor.insert_workspace(7, ws);
        monitor.switch_workspace(7);
        let mut after = engine_with(&[D, C, A]);
        after
            .tiled_windows
            .get_mut(&WindowId::new(C))
            .unwrap()
            .process_id = 456;
        handoff(&before, &mut after);
        let monitor = after.monitors.focused().unwrap();
        assert_eq!(monitor.active_workspace, 7);
        let in_workspace = |hwnd| {
            after
                .locate_window(WindowId::new(hwnd))
                .map(|(_, ws, _)| ws)
        };
        assert_eq!(in_workspace(A), Some(7));
        assert_eq!(in_workspace(B), None);
        assert_eq!(in_workspace(C), Some(0));
        assert_eq!(in_workspace(D), Some(0));
        assert_eq!(monitor.workspaces[&7].column_count(), 1);
        assert_eq!(monitor.workspaces[&0].column_count(), 2);
    }

    #[test]
    fn keeps_a_manual_tile_even_when_startup_would_float_it() {
        let before = engine_with(&[A, B]);
        let mut after = engine_with(&[B, A]);
        let id = WindowId::new(A);
        let output = after.focused_output().unwrap();
        after.monitors.focused_mut().unwrap().remove_window(id);
        after.register_float(id, output, 0, Rect::new(30, 60, 600, 400));
        handoff(&before, &mut after);
        assert!(!after.is_floating(id));
        assert!(after.float_location(id).is_none());
        assert_eq!(after.locate_window(id), Some((output, 0, 0)));
        assert_eq!(
            after
                .monitors
                .focused()
                .unwrap()
                .workspace()
                .unwrap()
                .column_count(),
            2
        );
    }

    #[test]
    fn remembers_the_focused_float_its_stack_and_the_previous_tile() {
        let mut before = engine_with(&[A, B, C, D]);
        let output = before.focused_output().unwrap();
        let tile = WindowId::new(B);
        let front = WindowId::new(C);
        let back = WindowId::new(D);
        let monitor = before.monitors.focused_mut().unwrap();
        monitor.remove_window(front);
        monitor.remove_window(back);
        monitor.set_focus(tile);
        for id in [back, front] {
            before.register_float(id, output, 0, Rect::new(120, 140, 640, 480));
        }
        before.remember_action_focus(front);
        let mut after = engine_with(&[D, C, A, B]);
        handoff(&before, &mut after);
        let monitor = after.monitors.focused().unwrap();
        let ws = monitor.workspace().unwrap();
        assert_eq!(monitor.focus_window, Some(front));
        assert_eq!(monitor.focus_column, None);
        assert_eq!(ws.active_float, Some(front));
        assert_eq!(ws.active_window, Some(tile));
        assert!(after.float_homes[&front].seq > after.float_homes[&back].seq);
    }

    #[test]
    fn a_float_reappears_on_its_workspace_without_a_duplicate_tile() {
        let mut before = engine_with(&[A, B]);
        let output = before.focused_output().unwrap();
        let id = WindowId::new(B);
        let rect = Rect::new(120, 100, 700, 420);
        let monitor = before.monitors.focused_mut().unwrap();
        monitor.remove_window(id);
        monitor.insert_workspace(7, Workspace::new());
        before.register_float(id, output, 7, rect);
        let mut after = engine_with(&[B, A]);
        handoff(&before, &mut after);
        assert_eq!(after.float_location(id), Some((output, 7)));
        assert_eq!(after.float_homes[&id].rect, rect);
        assert!(after.locate_window(id).is_none());
        assert!(after.locate_window(WindowId::new(A)).is_some());
    }

    #[test]
    fn closing_the_first_tab_does_not_select_a_different_window_in_an_unfocused_column() {
        let mut before = engine_with(&[A, B, C, D]);
        let monitor = before.monitors.focused_mut().unwrap();
        let ws = monitor.workspace_mut().unwrap();
        ws.remove_window(WindowId::new(B));
        ws.remove_window(WindowId::new(C));
        ws.add_window_to_column(0, WindowId::new(B));
        ws.add_window_to_column(0, WindowId::new(C));
        ws.columns[0].display = ColumnDisplay::Tabbed { active_tab: 1 };
        monitor.set_focus(WindowId::new(D));
        let mut after = engine_with(&[D, C, B]);
        handoff(&before, &mut after);
        let ws = after.monitors.focused().unwrap().workspace().unwrap();
        assert_eq!(ws.columns[0].active_window(), Some(WindowId::new(B)));
        assert_eq!(after.focused_window_hwnd(), Some(D));
    }

    #[test]
    fn leaving_fullscreen_or_edge_maximization_restores_the_original_column_width() {
        let backend = BackendHandle::default_for_test();
        let id = WindowId::new(A);
        for fullscreen in [true, false] {
            let mut before = engine_with(&[A, B]);
            let monitor = before.monitors.focused_mut().unwrap();
            monitor.set_focus(id);
            monitor.workspace_mut().unwrap().columns[0].set_width(Some(536));
            if fullscreen {
                before.set_fullscreen(id, true, false, &backend);
            } else {
                before.set_maximized_to_edges(id, true, &backend);
            }
            let mut after = engine_with(&[B, A]);
            handoff(&before, &mut after);
            if fullscreen {
                assert!(after.is_fullscreen(id));
                after.set_fullscreen(id, false, false, &backend);
            } else {
                assert!(after.is_maximized_to_edges(id));
                after.set_maximized_to_edges(id, false, &backend);
            }
            let column = &after
                .monitors
                .focused()
                .unwrap()
                .workspace()
                .unwrap()
                .columns[0];
            assert!(!column.maximized);
            assert_eq!(column.width, Some(536));
        }
    }

    #[test]
    fn display_changes_leave_fresh_admission_intact() {
        let before = engine_with(&[A, B]);
        let mut after = engine_with(&[B, A]);
        let other = OutputId::from_name("another-display");
        let bounds = Rect::new(1920, 0, 1920, 1080);
        after.register_monitor(other, bounds, bounds);
        handoff(&before, &mut after);
        assert_eq!(after.locate_window(WindowId::new(B)).unwrap().2, 0);
        assert_eq!(after.locate_window(WindowId::new(A)).unwrap().2, 1);
    }
}
