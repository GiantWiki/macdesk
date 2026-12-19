use crate::actions::AppAction;
use super::todo::{self, TodoLine, parse_todo_lines};
use super::media_controls::{draw_media_tile, draw_transport};
use chrono::{Datelike, Local, NaiveDate};
use macdesk_core::config::{MacDeskConfig, WidgetItemConfig};
use macdesk_core::dock_metrics::ScreenRect;
use macdesk_core::island_model::format_net_speed_short;
use macdesk_core::lunar::solar_to_lunar;
use macdesk_core::state::{AppSnapshot, PeripheralBattery, PeripheralKind};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use std::time::{Duration, Instant};

const CARD_PAD: f32 = 8.0;
const SMALL_W: f32 = 164.0;
const SMALL_H: f32 = 154.0;
const WIDE_W: f32 = 340.0; // exact SMALL_W * 2 + 12
const WIDE_H: f32 = 154.0;
const LARGE_W: f32 = 340.0;
const LARGE_H: f32 = 320.0; // exact SMALL_H * 2 + 12
const GRID_GAP: f32 = 12.0;
const MAX_WIDGET_SLOTS: usize = 16;

pub(super) fn countdown_date(input: &str) -> Option<NaiveDate> {
    let input = input.trim();
    if input.len() != 10 || !input.bytes().enumerate().all(|(i, byte)| match i {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    }) {
        return None;
    }
    NaiveDate::parse_from_str(input, "%Y-%m-%d").ok().filter(|date| date.year() > 0)
}

#[derive(Clone)]
pub enum WidgetHit {
    Action(AppAction),
}

/// Returns logical `(card_w, card_h)` for `"small"` (`1x1`), `"wide"` (`2x1`), or `"large"` (`2x2`).
pub fn widget_card_dims(size: &str) -> (f32, f32) {
    match size {
        "wide" => (WIDE_W, WIDE_H),
        "large" => (LARGE_W, LARGE_H),
        _ => (SMALL_W, SMALL_H),
    }
}

pub fn next_widget_size(size: &str) -> &'static str {
    match size {
        "small" => "wide",
        "wide" => "large",
        _ => "small",
    }
}

/// `wide` (2×1) and `large` (2×2) clock cards print a live `:SS` counter; `small` (1×1) shows `HH:MM`.
pub fn size_shows_clock_seconds(size: &str) -> bool {
    matches!(size, "wide" | "large")
}

pub fn next_widget_accent(accent: &str) -> &'static str {
    match accent {
        "" => "blue",
        "blue" => "purple",
        "purple" => "green",
        "green" => "amber",
        "amber" => "rose",
        "rose" => "teal",
        _ => "",
    }
}

pub fn accent_color_opt(accent: &str, theme: &Theme) -> Option<Color> {
    match accent {
        "blue" => Some(Color::rgb_u8(28, 126, 255, 1.0)),
        "purple" => Some(theme.purple),
        "green" => Some(theme.success),
        "amber" => Some(theme.warn),
        "rose" => Some(Color::rgb_u8(255, 55, 95, 1.0)),
        "teal" => Some(Color::rgb_u8(48, 198, 212, 1.0)),
        _ => None,
    }
}

fn widget_win_dims(size: &str) -> (i32, i32) {
    let (cw, ch) = widget_card_dims(size);
    (
        (cw + CARD_PAD * 2.0).round() as i32,
        (ch + CARD_PAD * 2.0).round() as i32,
    )
}

fn rects_overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32), pad: f32) -> bool {
    a.0 < b.0 + b.2 + pad
        && a.0 + a.2 + pad > b.0
        && a.1 < b.1 + b.3 + pad
        && a.1 + a.3 + pad > b.1
}

/// Computes a crisp, non-overlapping logical `(card_x, card_y)` slot on the primary desktop,
/// flowing top-to-bottom along right-aligned 2-column tracks and spilling cleanly leftward when full
/// (NEVER clipping off the bottom of the screen!).
pub fn find_free_widget_slot(
    size: &str,
    log_screen_w: f32,
    log_screen_h: f32,
    occupied: &[(f32, f32, f32, f32)],
) -> (f32, f32) {
    let (cw, ch) = widget_card_dims(size);
    let top_min = 46.0f32;
    let bottom_lim = (log_screen_h - 96.0).max(top_min + LARGE_H);
    let right_margin = 20.0f32;
    let macro_col_w = WIDE_W + GRID_GAP;
    let step_y = SMALL_H + GRID_GAP;
    let max_cols = ((log_screen_w - 24.0) / macro_col_w).floor().max(1.0) as usize;
    let max_rows = (((bottom_lim - top_min) + GRID_GAP) / step_y).floor().max(1.0) as usize;

    for col in 0..max_cols {
        let col_right = log_screen_w - right_margin - col as f32 * macro_col_w;
        let col_left = (col_right - WIDE_W).max(12.0);
        for row in 0..max_rows {
            let y = top_min + row as f32 * step_y;
            if y + ch > bottom_lim + 6.0 && row > 0 {
                continue;
            }
            let x_candidates: &[f32] = if cw <= SMALL_W + 1.0 {
                &[col_left, col_left + SMALL_W + GRID_GAP]
            } else {
                &[col_left]
            };
            for &x in x_candidates {
                if x < 10.0 || x + cw > log_screen_w - 8.0 {
                    continue;
                }
                let cand = (x, y, cw, ch);
                if !occupied.iter().any(|&o| rects_overlap(cand, o, 6.0)) {
                    return (x, y);
                }
            }
        }
    }

    // Fallback: stagger slightly if desktop is completely packed
    let n = occupied.len() as f32;
    let fx = (log_screen_w - right_margin - cw - (n % 4.0) * 24.0).max(14.0);
    let fy = (top_min + (n % 5.0) * 28.0).min((bottom_lim - ch).max(top_min));
    (fx, fy)
}

/// Snaps a dragged widget card's logical `(card_x, card_y)` to neighboring widgets' edges
/// (flush left/right/top/bottom or exact `GRID_GAP` = 12px spacing within a 14px magnetic zone),
/// falling back to a gentle 12px desktop grid when far from other widgets.
pub fn snap_card_to_neighbors_or_grid(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    neighbors: &[(f32, f32, f32, f32)],
) -> (f32, f32) {
    const THRESH: f32 = 14.0;
    let mut best_x = x;
    let mut best_dx = THRESH + 1.0;
    let mut best_y = y;
    let mut best_dy = THRESH + 1.0;

    for &(nx, ny, nw, nh) in neighbors {
        let near_y = y < ny + nh + 48.0 && y + h > ny - 48.0;
        let near_x = x < nx + nw + 48.0 && x + w > nx - 48.0;

        // Flush left/right makes sense when vertically aligned; exact 12px side gap only when vertically adjacent
        let mut x_cands = [f32::INFINITY; 4];
        x_cands[0] = nx;
        x_cands[1] = nx + nw - w;
        if near_y {
            x_cands[2] = nx + nw + GRID_GAP;
            x_cands[3] = nx - GRID_GAP - w;
        }
        for cx in x_cands {
            let d = (x - cx).abs();
            if d < best_dx {
                best_dx = d;
                best_x = cx;
            }
        }

        // Flush top/bottom makes sense when horizontally aligned; exact 12px vertical gap only when horizontally adjacent
        let mut y_cands = [f32::INFINITY; 4];
        y_cands[0] = ny;
        y_cands[1] = ny + nh - h;
        if near_x {
            y_cands[2] = ny + nh + GRID_GAP;
            y_cands[3] = ny - GRID_GAP - h;
        }
        for cy in y_cands {
            let d = (y - cy).abs();
            if d < best_dy {
                best_dy = d;
                best_y = cy;
            }
        }
    }

    let final_x = if best_dx <= THRESH {
        best_x
    } else {
        (x / GRID_GAP).round() * GRID_GAP
    };
    let final_y = if best_dy <= THRESH {
        best_y
    } else {
        (y / GRID_GAP).round() * GRID_GAP
    };
    (final_x, final_y)
}

struct WidgetSlot {
    id: String,
    kind: String,
    size: String,
    win: ComposedWindow,
    hovered: bool,
    hover_pos: Option<(f32, f32)>,
    last_hover_idx: Option<usize>,
    press_start_screen: Option<(i32, i32)>,
    drag_offset: (f32, f32),
    dragging: bool,
    last_click_at: Option<Instant>,
    last_drag_paint: Instant,
    hits: Vec<(RectF, WidgetHit)>,
    dirty: bool,
}

/// Independent Per-Widget Wallpaper-Layer (`HWND_BOTTOM`) Desktop Widgets Host!
/// Each widget gets its own lightweight DirectComposition surface so:
/// - Every widget can be dragged freely to ANY position on the desktop (with 12px magnetic snap)
/// - Spaces between widgets stay 100% native desktop (zero click-through blockage!)
/// - Supports 3 macOS sizes (`1x1`, `2x1`, `2x2`), custom glass tints, and direct editing
/// - Only dirty widgets repaint when clock/stats/media/AI/weather updates!
pub struct WidgetsView {
    pub test_windows: bool,
    slots: Vec<WidgetSlot>,
    monitor: ScreenRect,
    monitor_dpi: Option<f32>,
    monitor_changed: bool,
    layout_changed: bool,
    pub dirty: bool,
}

impl WidgetsView {
    pub fn new(screen_w: i32, screen_h: i32, _cfg: &MacDeskConfig) -> anyhow::Result<Self> {
        Ok(Self {
            test_windows: false,
            slots: Vec::with_capacity(8),
            monitor: ScreenRect { left: 0, top: 0, right: screen_w, bottom: screen_h },
            monitor_dpi: None,
            monitor_changed: true,
            layout_changed: false,
            dirty: true,
        })
    }

    /// Returns and clears the one-shot layout repair flag. Startup normalization and
    /// automatic collision repair must be persisted just like a manual drag.
    pub fn take_layout_changed(&mut self) -> bool {
        std::mem::take(&mut self.layout_changed)
    }

    pub fn any_visible(&self) -> bool {
        self.slots.iter().any(|s| s.win.visible)
    }

    /// Puts every widget in the layer appropriate for the current shell state.
    ///
    /// Widgets are `WS_EX_NOACTIVATE`, so Windows never notifies them when Win+D covers them. Keep
    /// them in the non-topmost desktop band above the wallpaper host in both shell states. The
    /// anchor repair raises them over the wallpaper without placing them over application windows.
    ///
    /// One Z-order snapshot is shared by all widgets (the old loop re-scanned the whole desktop per
    /// widget), and healthy widgets cost a pure slice check. Returns `(moved, failed)` so the main
    /// loop can log a widget that keeps refusing to sit in the layer instead of silently burning
    /// every tick.
    pub fn reconcile_desktop_layer(&mut self) -> (u32, u32) {
        if self.test_windows {
            return (0, 0);
        }
        let mut ids: Vec<isize> = Vec::with_capacity(self.slots.len());
        for slot in &mut self.slots {
            if !slot.win.visible {
                continue;
            }
            if slot.win.restore_desktop_visibility() {
                slot.dirty = true;
                self.dirty = true;
            }
            ids.push(slot.win.hwnd_isize());
        }
        let report = macdesk_win32::windows::place_widgets_in_desktop_layer(&ids);
        (report.moved, report.failed)
    }

    pub fn drop_gpu_resources(&mut self) {
        for s in &mut self.slots {
            s.win.drop_gpu_resources();
            s.dirty = true;
        }
        self.dirty = true;
    }

    pub fn take_device_lost(&mut self) -> bool {
        let mut lost = false;
        for s in &mut self.slots {
            if s.win.take_device_lost() {
                lost = true;
            }
        }
        lost
    }

    pub fn mark_all_dirty(&mut self) {
        for s in &mut self.slots {
            s.dirty = true;
        }
        self.dirty = true;
    }

    pub fn mark_kind_dirty(&mut self, kind: &str) {
        let mut any = false;
        for s in &mut self.slots {
            if s.kind == kind {
                s.dirty = true;
                any = true;
            }
        }
        if any {
            self.dirty = true;
        }
    }

    /// True when a live clock widget paints a seconds counter (`wide` / `large` presets).
    /// Those slots must be invalidated every second instead of only on minute rollover,
    /// otherwise the digits stay frozen until a hover event happens to repaint them.
    pub fn clock_shows_seconds(&self) -> bool {
        self.slots
            .iter()
            .any(|s| s.kind == "clock" && size_shows_clock_seconds(&s.size) && s.win.visible)
    }

    pub fn set_monitor(&mut self, monitor: ScreenRect) {
        let dpi = macdesk_win32::windows::monitor_dpi_scale(monitor);
        if self.monitor == monitor && self.monitor_dpi == dpi {
            return;
        }
        self.monitor = monitor;
        self.monitor_dpi = dpi;
        self.monitor_changed = true;
        for slot in &mut self.slots {
            if slot.press_start_screen.take().is_some() {
                slot.win.release_capture();
            }
            slot.dragging = false;
        }
        self.mark_all_dirty();
    }

    pub fn reset_positions(&mut self, cfg: &mut MacDeskConfig) {
        cfg.widgets.x = None;
        cfg.widgets.y = None;
        for item in &mut cfg.widgets.items {
            item.x = None;
            item.y = None;
        }
        self.mark_all_dirty();
    }

    pub fn mark_id_dirty(&mut self, id: &str) {
        for s in &mut self.slots {
            if s.id == id {
                s.dirty = true;
                self.dirty = true;
            }
        }
    }

    /// After resizing a widget (e.g. `1x1` -> `2x2`), clamps it inside the widget display
    /// and relocates it to the nearest clean non-overlapping slot if it would now cover a neighbor!
    pub fn relocate_if_overlapping(&mut self, cfg: &mut MacDeskConfig, id: &str, dpi_hint: f32) {
        let dpi = self.monitor_dpi.unwrap_or(dpi_hint).max(0.5);
        let Some(target_idx) = cfg.widgets.items.iter().position(|w| w.id == id) else {
            return;
        };
        let target_size = cfg.widgets.items[target_idx].size.clone();
        let (win_w, win_h) = widget_win_dims(&target_size);
        let (cw, ch) = widget_card_dims(&target_size);
        let (cur_px, cur_py) = match (
            cfg.widgets.items[target_idx].x,
            cfg.widgets.items[target_idx].y,
        ) {
            (Some(px), Some(py)) => self.clamp_phys_pos(dpi, win_w, win_h, px, py),
            _ => return,
        };
        let cur_rect = (
            cur_px as f32 / dpi + CARD_PAD,
            cur_py as f32 / dpi + CARD_PAD,
            cw,
            ch,
        );

        let mut neighbors: Vec<(f32, f32, f32, f32)> = Vec::new();
        for (i, other) in cfg.widgets.items.iter().enumerate() {
            if i == target_idx {
                continue;
            }
            if let (Some(ox), Some(oy)) = (other.x, other.y) {
                let (ow, oh) = widget_card_dims(&other.size);
                neighbors.push((
                    ox as f32 / dpi + CARD_PAD,
                    oy as f32 / dpi + CARD_PAD,
                    ow,
                    oh,
                ));
            }
        }

        if neighbors.iter().any(|&o| rects_overlap(cur_rect, o, 4.0)) {
            let log_screen_w = self.monitor.width() as f32 / dpi;
            let log_screen_h = self.monitor.height() as f32 / dpi;
            let (lx, ly) = find_free_widget_slot(&target_size, log_screen_w, log_screen_h, &neighbors);
            let (nx, ny) = self.clamp_phys_pos(
                dpi,
                win_w,
                win_h,
                ((lx - CARD_PAD) * dpi).round() as i32,
                ((ly - CARD_PAD) * dpi).round() as i32,
            );
            cfg.widgets.items[target_idx].x = Some(nx);
            cfg.widgets.items[target_idx].y = Some(ny);
        } else {
            cfg.widgets.items[target_idx].x = Some(cur_px);
            cfg.widgets.items[target_idx].y = Some(cur_py);
        }
        self.mark_id_dirty(id);
    }

    fn clamp_phys_pos(&self, dpi: f32, win_w: i32, win_h: i32, x: i32, y: i32) -> (i32, i32) {
        let phys_w = (win_w as f32 * dpi).round() as i32;
        let phys_h = (win_h as f32 * dpi).round() as i32;
        let min_x = 4;
        let max_x = (self.monitor.width() - phys_w - 4).max(min_x);
        let min_y = (34.0 * dpi).round() as i32;
        let max_y = (self.monitor.height() - phys_h - (8.0 * dpi).round() as i32).max(min_y);
        (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
    }

    fn sync_slots(&mut self, cfg: &mut MacDeskConfig, dpi_hint: f32) -> bool {
        let mut positions_assigned = false;
        let monitor_changed = std::mem::take(&mut self.monitor_changed);

        // Drop slots whose widget was removed from config
        let valid_ids: std::collections::HashSet<&str> = cfg
            .widgets
            .items
            .iter()
            .take(MAX_WIDGET_SLOTS)
            .map(|w| w.id.as_str())
            .collect();
        self.slots.retain(|s| valid_ids.contains(s.id.as_str()));

        // Saved positions are physical pixels relative to the selected monitor's origin.
        let dpi = self.monitor_dpi.unwrap_or(dpi_hint).max(0.5);
        if let Some(previous) = cfg.widgets.position_scale.filter(|value| *value > 0.0) {
            if (previous - dpi).abs() > 0.001 {
                for item in &mut cfg.widgets.items {
                    item.x = item.x.map(|x| (x as f32 * dpi / previous).round() as i32);
                    item.y = item.y.map(|y| (y as f32 * dpi / previous).round() as i32);
                }
            }
        }
        cfg.widgets.position_scale = Some(dpi);
        let log_screen_w = self.monitor.width() as f32 / dpi;
        let log_screen_h = self.monitor.height() as f32 / dpi;

        // Normalize saved positions before creating windows. A widget can become larger
        // through the context menu or by an older config being loaded, leaving an existing
        // neighbor under it. Keep the earlier item stable and move the later item to the
        // nearest clean slot so this repair also survives the next launch.
        let mut occupied: Vec<(f32, f32, f32, f32)> = Vec::new();
        for item in cfg.widgets.items.iter_mut().take(MAX_WIDGET_SLOTS) {
            if let (Some(px), Some(py)) = (item.x, item.y) {
                let (cw, ch) = widget_card_dims(&item.size);
                let mut lx = px as f32 / dpi + CARD_PAD;
                let mut ly = py as f32 / dpi + CARD_PAD;
                let current = (lx, ly, cw, ch);
                if occupied.iter().any(|&other| rects_overlap(current, other, 4.0)) {
                    let (new_lx, new_ly) =
                        find_free_widget_slot(&item.size, log_screen_w, log_screen_h, &occupied);
                    let win_w = widget_win_dims(&item.size).0;
                    let win_h = widget_win_dims(&item.size).1;
                    let (new_px, new_py) = self.clamp_phys_pos(
                        dpi,
                        win_w,
                        win_h,
                        ((new_lx - CARD_PAD) * dpi).round() as i32,
                        ((new_ly - CARD_PAD) * dpi).round() as i32,
                    );
                    item.x = Some(new_px);
                    item.y = Some(new_py);
                    lx = new_px as f32 / dpi + CARD_PAD;
                    ly = new_py as f32 / dpi + CARD_PAD;
                    positions_assigned = true;
                }
                occupied.push((lx, ly, cw, ch));
            }
        }

        for item in cfg.widgets.items.iter_mut().take(MAX_WIDGET_SLOTS) {
            let (win_w, win_h) = widget_win_dims(&item.size);
            if item.x.is_none() || item.y.is_none() {
                let (lx, ly) = find_free_widget_slot(&item.size, log_screen_w, log_screen_h, &occupied);
                let (cw, ch) = widget_card_dims(&item.size);
                occupied.push((lx, ly, cw, ch));
                let raw_px = ((lx - CARD_PAD) * dpi).round() as i32;
                let raw_py = ((ly - CARD_PAD) * dpi).round() as i32;
                let (px, py) = self.clamp_phys_pos(dpi, win_w, win_h, raw_px, raw_py);
                item.x = Some(px);
                item.y = Some(py);
                positions_assigned = true;
            }

            let (x, y) = self.clamp_phys_pos(
                dpi, win_w, win_h, item.x.unwrap_or(20), item.y.unwrap_or(46),
            );
            let x = self.monitor.left + x;
            let y = self.monitor.top + y;

            if let Some(slot) = self.slots.iter_mut().find(|s| s.id == item.id) {
                if slot.size != item.size
                    || slot.kind != item.kind
                    || slot.win.width != win_w
                    || slot.win.height != win_h
                    || (!slot.dragging && (slot.win.x != x || slot.win.y != y))
                {
                    slot.kind = item.kind.clone();
                    slot.size = item.size.clone();
                    slot.win.set_bounds(x, y, win_w, win_h);
                    slot.dirty = true;
                }
                if monitor_changed && slot.win.refresh_dpi_scale() {
                    slot.dirty = true;
                }
            } else if let Ok(mut win) = ComposedWindow::new(
                &format!("MacDesk Widget {}", item.id),
                WindowSpec {
                    x,
                    y,
                    width: win_w,
                    height: win_h,
                    topmost: false,
                    no_activate: !self.test_windows,
                    accept_drops: false,
                    desktop_layer: !self.test_windows,
                },
            ) {
                // Single-buffered IDCompositionSurface cuts Desktop Widget pixel memory by 50%!
                if self.test_windows { win.expose_test_window(); }
                win.set_single_buffered(true);
                win.refresh_dpi_scale();
                self.slots.push(WidgetSlot {
                    id: item.id.clone(),
                    kind: item.kind.clone(),
                    size: item.size.clone(),
                    win,
                    hovered: false,
                    hover_pos: None,
                    last_hover_idx: None,
                    press_start_screen: None,
                    drag_offset: (0.0, 0.0),
                    dragging: false,
                    last_click_at: None,
                    last_drag_paint: Instant::now() - Duration::from_secs(1),
                    hits: Vec::new(),
                    dirty: true,
                });
            }
        }
        if positions_assigned {
            self.layout_changed = true;
        }
        positions_assigned
    }

    pub fn handle_events(&mut self, cfg: &mut MacDeskConfig, actions: &mut Vec<AppAction>) {
        let locked = cfg.widgets.locked;
        for slot in &mut self.slots {
            for ev in slot.win.drain_events() {
                match ev {
                    WindowEvent::DoubleClick { x, y } => {
                        slot.press_start_screen = None;
                        slot.last_click_at = None;
                        slot.win.release_capture();
                        if !slot.dragging {
                            if matches!(slot.kind.as_str(), "note" | "todo" | "weather" | "countdown") {
                                // Checkboxes and row buttons keep their single-click behavior.
                                if !slot.hits.iter().any(|(rect, _)| rect.contains(x, y)) {
                                    actions.push(AppAction::OpenWidgetEditor(slot.id.clone()));
                                }
                            } else if slot.kind == "ai_quota" {
                                actions.push(AppAction::ToggleAiQuotaPopover(0.0));
                            }
                        }
                    }
                    WindowEvent::PointerMove { x, y } => {
                        slot.hover_pos = Some((x, y));
                        if !slot.hovered {
                            slot.hovered = true;
                            slot.dirty = true;
                            self.dirty = true;
                        }
                        if !locked {
                            if let Some((sx, sy)) = slot.press_start_screen {
                                let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                                if !slot.dragging && ((gx - sx).abs() >= 6 || (gy - sy).abs() >= 6) {
                                    slot.dragging = true;
                                    slot.last_click_at = None;
                                    slot.dirty = true;
                                    self.dirty = true;
                                }
                                if slot.dragging {
                                    let mon = self.monitor;
                                    let scale = slot.win.dpi_scale.max(0.5);
                                    let phys_w = (slot.win.width as f32 * scale).round() as i32;
                                    let phys_h = (slot.win.height as f32 * scale).round() as i32;
                                    let min_x = mon.left + 4;
                                    let max_x = (mon.right - phys_w - 4).max(min_x);
                                    let min_y = mon.top + (34.0 * scale).round() as i32;
                                    let max_y = (mon.bottom - phys_h - (8.0 * scale).round() as i32)
                                        .max(min_y);
                                    let nx = (gx - (slot.drag_offset.0 * scale).round() as i32)
                                        .clamp(min_x, max_x);
                                    let ny = (gy - (slot.drag_offset.1 * scale).round() as i32)
                                        .clamp(min_y, max_y);
                                    if nx != slot.win.x || ny != slot.win.y {
                                        slot.win.set_bounds(nx, ny, slot.win.width, slot.win.height);
                                        if let Some(item) =
                                            cfg.widgets.items.iter_mut().find(|w| w.id == slot.id)
                                        {
                                            item.x = Some(nx - mon.left);
                                            item.y = Some(ny - mon.top);
                                        }
                                        if slot.last_drag_paint.elapsed() >= Duration::from_millis(16) {
                                            slot.last_drag_paint = Instant::now();
                                            slot.dirty = true;
                                            self.dirty = true;
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                        let next = slot.hits.iter().rposition(|(r, _)| r.contains(x, y));
                        if next != slot.last_hover_idx {
                            slot.last_hover_idx = next;
                            slot.dirty = true;
                            self.dirty = true;
                        }
                    }
                    WindowEvent::PointerLeave => {
                        if !slot.dragging && slot.press_start_screen.is_none() {
                            slot.hovered = false;
                            slot.hover_pos = None;
                            slot.last_hover_idx = None;
                            slot.dirty = true;
                            self.dirty = true;
                        }
                    }
                    WindowEvent::PointerDown {
                        x,
                        y,
                        button: MouseButton::Left,
                    } => {
                        if let Some((_, hit)) =
                            slot.hits.iter().rev().find(|(r, _)| r.contains(x, y)).cloned()
                        {
                            match hit {
                                WidgetHit::Action(act) => actions.push(act),
                            }
                        } else {
                            let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                            slot.press_start_screen = Some((gx, gy));
                            slot.drag_offset = (x, y);
                            slot.dragging = false;
                            if !locked {
                                slot.win.set_capture();
                            }
                        }
                    }
                    WindowEvent::PointerDown {
                        button: MouseButton::Right,
                        x,
                        y,
                    } => {
                        // Use the original click even if the cursor has since crossed monitors.
                        actions.push(AppAction::ShowWidgetContextMenu {
                            widget_id: slot.id.clone(),
                            anchor_x_phys: slot.win.x + (x * slot.win.dpi_scale).round() as i32,
                            anchor_y_phys: slot.win.y + (y * slot.win.dpi_scale).round() as i32,
                        });
                    }
                    WindowEvent::PointerUp {
                        button: MouseButton::Left,
                        ..
                    } => {
                        let was_pressed = slot.press_start_screen.take().is_some();
                        if was_pressed && !locked {
                            slot.win.release_capture();
                        }
                        if slot.dragging {
                            slot.dragging = false;
                            // Smart magnetic edge snap to neighboring widgets (flush or exact 12px gap!)
                            let mon = self.monitor;
                            let scale = slot.win.dpi_scale.max(0.5);
                            let (cw, ch) = widget_card_dims(&slot.size);
                            let cur_lx = (slot.win.x - mon.left) as f32 / scale + CARD_PAD;
                            let cur_ly = (slot.win.y - mon.top) as f32 / scale + CARD_PAD;

                            let mut neighbors: Vec<(f32, f32, f32, f32)> = Vec::new();
                            for other in &cfg.widgets.items {
                                if other.id == slot.id {
                                    continue;
                                }
                                if let (Some(ox), Some(oy)) = (other.x, other.y) {
                                    let (ow, oh) = widget_card_dims(&other.size);
                                    neighbors.push((
                                        ox as f32 / scale + CARD_PAD,
                                        oy as f32 / scale + CARD_PAD,
                                        ow,
                                        oh,
                                    ));
                                }
                            }
                            let (snap_lx, snap_ly) =
                                snap_card_to_neighbors_or_grid(cur_lx, cur_ly, cw, ch, &neighbors);
                            let phys_w = (slot.win.width as f32 * scale).round() as i32;
                            let phys_h = (slot.win.height as f32 * scale).round() as i32;
                            let min_x = mon.left + 4;
                            let max_x = (mon.right - phys_w - 4).max(min_x);
                            let min_y = mon.top + (34.0 * scale).round() as i32;
                            let max_y =
                                (mon.bottom - phys_h - (8.0 * scale).round() as i32).max(min_y);
                            let fx = (mon.left + ((snap_lx - CARD_PAD) * scale).round() as i32)
                                .clamp(min_x, max_x);
                            let fy = (mon.top + ((snap_ly - CARD_PAD) * scale).round() as i32)
                                .clamp(min_y, max_y);
                            slot.win.set_bounds(fx, fy, slot.win.width, slot.win.height);
                            if let Some(item) =
                                cfg.widgets.items.iter_mut().find(|w| w.id == slot.id)
                            {
                                item.x = Some(fx - mon.left);
                                item.y = Some(fy - mon.top);
                            }
                            slot.dirty = true;
                            self.dirty = true;
                            // Silent disk save ONLY (zero repaint flash on MenuBar/Dock/other widgets!)
                            actions.push(AppAction::WidgetSaveLayoutOnly);
                        } else if was_pressed {
                            let is_double = slot
                                .last_click_at
                                .is_some_and(|t| t.elapsed() < Duration::from_millis(420));
                            if is_double {
                                slot.last_click_at = None;
                                match slot.kind.as_str() {
                                    "note" | "todo" | "weather" | "countdown" => {
                                        actions.push(AppAction::OpenWidgetEditor(slot.id.clone()));
                                    }
                                    "ai_quota" => {
                                        actions.push(AppAction::ToggleAiQuotaPopover(0.0));
                                    }
                                    "battery" => {
                                        actions.push(AppAction::RefreshPeripherals);
                                    }
                                    _ => {}
                                }
                            } else {
                                slot.last_click_at = Some(Instant::now());
                                if slot.kind == "battery" {
                                    // Gentle in-place refresh without flying a popover from the top MenuBar!
                                    actions.push(AppAction::RefreshPeripherals);
                                }
                            }
                        }
                    }
                    WindowEvent::CaptureLost => {
                        slot.press_start_screen = None;
                        if slot.dragging {
                            slot.dragging = false;
                            slot.dirty = true;
                            self.dirty = true;
                        }
                    }
                    WindowEvent::Deactivated => {
                        if !self.test_windows {
                            // Back into the DESKTOP layer (above wallpaper, below every app
                            // window) — not HWND_BOTTOM, which would drop it under Progman and
                            // let the wallpaper paint over it.
                            macdesk_win32::windows::set_widget_topmost(slot.win.hwnd_isize(), false);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &mut MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
        dpi_hint: f32,
        suppress_for_system: bool,
    ) {
        if !cfg.widgets.enabled || cfg.widgets.items.is_empty() {
            for slot in &mut self.slots {
                slot.win.hide_and_release();
                slot.dirty = false;
            }
            self.dirty = false;
            return;
        }
        if suppress_for_system {
            // Release widget GPU surfaces while fullscreen apps/games or Windows lock screen are active!
            for slot in &mut self.slots {
                slot.win.hide_and_release();
            }
            self.dirty = false;
            return;
        }

        let _assigned = self.sync_slots(cfg, dpi_hint);

        for slot in &mut self.slots {
            let Some(item) = cfg.widgets.items.iter().find(|w| w.id == slot.id) else {
                slot.win.hide_and_release();
                slot.dirty = false;
                continue;
            };
            if !slot.dirty && slot.win.visible {
                continue;
            }

            let was_visible = slot.win.visible;
            slot.win.show();
            if !was_visible && !self.test_windows {
                // `show()` places desktop-layer windows at HWND_BOTTOM (under Progman) because the
                // gfx crate cannot see the shell's host windows. Re-anchor above the live
                // wallpaper host while keeping the widget in the non-topmost band.
                macdesk_win32::windows::set_widget_topmost(slot.win.hwnd_isize(), false);
            }

            let (cw, ch) = widget_card_dims(&item.size);
            let card = RectF::new(CARD_PAD, CARD_PAD, cw, ch);
            let hovered = slot.hovered;
            let dragging = slot.dragging;
            let hover_pos = slot.hover_pos;
            let mut hits: Vec<(RectF, WidgetHit)> = Vec::new();

            let _ = slot.win.render(gpu, |c: &mut GlassCanvas<'_>| {
                render_widget_card(c, item, card, snap, theme, false, hover_pos, &mut hits);

                // Calm macOS Sonoma glass hover & drag feedback (NO intrusive dark hover bar!)
                // Right-click ANY widget for its native context menu (size, tint, edit, lock, remove).
                if dragging {
                    c.stroke_rounded_rect(
                        card.inset(0.5, 0.5),
                        22.0,
                        theme.accent.with_alpha(0.90),
                        2.0,
                    );
                } else if hovered {
                    c.stroke_rounded_rect(
                        card.inset(0.6, 0.6),
                        21.6,
                        Color::rgba(1.0, 1.0, 1.0, if theme.dark { 0.28 } else { 0.52 }),
                        1.0,
                    );
                }
            });

            slot.hits = hits;
            slot.dirty = false;
        }

        self.dirty = false;
    }
}

/// Draws a single-pass clipped macOS top header banner whose top corners match the card's
/// exact circular `22px` corner radius with ZERO double-alpha seam and ZERO corner gap.
fn draw_card_top_banner(
    c: &GlassCanvas<'_>,
    card: RectF,
    banner_h: f32,
    top_col: Color,
    bot_col: Color,
) {
    let inner = card.inset(0.8, 0.8);
    let clip = RectF::new(inner.x, inner.y, inner.w, banner_h);
    c.push_clip(clip);
    c.fill_gradient_rounded_rect(inner, 21.2, top_col, bot_col);
    c.pop_clip();
    // Crisp subtle bottom hairline + preserve translucent top glass rim
    c.draw_line(
        inner.x,
        clip.bottom(),
        inner.right(),
        clip.bottom(),
        Color::rgba(0.0, 0.0, 0.0, 0.10),
        0.75,
    );
    c.stroke_rounded_rect(inner, 21.2, Color::rgba(1.0, 1.0, 1.0, 0.24), 0.85);
}

pub fn render_widget_card(
    c: &GlassCanvas<'_>,
    item: &WidgetItemConfig,
    card: RectF,
    snap: &AppSnapshot,
    theme: &Theme,
    is_preview: bool,
    hover_pos: Option<(f32, f32)>,
    hits: &mut Vec<(RectF, WidgetHit)>,
) {
    let now = Local::now();
    let is_wide = card.w > 220.0;
    let is_large = card.h > 200.0;
    if item.kind == "weather" {
        // Weather paints its own 0.94-alpha gradient over the full card — skip redundant frosted-glass
        // panel baking and draw only a lightweight drop shadow!
        c.fill_rounded_rect(
            RectF::new(card.x + 1.0, card.y + 4.0, card.w, card.h),
            22.0,
            Color::rgba(0.0, 0.0, 0.0, if theme.dark { 0.28 } else { 0.14 }),
        );
    } else {
        c.draw_liquid_glass(card, 22.0, theme, false);
    }

    // Optional user-selected glass color tint
    if item.kind != "weather" {
        if let Some(tint) = accent_color_opt(&item.accent, theme) {
            c.fill_rounded_rect(
                card.inset(1.0, 1.0),
                21.0,
                tint.with_alpha(if theme.dark { 0.14 } else { 0.10 }),
            );
            c.stroke_rounded_rect(card.inset(0.8, 0.8), 21.2, tint.with_alpha(0.32), 1.0);
        }
    }

    match item.kind.as_str() {
        "clock" => {
            let hm = now.format("%H:%M").to_string();
            let sec = now.format(":%S").to_string();
            let wd = match now.weekday() {
                chrono::Weekday::Mon => "星期一",
                chrono::Weekday::Tue => "星期二",
                chrono::Weekday::Wed => "星期三",
                chrono::Weekday::Thu => "星期四",
                chrono::Weekday::Fri => "星期五",
                chrono::Weekday::Sat => "星期六",
                chrono::Weekday::Sun => "星期日",
            };
            let lunar_only = solar_to_lunar(now.date_naive())
                .map(|l| format!("{}{}", l.month_name, l.short_label))
                .unwrap_or_default();
            let short_date_lunar = if lunar_only.is_empty() {
                now.format("%Y年%m月%d日").to_string()
            } else {
                format!("{} {}", now.format("%m月%d日"), lunar_only)
            };
            let acc = accent_color_opt(&item.accent, theme).unwrap_or(theme.accent);

            c.draw_text_ex(
                wd,
                RectF::new(card.x + 16.0, card.y + 14.0, card.w - 32.0, 18.0),
                12.0,
                TextWeight::SemiBold,
                acc,
                TextAlign::Center,
                false,
                true,
            );
            if is_large {
                let time_sz = if card.h >= 280.0 { 54.0 } else { 42.0 };
                let time_h = if card.h >= 280.0 { 74.0 } else { 56.0 };
                let time_y = card.y + (card.h * 0.14).clamp(34.0, 48.0);
                c.draw_text_ex(
                    &format!("{hm}{sec}"),
                    RectF::new(card.x + 14.0, time_y, card.w - 28.0, time_h),
                    time_sz,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Center,
                    false,
                    true,
                );
                let date_y = time_y + time_h + 10.0;
                c.draw_text_ex(
                    &format!("{}  {}", now.format("%Y年%m月%d日"), wd),
                    RectF::new(card.x + 16.0, date_y, card.w - 32.0, 22.0),
                    13.8,
                    TextWeight::SemiBold,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
                if !lunar_only.is_empty() {
                    c.draw_text_ex(
                        &format!("农历 {}", lunar_only),
                        RectF::new(card.x + 16.0, date_y + 26.0, card.w - 32.0, 20.0),
                        12.4,
                        TextWeight::Medium,
                        acc,
                        TextAlign::Center,
                        false,
                        true,
                    );
                }
                if card.h >= 260.0 {
                    c.draw_line(
                        card.x + 16.0,
                        card.bottom() - 48.0,
                        card.right() - 16.0,
                        card.bottom() - 48.0,
                        theme.glass_divider,
                        0.8,
                    );
                    c.draw_text(
                        "MacDesk Native 桌面时钟",
                        RectF::new(card.x + 16.0, card.bottom() - 34.0, card.w - 32.0, 18.0),
                        11.0,
                        TextWeight::Normal,
                        theme.text_tertiary,
                        TextAlign::Center,
                    );
                }
            } else if is_wide {
                c.draw_text_ex(
                    &format!("{hm}{sec}"),
                    RectF::new(card.x + 14.0, card.y + 36.0, card.w - 28.0, 66.0),
                    44.0,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Center,
                    false,
                    true,
                );
                let wide_sub = if lunar_only.is_empty() {
                    now.format("%Y年%m月%d日").to_string()
                } else {
                    format!("{} | 农历 {}", now.format("%Y年%m月%d日"), lunar_only)
                };
                c.draw_text_ex(
                    &wide_sub,
                    RectF::new(card.x + 16.0, card.bottom() - 30.0, card.w - 32.0, 18.0),
                    11.8,
                    TextWeight::Medium,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
            } else {
                c.draw_text_ex(
                    &hm,
                    RectF::new(card.x + 12.0, card.y + 38.0, card.w - 24.0, 58.0),
                    38.0,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Center,
                    false,
                    true,
                );
                c.draw_text_ex(
                    &short_date_lunar,
                    RectF::new(card.x + 14.0, card.bottom() - 30.0, card.w - 28.0, 18.0),
                    11.0,
                    TextWeight::Medium,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
            }
        }
        "calendar" => {
            let base_col = accent_color_opt(&item.accent, theme).unwrap_or(theme.danger);
            let top_col = Color::rgba(
                (base_col.r * 1.06).min(1.0),
                (base_col.g * 1.06).min(1.0),
                (base_col.b * 1.06).min(1.0),
                0.95,
            );
            let bot_col = Color::rgba(
                base_col.r * 0.90,
                base_col.g * 0.90,
                base_col.b * 0.90,
                0.96,
            );
            let banner_col = base_col.with_alpha(0.94);
            draw_card_top_banner(c, card, 32.0, top_col, bot_col);
            let wd_short = match now.weekday() {
                chrono::Weekday::Mon => "周一",
                chrono::Weekday::Tue => "周二",
                chrono::Weekday::Wed => "周三",
                chrono::Weekday::Thu => "周四",
                chrono::Weekday::Fri => "周五",
                chrono::Weekday::Sat => "周六",
                chrono::Weekday::Sun => "周日",
            };
            let hdr_txt = if is_wide {
                format!("{}年{}月 | {}", now.year(), now.month(), wd_short)
            } else {
                format!("{}月 {wd_short}", now.month())
            };
            c.draw_text(
                &hdr_txt,
                RectF::new(card.x + 12.0, card.y + 1.0, card.w - 24.0, 32.0),
                12.2,
                TextWeight::Bold,
                Color::rgba(1.0, 1.0, 1.0, 0.98),
                TextAlign::Center,
            );
            let lunar_txt = solar_to_lunar(now.date_naive())
                .map(|l| format!("{} {}", l.month_name, l.short_label))
                .unwrap_or_default();

            if is_large {
                // Full Monthly Calendar Grid (2x2), adaptive height for both desktop and gallery preview!
                let today = now.date_naive();
                let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
                let lead = first.weekday().num_days_from_sunday() as i32;
                let days_in_month = (if today.month() == 12 {
                    NaiveDate::from_ymd_opt(today.year() + 1, 1, 1)
                } else {
                    NaiveDate::from_ymd_opt(today.year(), today.month() + 1, 1)
                })
                .unwrap_or(today)
                .signed_duration_since(first)
                .num_days() as i32;
                let total_rows = ((lead + days_in_month + 6) / 7).clamp(4, 6);

                let cell_w = (card.w - 24.0) / 7.0;
                let dow_y = card.y + 39.0;
                for (i, d) in ["日", "一", "二", "三", "四", "五", "六"].iter().enumerate() {
                    c.draw_text(
                        d,
                        RectF::new(card.x + 12.0 + i as f32 * cell_w, dow_y, cell_w, 16.0),
                        10.6,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Center,
                    );
                }
                let grid_y0 = dow_y + 19.0;
                let foot_y = card.bottom() - 28.0;
                let cell_h = ((foot_y - 6.0 - grid_y0) / total_rows as f32).clamp(20.0, 34.0);
                let dot_r = (cell_h * 0.39).clamp(9.0, 13.0);
                let day_fs = if cell_h < 25.0 { 10.6 } else { 12.0 };
                for day in 1..=days_in_month {
                    let slot = lead + day - 1;
                    let row = slot / 7;
                    let col = slot % 7;
                    if row >= 6 {
                        break;
                    }
                    let r = RectF::new(
                        card.x + 12.0 + col as f32 * cell_w,
                        grid_y0 + row as f32 * cell_h,
                        cell_w,
                        cell_h,
                    );
                    let is_today = day as u32 == today.day();
                    if is_today {
                        c.fill_circle(r.cx(), r.cy(), dot_r, banner_col);
                    }
                    c.draw_text(
                        &day.to_string(),
                        r,
                        day_fs,
                        if is_today { TextWeight::Bold } else { TextWeight::Medium },
                        if is_today {
                            Color::rgba(1.0, 1.0, 1.0, 0.98)
                        } else {
                            theme.text
                        },
                        TextAlign::Center,
                    );
                }
                c.draw_line(
                    card.x + 14.0,
                    foot_y - 4.0,
                    card.right() - 14.0,
                    foot_y - 4.0,
                    theme.glass_divider.with_alpha(0.55),
                    0.7,
                );
                c.draw_text_ex(
                    &format!("今日农历：{}", lunar_txt),
                    RectF::new(card.x + 14.0, foot_y, card.w - 28.0, 20.0),
                    11.0,
                    TextWeight::SemiBold,
                    theme.accent,
                    TextAlign::Center,
                    false,
                    true,
                );
            } else if is_wide {
                // 2x1 Wide Calendar: Left Big Day + Right Current Week Strip
                c.draw_text(
                    &now.day().to_string(),
                    RectF::new(card.x + 14.0, card.y + 42.0, 96.0, 64.0),
                    50.0,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Center,
                );
                c.draw_text_ex(
                    &lunar_txt,
                    RectF::new(card.x + 10.0, card.bottom() - 28.0, 104.0, 18.0),
                    11.2,
                    TextWeight::SemiBold,
                    theme.accent,
                    TextAlign::Center,
                    false,
                    true,
                );
                c.draw_line(
                    card.x + 118.0,
                    card.y + 44.0,
                    card.x + 118.0,
                    card.bottom() - 16.0,
                    theme.glass_divider,
                    0.8,
                );
                let today = now.date_naive();
                let sun = today - chrono::Duration::days(today.weekday().num_days_from_sunday() as i64);
                let wx0 = card.x + 128.0;
                let col_w = (card.right() - wx0 - 10.0) / 7.0;
                for (i, d) in ["日", "一", "二", "三", "四", "五", "六"].iter().enumerate() {
                    let dt = sun + chrono::Duration::days(i as i64);
                    let cx = wx0 + i as f32 * col_w;
                    c.draw_text(d, RectF::new(cx, card.y + 54.0, col_w, 18.0), 10.2, TextWeight::SemiBold, theme.text_muted, TextAlign::Center);
                    let dr = RectF::new(cx, card.y + 82.0, col_w, 28.0);
                    if dt == today {
                        c.fill_circle(dr.cx(), dr.cy(), 12.0, banner_col);
                    }
                    c.draw_text(
                        &dt.day().to_string(),
                        dr,
                        11.5,
                        if dt == today { TextWeight::Bold } else { TextWeight::Medium },
                        if dt == today { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.text },
                        TextAlign::Center,
                    );
                }
            } else {
                c.draw_text(
                    &now.day().to_string(),
                    RectF::new(card.x + 8.0, card.y + 42.0, card.w - 16.0, 64.0),
                    50.0,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Center,
                );
                c.draw_text_ex(
                    &lunar_txt,
                    RectF::new(card.x + 10.0, card.bottom() - 28.0, card.w - 20.0, 18.0),
                    11.5,
                    TextWeight::SemiBold,
                    theme.accent,
                    TextAlign::Center,
                    false,
                    true,
                );
            }
        }
        "stats" => {
            let track = theme.slider_track;
            if is_wide {
                c.draw_text(
                    "系统性能",
                    RectF::new(card.x + 14.0, card.y + 12.0, 90.0, 18.0),
                    11.8,
                    TextWeight::SemiBold,
                    theme.text_muted,
                    TextAlign::Left,
                );
                if hover_pos.is_none() {
                    c.draw_text(
                        &format!("MacDesk {:.1} MB", snap.stats.process_mem_mb),
                        RectF::new(card.right() - 134.0, card.y + 12.0, 120.0, 18.0),
                        10.5,
                        TextWeight::SemiBold,
                        theme.success,
                        TextAlign::Right,
                    );
                }
                let cy = if is_large && card.h < 250.0 { card.y + 66.0 } else { card.y + 76.0 };
                let ring_r = if is_large && card.h < 250.0 { 23.0 } else { 27.0 };
                let xs = [card.x + 62.0, card.cx(), card.right() - 62.0];
                c.draw_arc_ring(xs[0], cy, ring_r, 5.2, snap.stats.cpu_pct as f32 / 100.0, track, theme.accent);
                c.draw_text(&format!("{}%", snap.stats.cpu_pct), RectF::new(xs[0] - 26.0, cy - 10.0, 52.0, 20.0), 12.0, TextWeight::Bold, theme.text, TextAlign::Center);
                c.draw_text("CPU", RectF::new(xs[0] - 26.0, cy + ring_r + 5.0, 52.0, 16.0), 10.5, TextWeight::Medium, theme.text_muted, TextAlign::Center);

                c.draw_arc_ring(xs[1], cy, ring_r, 5.2, snap.stats.ram_pct as f32 / 100.0, track, theme.purple);
                c.draw_text(&format!("{}%", snap.stats.ram_pct), RectF::new(xs[1] - 26.0, cy - 10.0, 52.0, 20.0), 12.0, TextWeight::Bold, theme.text, TextAlign::Center);
                c.draw_text("内存", RectF::new(xs[1] - 26.0, cy + ring_r + 5.0, 52.0, 16.0), 10.5, TextWeight::Medium, theme.text_muted, TextAlign::Center);

                let net_p = ((snap.stats.net_rx_bps as f32) / (10.0 * 1024.0 * 1024.0)).clamp(0.05, 1.0);
                c.draw_arc_ring(xs[2], cy, ring_r, 5.2, net_p, track, theme.success);
                c.draw_text_ex(&format_net_speed_short(snap.stats.net_rx_bps), RectF::new(xs[2] - 26.0, cy - 9.0, 52.0, 18.0), 9.6, TextWeight::Bold, theme.text, TextAlign::Center, false, true);
                c.draw_text("下行网速", RectF::new(xs[2] - 32.0, cy + ring_r + 5.0, 64.0, 16.0), 10.5, TextWeight::Medium, theme.text_muted, TextAlign::Center);

                if is_large {
                    let by = cy + ring_r + 28.0;
                    c.draw_line(card.x + 14.0, by, card.right() - 14.0, by, theme.glass_divider, 0.8);
                    let rows = [
                        ("CPU 处理器占用", format!("{}%", snap.stats.cpu_pct), snap.stats.cpu_pct as f32 / 100.0, theme.accent),
                        ("物理内存使用率", format!("{}%", snap.stats.ram_pct), snap.stats.ram_pct as f32 / 100.0, theme.purple),
                        ("下行吞吐", format!("↓ {}", format_net_speed_short(snap.stats.net_rx_bps)), net_p, theme.success),
                    ];
                    let row_gap = ((card.bottom() - by - 16.0) / 3.0).clamp(27.0, 46.0);
                    for (i, (lbl, val, ratio, col)) in rows.iter().enumerate() {
                        let ry = by + 10.0 + i as f32 * row_gap;
                        c.draw_text(lbl, RectF::new(card.x + 16.0, ry, 160.0, 16.0), 11.0, TextWeight::Medium, theme.text, TextAlign::Left);
                        c.draw_text(val, RectF::new(card.right() - 110.0, ry, 94.0, 16.0), 11.0, TextWeight::Bold, *col, TextAlign::Right);
                        let pb = RectF::new(card.x + 16.0, ry + (row_gap * 0.52).clamp(18.0, 24.0), card.w - 32.0, 5.5);
                        c.fill_rounded_rect(pb, 2.75, track);
                        c.fill_rounded_rect(RectF::new(pb.x, pb.y, pb.w * ratio.clamp(0.0, 1.0), pb.h), 2.75, *col);
                    }
                }
            } else {
                // 1x1 Small Stats (zero overlap!)
                c.draw_text(
                    "性能",
                    RectF::new(card.x + 14.0, card.y + 12.0, 48.0, 18.0),
                    11.5,
                    TextWeight::SemiBold,
                    theme.text_muted,
                    TextAlign::Left,
                );
                let cy = card.y + 74.0;
                c.draw_arc_ring(card.cx(), cy, 31.0, 6.0, snap.stats.cpu_pct as f32 / 100.0, track, theme.accent);
                c.draw_text(&format!("{}%", snap.stats.cpu_pct), RectF::new(card.x + 10.0, cy - 11.0, card.w - 20.0, 22.0), 15.0, TextWeight::Bold, theme.text, TextAlign::Center);
                c.draw_text_ex(
                    &format!("CPU | 内存 {}%", snap.stats.ram_pct),
                    RectF::new(card.x + 10.0, card.bottom() - 28.0, card.w - 20.0, 16.0),
                    10.5,
                    TextWeight::Medium,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
            }
        }
        "media" => {
            let title = if snap.media.title.is_empty() { "暂无媒体播放" } else { &snap.media.title };
            let artist = if snap.media.artist.is_empty() && !snap.media.active {
                "打开音乐应用后自动同步"
            } else {
                &snap.media.artist
            };
            let inset = if is_large { 18.0 } else { 14.0 };
            let art_size = if is_large { 48.0 } else { 36.0 };
            let art = RectF::new(card.x + inset, card.y + inset, art_size, art_size);
            draw_media_tile(c, art, theme.accent.with_alpha(0.12), theme.accent);
            let metadata_x = art.right() + 10.0;
            let show_status = card.w >= 240.0 && snap.media.active;
            let metadata_w = card.right() - inset - metadata_x - if show_status { 50.0 } else { 0.0 };
            c.draw_text_ex(
                title,
                RectF::new(metadata_x, art.y, metadata_w, if is_large { 26.0 } else { 20.0 }),
                if is_large { 20.0 } else { 15.0 },
                TextWeight::SemiBold,
                theme.text,
                TextAlign::Left,
                false,
                true,
            );
            c.draw_text_ex(
                artist,
                RectF::new(metadata_x, art.y + if is_large { 28.0 } else { 21.0 }, metadata_w, 16.0),
                if is_large { 12.5 } else { 11.0 },
                TextWeight::Normal,
                theme.text_muted,
                TextAlign::Left,
                false,
                true,
            );
            if show_status {
                c.draw_text(
                    if snap.media.playing { "播放中" } else { "已暂停" },
                    RectF::new(card.right() - inset - 44.0, art.y + 2.0, 44.0, 17.0),
                    10.5, TextWeight::Medium, theme.text_muted, TextAlign::Right,
                );
            }
            if let Some(lyric) = snap.media_lyric.as_deref() {
                let lyric_band = RectF::new(
                    card.x + inset,
                    if is_large { card.y + 105.0 } else { art.bottom() + 11.0 },
                    card.w - inset * 2.0,
                    if is_large { 94.0 } else { 39.0 },
                );
                c.fill_rounded_rect(lyric_band, 10.0, theme.text.with_alpha(0.055));
                c.draw_text_ex(
                    lyric,
                    lyric_band.inset(if is_large { 14.0 } else { 8.0 }, 2.0),
                    if is_large { 18.0 } else { 13.0 },
                    TextWeight::Medium,
                    theme.text,
                    TextAlign::Center,
                    false,
                    true,
                );
            }

            if !is_preview {
                let controls_y = card.bottom() - if is_large { 39.0 } else { 26.0 };
                for (rect, action) in draw_transport(
                    c, card.cx(), controls_y, if is_large { 38.0 } else { 29.0 },
                    hover_pos, snap.media.playing, theme.text, theme.accent.with_alpha(0.14),
                ) {
                    hits.push((rect, WidgetHit::Action(AppAction::MediaControl(action))));
                }
            }
        }
        "ai_quota" => {
            c.draw_text(
                "✦ AI 额度监控",
                RectF::new(card.x + 14.0, card.y + 12.0, card.w - 28.0, 18.0),
                11.5,
                TextWeight::SemiBold,
                theme.purple,
                TextAlign::Left,
            );
            if is_large {
                // 2x2 Multi-Provider Live AI Dashboard (adaptive row cap so nothing ever clips!)
                c.draw_text_ex(
                    &snap.ai_quota.compact_text,
                    RectF::new(card.x + 14.0, card.y + 34.0, card.w - 28.0, 26.0),
                    17.0,
                    TextWeight::Bold,
                    if snap.ai_quota.primary_is_low { theme.danger } else { theme.text },
                    TextAlign::Left,
                    false,
                    true,
                );
                let mut py = card.y + 66.0;
                if snap.ai_quota.providers.is_empty() {
                    c.draw_text(
                        "暂未检测到本机已登录 AI\n点击卡片可添加中转站监控",
                        RectF::new(card.x + 14.0, py + 28.0, card.w - 28.0, 48.0),
                        11.5,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Center,
                    );
                } else {
                    let avail = (card.bottom() - py - 10.0).max(54.0);
                    let max_n = ((avail / 56.0).floor() as usize).clamp(2, 4);
                    let count = snap.ai_quota.providers.len().min(max_n);
                    let row_h = ((avail - (count.saturating_sub(1) as f32) * 6.0) / count as f32)
                        .clamp(42.0, 54.0);
                    for p in snap.ai_quota.providers.iter().take(count) {
                        let row = RectF::new(card.x + 12.0, py, card.w - 24.0, row_h);
                        c.fill_rounded_rect(row, 11.0, theme.surface_card);
                        c.draw_text_ex(
                            &p.label,
                            RectF::new(row.x + 10.0, row.y + 5.0, row.w - 20.0, 16.0),
                            11.5,
                            TextWeight::SemiBold,
                            theme.text,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        c.draw_text_ex(
                            &p.detail,
                            RectF::new(row.x + 10.0, row.y + 21.0, row.w - 20.0, 15.0),
                            10.0,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        if let Some(u) = p.used_pct {
                            let rem = p.remaining_pct.unwrap_or((100.0 - u).clamp(0.0, 100.0));
                            let pb = RectF::new(row.x + 10.0, row.bottom() - 8.0, row.w - 20.0, 3.8);
                            c.fill_rounded_rect(pb, 1.9, theme.slider_track);
                            c.fill_rounded_rect(
                                RectF::new(pb.x, pb.y, pb.w * (rem as f32 / 100.0).clamp(0.0, 1.0), pb.h),
                                1.9,
                                if p.status == "low" { theme.danger } else { theme.success },
                            );
                        }
                        py += row_h + 6.0;
                    }
                }
            } else {
                c.draw_text_ex(
                    &snap.ai_quota.compact_text,
                    RectF::new(card.x + 14.0, card.y + 38.0, card.w - 28.0, 26.0),
                    if is_wide { 17.0 } else { 14.5 },
                    TextWeight::Bold,
                    if snap.ai_quota.primary_is_low { theme.danger } else { theme.text },
                    TextAlign::Left,
                    false,
                    true,
                );
                if is_wide && !snap.ai_quota.providers.is_empty() {
                    for (idx, p) in snap.ai_quota.providers.iter().take(2).enumerate() {
                        c.draw_text_ex(
                            &format!("{}: {}", p.label, p.detail),
                            RectF::new(card.x + 14.0, card.y + 72.0 + idx as f32 * 19.0, card.w - 28.0, 17.0),
                            10.6,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                            false,
                            true,
                        );
                    }
                } else {
                    c.draw_text_ex(
                        &snap.ai_quota.primary_subtitle,
                        RectF::new(card.x + 14.0, card.y + 74.0, card.w - 28.0, 18.0),
                        10.5,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                        false,
                        true,
                    );
                }
                let pct = snap.ai_quota.primary_pct.unwrap_or(0) as f32 / 100.0;
                let bar = RectF::new(card.x + 14.0, card.bottom() - 22.0, card.w - 28.0, 5.5);
                c.fill_rounded_rect(bar, 2.75, theme.slider_track);
                c.fill_rounded_rect(
                    RectF::new(bar.x, bar.y, bar.w * pct.clamp(0.0, 1.0), bar.h),
                    2.75,
                    if snap.ai_quota.primary_is_low { theme.danger } else { theme.purple },
                );
            }
        }
        "countdown" => {
            let target_str = item.subtitle.trim();
            let title = if item.title.is_empty() { "倒数日" } else { &item.title };
            let days = countdown_date(target_str).map(|date| (date - now.date_naive()).num_days());
            let acc = accent_color_opt(&item.accent, theme).unwrap_or(theme.warn);
            let (dir_lbl, value) = match days {
                Some(0) => ("倒数日", "今天".to_owned()),
                Some(n) if n > 0 => ("倒数日 还有", format!("{n} 天")),
                Some(n) => ("倒数日 已过", format!("{} 天", n.abs())),
                None => ("日期无效", "双击修改".to_owned()),
            };
            c.draw_text_ex(
                dir_lbl,
                RectF::new(card.x + 14.0, card.y + 12.0, card.w - 28.0, 18.0),
                11.4,
                TextWeight::SemiBold,
                acc,
                TextAlign::Center,
                false,
                true,
            );
            let num_y = if is_large {
                card.y + (card.h * 0.28).clamp(52.0, 86.0)
            } else {
                card.y + 40.0
            };
            let num_h = if is_large { 76.0 } else if is_wide { 62.0 } else { 52.0 };
            c.draw_text_ex(
                &value,
                RectF::new(card.x + 14.0, num_y, card.w - 28.0, num_h),
                if days.is_none() { 18.0 } else if is_large { 50.0 } else if is_wide { 40.0 } else { 32.0 },
                TextWeight::Bold,
                theme.text,
                TextAlign::Center,
                false,
                true,
            );
            if is_large {
                let badge = RectF::new(card.x + 14.0, num_y + num_h + 12.0, card.w - 28.0, 28.0);
                c.fill_rounded_rect(badge, 10.0, acc.with_alpha(0.14));
                c.draw_text_ex(
                    &format!("目标日期 {}", target_str),
                    badge.inset(10.0, 0.0),
                    11.5,
                    TextWeight::SemiBold,
                    acc,
                    TextAlign::Center,
                    false,
                    true,
                );
            }
            c.draw_text_ex(
                &format!("{title} | {target_str}"),
                RectF::new(card.x + 14.0, card.bottom() - 30.0, card.w - 28.0, 18.0),
                11.5,
                TextWeight::Medium,
                theme.text_muted,
                TextAlign::Center,
                false,
                true,
            );
        }
        "todo" => {
            let title = if item.title.is_empty() { "今日待办" } else { &item.title };
            let parsed = parse_todo_lines(&item.subtitle, item.checked_mask);
            let total = parsed.len();
            let done_cnt = parsed.iter().filter(|t| t.done).count();
            let all_done = total > 0 && done_cnt == total;
            let acc = accent_color_opt(&item.accent, theme).unwrap_or(theme.success);

            // Clean Reminders Header + Adaptive Progress Pill (always visible, never obscured!)
            let show_badge = total > 0;
            let badge_txt = if all_done {
                "✓ 全完".to_string()
            } else {
                format!("{done_cnt}/{total}")
            };
            let bw = if show_badge {
                (badge_txt.chars().count() as f32 * 8.0 + 14.0).clamp(36.0, 58.0)
            } else {
                0.0
            };
            let title_w = (card.w - 28.0 - if show_badge { bw + 6.0 } else { 0.0 }).max(48.0);
            c.draw_text_ex(
                &format!("☑ {title}"),
                RectF::new(card.x + 14.0, card.y + 10.0, title_w, 20.0),
                12.2,
                TextWeight::Bold,
                acc,
                TextAlign::Left,
                false,
                true,
            );
            if show_badge {
                let br = RectF::new(card.right() - bw - 12.0, card.y + 11.0, bw, 18.0);
                let bcol = if all_done { theme.success } else { acc };
                c.fill_rounded_rect(br, 9.0, bcol.with_alpha(0.16));
                c.draw_text(&badge_txt, br, 9.5, TextWeight::Bold, bcol, TextAlign::Center);
            }

            // Sleek completion progress bar right under header
            let prog_y = card.y + 34.0;
            let prog_r = RectF::new(card.x + 14.0, prog_y, card.w - 28.0, 3.5);
            c.fill_rounded_rect(prog_r, 1.75, theme.slider_track);
            if total > 0 {
                let frac = (done_cnt as f32 / total as f32).clamp(0.0, 1.0);
                c.fill_rounded_rect(
                    RectF::new(prog_r.x, prog_r.y, prog_r.w * frac, prog_r.h),
                    1.75,
                    if all_done { theme.success } else { acc },
                );
            }

            let footer_h = if is_preview { 10.0 } else { 28.0 };
            let list_top = prog_y + 8.0;
            let list_bot = card.bottom() - footer_h - 4.0;
            let avail_h = (list_bot - list_top).max(60.0);
            let max_rows = if is_large {
                ((avail_h / 26.0).floor() as usize).clamp(4, 9)
            } else {
                3usize
            };

            if parsed.is_empty() {
                let empty_r = RectF::new(card.x + 14.0, list_top, card.w - 28.0, avail_h);
                c.draw_text(
                    "暂无待办事项\n点击下方「+ 新建待办」立即记录",
                    empty_r,
                    11.2,
                    TextWeight::Normal,
                    theme.text_muted,
                    TextAlign::Center,
                );
                if !is_preview {
                    hits.push((empty_r, WidgetHit::Action(AppAction::OpenWidgetEditor(item.id.clone()))));
                }
            } else {
                // Show active (unfinished) tasks first, then completed tasks with strikethrough,
                // preserving every item's original index for accurate toggle & delete!
                let mut ordered: Vec<(usize, &TodoLine)> = parsed.iter().enumerate().collect();
                ordered.sort_by_key(|(idx, t)| (t.done, !t.important, *idx));

                let row_step = (avail_h / max_rows as f32).clamp(24.0, 27.0);

                for (vis_i, (orig_idx, line)) in ordered.iter().take(max_rows).enumerate() {
                    let row = RectF::new(
                        card.x + 10.0,
                        list_top + vis_i as f32 * row_step,
                        card.w - 20.0,
                        row_step - 2.0,
                    );
                    let row_hov = !is_preview && hover_pos.is_some_and(|(hx, hy)| row.contains(hx, hy));
                    if row_hov {
                        c.fill_rounded_rect(row, 8.0, theme.surface_card_hover);
                    }

                    // Circular tactile checkbox
                    let chk_cx = row.x + 12.0;
                    let chk_cy = row.cy();
                    let chk_fill = if line.done {
                        theme.success
                    } else if line.important {
                        theme.warn.with_alpha(0.16)
                    } else {
                        theme.input_bg
                    };
                    c.fill_circle(chk_cx, chk_cy, 7.0, chk_fill);
                    if !line.done {
                        c.stroke_rounded_rect(
                            RectF::new(chk_cx - 7.0, chk_cy - 7.0, 14.0, 14.0),
                            7.0,
                            if line.important {
                                theme.warn
                            } else if row_hov {
                                acc
                            } else {
                                theme.text_tertiary.with_alpha(0.65)
                            },
                            if line.important { 1.4 } else { 1.1 },
                        );
                    } else {
                        c.draw_text(
                            "✓",
                            RectF::new(chk_cx - 6.0, chk_cy - 6.0, 12.0, 12.0),
                            9.0,
                            TextWeight::Bold,
                            Color::rgba(1.0, 1.0, 1.0, 0.98),
                            TextAlign::Center,
                        );
                    }

                    // Optional urgent/important priority badge
                    let mut text_x = row.x + 25.0;
                    if line.important && !line.done {
                        let dot_r = RectF::new(text_x, chk_cy - 6.5, 13.0, 13.0);
                        c.fill_rounded_rect(dot_r, 4.0, theme.danger.with_alpha(0.18));
                        c.draw_text("!", dot_r, 9.2, TextWeight::Bold, theme.danger, TextAlign::Center);
                        text_x += 16.0;
                    }

                    // Delete button on hovered row right edge
                    let del_w = if row_hov { 22.0 } else { 4.0 };
                    let text_w = (row.right() - text_x - del_w).max(24.0);
                    let font_sz = item.font_size.clamp(11.0, 22.0);
                    let txt_r = RectF::new(text_x, row.y, text_w, row.h);
                    let weight = if item.font_bold || (line.important && !line.done) {
                        TextWeight::SemiBold
                    } else {
                        TextWeight::Medium
                    };
                    c.draw_text_with_family(
                        &line.text,
                        txt_r,
                        font_sz,
                        weight,
                        if line.done { theme.text_tertiary } else { theme.text },
                        TextAlign::Left,
                        false,
                        true,
                        &item.font_family,
                    );

                    // Pixel-exact DirectWrite strikethrough line across completed items!
                    if line.done {
                        let (end_x, _, _) =
                            c.measure_caret_end_with_family(&line.text, txt_r, font_sz, weight, false, true, &item.font_family);
                        let sw = (end_x - text_x).clamp(0.0, text_w - 2.0);
                        if sw > 4.0 {
                            c.draw_line(
                                text_x,
                                chk_cy + 0.5,
                                text_x + sw,
                                chk_cy + 0.5,
                                theme.text_tertiary.with_alpha(0.82),
                                1.1,
                            );
                        }
                    }

                    if !is_preview {
                        let toggle_r = RectF::new(row.x, row.y, 24.0, row.h);
                        let action = if *orig_idx < todo::CAPACITY {
                            AppAction::WidgetToggleTodo { id: item.id.clone(), bit: *orig_idx as u32 }
                        } else {
                            AppAction::OpenWidgetEditor(item.id.clone())
                        };
                        hits.push((toggle_r, WidgetHit::Action(action)));
                        if row_hov {
                            let del_r = RectF::new(row.right() - 20.0, chk_cy - 8.5, 17.0, 17.0);
                            let del_hov = hover_pos.is_some_and(|(hx, hy)| del_r.contains(hx, hy));
                            c.fill_circle(
                                del_r.cx(),
                                del_r.cy(),
                                7.5,
                                if del_hov { theme.danger } else { theme.input_bg },
                            );
                            c.draw_text(
                                "×",
                                del_r,
                                10.0,
                                TextWeight::Bold,
                                if del_hov {
                                    Color::rgba(1.0, 1.0, 1.0, 0.98)
                                } else {
                                    theme.text_muted
                                },
                                TextAlign::Center,
                            );
                            hits.push((
                                del_r.inset(-2.0, -2.0),
                                WidgetHit::Action(AppAction::WidgetTodoDeleteItem {
                                    id: item.id.clone(),
                                    index: *orig_idx,
                                }),
                            ));
                        }
                    }
                }
            }

            // Bottom Quick Action Strip: [+ 新建待办]  [还有 N 项]  [清理已完成]
            if !is_preview {
                let fy = card.bottom() - footer_h + 2.0;
                let add_w = if is_wide { 86.0 } else { 64.0 };
                let add_r = RectF::new(card.x + 12.0, fy, add_w, 20.0);
                let hov_add = hover_pos.is_some_and(|(hx, hy)| add_r.contains(hx, hy));
                c.fill_rounded_rect(
                    add_r,
                    10.0,
                    if hov_add { acc } else { acc.with_alpha(0.16) },
                );
                c.draw_text(
                    if is_wide { "+ 新建待办" } else { "+ 新建" },
                    add_r,
                    9.8,
                    TextWeight::SemiBold,
                    if hov_add { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { acc },
                    TextAlign::Center,
                );
                hits.push((add_r, WidgetHit::Action(AppAction::OpenWidgetEditor(item.id.clone()))));

                if total > max_rows && is_wide {
                    c.draw_text(
                        &format!("还有 {} 项", total - max_rows),
                        RectF::new(add_r.right() + 8.0, fy, 74.0, 20.0),
                        9.8,
                        TextWeight::Normal,
                        theme.text_tertiary,
                        TextAlign::Left,
                    );
                }

                if done_cnt > 0 {
                    let clr_w = if is_wide { 80.0 } else { 52.0 };
                    let clr_r = RectF::new(card.right() - clr_w - 12.0, fy, clr_w, 20.0);
                    let hov_clr = hover_pos.is_some_and(|(hx, hy)| clr_r.contains(hx, hy));
                    c.fill_rounded_rect(
                        clr_r,
                        10.0,
                        if hov_clr {
                            theme.danger.with_alpha(0.85)
                        } else {
                            theme.surface_card_hover
                        },
                    );
                    c.draw_text(
                        if is_wide { "清理已完成" } else { "清理" },
                        clr_r,
                        9.6,
                        TextWeight::SemiBold,
                        if hov_clr { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.text_muted },
                        TextAlign::Center,
                    );
                    hits.push((clr_r, WidgetHit::Action(AppAction::WidgetTodoClearDone(item.id.clone()))));
                }
            }
        }
        "note" => {
            let base_col = accent_color_opt(&item.accent, theme)
                .unwrap_or_else(|| Color::rgb_u8(246, 196, 46, 1.0));
            let top_col = Color::rgba(
                (base_col.r * 1.05).min(1.0),
                (base_col.g * 1.05).min(1.0),
                (base_col.b * 1.05).min(1.0),
                0.96,
            );
            let bot_col = Color::rgba(
                base_col.r * 0.92,
                base_col.g * 0.92,
                base_col.b * 0.92,
                0.97,
            );
            let title_fg = if item.accent.is_empty() || item.accent == "amber" {
                Color::rgb_u8(38, 28, 6, 1.0)
            } else {
                Color::rgba(1.0, 1.0, 1.0, 0.98)
            };
            draw_card_top_banner(c, card, 32.0, top_col, bot_col);
            let title = if item.title.is_empty() { "桌面备忘录" } else { &item.title };
            c.draw_text_ex(
                title,
                RectF::new(card.x + 14.0, card.y + 1.0, card.w - 28.0, 32.0),
                12.4,
                TextWeight::Bold,
                title_fg,
                TextAlign::Left,
                false,
                true,
            );

            // Subtle Apple Notes horizontal notebook guide lines
            let body_top = card.y + 42.0;
            let body_bot = card.bottom() - 12.0;
            let rule_col = if theme.dark {
                Color::rgba(1.0, 1.0, 1.0, 0.055)
            } else {
                Color::rgba(0.08, 0.12, 0.22, 0.055)
            };
            let body_size = item.font_size.clamp(11.0, 22.0);
            let rule_step = (body_size * 1.65).max(22.0);
            let mut ry = body_top + rule_step - 3.0;
            while ry < body_bot - 6.0 {
                c.draw_line(card.x + 14.0, ry, card.right() - 14.0, ry, rule_col, 0.7);
                ry += rule_step;
            }

            let body = if item.subtitle.is_empty() {
                "双击便签自由编辑内容\n右键卡片可改尺寸、配色或锁定位置"
            } else {
                &item.subtitle
            };
            c.draw_text_with_family(
                body,
                RectF::new(card.x + 14.0, body_top, card.w - 28.0, (body_bot - body_top).max(24.0)),
                body_size,
                if item.font_bold { TextWeight::SemiBold } else { TextWeight::Normal },
                if item.subtitle.is_empty() { theme.text_muted } else { theme.text },
                TextAlign::Left,
                true,
                false,
                &item.font_family,
            );
        }
        "battery" => {
            let track = theme.slider_track;
            let devices = collect_battery_ring_devices(snap);
            let conn_cnt = devices.iter().filter(|d| d.connected).count();
            c.draw_text(
                "电池与外设",
                RectF::new(card.x + 14.0, card.y + 11.0, 96.0, 18.0),
                11.8,
                TextWeight::SemiBold,
                theme.text_muted,
                TextAlign::Left,
            );
            if conn_cnt > 0 {
                c.draw_text(
                    &format!("{conn_cnt} 台在线"),
                    RectF::new(card.right() - 84.0, card.y + 11.0, 70.0, 18.0),
                    10.5,
                    TextWeight::SemiBold,
                    theme.success,
                    TextAlign::Right,
                );
            }

            if devices.is_empty() {
                // Sleek empty macOS placeholder rings
                let ring_cy = card.y + if is_wide { 74.0 } else { 76.0 };
                c.draw_arc_ring(card.cx(), ring_cy, 26.0, 5.0, 0.0, track, theme.success);
                draw_peripheral_glyph(c, card.cx(), ring_cy, PeripheralKind::Headphones, theme.text_tertiary);
                c.draw_text_ex(
                    "暂无无线外设",
                    RectF::new(card.x + 12.0, card.bottom() - 36.0, card.w - 24.0, 16.0),
                    11.2,
                    TextWeight::SemiBold,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
                c.draw_text_ex(
                    "连入蓝牙鼠标/键盘/耳机/手柄自动显示",
                    RectF::new(card.x + 10.0, card.bottom() - 20.0, card.w - 20.0, 14.0),
                    9.5,
                    TextWeight::Normal,
                    theme.text_tertiary,
                    TextAlign::Center,
                    false,
                    true,
                );
            } else if is_wide {
                // Authentic macOS 4-ring horizontal Batteries strip (2x1 & top of 2x2!)
                let ring_cy = if is_large && card.h < 250.0 {
                    card.y + 62.0
                } else {
                    card.y + 70.0
                };
                let ring_r = if is_large && card.h < 250.0 { 20.5 } else { 23.0 };
                let pad_x = 16.0f32;
                let step_x = (card.w - pad_x * 2.0) / 4.0;
                for slot_i in 0..4usize {
                    let cx = card.x + pad_x + step_x * (slot_i as f32 + 0.5);
                    if let Some(dev) = devices.get(slot_i) {
                        let col = battery_level_color(dev.percent, dev.charging, dev.connected, theme);
                        let ratio = if dev.connected {
                            (dev.percent as f32 / 100.0).clamp(0.03, 1.0)
                        } else {
                            (dev.percent as f32 / 100.0).clamp(0.03, 1.0)
                        };
                        c.draw_arc_ring(cx, ring_cy, ring_r, 4.8, ratio, track, col);
                        let glyph_col = if dev.connected { theme.text } else { theme.text_tertiary };
                        draw_peripheral_glyph(c, cx, ring_cy, dev.kind, glyph_col);
                        if dev.charging {
                            let bx = cx + ring_r * 0.72;
                            let by = ring_cy - ring_r * 0.72;
                            c.fill_circle(bx, by, 6.2, theme.success);
                            c.draw_text(
                                "⚡",
                                RectF::new(bx - 6.0, by - 6.5, 12.0, 13.0),
                                8.2,
                                TextWeight::Bold,
                                Color::rgba(1.0, 1.0, 1.0, 0.98),
                                TextAlign::Center,
                            );
                        }
                        c.draw_text(
                            &format!("{}%", dev.percent),
                            RectF::new(cx - 28.0, ring_cy + ring_r + 4.0, 56.0, 15.0),
                            11.5,
                            TextWeight::Bold,
                            if dev.connected { theme.text } else { theme.text_muted },
                            TextAlign::Center,
                        );
                        let sub = if dev.connected {
                            dev.name.as_str()
                        } else if dev.source == "休眠" {
                            "休眠中"
                        } else {
                            "未连接"
                        };
                        c.draw_text_ex(
                            sub,
                            RectF::new(cx - step_x * 0.48, ring_cy + ring_r + 19.0, step_x * 0.96, 14.0),
                            9.6,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Center,
                            false,
                            true,
                        );
                    } else {
                        c.draw_arc_ring(cx, ring_cy, ring_r, 4.4, 0.0, track.with_alpha(0.55), track);
                    }
                }

                if is_large {
                    let list_y = ring_cy + ring_r + 40.0;
                    c.draw_line(
                        card.x + 14.0,
                        list_y,
                        card.right() - 14.0,
                        list_y,
                        theme.glass_divider,
                        0.8,
                    );
                    let max_rows = (((card.bottom() - list_y - 12.0) / 30.0).floor() as usize).clamp(1, 5);
                    let row_gap = ((card.bottom() - list_y - 12.0) / max_rows as f32).clamp(24.0, 38.0);
                    for (idx, dev) in devices.iter().take(max_rows).enumerate() {
                        let ry = list_y + 8.0 + idx as f32 * row_gap;
                        let col = battery_level_color(dev.percent, dev.charging, dev.connected, theme);
                        let tag = if dev.connected {
                            dev.source.as_str()
                        } else if dev.source == "休眠" {
                            "休眠中"
                        } else {
                            "未连接"
                        };
                        c.draw_text_ex(
                            &format!("{} ({tag})", dev.name),
                            RectF::new(card.x + 14.0, ry, card.w - 92.0, 16.0),
                            11.0,
                            TextWeight::Medium,
                            if dev.connected { theme.text } else { theme.text_muted },
                            TextAlign::Left,
                            false,
                            true,
                        );
                        c.draw_text(
                            &format!("{}%", dev.percent),
                            RectF::new(card.right() - 68.0, ry, 54.0, 16.0),
                            11.0,
                            TextWeight::Bold,
                            col,
                            TextAlign::Right,
                        );
                        let pb = RectF::new(
                            card.x + 14.0,
                            ry + (row_gap * 0.56).clamp(16.0, 22.0),
                            card.w - 28.0,
                            4.5,
                        );
                        c.fill_rounded_rect(pb, 2.25, track);
                        c.fill_rounded_rect(
                            RectF::new(pb.x, pb.y, pb.w * (dev.percent as f32 / 100.0).clamp(0.02, 1.0), pb.h),
                            2.25,
                            col,
                        );
                    }
                }
            } else if devices.len() == 1 {
                // 1x1 Single Device Hero Ring
                let dev = &devices[0];
                let col = battery_level_color(dev.percent, dev.charging, dev.connected, theme);
                let cy = card.y + 72.0;
                c.draw_arc_ring(card.cx(), cy, 30.0, 5.8, (dev.percent as f32 / 100.0).clamp(0.03, 1.0), track, col);
                draw_peripheral_glyph(c, card.cx(), cy - 6.0, dev.kind, if dev.connected { theme.text } else { theme.text_tertiary });
                c.draw_text(
                    &format!("{}%", dev.percent),
                    RectF::new(card.x + 12.0, cy + 4.0, card.w - 24.0, 18.0),
                    12.5,
                    TextWeight::Bold,
                    if dev.connected { theme.text } else { theme.text_muted },
                    TextAlign::Center,
                );
                let footer = if dev.connected {
                    dev.name.clone()
                } else if dev.source == "休眠" {
                    format!("{} (休眠中)", dev.name)
                } else {
                    format!("{} (未连接)", dev.name)
                };
                c.draw_text_ex(
                    &footer,
                    RectF::new(card.x + 10.0, card.bottom() - 28.0, card.w - 20.0, 16.0),
                    10.5,
                    TextWeight::Medium,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
            } else {
                // 1x1 Classic macOS 2x2 Four-Ring Compact Grid!
                let gx0 = card.x + 42.0;
                let gx1 = card.right() - 42.0;
                let gy0 = card.y + 56.0;
                let gy1 = card.y + 114.0;
                let centers = [(gx0, gy0), (gx1, gy0), (gx0, gy1), (gx1, gy1)];
                for (slot_i, &(cx, cy)) in centers.iter().enumerate() {
                    if let Some(dev) = devices.get(slot_i) {
                        let col = battery_level_color(dev.percent, dev.charging, dev.connected, theme);
                        c.draw_arc_ring(cx, cy, 19.5, 4.2, (dev.percent as f32 / 100.0).clamp(0.03, 1.0), track, col);
                        draw_peripheral_glyph(c, cx, cy - 3.0, dev.kind, if dev.connected { theme.text } else { theme.text_tertiary });
                        c.draw_text(
                            &format!("{}", dev.percent),
                            RectF::new(cx - 16.0, cy + 5.0, 32.0, 12.0),
                            8.8,
                            TextWeight::Bold,
                            if dev.connected { theme.text } else { theme.text_muted },
                            TextAlign::Center,
                        );
                    } else {
                        c.draw_arc_ring(cx, cy, 19.5, 3.8, 0.0, track.with_alpha(0.5), track);
                    }
                }
            }
        }
        _ => {
            // Live Weather Card (custom city + IP auto-location + click to switch city + drag anywhere!)
            let city_cfg = item.title.trim();
            let wkey = macdesk_win32::weather::normalize_weather_city_key(city_cfg);
            let live = snap.weather_by_city.get(&wkey);

            let (grad_top, grad_bot) = match live.filter(|w| w.ok).map(|w| w.icon.as_str()) {
                Some("🌧" | "🌦" | "⛈") => (
                    Color::rgb_u8(52, 86, 134, 0.94),
                    Color::rgb_u8(28, 48, 84, 0.96),
                ),
                Some("☁" | "🌫") => (
                    Color::rgb_u8(78, 114, 156, 0.92),
                    Color::rgb_u8(46, 74, 112, 0.95),
                ),
                Some("❄") => (
                    Color::rgb_u8(84, 148, 210, 0.92),
                    Color::rgb_u8(52, 102, 168, 0.95),
                ),
                _ => (
                    Color::rgb_u8(46, 134, 222, 0.90),
                    Color::rgb_u8(27, 82, 168, 0.94),
                ),
            };
            c.fill_gradient_rounded_rect(card.inset(0.8, 0.8), 21.2, grad_top, grad_bot);
            c.stroke_rounded_rect(card.inset(0.8, 0.8), 21.2, Color::rgba(1.0, 1.0, 1.0, 0.24), 0.85);

            let white = Color::rgba(1.0, 1.0, 1.0, 0.96);
            let display_city = live
                .filter(|w| !w.city.is_empty())
                .map(|w| w.city.as_str())
                .unwrap_or(if city_cfg.is_empty() { "自动定位" } else { city_cfg });

            c.draw_text_ex(
                display_city,
                RectF::new(card.x + 14.0, card.y + 12.0, card.w - 28.0, 20.0),
                13.0,
                TextWeight::SemiBold,
                white,
                TextAlign::Center,
                false,
                true,
            );

            if let Some(w) = live.filter(|w| w.ok) {
                let main_txt = format!("{} {}°", w.icon, w.temp_c);
                let temp_h = if is_large { 56.0 } else { 52.0 };
                let temp_y = if is_large && card.h < 250.0 { card.y + 32.0 } else { card.y + 38.0 };
                c.draw_text_ex(
                    &main_txt,
                    RectF::new(card.x + 14.0, temp_y, card.w - 28.0, temp_h),
                    if is_large && card.h >= 260.0 { 42.0 } else if is_wide { 34.0 } else { 28.0 },
                    TextWeight::Bold,
                    white,
                    TextAlign::Center,
                    false,
                    true,
                );
                let sub = match (w.min_c, w.max_c) {
                    (Some(lo), Some(hi)) if is_wide => {
                        format!("{} | {}° / {}° | 湿度 {}% | 风速 {}km/h", w.condition, lo, hi, w.humidity, w.wind_kmh)
                    }
                    (Some(lo), Some(hi)) => format!("{} {}°/{}° 湿{}%", w.condition, lo, hi, w.humidity),
                    _ => format!("{} | 湿度 {}%", w.condition, w.humidity),
                };
                let sub_y = if is_large { temp_y + temp_h + 2.0 } else { card.bottom() - 32.0 };
                c.draw_text_ex(
                    &sub,
                    RectF::new(card.x + 14.0, sub_y, card.w - 28.0, 20.0),
                    11.0,
                    TextWeight::Normal,
                    white.with_alpha(0.90),
                    TextAlign::Center,
                    false,
                    true,
                );
                if is_large {
                    let tiles = [
                        ("天气状况", w.condition.clone()),
                        ("空气湿度", format!("{}%", w.humidity)),
                        ("实时风速", format!("{} km/h", w.wind_kmh)),
                        (
                            "今日温差",
                            match (w.min_c, w.max_c) {
                                (Some(lo), Some(hi)) => format!("{lo}° ~ {hi}°"),
                                _ => "--".into(),
                            },
                        ),
                    ];
                    let tw = (card.w - 38.0) * 0.5;
                    let ty0 = sub_y + 26.0;
                    let th = ((card.bottom() - ty0 - 20.0) * 0.5).clamp(38.0, 68.0);
                    let val_fs = if th < 50.0 { 13.5 } else { 16.5 };
                    for (i, (k, v)) in tiles.iter().enumerate() {
                        let tr = RectF::new(
                            card.x + 14.0 + (i % 2) as f32 * (tw + 10.0),
                            ty0 + (i / 2) as f32 * (th + 8.0),
                            tw,
                            th,
                        );
                        c.fill_rounded_rect(tr, 12.0, Color::rgba(1.0, 1.0, 1.0, 0.14));
                        c.draw_text(k, RectF::new(tr.x + 10.0, tr.y + 6.0, tr.w - 20.0, 15.0), 10.0, TextWeight::Medium, white.with_alpha(0.80), TextAlign::Left);
                        c.draw_text_ex(v, RectF::new(tr.x + 10.0, tr.y + (th * 0.44).clamp(19.0, 30.0), tr.w - 20.0, 22.0), val_fs, TextWeight::Bold, white, TextAlign::Left, false, true);
                    }
                }
            } else if let Some(w) = live {
                c.draw_text(
                    "☁ 暂离线",
                    RectF::new(card.x + 14.0, card.y + 48.0, card.w - 28.0, 34.0),
                    22.0,
                    TextWeight::Bold,
                    white,
                    TextAlign::Left,
                );
                let err_hint = if w.error.is_empty() { "点击卡片切换城市重试" } else { &w.error };
                c.draw_text_ex(
                    err_hint,
                    RectF::new(card.x + 14.0, card.bottom() - 30.0, card.w - 28.0, 18.0),
                    10.5,
                    TextWeight::Normal,
                    white.with_alpha(0.86),
                    TextAlign::Left,
                    false,
                    true,
                );
            } else {
                c.draw_text(
                    "⛅ 获取中...",
                    RectF::new(card.x + 14.0, card.y + 48.0, card.w - 28.0, 34.0),
                    22.0,
                    TextWeight::Bold,
                    white,
                    TextAlign::Left,
                );
                c.draw_text(
                    "点击切换城市 | 拖拽自由摆放",
                    RectF::new(card.x + 14.0, card.bottom() - 30.0, card.w - 28.0, 18.0),
                    10.5,
                    TextWeight::Normal,
                    white.with_alpha(0.86),
                    TextAlign::Left,
                );
            }
        }
    }
}

/// Builds the unified ordered battery device list (Laptop internal battery + live connected
/// wireless peripherals + fallback cached paired Bluetooth devices) for the macOS Battery widget.
pub fn collect_battery_ring_devices(snap: &AppSnapshot) -> Vec<PeripheralBattery> {
    let mut list = Vec::with_capacity(snap.peripherals.len() + 1);
    if snap.stats.has_battery {
        list.push(PeripheralBattery {
            id: "system:laptop".into(),
            name: "本机电池".into(),
            kind: PeripheralKind::Laptop,
            percent: snap.stats.battery_pct,
            charging: snap.stats.battery_charging,
            connected: true,
            source: "本机".into(),
        });
    }
    for dev in &snap.peripherals {
        if dev.connected {
            list.push(dev.clone());
        }
    }
    for dev in &snap.peripherals {
        if !dev.connected && list.len() < 4 {
            list.push(dev.clone());
        }
    }
    list
}

/// Maps battery level + charging + connection state to crisp Apple battery semantics.
pub fn battery_level_color(pct: u8, charging: bool, connected: bool, theme: &Theme) -> Color {
    if !connected {
        return theme.text_tertiary.with_alpha(0.55);
    }
    if charging || pct > 30 {
        theme.success
    } else if pct > 15 {
        theme.warn
    } else {
        theme.danger
    }
}

/// Draws a crisp Direct2D vector SF-Symbol-style peripheral silhouette inside battery rings & cards.
pub fn draw_peripheral_glyph(
    c: &GlassCanvas<'_>,
    cx: f32,
    cy: f32,
    kind: PeripheralKind,
    col: Color,
) {
    match kind {
        PeripheralKind::Laptop => {
            c.stroke_rounded_rect(RectF::new(cx - 6.5, cy - 4.8, 13.0, 8.2), 1.6, col, 1.3);
            c.draw_line(cx - 8.5, cy + 4.8, cx + 8.5, cy + 4.8, col, 1.5);
        }
        PeripheralKind::Mouse => {
            c.stroke_rounded_rect(RectF::new(cx - 4.5, cy - 6.5, 9.0, 13.0), 4.5, col, 1.3);
            c.draw_line(cx, cy - 3.8, cx, cy - 0.8, col, 1.4);
        }
        PeripheralKind::Keyboard => {
            c.stroke_rounded_rect(RectF::new(cx - 7.5, cy - 4.5, 15.0, 9.0), 2.0, col, 1.3);
            c.draw_line(cx - 4.5, cy - 1.2, cx + 4.5, cy - 1.2, col, 1.1);
            c.draw_line(cx - 3.5, cy + 1.8, cx + 3.5, cy + 1.8, col, 1.2);
        }
        PeripheralKind::Headphones => {
            c.push_clip(RectF::new(cx - 8.5, cy - 8.0, 17.0, 8.8));
            c.stroke_circle(cx, cy + 0.8, 5.8, col, 1.45);
            c.pop_clip();
            c.fill_rounded_rect(RectF::new(cx - 7.4, cy - 0.5, 3.0, 6.2), 1.4, col);
            c.fill_rounded_rect(RectF::new(cx + 4.4, cy - 0.5, 3.0, 6.2), 1.4, col);
        }
        PeripheralKind::Speaker => {
            c.stroke_rounded_rect(RectF::new(cx - 4.6, cy - 6.6, 9.2, 13.2), 2.0, col, 1.3);
            c.fill_circle(cx, cy - 3.0, 1.1, col);
            c.draw_arc_ring(cx, cy + 2.2, 2.5, 1.2, 1.0, col, col);
        }
        PeripheralKind::Gamepad => {
            c.stroke_rounded_rect(RectF::new(cx - 7.5, cy - 4.5, 15.0, 9.0), 4.2, col, 1.3);
            c.fill_circle(cx - 3.4, cy, 1.3, col);
            c.fill_circle(cx + 3.4, cy - 1.0, 1.0, col);
            c.fill_circle(cx + 3.4, cy + 1.4, 1.0, col);
        }
        PeripheralKind::Stylus => {
            c.draw_line(cx - 5.0, cy + 5.0, cx + 5.0, cy - 5.0, col, 1.8);
            c.fill_circle(cx - 5.2, cy + 5.2, 1.1, col);
        }
        PeripheralKind::Device => {
            c.stroke_rounded_rect(RectF::new(cx - 6.5, cy - 3.8, 12.0, 7.6), 1.8, col, 1.3);
            c.fill_rounded_rect(RectF::new(cx + 5.6, cy - 1.7, 1.8, 3.4), 0.7, col);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_reconciliation_restores_only_externally_hidden_or_minimized_widgets()
    -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
              GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible,
              ShowWindow, GWL_EXSTYLE, SW_HIDE, SW_SHOWMINNOACTIVE, WS_EX_TOPMOST,
        };

        let mut cfg = MacDeskConfig::default();
        cfg.widgets.items = vec![WidgetItemConfig {
            id: "restore".into(),
            kind: "clock".into(),
            ..Default::default()
        }];
        let mut view = WidgetsView::new(1280, 720, &cfg)?;
        view.sync_slots(&mut cfg, 1.0);
        view.slots[0].win.show();
        let hwnd = view.slots[0].win.hwnd();
          view.reconcile_desktop_layer();
          let extended_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
          assert_eq!(
              extended_style & WS_EX_TOPMOST.0 as isize,
              0,
              "desktop reconciliation must never promote a widget"
          );
        let mut original = windows::Win32::Foundation::RECT::default();
        unsafe { GetWindowRect(hwnd, &mut original)? };
        for commands in [
            &[SW_HIDE][..],
            &[SW_SHOWMINNOACTIVE],
            &[SW_SHOWMINNOACTIVE, SW_HIDE],
        ] {
            view.dirty = false;
            view.slots[0].dirty = false;
            unsafe {
                for &cmd in commands {
                    let _ = ShowWindow(hwnd, cmd);
                }
                assert!(!IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool());
            }
            let before = unsafe { GetForegroundWindow() };
            view.reconcile_desktop_layer();
            unsafe {
                assert!(IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool());
                assert_ne!(
                    GetForegroundWindow(),
                    hwnd,
                    "commands={commands:?}, before={before:?}"
                );
                let mut restored = windows::Win32::Foundation::RECT::default();
                GetWindowRect(hwnd, &mut restored)?;
                assert_eq!(restored, original, "commands={commands:?}");
            }
            assert!(view.dirty && view.slots[0].dirty);
            view.dirty = false;
            view.slots[0].dirty = false;
            view.reconcile_desktop_layer();
            assert!(!view.dirty && !view.slots[0].dirty);
        }
        view.slots[0].win.hide_and_release();
        view.reconcile_desktop_layer();
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());
        assert!(!view.dirty && !view.any_visible());
        Ok(())
    }

    #[test]
    fn free_slot_layout_never_overlaps_and_spills_to_second_column() {
        let mut occupied = Vec::new();
        let screen_w = 1920.0;
        let screen_h = 1080.0;
        let sizes = ["small", "small", "wide", "wide", "wide", "wide", "large", "small"];
        for sz in sizes {
            let (x, y) = find_free_widget_slot(sz, screen_w, screen_h, &occupied);
            let (cw, ch) = widget_card_dims(sz);
            let cand = (x, y, cw, ch);
            assert!(x >= 8.0 && x + cw <= screen_w, "x out of screen: {cand:?}");
            assert!(y >= 40.0 && y + ch <= screen_h - 80.0, "y clipped off bottom: {cand:?}");
            for prev in &occupied {
                assert!(!rects_overlap(cand, *prev, 2.0), "overlap {cand:?} vs {prev:?}");
            }
            occupied.push(cand);
        }
        // Verify spill happened into column 2 (left of column 1)
        let min_x = occupied.iter().map(|r| r.0).fold(f32::INFINITY, f32::min);
        assert!(min_x < screen_w - 400.0, "expected second column spill, min_x={min_x}");
    }

    #[test]
    fn existing_saved_positions_are_repaired_after_a_widget_grows() -> anyhow::Result<()> {
        let mut cfg = MacDeskConfig::default();
        cfg.widgets.items = vec![
            WidgetItemConfig {
                id: "countdown".into(),
                kind: "countdown".into(),
                size: "small".into(),
                x: Some(1552),
                y: Some(244),
                ..Default::default()
            },
            WidgetItemConfig {
                id: "quota".into(),
                kind: "ai_quota".into(),
                size: "large".into(),
                x: Some(1552),
                y: Some(370),
                ..Default::default()
            },
        ];
        let mut view = WidgetsView::new(1920, 1080, &cfg)?;
        view.sync_slots(&mut cfg, 1.0);

        let mut occupied = Vec::new();
        for item in &cfg.widgets.items {
            let (w, h) = widget_card_dims(&item.size);
            let rect = (
                item.x.unwrap() as f32 + CARD_PAD,
                item.y.unwrap() as f32 + CARD_PAD,
                w,
                h,
            );
            assert!(
                !occupied.iter().any(|&other| rects_overlap(rect, other, 2.0)),
                "repaired widgets still overlap: {rect:?} vs {occupied:?}"
            );
            occupied.push(rect);
        }
        assert!(view.take_layout_changed());
        for slot in &mut view.slots {
            slot.win.hide_and_release();
        }
        Ok(())
    }

    #[test]
    fn countdown_requires_a_real_calendar_date_in_the_displayed_format() {
        assert_eq!(countdown_date(" 2028-02-29 "), NaiveDate::from_ymd_opt(2028, 2, 29));
        for invalid in [
            "", "0000-01-01", "2027-02-29", "2028-02-30", "2028/01/01", "2028-1-1",
            "2028-01-01xyz", "2028-13-01", "+10000-01-01", "2028- 1-01",
        ] {
            assert_eq!(countdown_date(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn only_wide_and_large_clock_cards_render_seconds() {
        assert!(!size_shows_clock_seconds("small"));
        assert!(size_shows_clock_seconds("wide"));
        assert!(size_shows_clock_seconds("large"));
        assert!(!size_shows_clock_seconds(""));
    }

    #[test]
    fn widget_size_and_accent_cycle_cleanly() {
        assert_eq!(next_widget_size("small"), "wide");
        assert_eq!(next_widget_size("wide"), "large");
        assert_eq!(next_widget_size("large"), "small");

        let mut acc = "";
        for _ in 0..7 {
            acc = next_widget_accent(acc);
        }
        assert_eq!(acc, "");
    }

    #[test]
    fn todo_delete_and_clear_done_preserve_checkmarks_and_priority() {
        use super::todo::{todo_clear_done, todo_delete_at};
        let sub = "! 核心功能上线\n回复用户评论\n喝水休息";
        // items 0 and 2 checked (bits 0 and 2 -> mask 0b101 = 5)
        let parsed = parse_todo_lines(sub, 0b101);
        assert_eq!(parsed.len(), 3);
        assert!(parsed[0].important && parsed[0].done);
        assert!(!parsed[1].important && !parsed[1].done);
        assert!(parsed[2].done);

        // Delete item 1 ("回复用户评论"): remaining items are old 0 (done) and old 2 (done) -> mask 0b11 = 3!
        let (sub2, mask2) = todo_delete_at(sub, 0b101, 1);
        let p2 = parse_todo_lines(&sub2, mask2);
        assert_eq!(p2.len(), 2);
        assert_eq!(p2[0].text, "核心功能上线");
        assert!(p2[0].important && p2[0].done);
        assert_eq!(p2[1].text, "喝水休息");
        assert!(p2[1].done);

        // Clear done from original -> only unfinished item 1 stays, mask = 0
        let (sub3, mask3) = todo_clear_done(sub, 0b101);
        let p3 = parse_todo_lines(&sub3, mask3);
        assert_eq!(p3.len(), 1);
        assert_eq!(p3[0].text, "回复用户评论");
        assert_eq!(mask3, 0);
    }

    #[test]
    fn magnetic_edge_snap_aligns_flush_and_exact_gap_with_neighbors() {
        let neighbor = (1560.0f32, 46.0f32, WIDE_W, WIDE_H);
        // Dragging a small card slightly off neighbor's left edge & right below it -> snaps flush left + 12px gap!
        let (sx, sy) = snap_card_to_neighbors_or_grid(
            1567.0,
            46.0 + WIDE_H + GRID_GAP + 5.0,
            SMALL_W,
            SMALL_H,
            &[neighbor],
        );
        assert!((sx - 1560.0).abs() < 0.01);
        assert!((sy - (46.0 + WIDE_H + GRID_GAP)).abs() < 0.01);

        // Far from any neighbor -> falls back to 12px grid
        let (gx, gy) = snap_card_to_neighbors_or_grid(103.0, 211.0, SMALL_W, SMALL_H, &[neighbor]);
        assert!((gx % GRID_GAP).abs() < 0.01);
        assert!((gy % GRID_GAP).abs() < 0.01);
    }
}
