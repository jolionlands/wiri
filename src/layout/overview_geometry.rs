//! niri's overview camera, as pure arithmetic.
//!
//! niri's overview is not a "fit everything on one screen" zoom: the desktop is an
//! infinite grid (x: each workspace's endless strip of columns, y: the workspaces
//! stacked vertically) and the overview is the *same* grid seen through a fixed
//! zoom.  The camera pans in x (each workspace keeps its own horizontal view
//! offset) and in y (the workspace stack follows the focused workspace).
//!
//! Pinned source (niri `e19df12cf81ffe805609fee497da1a097066ad2f`):
//! * `src/layout/mod.rs:5034-5044` `compute_overview_zoom`: the configured zoom is
//!   clamped to `0.0001..=0.75` and the open/close animation interpolates
//!   `1 - progress * (1 - zoom)`.
//! * `src/layout/monitor.rs:1329-1336` `Monitor::workspace_size` /
//!   `workspace_gap` / `workspace_size_with_gap`: workspace size is the view scaled
//!   by the zoom (ceiled to physical pixels) and the gap between workspaces is 10%
//!   of the view height, also scaled by the zoom (at least one pixel).
//! * `src/layout/monitor.rs:1467-1497` `Monitor::workspaces_render_geo`: every
//!   workspace gets `y = (view.h - ws.h)/2 - render_idx * (ws.h + gap) + idx *
//!   (ws.h + gap)`, i.e. the active workspace is centred vertically and its
//!   neighbours show above and below; `x` centres the workspace in the view.
//!   `render_idx` is `workspace_render_idx()` (`src/layout/monitor.rs:1410-1465`),
//!   the fractional index of the focused workspace, animated by the workspace
//!   switch, and empty workspaces are ordinary entries of that stack.
//! * `src/layout/monitor.rs:1735-1745` `Monitor::render_workspaces`: each workspace is
//!   relocated to its `workspaces_render_geo` rectangle and rescaled by the zoom, so
//!   a window is drawn at `zoom * tile size`.
//!
//! Windows cannot rescale a live HWND, so wiri draws the same rectangles out of
//! DWM thumbnails and crops each one to its workspace rectangle, exactly like the
//! monitor bounds crop already implemented in `overlay::thumbnail_overview`.

use crate::utils::{Point, Rect, Size};

/// Smallest zoom niri will use: `compute_overview_zoom` clamps to it so the
/// workspaces never collapse to nothing.
pub const MIN_ZOOM: f64 = 0.0001;
/// Largest zoom niri will use, even if `overview { zoom }` asks for more
/// (`src/layout/mod.rs:5036`).
pub const MAX_ZOOM: f64 = 0.75;
/// niri's default `overview { zoom }` (`niri-config/src/misc.rs:147`).
pub const DEFAULT_ZOOM: f64 = 0.5;

/// The configured zoom, clamped the way `compute_overview_zoom` clamps it.
pub fn configured_zoom(zoom: f64) -> f64 {
    if !zoom.is_finite() {
        return DEFAULT_ZOOM;
    }
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

/// The zoom actually drawn at `progress` (0 = normal view, 1 = fully in the
/// overview): `compute_overview_zoom`'s `1 - p * (1 - zoom)`.
pub fn zoom_for_progress(zoom: f64, progress: f64) -> f64 {
    let zoom = configured_zoom(zoom);
    let progress = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (1.0 - progress * (1.0 - zoom)).max(MIN_ZOOM)
}

/// `Monitor::workspace_size`: the view scaled by the zoom, ceiled like niri's
/// `to_physical_precise_ceil` at scale 1.
pub fn workspace_size(view: Rect, zoom: f64) -> Size {
    let zoom = if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    };
    Size::new(
        ((view.size.w as f64 * zoom).ceil() as u32).max(1),
        ((view.size.h as f64 * zoom).ceil() as u32).max(1),
    )
}

/// `Monitor::workspace_gap`: 10% of the view height, scaled by the zoom, at least
/// one pixel (`round_logical_in_physical_max1`).
pub fn workspace_gap(view: Rect, zoom: f64) -> i32 {
    let zoom = if zoom.is_finite() {
        zoom.clamp(0.0, 1.0)
    } else {
        1.0
    };
    ((view.size.h as f64 * 0.1 * zoom).round() as i32).max(1)
}

/// Round half away from zero, like niri's `round_logical_in_physical` at scale 1.
fn round_logical(value: f64) -> i32 {
    if value >= 0.0 {
        (value + 0.5) as i32
    } else {
        -((-value + 0.5) as i32)
    }
}

/// `Monitor::workspaces_render_geo`, for `count` workspaces:
/// `y = static_offset.y + (idx - render_index) * (ws.h + gap)`,
/// `x = static_offset.x`, where `static_offset` centres the workspace in the view.
///
/// `render_index` is the fractional focused-workspace index, so a workspace switch
/// pans the camera in y instead of jumping.
pub fn workspace_rects(view: Rect, count: usize, render_index: f64, zoom: f64) -> Vec<Rect> {
    let size = workspace_size(view, zoom);
    let gap = workspace_gap(view, zoom);
    let stride = size.h as i32 + gap;
    let render_index = if render_index.is_finite() {
        render_index
    } else {
        0.0
    };
    let static_offset = Point::new(
        round_logical((view.size.w as f64 - size.w as f64) / 2.0),
        round_logical((view.size.h as f64 - size.h as f64) / 2.0),
    );
    let first_y = round_logical(-render_index * stride as f64);
    (0..count)
        .map(|idx| {
            Rect::new(
                view.loc.x + static_offset.x,
                view.loc.y + static_offset.y + first_y + idx as i32 * stride,
                size.w,
                size.h,
            )
        })
        .collect()
}

/// wiri `depth { overview }`: workspace rows away from the current one recede.  A row
/// `distance` rows away is drawn at this share of its size (1 for the current row).
pub fn depth_scale(distance: f64) -> f64 {
    let d = if distance.is_finite() {
        distance.abs().min(3.0)
    } else {
        0.0
    };
    1.0 / (1.0 + DEPTH_STEP * d)
}

/// ... and at this share of its opacity.
pub fn depth_opacity(distance: f64) -> f64 {
    let d = if distance.is_finite() {
        distance.abs().min(2.5)
    } else {
        0.0
    };
    1.0 - DEPTH_FADE * d
}

const DEPTH_STEP: f64 = 0.22;
const DEPTH_FADE: f64 = 0.16;

/// [`workspace_rects`] with depth: each row shrinks about its own centre by
/// [`depth_scale`], and rows draw nearer the current one by `(1 + scale) / 2` as they
/// recede, the way rows further away look closer together.  Returns each row with its
/// scale.  The current row (the camera's fractional index) is unchanged.
pub fn workspace_rects_with_depth(
    view: Rect,
    count: usize,
    render_index: f64,
    zoom: f64,
) -> Vec<(Rect, f64)> {
    let render_index = if render_index.is_finite() {
        render_index
    } else {
        0.0
    };
    let centre_y = view.loc.y as f64 + view.size.h as f64 / 2.0;
    workspace_rects(view, count, render_index, zoom)
        .into_iter()
        .enumerate()
        .map(|(idx, r)| {
            let s = depth_scale(idx as f64 - render_index);
            let row_cy = r.loc.y as f64 + r.size.h as f64 / 2.0;
            let cy = centre_y + (row_cy - centre_y) * (1.0 + s) / 2.0;
            let cx = r.loc.x as f64 + r.size.w as f64 / 2.0;
            let w = (r.size.w as f64 * s).round().max(1.0);
            let h = (r.size.h as f64 * s).round().max(1.0);
            (
                Rect::new(
                    (cx - w / 2.0).round() as i32,
                    (cy - h / 2.0).round() as i32,
                    w as u32,
                    h as u32,
                ),
                s,
            )
        })
        .collect()
}

/// The one per-workspace horizontal camera.
///
/// Each workspace keeps its own endless strip and therefore its own view offset, so
/// the overview shows the columns that workspace currently shows (scaled), and
/// `focus-column-left/right` pans *that* strip.  niri has no unified camera
/// (`src/layout/monitor.rs:1720-1730` relocates every workspace by its own
/// `geo.loc` and lets the workspace scroll itself), so `monitor_camera` is `None`
/// today; the opt-in `layout { unified-grid }` mode fills it with the monitor's
/// camera so every row shares one horizontal offset.
pub fn workspace_camera(workspace_scroll: i32, monitor_camera: Option<i32>) -> i32 {
    monitor_camera.unwrap_or(workspace_scroll)
}

/// The horizontal offset the overview still has to apply to a workspace's tiles.
///
/// The per-workspace layout already subtracts the workspace's own camera
/// (`calculate_positions_at_zoom` uses `col_x - scroll_offset.x`), so niri's
/// per-workspace camera needs no extra offset here.  A shared monitor camera is the
/// difference between the two offsets.
pub fn workspace_camera_adjustment(workspace_scroll: i32, monitor_camera: Option<i32>) -> i32 {
    workspace_camera(workspace_scroll, monitor_camera) - workspace_scroll
}

/// Intersect two screen rectangles; `None` when they do not overlap.
pub fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.loc.x.max(b.loc.x);
    let y = a.loc.y.max(b.loc.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    if right <= x || bottom <= y {
        return None;
    }
    Some(Rect::new(x, y, (right - x) as u32, (bottom - y) as u32))
}

/// Where a tile drawn at `tile` (in the workspace's own, unscaled coordinate space,
/// already offset by the workspace's horizontal camera) lands on screen when the
/// workspace rectangle is `workspace`.  niri relocates to `geo.loc` and rescales by
/// the zoom (`src/layout/monitor.rs:1735-1745`), so the tile's offset inside the
/// workspace is multiplied by the zoom.
pub fn zoom_tile(tile: Rect, workspace: Rect, view: Rect, zoom: f64) -> Rect {
    let zoom = if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    };
    // Project both edges in the same coordinate system. Rounding the width
    // independently can separate two tiles that shared an edge before zoom.
    let project = |start: i32, length: u32, view_start: i32, workspace_start: i32| {
        let offset = f64::from(start) - f64::from(view_start);
        let first = (offset * zoom).round();
        let last = ((offset + f64::from(length)) * zoom).round();
        (
            (f64::from(workspace_start) + first) as i32,
            ((last - first) as u32).max(1),
        )
    };
    let (x, width) = project(tile.loc.x, tile.size.w, view.loc.x, workspace.loc.x);
    let (y, height) = project(tile.loc.y, tile.size.h, view.loc.y, workspace.loc.y);
    Rect::new(x, y, width, height)
}

/// The visible part of a published thumbnail: the workspace crop first, so a
/// column that scrolls past the workspace edge is cut there, at any zoom.
pub fn visible_tile(tile: Rect, workspace: Rect) -> Option<Rect> {
    intersect(tile, workspace)
}

#[cfg(test)]
mod depth_tests {
    use super::*;

    #[test]
    fn rows_away_from_the_current_one_recede_without_overlapping() {
        let view = Rect::new(0, 0, 1366, 728);
        let flat = workspace_rects(view, 4, 1.0, 0.5);
        let deep = workspace_rects_with_depth(view, 4, 1.0, 0.5);
        // The current row is untouched.
        assert_eq!(deep[1], (flat[1], 1.0));
        // Neighbours are smaller, dimmer the further they are, and stay centred in x.
        assert!(deep[0].1 < 1.0 && deep[2].1 == deep[0].1 && deep[3].1 < deep[2].1);
        for (rect, _) in &deep {
            let cx = rect.loc.x as i64 * 2 + rect.size.w as i64;
            assert!((cx - flat[1].loc.x as i64 * 2 - flat[1].size.w as i64).abs() <= 2);
        }
        assert!(depth_opacity(2.0) < depth_opacity(1.0) && depth_opacity(0.0) == 1.0);
        // Order and gaps survive: each row starts below the previous one's bottom.
        for pair in deep.windows(2) {
            assert!(pair[1].0.loc.y > pair[0].0.loc.y + pair[0].0.size.h as i32);
        }
        // A fractional index (mid-pan) keeps both neighbours partly deep.
        let mid = workspace_rects_with_depth(view, 3, 0.5, 0.5);
        assert_eq!(mid[0].1, mid[1].1);
        assert!(mid[0].1 < 1.0);
        assert_eq!(depth_scale(f64::NAN), 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_tiles_share_pixel_edges_at_fractional_zoom() {
        let view = Rect::new(-1500, 100, 1440, 900);
        let workspace = Rect::new(-1000, 300, 720, 450);
        for start in [-13, 1, 3] {
            let tile = Rect::new(view.loc.x + start, view.loc.y + start, 13, 13);
            let right = Rect::new(tile.right(), tile.loc.y, 15, 13);
            let below = Rect::new(tile.loc.x, tile.bottom(), 13, 15);
            for zoom in [0.3, 0.5, 0.75] {
                let first = zoom_tile(tile, workspace, view, zoom);
                assert_eq!(first.right(), zoom_tile(right, workspace, view, zoom).loc.x);
                assert_eq!(
                    first.bottom(),
                    zoom_tile(below, workspace, view, zoom).loc.y
                );
            }
        }
    }

    fn view() -> Rect {
        Rect::new(0, 0, 1366, 768)
    }

    /// niri `compute_overview_zoom` (`src/layout/mod.rs:5034`): the config value is
    /// clamped to 0.0001..=0.75, and only the *animation* interpolates towards 1.
    #[test]
    fn zoom_comes_from_config_and_is_clamped_like_niri() {
        assert_eq!(configured_zoom(0.3), 0.3);
        assert_eq!(configured_zoom(0.5), DEFAULT_ZOOM);
        assert_eq!(configured_zoom(0.9), MAX_ZOOM);
        assert_eq!(configured_zoom(-2.0), MIN_ZOOM);
        assert_eq!(configured_zoom(0.0), MIN_ZOOM);
        assert_eq!(configured_zoom(f64::NAN), DEFAULT_ZOOM);
        // Open/close animation endpoints and middle.
        assert_eq!(zoom_for_progress(0.5, 0.0), 1.0);
        assert_eq!(zoom_for_progress(0.5, 1.0), 0.5);
        assert_eq!(zoom_for_progress(0.5, 0.5), 0.75);
        assert_eq!(zoom_for_progress(0.5, 2.0), 0.5);
    }

    /// A workspace is `zoom * view` and the gap is 10% of the view height, times the
    /// zoom (niri `src/layout/monitor.rs:1329-1341`).
    #[test]
    fn workspace_size_and_gap_follow_the_zoom() {
        let size = workspace_size(view(), 0.5);
        assert_eq!((size.w, size.h), (683, 384));
        assert_eq!(workspace_gap(view(), 0.5), 38); // 38.4 rounded
        assert_eq!(workspace_gap(view(), 1.0), 77); // 76.8 rounded
        assert_eq!(workspace_gap(view(), 0.01), 1); // never below one pixel
                                                    // 0.3 of 1366 = 409.8, ceiled like niri's physical ceil.
        assert_eq!(workspace_size(view(), 0.3).w, 410);
    }

    /// niri `Monitor::workspaces_render_geo` (`src/layout/monitor.rs:1467`): the
    /// focused workspace is centred, neighbours above and below keep the 10% gap,
    /// and the stack is a *camera*, so off-screen workspaces have off-screen y.
    #[test]
    fn focused_workspace_is_centred_and_neighbours_are_visible() {
        let rects = workspace_rects(view(), 5, 2.0, 0.5);
        // (1366-683)/2 = 341.5 -> 342; (768-384)/2 = 192.
        assert_eq!(rects[2], Rect::new(342, 192, 683, 384));
        let stride = 384 + 38;
        assert_eq!(rects[1], Rect::new(342, 192 - stride, 683, 384));
        assert_eq!(rects[3], Rect::new(342, 192 + stride, 683, 384));
        // The neighbour above is partly visible: its bottom 192-38 pixels are on screen.
        assert!(rects[1].intersects(view()));
        assert_eq!(rects[1].bottom(), 192 - 38);
        // The second neighbour up is entirely off screen.
        assert!(!rects[0].intersects(view()));
        assert_eq!(rects.len(), 5);
    }

    /// The vertical camera follows the focused workspace, including mid-animation.
    #[test]
    fn camera_pans_vertically_with_the_focused_workspace() {
        let stride = (workspace_size(view(), 0.5).h + workspace_gap(view(), 0.5) as u32) as i32;
        let first = workspace_rects(view(), 3, 0.0, 0.5);
        let second = workspace_rects(view(), 3, 1.0, 0.5);
        assert_eq!(second[0].loc.y - first[0].loc.y, -stride);
        assert_eq!(second[1].loc.y, first[0].loc.y); // workspace 1 is now where 0 was
                                                     // Halfway through the switch the stack sits half a stride up.
        let middle = workspace_rects(view(), 3, 0.5, 0.5);
        assert_eq!(first[0].loc.y - middle[0].loc.y, stride / 2);
    }

    /// A 3x10 grid: x is each workspace's own strip camera, y is the workspace stack.
    #[test]
    fn navigation_across_x_and_y_in_a_three_by_ten_grid() {
        let zoom = 0.5;
        // 10 workspaces, focused one in the middle: only a few are on screen.
        let rects = workspace_rects(view(), 10, 5.0, zoom);
        let on_screen: Vec<usize> = rects
            .iter()
            .enumerate()
            .filter(|(_, r)| r.intersects(view()))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(on_screen, vec![4, 5, 6]);
        // Each workspace's strip is panned by its own camera.
        assert_eq!(workspace_camera(400, None), 400);
        assert_eq!(workspace_camera(400, Some(120)), 120);
        // The layout already applied the workspace's own camera, so niri's
        // per-workspace overview needs no extra offset; a shared monitor camera is
        // the difference between the two.
        assert_eq!(workspace_camera_adjustment(400, None), 0);
        assert_eq!(workspace_camera_adjustment(400, Some(120)), -280);
        // Column focus moves pan the strip; the tile's on-screen x follows it.
        let ws = rects[5];
        let tile = Rect::new(1000, 0, 500, 768);
        let before = zoom_tile(tile, ws, view(), zoom);
        let after = zoom_tile(Rect::new(1000 - 300, 0, 500, 768), ws, view(), zoom);
        assert_eq!(before.loc.x - after.loc.x, 150);
    }

    /// Empty workspaces are ordinary entries of niri's stack, so they keep their
    /// slot and the neighbours do not jump.
    #[test]
    fn empty_workspaces_keep_their_slot_in_the_stack() {
        let rects = workspace_rects(view(), 4, 1.0, 0.5);
        let stride = 384 + 38;
        assert_eq!(rects[1].loc.y, 192);
        assert_eq!(rects[2].loc.y, 192 + stride);
        assert_eq!(rects[2], Rect::new(342, 192 + stride, 683, 384));
    }

    /// wiri `unified-grid` in the overview: with the monitor's one camera, a column at
    /// strip x `k * 416` is drawn at the same screen x in every row, whatever each row's
    /// own remembered offset is (three rows of 4, 2 and 6 equal columns). With the mode
    /// off every row keeps its own camera, which is niri's behaviour, unchanged.
    #[test]
    fn a_unified_camera_puts_the_same_strip_x_at_the_same_screen_x_in_every_row() {
        let view = view();
        let zoom = 0.5;
        let rects = workspace_rects(view, 3, 1.0, zoom);
        // Column k starts at k * (400 px + 16 px) in every row; rows 0..2 hold 4, 2 and 6.
        let column_count = [4, 2, 6];
        let own_offset = [0, 500, 1200];
        let monitor_camera = 316;
        let drawn_x = |row: usize, k: usize, camera: Option<i32>| {
            let own = own_offset[row];
            let adjustment = workspace_camera_adjustment(own, camera);
            // `calculate_positions_at_zoom` already subtracts the row's own offset.
            let tile = Rect::new(
                k as i32 * (400 + 16) - own - adjustment,
                0,
                400,
                view.size.h,
            );
            zoom_tile(tile, rects[row], view, zoom).loc.x
        };
        // The first two columns exist in every row.
        for k in 0..2 {
            assert!(column_count.iter().all(|count| k < *count));
            let unified: Vec<i32> = (0..3)
                .map(|row| drawn_x(row, k, Some(monitor_camera)))
                .collect();
            assert_eq!(unified[0], unified[1], "column {k} row 0 vs row 1");
            assert_eq!(unified[1], unified[2], "column {k} row 1 vs row 2");
        }
        // Also inside the workspace rect: (683 - 400 * 0.5) is not the whole frame, so
        // this is the zoom of a strip x, not a fit.
        assert_eq!(
            drawn_x(2, 1, Some(monitor_camera)) - drawn_x(2, 0, Some(monitor_camera)),
            208
        );
        // Mode off: each row draws through its own camera, so the rows differ.
        let off: Vec<i32> = (0..3).map(|row| drawn_x(row, 0, None)).collect();
        assert_ne!(off[0], off[1]);
        assert_ne!(off[1], off[2]);
        // The two seams the rows are built from: niri's per-row camera, and the monitor's
        // one camera in unified mode.
        assert_eq!(workspace_camera(own_offset[0], None), own_offset[0]);
        assert_eq!(
            workspace_camera(own_offset[0], Some(monitor_camera)),
            monitor_camera
        );
    }

    /// A thumbnail whose column runs past the workspace edge is cropped exactly
    /// there (`Monitor::render_workspaces` crops to the workspace height and the
    /// workspace's own render rect); a fully off-screen column is dropped.
    #[test]
    fn a_column_past_the_workspace_edge_is_cropped_and_one_beyond_is_dropped() {
        let ws = Rect::new(342, 192, 683, 384);
        // Half inside the workspace's right edge.
        let tile = Rect::new(900, 192, 400, 384);
        let visible = visible_tile(tile, ws).expect("edge column is visible");
        assert_eq!(visible, Rect::new(900, 192, 125, 384));
        assert_eq!(visible.right(), ws.right());
        // Not intersecting at all.
        assert_eq!(visible_tile(Rect::new(1100, 192, 100, 100), ws), None);
        assert_eq!(intersect(ws, Rect::new(0, 0, 10, 10)), None);
    }

    /// `zoom_tile` is the fixture the live gate reads: a full-height tile becomes
    /// exactly `zoom` times its size, not "fit to the screen".
    #[test]
    fn tile_size_is_the_zoom_times_the_tile_size() {
        let view = view();
        let ws = workspace_rects(view, 1, 0.0, 0.3)[0];
        let tile = Rect::new(0, 0, 1366, 768);
        let scaled = zoom_tile(tile, ws, view, 0.3);
        assert_eq!(scaled.size, Size::new(410, 230));
        assert_eq!((scaled.loc.x, scaled.loc.y), (478, 269));
    }
}
