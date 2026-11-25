use super::*;
use crate::backend::NativeBoundsSample;
use crate::layout::workspace::WorkspaceLayout;

impl TilingEngine {
    pub(crate) fn preview_window_placement(
        &self,
        window: &WindowInfo,
        native: NativeBoundsSample,
        backend: &BackendHandle,
    ) -> Option<Rect> {
        let id = WindowId::new(window.hwnd);
        if self.shut_down
            || self.tiled_windows.contains_key(&id)
            || self.motion.enabled
            || self.has_active_animations()
            || self.is_overview()
            || self.auto_tile_threshold.is_some()
            || self.gesture_output.is_some()
            || self.gesture_workspace_offset.is_some()
            || backend.display_change_deadline().is_some()
            || self.rule_flags.focus
        {
            return None;
        }
        let process_name = backend.process_name_for_pid(window.process_id);
        let aumid = self
            .rule_flags
            .aumid
            .then(|| backend.aumid_for_window(window.hwnd))
            .flatten();
        let rules =
            self.resolve_rules_for_open(window, process_name.as_deref(), aumid.as_deref(), false);
        let effective = native.bounds.merge(rules::RuleLimits::of(&rules));
        if native_bounds::open_floating(effective, rules.open_floating, rules.float)
            || rules.open_fullscreen == Some(true)
            || rules.open_maximized_to_edges == Some(true)
            || rules.open_maximized == Some(true)
            || rules.default_column_width == Some(None)
            || (self.config.strict_new_window_focus_policy && rules.open_focused.is_none())
        {
            return None;
        }
        let (output, destination) = self.rule_placement(window, &rules);
        let monitor = self.monitors.get(&output)?;
        let workspace = monitor.workspace()?;
        if self.monitors.focused_id() != Some(output)
            || destination.is_some_and(|destination| destination != monitor.active_workspace)
            || workspace.layout_mode != WorkspaceLayout::Scrolling
            || workspace
                .columns
                .iter()
                .flat_map(|column| &column.tiles)
                .any(|tile| {
                    self.window_sizing
                        .get(&tile.window_id)
                        .is_some_and(|mode| *mode != SizingMode::Normal)
                })
            || crate::backend::hooks::covers_monitor(window.bounds, monitor.bounds)
        {
            return None;
        }
        let cfg = self.active_workspace_config(output);
        if cfg.strip_frame {
            return None;
        }

        // Run the ordinary column sizing and reveal code against a scratch
        // monitor. No HWND is registered and no native layout pass runs here.
        let mut preview = Self::new(cfg.clone());
        let mut scratch_monitor = monitor.clone();
        scratch_monitor
            .workspaces
            .retain(|key, _| *key == monitor.active_workspace);
        preview.monitors.insert(output, scratch_monitor);
        preview.monitors.set_focused(output);
        preview.rule_state = self.rule_state.clone();
        preview.rule_state.insert(
            id,
            rules::RuleState {
                process_name,
                aumid,
                resolved: rules.clone(),
            },
        );
        preview.native_bounds_cache = self.native_bounds_cache.clone();
        preview.native_bounds_cache.insert(
            id,
            native_bounds::NativeBoundsCache::new(0, Some(native), std::time::Instant::now()),
        );
        preview.rule_limits = self.rule_limits.clone();
        preview.rule_heights = self.rule_heights.clone();
        preview.window_min_widths = self.window_min_widths.clone();
        preview.remember_open_rules(id, output, destination, window, &rules);
        preview.place_new_tile(
            id,
            output,
            destination,
            self.new_tile_width(output, destination, window, &rules),
        );
        preview.remember_column_width_spec(id, rules.default_column_width, rules.default_width_px);
        preview.sync_min_widths();
        preview.apply_new_column_policy(id);
        if rules.open_focused == Some(false) {
            if let Some(previous) = monitor.focus_window.or(self.os_foreground) {
                preview.monitors.get_mut(&output)?.set_focus(previous);
            }
        }
        preview.reveal_focused_column(output);

        let scratch_monitor = preview.monitors.get(&output)?;
        let work = Self::precise_tiling_area(scratch_monitor, cfg);
        let tile = preview
            .calculate_positions(scratch_monitor.workspace()?, work, cfg)
            .into_iter()
            .find_map(|(candidate, rect)| (candidate == id).then_some(rect))?;
        let inset = preview.rule_border_inset(id, cfg);
        let frame = preview
            .resolved_window_geometry(id, tile, cfg, inset, true)
            .window;
        let rect = crate::backend::preview_outer_rect(window.hwnd(), frame)?;
        let center = Point::new(
            rect.loc.x + rect.size.w as i32 / 2,
            rect.loc.y + rect.size.h as i32 / 2,
        );
        // A hidden preview must not open outside the view or turn into an
        // app-requested fullscreen window when ordinary admission reads it.
        (crate::window::has_tileable_area(rect.size.w, rect.size.h)
            && monitor.bounds.contains_point(center)
            && frame.loc.x >= monitor.bounds.loc.x
            && frame.right() <= monitor.bounds.right()
            && frame.loc.y >= monitor.bounds.loc.y
            && frame.bottom() <= monitor.bounds.bottom()
            && !crate::backend::hooks::covers_monitor(rect, monitor.bounds))
        .then_some(rect)
    }
}
