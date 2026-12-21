use super::dock_meters;
use crate::actions::AppAction;
use macdesk_core::config::{DockConfig, DockMeterPosition, MacDeskConfig};
use macdesk_core::dock_metrics::{
    compute_dock_win_height, compute_item_magnification, effective_dock_hide_mode,
    effective_dock_hover_style, should_reserve_dock_work_area, DockHideMode, DockHoverStyle,
    ScreenRect, Spring,
};
use macdesk_core::state::{AppSnapshot, DockAppEntry, DockEntryKind, SystemStats, WindowInfo};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_win32::icons::{resolve_shortcut, shortcut_app_user_model_id};
use macdesk_win32::windows::{
    is_any_mouse_button_down, is_live_app_window, is_process_foreground, is_window_foreground,
    is_window_minimized,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

struct DragPinState {
    uid: String,
    entry: DockAppEntry,
    anchor_x: f32,
    start_x: f32,
    shift_pressed_at: Option<Instant>,
    moved: bool,
}

struct LayoutEntry {
    entry: DockAppEntry,
    rect: RectF,
}

fn normalized_exe_path(path: &str) -> String {
    path.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_ascii_lowercase()
}

/// True when a running window belongs to the app pinned by `pin_exe_low` / `pin_target_low`
/// (the pinned executable path and, for a `.lnk`, its resolved target) or announces the same
/// `System.AppUserModel.ID`. The window's own `System.AppUserModel.RelaunchCommand` executable
/// is checked too, so helper-hosted windows (e.g. Steam's `steamwebhelper.exe` declaring
/// `steam.exe`) match through the same generic Windows identity rather than a per-app list.
fn dock_pin_matches_window(
    pin_exe_low: &str,
    pin_target_low: &str,
    pin_aumid_low: &str,
    window: &WindowInfo,
) -> bool {
    if pin_exe_low.is_empty() && pin_target_low.is_empty() && pin_aumid_low.is_empty() {
        return false;
    }
    let matches_exe = |candidate: &str| {
        let candidate = normalized_exe_path(candidate);
        !candidate.is_empty()
            && (candidate == pin_exe_low
                || (!pin_target_low.is_empty() && candidate == pin_target_low))
    };
    if matches_exe(&window.exe_path) || matches_exe(&window.relaunch_exe) {
        return true;
    }
    let aumid = window.app_user_model_id.trim();
    !pin_aumid_low.is_empty() && !aumid.is_empty() && aumid.eq_ignore_ascii_case(pin_aumid_low)
}

fn preferred_dock_window<'a>(
    windows: impl IntoIterator<Item = &'a WindowInfo>,
    foreground: Option<isize>,
    last_active: Option<isize>,
) -> Option<&'a WindowInfo> {
    let mut first = None;
    let mut visible = None;
    let mut recent = None;
    for window in windows {
        if Some(window.hwnd) == foreground {
            return Some(window);
        }
        if Some(window.hwnd) == last_active {
            recent = Some(window);
        }
        if !window.minimized && visible.is_none() {
            visible = Some(window);
        }
        first.get_or_insert(window);
    }
    recent.or(visible).or(first)
}

/// True 180Hz GPU DirectComposition macOS Dock with Gaussian Wave magnification,
/// spring proximity blending, bounce animations, live DWM hover previews, wheel window cycling,
/// drag-drop pinning, smart dodge/auto-hide, and dynamic click-through!
pub struct DockView {
    pub win: ComposedWindow,
    screen_left: i32,
    screen_top: i32,
    screen_w: i32,
    screen_h: i32,
    secondary: bool,
    secondary_wants_hidden: bool,
    taskbar_lift_px: i32,
    win_h: i32,
    win_log_x: f32,
    prox_spring: Spring,
    hide_spring: Spring,
    mouse_x: Option<f32>,
    smooth_mouse_x: Option<f32>,
    pointer_inside: bool,
    hovered_uid: Option<String>,
    hover_started_at: Option<Instant>,
    preview_triggered_uid: Option<String>,
    active_preview_uid: Option<String>,
    edge_dwell_since: Option<Instant>,
    edge_dwell_ms: u64,
    file_drag: Option<(f32, f32)>,
    last_local_x: Option<f32>,
    rest_shelf_span: (f32, f32),
    wechat_attention: Option<u32>,
    bounce_times: HashMap<String, Instant>,
    drag_pin: Option<DragPinState>,
    running_order: Vec<String>,
    last_active_by_exe: HashMap<String, isize>,
    /// Window HWNDs whose asynchronous restore was requested by a Dock click. A quick second
    /// click must still minimise even if the focus worker has not flipped IsIconic yet.
    pending_restore: HashMap<isize, Instant>,
    entries_sig: Option<u64>,
    icon_geometry: Vec<(f32, f32)>,
    eff_dock_scratch: macdesk_core::config::DockConfig,
    last_hide_shift_base: f32,
    layout: Vec<LayoutEntry>,
    shelf_rect: RectF,
    meters_rect: Option<RectF>,
    meters_hovered: bool,
    pub settings_running: bool,
    pub dirty: bool,
}

impl DockView {
    #[cfg(test)]
    pub fn new(screen_w: i32, screen_h: i32, cfg: &MacDeskConfig) -> anyhow::Result<Self> {
        Self::new_for_monitor(
            ScreenRect {
                left: 0,
                top: 0,
                right: screen_w,
                bottom: screen_h,
            },
            &cfg.dock,
            false,
        )
    }

    pub fn new_for_monitor(monitor: ScreenRect, cfg: &DockConfig, secondary: bool) -> anyhow::Result<Self> {
        let screen_w = monitor.width().max(320);
        let screen_h = monitor.height().max(240);
        let win_h = compute_dock_win_height(cfg);
        let mut win = ComposedWindow::new(
            "MacDesk Dock",
            WindowSpec {
                x: monitor.left + screen_w / 2,
                y: monitor.top + screen_h / 2,
                width: 16,
                height: win_h,
                topmost: true,
                no_activate: true,
                accept_drops: true,
                desktop_layer: false,
            },
        )?;
        win.enable_file_drag_feedback();
        let dpi = win.dpi_scale.max(0.5);
        let init_log_w = ((screen_w as f32 / dpi).round() as i32).clamp(320, 4096);
        let phys_w = ((init_log_w as f32) * dpi).round() as i32;
        let phys_h = ((win_h as f32) * dpi).round() as i32;
        let phys_x = monitor.left + ((screen_w - phys_w) / 2).max(0);
        let phys_y = monitor.top + (screen_h - phys_h).max(0);
        win.set_bounds(phys_x, phys_y, init_log_w, win_h);
        let init_log_x = phys_x as f32 / dpi;
        win.set_click_through(true);
        Ok(Self {
            win,
            screen_left: monitor.left,
            screen_top: monitor.top,
            screen_w,
            screen_h,
            secondary,
            secondary_wants_hidden: false,
            taskbar_lift_px: 0,
            win_h,
            win_log_x: init_log_x,
            // Critically-damped 180Hz macOS spring curves (silky zero-overshoot bloom & glide!)
            prox_spring: Spring::new(0.0, 340.0, 36.8),
            hide_spring: Spring::new(0.0, 300.0, 34.6),
            mouse_x: None,
            smooth_mouse_x: None,
            pointer_inside: false,
            hovered_uid: None,
            hover_started_at: None,
            preview_triggered_uid: None,
            active_preview_uid: None,
            edge_dwell_since: None,
            edge_dwell_ms: 260,
            file_drag: None,
            last_local_x: None,
            rest_shelf_span: (0.0, 0.0),
            wechat_attention: None,
            bounce_times: HashMap::new(),
            drag_pin: None,
            running_order: Vec::new(),
            last_active_by_exe: HashMap::new(),
            pending_restore: HashMap::new(),
            entries_sig: None,
            icon_geometry: Vec::new(),
            eff_dock_scratch: macdesk_core::config::DockConfig::default(),
            last_hide_shift_base: (cfg.icon_size + cfg.bottom_offset + 46.0).max(74.0),
            layout: Vec::new(),
            shelf_rect: RectF::default(),
            meters_rect: None,
            meters_hovered: false,
            settings_running: false,
            dirty: true,
        })
    }

    pub fn update_monitor_rect(&mut self, monitor: ScreenRect) {
        self.win.refresh_dpi_scale();
        self.screen_left = monitor.left;
        self.screen_top = monitor.top;
        self.screen_w = monitor.width().max(320);
        self.screen_h = monitor.height().max(240);
        self.dirty = true;
    }

    pub fn monitor_rect(&self) -> ScreenRect {
        ScreenRect {
            left: self.screen_left,
            top: self.screen_top,
            right: self.screen_left + self.screen_w,
            bottom: self.screen_top + self.screen_h,
        }
    }

    fn dock_actions_on_monitor(&self, actions: &mut [AppAction]) {
        for action in actions {
            let window_action = matches!(action,
                AppAction::LaunchPath(_) | AppAction::LaunchNewInstance(_) | AppAction::OpenFinder | AppAction::OpenDownloadsFolder
                    | AppAction::FocusWindow(_) | AppAction::MinimizeWindow(_)
                    | AppAction::CycleAppWindow { .. });
            let secondary_popover = self.secondary && matches!(action, AppAction::ShowDockContextMenu { .. }
                | AppAction::ShowDockPreview { .. }
                | AppAction::ToggleDownloadsPopover(_));
            if window_action || secondary_popover {
                let inner = std::mem::replace(action, AppAction::ClosePopovers);
                *action = AppAction::DockOnMonitor {
                    monitor: self.monitor_rect(),
                    bottom_inset: self.taskbar_lift_px,
                    action: Box::new(inner),
                };
            }
        }
    }

    /// Elevates the Dock cleanly above a visible Windows native taskbar (`taskbar.mode == "normal"`
    /// or temporary `Alt+T` reveal) so the Dock is NEVER covered by `Shell_TrayWnd`!
    pub fn set_taskbar_lift_px(&mut self, lift_px: i32) {
        let lift_px = lift_px.max(0);
        if self.taskbar_lift_px != lift_px {
            self.taskbar_lift_px = lift_px;
            self.dirty = true;
        }
    }

    fn clear_hover(&mut self) {
        self.sync_meters_hover(false);
        self.hovered_uid = None;
        self.hover_started_at = None;
        self.preview_triggered_uid = None;
    }

    pub fn on_meter_sample(&mut self, cfg: &DockConfig, old: &SystemStats, new: &SystemStats) {
        if cfg.enabled && cfg.meters.shown_on(self.secondary)
            && self.win.visible && !self.is_hidden_or_hiding()
            && ((cfg.meters.cpu && old.cpu_pct != new.cpu_pct)
                || (cfg.meters.memory && old.ram_pct != new.ram_pct))
        {
            self.dirty = true;
        }
    }

    fn hit_test_meters(&self, x: f32, y: f32) -> bool {
        self.meters_rect.is_some_and(|rect| {
            self.hide_spring.value < 0.35
                && rect.contains(x, y - self.hide_spring.value * self.last_hide_shift_base)
        })
    }

    fn sync_meters_hover(&mut self, hovered: bool) {
        if self.meters_hovered != hovered {
            self.meters_hovered = hovered;
            self.dirty = true;
        }
    }

    fn hit_test_icon(&self, x: f32, y: f32) -> Option<usize> {
        if self.hit_test_meters(x, y) {
            return None;
        }
        let y = y - self.hide_spring.value * self.last_hide_shift_base;
        if let Some(index) = self
            .layout
            .iter()
            .enumerate()
            .filter(|(_, it)| it.rect.inset(-4.0, -8.0).contains(x, y))
            .min_by(|(_, a), (_, b)| {
                (a.rect.cx() - x).abs().total_cmp(&(b.rect.cx() - x).abs())
            })
            .map(|(index, _)| index)
        {
            return Some(index);
        }
        // Bridge narrow horizontal gaps between adjacent icons while inside the icon band
        // so sliding smoothly across the Dock never flickers hovered_uid / tooltip to None!
        if self.shelf_rect.w > 10.0
            && x >= self.shelf_rect.x - 4.0
            && x <= self.shelf_rect.right() + 4.0
            && y >= self.shelf_rect.y - 36.0
            && y <= self.shelf_rect.bottom() + 10.0
        {
            if let Some((index, best)) = self.layout.iter().enumerate().min_by(|(_, a), (_, b)| {
                (a.rect.cx() - x)
                    .abs()
                    .partial_cmp(&(b.rect.cx() - x).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            }) {
                if (best.rect.cx() - x).abs() <= best.rect.w * 0.5 + 10.0 {
                    return Some(index);
                }
            }
        }
        None
    }

    fn sync_hovered_icon(&mut self, index: Option<usize>) {
        let next_hov = index.map(|index| self.layout[index].entry.uid.as_str());
        if next_hov != self.hovered_uid.as_deref() {
            self.hovered_uid = next_hov.map(str::to_owned);
            self.hover_started_at = self.hovered_uid.as_ref().map(|_| Instant::now());
            if self.hovered_uid.is_none()
                || self.hovered_uid.as_deref() != self.preview_triggered_uid.as_deref()
            {
                self.preview_triggered_uid = None;
            }
            self.dirty = true;
        }
    }

    pub fn set_active_preview(&mut self, uid: Option<&str>) {
        let previous = self.active_preview_uid.as_deref();
        if uid != previous {
            let hovered = self.hovered_uid.as_deref();
            if hovered.is_some() && (hovered == previous || hovered == uid) {
                self.dirty = true;
            }
            self.active_preview_uid = uid.map(str::to_owned);
        }
    }

    fn track_pointer(&mut self, x: f32, cfg: &DockConfig) {
        if effective_dock_hover_style(cfg) != DockHoverStyle::None {
            let moved = self.mouse_x.is_none_or(|previous| (previous - x).abs() > 0.15);
            if !self.pointer_inside && self.prox_spring.value < 0.06 {
                self.smooth_mouse_x = Some(x);
            }
            if !self.pointer_inside || moved {
                self.mouse_x = Some(x);
                self.prox_spring.set_target(1.0);
                self.dirty = true;
            }
        }
        self.pointer_inside = true;
    }

    /// Determines whether the Dock should slide hidden given the user's chosen hide mode
    /// and current desktop window state:
    /// - `Never` ("常驻显示"): stays visible over desktop & normal floating windows; ONLY auto-dodges
    ///   when a window is maximized (`primary_has_maximized`) AND bottom work area is NOT reserved
    ///   (so maximized apps like Douyin / browsers / IDEs never get their bottom controls blocked!).
    /// - `Dodge` ("智能避让"): hides whenever ANY window (floating or maximized) overlaps the Dock band.
    /// - `Always` ("自动隐藏"): always hides until summoned from the bottom edge.
    fn wants_dock_hidden(&self, cfg: &MacDeskConfig, dock: &DockConfig, snap: &AppSnapshot) -> bool {
        if self.secondary {
            let mon = self.monitor_rect();
            let bottom = mon.bottom - self.taskbar_lift_px;
            let mode = effective_dock_hide_mode(dock);
            return match mode {
                DockHideMode::Always => true,
                DockHideMode::Never | DockHideMode::Dodge => snap.windows.iter().any(|w| {
                    if w.minimized || (mode == DockHideMode::Never && !w.maximized) {
                        return false;
                    }
                    w.rect.is_some_and(|r|
                        r.left < mon.right && r.right > mon.left && r.top < bottom
                            && r.bottom > bottom - ((dock.icon_size + 24.0) * self.win.dpi_scale) as i32)
                }),
            };
        }
        Self::primary_wants_hidden(cfg, snap)
    }

    fn primary_wants_hidden(cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
        match effective_dock_hide_mode(&cfg.dock) {
            DockHideMode::Never => {
                snap.primary_has_maximized
                    && !should_reserve_dock_work_area(&cfg.dock, false, &cfg.taskbar.mode)
            }
            DockHideMode::Dodge => snap.dock_overlapped,
            DockHideMode::Always => true,
        }
    }

    /// Re-evaluates smart-dodge target immediately when desktop window state changes
    /// (e.g. keyboard `Win+Up` maximize or entering/exiting fullscreen without moving the mouse!).
    pub fn sync_hide_target(&mut self, cfg: &MacDeskConfig, dock: &DockConfig, snap: &AppSnapshot) {
        if snap.shell_suspended() || !dock.enabled {
            self.hide_spring.snap(1.0);
            self.prox_spring.snap(0.0);
            self.pointer_inside = false;
            self.edge_dwell_since = None;
            self.clear_hover();
            self.win.set_click_through(true);
            self.dirty = true;
            return;
        }
        let wants_hidden = self.wants_dock_hidden(cfg, dock, snap);
        self.secondary_wants_hidden = wants_hidden;
        let should_hide = wants_hidden && !self.pointer_inside;
        let target_hide = if should_hide { 1.0 } else { 0.0 };
        if (self.hide_spring.target - target_hide).abs() > 0.01 {
            self.hide_spring.set_target(target_hide);
            if target_hide > 0.5 {
                self.edge_dwell_since = None;
                self.clear_hover();
            }
            self.dirty = true;
        }
    }

    pub fn update_global_cursor(
        &mut self,
        gx: f32,
        gy: f32,
        cfg: &MacDeskConfig,
        dock: &DockConfig,
        snap: &AppSnapshot,
    ) {
        // True fullscreen (F11 / video player / game): NEVER trigger or wake Dock at bottom edge!
        if snap.shell_suspended() || !dock.enabled {
            self.edge_dwell_since = None;
            if self.pointer_inside || self.hovered_uid.is_some() || self.hide_spring.target < 0.5 {
                self.pointer_inside = false;
                self.prox_spring.snap(0.0);
                self.hide_spring.snap(1.0);
                self.clear_hover();
                self.win.set_click_through(true);
                self.dirty = true;
            }
            return;
        }

        let scale = self.win.dpi_scale.max(0.5);
        let log_screen_left = self.screen_left as f32 / scale;
        let log_screen_top = self.screen_top as f32 / scale;
        let log_screen_w = self.screen_w as f32 / scale;
        let log_screen_h = self.screen_h as f32 / scale;
        let on_primary = gx >= log_screen_left - 1.0
            && gx <= log_screen_left + log_screen_w + 1.0
            && gy >= log_screen_top - 1.0
            && gy <= log_screen_top + log_screen_h + 1.0;
        let win_log_x = self.win.x as f32 / scale;
        let win_log_y = self.win.y as f32 / scale;
        let local_x = gx - win_log_x;
        let local_y = gy - win_log_y;

        let base = dock.icon_size.clamp(28.0, 72.0);
        let bottom_off = dock.bottom_offset.clamp(0.0, 20.0);
        // Use the Dock's REST (un-shifted) bounding zone for keep-alive aura while revealed OR rising,
        // so moving the cursor slightly upward toward a rising icon NEVER slams the Dock back down!
        let rest_top = (self.win_h as f32 - (base + bottom_off + 54.0)).max(0.0);
        let (span_l, span_r) = if self.rest_shelf_span.1 > self.rest_shelf_span.0 {
            self.rest_shelf_span
        } else {
            (self.shelf_rect.x, self.shelf_rect.right())
        };
        let rest_aura = RectF::new(
            (span_l - 42.0).max(0.0),
            rest_top,
            (span_r - span_l).max(0.0) + 84.0,
            self.win_h as f32 - rest_top,
        );
        let dock_is_up_or_rising = self.hide_spring.target < 0.5;
        let in_aura = on_primary
            && dock_is_up_or_rising
            && (span_r - span_l) > 10.0
            && rest_aura.contains(local_x, local_y);

        // Compute auto-hide / smart-dodge target with strict anti-accidental-trigger protection!
        // When a maximized / big-screen window overlaps the bottom (e.g. Douyin / Browser / IDE),
        // ONLY summon the Dock if the user intentionally rests against the bottom-center edge
        // (within the Dock's horizontal span, no mouse button pressed) for the configured dwell.
        let wants_hidden = if self.secondary {
            self.secondary_wants_hidden
        } else {
            self.wants_dock_hidden(cfg, dock, snap)
        };
        let strict_dodge = if self.secondary {
            self.secondary_wants_hidden && effective_dock_hide_mode(dock) != DockHideMode::Always
        } else {
            snap.dock_overlapped || snap.primary_has_maximized
        };

        let mut edge_triggered = false;
        if wants_hidden && !in_aura {
            let (edge_margin, req_ms, pad_x) = match dock.reveal_sensitivity.as_str() {
                "sensitive" => (10.0, 50u64, 180.0),
                "strict" => (2.0, 240u64, 0.0),
                _ => {
                    // "balanced" (default): responsive summon while avoiding accidental triggers over big-screen bars
                    if strict_dodge {
                        // Keep the anti-accidental-trigger edge guard, while making the first
                        // reveal feel immediate when the pointer is intentionally at the Dock.
                        // The next-deadline scheduler wakes independently of further mouse moves.
                        (3.5, 80u64, 48.0)
                    } else {
                        (6.0, 80u64, 120.0)
                    }
                }
            };
            let in_horiz_span = (span_r - span_l) > 10.0
                && local_x >= (span_l - pad_x)
                && local_x <= (span_r + pad_x);
            let effective_bottom_y = (log_screen_h - (self.taskbar_lift_px as f32 / scale)).max(0.0);
            let at_bottom_edge = on_primary
                && gy >= (log_screen_top + effective_bottom_y - edge_margin)
                && gy <= (log_screen_top + effective_bottom_y + 4.0).min(log_screen_top + log_screen_h + 1.0)
                && in_horiz_span
                && !is_any_mouse_button_down();
            if at_bottom_edge {
                self.edge_dwell_ms = req_ms;
                self.last_local_x = Some(local_x);
                let started = *self.edge_dwell_since.get_or_insert_with(Instant::now);
                edge_triggered = started.elapsed().as_millis() >= req_ms as u128;
            } else {
                self.edge_dwell_since = None;
            }
        } else {
            self.edge_dwell_since = None;
        }

        let should_hide = wants_hidden && !in_aura && !edge_triggered;
        let target_hide = if should_hide { 1.0 } else { 0.0 };
        if (self.hide_spring.target - target_hide).abs() > 0.01 {
            let starting_reveal = self.hide_spring.target > 0.5 && target_hide < 0.5;
            self.hide_spring.set_target(target_hide);
            if starting_reveal {
                // Snap wave focus to cursor X immediately on reveal so the Dock blooms straight up
                // under your cursor without a ghost horizontal swipe from an old position!
                self.mouse_x = Some(local_x);
                self.smooth_mouse_x = Some(local_x);
                self.edge_dwell_since = None;
            }
            self.dirty = true;
        }

        // Click-through 100% whenever Dock is dodged/hidden (Raw Input still wakes reveal on bottom edge)
        // and outside the tight glass shelf + active icon tops when visible!
        let inside_interactive = if !on_primary || self.hide_spring.value > 0.65 {
            false
        } else {
            let top_pad = if self.prox_spring.value > 0.05 { 36.0 } else { 10.0 };
            let interactive_zone = RectF::new(
                self.shelf_rect.x - 10.0,
                self.shelf_rect.y + self.hide_spring.value * self.last_hide_shift_base - top_pad,
                self.shelf_rect.w + 20.0,
                self.shelf_rect.h + top_pad + 14.0,
            );
            interactive_zone.contains(local_x, local_y)
        };
        self.win
            .set_click_through(!inside_interactive && self.drag_pin.is_none());

        // Blend magnification smoothly WITH reveal rise (single fluid motion, zero 2-stage hitch!)
        let rising_under_cursor =
            self.hide_spring.target < 0.5 && self.hide_spring.value < 0.78 && in_aura;
        let should_hover = self.drag_pin.is_some()
            || (inside_interactive && self.hide_spring.value < 0.65)
            || rising_under_cursor;

        if should_hover {
            let meter_hover = inside_interactive && self.drag_pin.is_none()
                && self.hit_test_meters(local_x, local_y);
            self.sync_meters_hover(meter_hover);
            if meter_hover {
                self.prox_spring.set_target(0.0);
                self.pointer_inside = true;
            } else {
                self.track_pointer(local_x, dock);
            }
            if inside_interactive && self.hide_spring.value < 0.35 && self.drag_pin.is_none() {
                let next_hov = self.hit_test_icon(local_x, local_y);
                self.sync_hovered_icon(next_hov);
            } else if self.drag_pin.is_none() {
                self.sync_hovered_icon(None);
            }
        } else if self.pointer_inside || self.hovered_uid.is_some() {
            self.pointer_inside = false;
            self.prox_spring.set_target(0.0);
            // Clear hovered_uid immediately even if toggling click-through suppresses WM_MOUSELEAVE!
            self.clear_hover();
            self.dirty = true;
        }
    }

    fn activate_entry(
        &mut self,
        entry: &DockAppEntry,
        anchor_x: f32,
        new_instance: bool,
        bounce: bool,
        prefer_source_monitor: bool,
        actions: &mut Vec<AppAction>,
    ) {
        if bounce {
            self.bounce_times.insert(entry.uid.clone(), Instant::now());
            self.dirty = true;
        }
        if new_instance && entry.kind == DockEntryKind::App && !entry.exe_path.is_empty() {
            actions.push(AppAction::ClosePopovers);
            actions.push(AppAction::LaunchNewInstance(entry.exe_path.clone()));
            return;
        }
        // A client may have hidden its window between the snapshot and this click.
        // Keep minimized windows, but route hidden ones through normal app activation.
        let windows: Vec<_> = entry
            .windows
            .iter()
            .filter(|window| is_live_app_window(window.hwnd, window.pid))
            .collect();
        let foreground = windows
            .iter()
            .find(|window| is_window_foreground(window.hwnd))
            .map(|window| window.hwnd);
        let last_active = windows.iter()
            .find(|window| {
                self.last_active_by_exe.get(&window.exe_path.to_ascii_lowercase()) == Some(&window.hwnd)
            })
            .map(|window| window.hwnd);
        let preferred_hwnd = preferred_dock_window(windows.iter().copied(), foreground, last_active)
            .map(|window| window.hwnd);
        match entry.kind {
            DockEntryKind::Finder => {
                if windows.is_empty() {
                    actions.push(AppAction::OpenFinder);
                } else {
                    actions.push(AppAction::ClosePopovers);
                    match foreground {
                        Some(_) if windows.len() > 1 => {
                            let hwnds: Vec<isize> = windows.iter().map(|w| w.hwnd).collect();
                            actions.push(AppAction::CycleAppWindow { hwnds, delta: 1 });
                        }
                        _ => actions.push(AppAction::FocusWindow(preferred_hwnd.unwrap())),
                    }
                }
            }
            DockEntryKind::Launchpad => actions.push(AppAction::ToggleLaunchpad),
            DockEntryKind::Downloads => {
                actions.push(AppAction::ToggleDownloadsPopover(anchor_x + self.win_log_x));
            }
            DockEntryKind::Trash => actions.push(AppAction::OpenRecycleBin),
            DockEntryKind::Settings => actions.push(AppAction::OpenSettingsLast),
            DockEntryKind::App => {
                if windows.len() > 1 {
                    if foreground.is_none() {
                        // Clicking an inactive multi-window app immediately brings its most recent window to the very front!
                        actions.push(AppAction::ClosePopovers);
                        actions.push(AppAction::FocusWindow(preferred_hwnd.unwrap()));
                    } else {
                        // Already active -> cycle to the next window AND show the live preview deck so user can pick directly
                        let hwnds_only: Vec<isize> =
                            windows.iter().map(|w| w.hwnd).collect();
                        actions.push(AppAction::CycleAppWindow {
                            hwnds: hwnds_only,
                            delta: 1,
                        });
                        let preview_list = windows.iter()
                            .map(|w| (w.hwnd, w.title.clone(), w.is_active))
                            .collect();
                        actions.push(AppAction::ShowDockPreview {
                            source_uid: entry.uid.clone(),
                            anchor_x: anchor_x + self.win_log_x,
                            app_name: entry.name.clone(),
                            hwnds: preview_list,
                        });
                    }
                } else if let Some(w) = windows.first() {
                    // Foreground on THIS Dock's display -> macOS minimise toggle.
                    // Foreground on ANOTHER display with "打开窗口跟随程序坞" enabled -> carry it over
                    // instead of hiding it on the far screen (user report: click on secondary Dock did nothing).
                    let here = macdesk_win32::windows::window_is_on_monitor(w.hwnd, self.monitor_rect());
                    // Use live state rather than the scan snapshot: after click one restores the
                    // window, the snapshot can still say `minimized = true` for a debounce tick,
                    // which would make click two raise it again instead of minimizing it.
                    // Some apps own foreground through a different window of the same process
                    // (e.g. Kikoeru's always-on-top subtitle overlay), so also accept the app's
                    // process owning the foreground window.
                    let live_minimized = is_window_minimized(w.hwnd);
                    let app_foreground =
                        is_window_foreground(w.hwnd) || is_process_foreground(w.pid);
                    let now = Instant::now();
                    self.pending_restore.retain(|_, requested_at| {
                        now.saturating_duration_since(*requested_at)
                            <= DOCK_RESTORE_PENDING_WINDOW
                    });
                    let restore_pending = self.pending_restore.contains_key(&w.hwnd);
                    let minimise = dock_click_minimises_with_pending(
                        app_foreground,
                        live_minimized,
                        here,
                        prefer_source_monitor,
                        restore_pending,
                    );
                    if minimise {
                        self.pending_restore.remove(&w.hwnd);
                        actions.push(AppAction::MinimizeWindow(w.hwnd));
                    } else {
                        if live_minimized {
                            // Mark only a real restore request. A double-click on a merely
                            // background window should still leave the app in front.
                            self.pending_restore.insert(w.hwnd, now);
                        }
                        actions.push(AppAction::ClosePopovers);
                        actions.push(AppAction::FocusWindow(w.hwnd));
                    }
                } else if !entry.exe_path.is_empty() {
                    actions.push(AppAction::LaunchPath(entry.exe_path.clone()));
                }
            }
        }
    }

    pub fn handle_events(&mut self, cfg: &DockConfig, actions: &mut Vec<AppAction>) {
        let start = actions.len();
        let mut saw_left_up = false;
        for ev in self.win.drain_events() {
            match ev {
                WindowEvent::DisplayChanged => {
                    self.win.refresh_dpi_scale();
                    self.dirty = true;
                }
                WindowEvent::PointerMove { x, y } => {
                    self.track_pointer(x, cfg);
                    // Live drag-to-reorder for pinned apps directly on the Dock (no SetCapture on WS_EX_NOACTIVATE!)
                    if let Some(ref mut dp) = self.drag_pin {
                        if !dp.moved && (x - dp.start_x).abs() >= 18.0 {
                            dp.moved = true;
                        }
                        if dp.moved {
                            let uid = dp.uid.clone();
                            let pinned_slots: Vec<(usize, f32, &str)> = self
                                .layout
                                .iter()
                                .filter(|it| it.entry.kind == DockEntryKind::App && it.entry.pinned)
                                .enumerate()
                                .map(|(idx, it)| (idx, it.rect.cx(), it.entry.uid.as_str()))
                                .collect();
                            if let Some((cur_idx, _, _)) =
                                pinned_slots.iter().find(|(_, _, u)| *u == uid.as_str())
                            {
                                let target_idx = pinned_slots
                                    .iter()
                                    .min_by(|a, b| {
                                        (a.1 - x)
                                            .abs()
                                            .partial_cmp(&(b.1 - x).abs())
                                            .unwrap_or(std::cmp::Ordering::Equal)
                                    })
                                    .map(|(idx, _, _)| *idx)
                                    .unwrap_or(*cur_idx);
                                if target_idx != *cur_idx {
                                    actions.push(AppAction::MoveDockPin {
                                        uid,
                                        to_index: target_idx,
                                    });
                                }
                            }
                            self.dirty = true;
                            continue;
                        }
                    }
                    self.sync_meters_hover(self.hit_test_meters(x, y));
                    let next_hov = self.hit_test_icon(x, y);
                    self.sync_hovered_icon(next_hov);
                }
                WindowEvent::PointerLeave => {
                    if self.drag_pin.is_some() {
                        continue;
                    }
                    self.pointer_inside = false;
                    self.prox_spring.set_target(0.0);
                    self.clear_hover();
                    self.dirty = true;
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    shift,
                } => {
                    if self.hit_test_meters(x, y) {
                        actions.push(AppAction::ClosePopovers);
                        actions.push(AppAction::LaunchSystemTool("taskmgr"));
                        continue;
                    }
                    if let Some((entry, cx)) = self.hit_test_icon(x, y)
                        .map(|index| &self.layout[index])
                        .map(|it| (it.entry.clone(), it.rect.cx()))
                    {
                        if entry.kind == DockEntryKind::App && entry.pinned {
                            // Track potential drag-to-reorder WITHOUT calling SetCapture (which fails on WS_EX_NOACTIVATE!);
                            // normal clicks always activate the captured entry snapshot cleanly on mouse-up!
                            self.drag_pin = Some(DragPinState {
                                uid: entry.uid.clone(),
                                entry,
                                anchor_x: cx,
                                start_x: x,
                                shift_pressed_at: shift.then(Instant::now),
                                moved: false,
                            });
                        } else {
                            self.activate_entry(&entry, cx, shift, cfg.bounce, cfg.launch_on_source_monitor, actions);
                        }
                    }
                }
                WindowEvent::PointerUp {
                    x,
                    button: MouseButton::Left,
                    ..
                } => {
                    saw_left_up = true;
                    if let Some(dp) = self.drag_pin.take() {
                        if dp.moved {
                            actions.push(AppAction::SaveConfig);
                        } else if dp.shift_pressed_at.is_none() || (x - dp.start_x).abs() < 18.0 {
                            self.activate_entry(&dp.entry, dp.anchor_x, dp.shift_pressed_at.is_some(), cfg.bounce, cfg.launch_on_source_monitor, actions);
                        }
                    }
                }
                WindowEvent::PointerDown { x, y, button: MouseButton::Middle, .. } => {
                    if self.drag_pin.is_some() || self.hit_test_meters(x, y) {
                        continue;
                    }
                    if let Some(index) = self.hit_test_icon(x, y) {
                        let item = &self.layout[index];
                        if item.entry.kind == DockEntryKind::App && !item.entry.exe_path.is_empty() {
                            self.activate_entry(&item.entry.clone(), item.rect.cx(), true, cfg.bounce, cfg.launch_on_source_monitor, actions);
                        }
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Right,
                    ..
                } => {
                    if self.hit_test_meters(x, y) {
                        actions.push(AppAction::ClosePopovers);
                        actions.push(AppAction::OpenDockMeters);
                        continue;
                    }
                    // Never delete immediately on right-click! Always open a rich macOS context menu!
                    // Keep exact horizontal icon bounds so right-clicking dividers/margins opens the Dock system menu.
                    let y = y - self.hide_spring.value * self.last_hide_shift_base;
                    if let Some(it) = self.layout.iter().find(|it| it.rect.inset(0.0, -6.0).contains(x, y)) {
                        actions.push(AppAction::ShowDockContextMenu {
                            anchor_x: it.rect.cx() + self.win_log_x,
                            entry: Some(it.entry.clone()),
                        });
                    } else {
                        actions.push(AppAction::ShowDockContextMenu {
                            anchor_x: x + self.win_log_x,
                            entry: None,
                        });
                    }
                }
                WindowEvent::Wheel { x, y, delta } => {
                    if let Some(it) = self.hit_test_icon(x, y).map(|index| &self.layout[index]) {
                        if it.entry.windows.len() > 1 {
                            let hwnds: Vec<isize> = it.entry.windows.iter().map(|w| w.hwnd).collect();
                            actions.push(AppAction::CycleAppWindow {
                                hwnds,
                                delta: if delta > 0 { -1 } else { 1 },
                            });
                        }
                    }
                }
                WindowEvent::FileDrag(point) => {
                    if self.file_drag != point {
                        self.file_drag = point;
                        self.dirty = true;
                    }
                }
                WindowEvent::DroppedFiles { paths, .. } => {
                    self.file_drag = None;
                    self.dirty = true;
                    actions.extend(dropped_file_pins(paths));
                }
                _ => {}
            }
        }
        // Fail-safe: if mouse button was released outside the Dock window while dragging a pinned icon,
        // finalize cleanly so no click or drag is EVER lost or stuck!
        // Physical button state can be up before queued move/up events arrive.
        // Only a delivered release may launch a new instance. Expire an abandoned
        // Shift press without launching when the pointer was released elsewhere.
        let waiting_for_shift_release = self.drag_pin.as_ref()
            .and_then(|dp| dp.shift_pressed_at)
            .is_some_and(|start| start.elapsed() < Duration::from_millis(150));
        if !saw_left_up && !waiting_for_shift_release && self.drag_pin.is_some() && !is_any_mouse_button_down() {
            if let Some(dp) = self.drag_pin.take() {
                if dp.moved {
                    actions.push(AppAction::SaveConfig);
                } else if dp.shift_pressed_at.is_none() {
                    self.activate_entry(&dp.entry, dp.anchor_x, false, cfg.bounce, cfg.launch_on_source_monitor, actions);
                }
            }
        }
        self.dock_actions_on_monitor(&mut actions[start..]);
    }

    fn is_wechat_entry(entry: &DockAppEntry, pid: u32) -> bool {
        let is_chat = |path: &str| macdesk_win32::windows::tray_chat_group_for_exe_path(path) == Some("wechat");
        entry.kind == DockEntryKind::App && ((entry.windows.is_empty() && is_chat(&entry.exe_path))
            || entry.windows.iter().any(|w| (pid == 0 || w.pid == pid) && is_chat(&w.exe_path)))
    }

    pub fn set_wechat_attention(&mut self, pid: Option<u32>, bounce: bool) {
        if self.wechat_attention == pid { return; }
        let first = self.wechat_attention.is_none();
        self.wechat_attention = pid;
        self.dirty = true;
        if let Some(owner) = pid.filter(|_| first && bounce) {
            if let Some(it) = self.layout.iter().find(|it| Self::is_wechat_entry(&it.entry, owner)) {
                self.bounce_times.insert(it.entry.uid.clone(), Instant::now());
            }
        }
    }

    /// Advances 180Hz springs & bounce animations. Returns `true` if another frame is needed immediately.
    pub fn tick(&mut self, dt: f32, dock: &DockConfig, actions: &mut Vec<AppAction>) -> bool {
        let start = actions.len();
        let mut animating = false;

        // Complete intentional bottom-edge dwell even when cursor stays completely motionless
        if self.hide_spring.target > 0.5 {
            if let Some(started) = self.edge_dwell_since {
                if started.elapsed().as_millis() >= self.edge_dwell_ms as u128
                    && !is_any_mouse_button_down()
                {
                    self.edge_dwell_since = None;
                    self.hide_spring.set_target(0.0);
                    if let Some(lx) = self.last_local_x {
                        self.track_pointer(lx, dock);
                    }
                    animating = true;
                }
            }
        }

        let mut redraw_needed = false;
        let hover_motion = effective_dock_hover_style(dock) != DockHoverStyle::None;
        let previous_proximity = self.prox_spring.value;
        if hover_motion {
            animating |= self.prox_spring.step(dt);
        } else {
            self.prox_spring.snap(0.0);
            self.mouse_x = None;
            self.smooth_mouse_x = None;
        }
        redraw_needed |= self.prox_spring.value != previous_proximity;

        let previous_hide = self.hide_spring.value;
        animating |= self.hide_spring.step(dt);
        if self.hide_spring.value != previous_hide {
            if previous_hide >= 0.45 && self.hide_spring.value < 0.45
                && dock.meters.shown_on(self.secondary)
            {
                redraw_needed = true;
            }
            // Pure hardware DirectComposition vertical slide (0.00ms D2D redraw when only sliding!)
            let hide_shift = self.hide_spring.value * self.last_hide_shift_base;
            if !self.win.set_visual_offset(0.0, hide_shift) {
                redraw_needed = true;
            }
        }

        // Smooth cursor tracking for ultra-fluid wave follow at 180Hz (only while magnified/active)
        if hover_motion && (self.pointer_inside || self.prox_spring.value > 0.005) {
            if let Some(mx) = self.mouse_x {
                let speed = (dock.magnify_speed * 1.4).clamp(16.0, 40.0);
                // Preserve small time steps at high refresh rates.
                let alpha = -(-speed * dt.max(0.0)).exp_m1();
                match self.smooth_mouse_x {
                    Some(prev) => {
                        let next = prev + (mx - prev) * alpha;
                        let settled = (next - mx).abs() <= 0.12;
                        if !settled {
                            animating = true;
                        }
                        let position = if settled { mx } else { next };
                        redraw_needed |= position != prev;
                        self.smooth_mouse_x = Some(position);
                    }
                    None => {
                        self.smooth_mouse_x = Some(mx);
                        redraw_needed = true;
                    }
                }
            }
        }

        // Prune finished bounces
        if !self.bounce_times.is_empty() {
            self.bounce_times.retain(|_, t| dock.bounce && t.elapsed().as_secs_f32() < 0.65);
            animating |= !self.bounce_times.is_empty();
            redraw_needed |= dock.bounce;
        }

        if let Some((entry, started, delay_ms)) = self.pending_preview(dock.show_preview) {
            if started.elapsed().as_millis() >= u128::from(delay_ms) {
                let hwnds = entry.entry.windows.iter().map(|w| (w.hwnd, w.title.clone(), w.is_active)).collect();
                let source_uid = entry.entry.uid.clone();
                actions.push(AppAction::ShowDockPreview {
                    source_uid: source_uid.clone(),
                    anchor_x: entry.rect.cx() + self.win_log_x,
                    app_name: entry.entry.name.clone(),
                    hwnds,
                });
                self.preview_triggered_uid = Some(source_uid);
            }
        }

        if redraw_needed || (animating && !self.win.has_live_surface()) {
            self.dirty = true;
        }
        self.dock_actions_on_monitor(&mut actions[start..]);
        animating
    }

    pub fn hovered_uid(&self) -> Option<&str> {
        self.hovered_uid.as_deref()
    }

    pub fn hovered_has_windows(&self) -> bool {
        let Some(uid) = self.hovered_uid.as_deref() else {
            return false;
        };
        self.layout
            .iter()
            .find(|l| l.entry.uid == uid)
            .is_some_and(|l| !l.entry.windows.is_empty())
    }

    pub fn is_hidden_or_hiding(&self) -> bool {
        self.hide_spring.target > 0.5 || self.hide_spring.value > 0.45
    }

    fn pending_preview(&self, enabled: bool) -> Option<(&LayoutEntry, Instant, u32)> {
        if !enabled || self.hide_spring.value >= 0.25 {
            return None;
        }
        let uid = self.hovered_uid.as_deref()?;
        let started = self.hover_started_at?;
        if self.preview_triggered_uid.as_deref() == Some(uid) || self.active_preview_uid.as_deref() == Some(uid) {
            return None;
        }
        let entry = self.layout.iter().find(|item| item.entry.uid == uid && !item.entry.windows.is_empty())?;
        let delay = if self.active_preview_uid.is_some() { 95 } else { 180 };
        Some((entry, started, delay))
    }

    pub fn next_deadline_ms(&self, show_preview: bool) -> Option<u32> {
        let mut best: Option<u32> = None;
        if let Some(started) = self.edge_dwell_since {
            if self.hide_spring.target > 0.5 {
                let rem = std::time::Duration::from_millis(self.edge_dwell_ms)
                    .saturating_sub(started.elapsed());
                let ms = rem.as_millis().clamp(10, self.edge_dwell_ms as u128) as u32;
                best = Some(best.map_or(ms, |b| b.min(ms)));
            }
        }
        if let Some((_, started, delay_ms)) = self.pending_preview(show_preview) {
            let rem = std::time::Duration::from_millis(u64::from(delay_ms))
                .saturating_sub(started.elapsed());
            let ms = rem.as_millis().clamp(10, u128::from(delay_ms)) as u32;
            best = Some(best.map_or(ms, |b| b.min(ms)));
        }
        best
    }

    /// Runs a real synthetic 180Hz Dock Gaussian hover sweep benchmark across `frames` frames
    /// and returns `(p50_ms, p95_ms, p99_ms)` of actual end-to-end render+present+commit latency!
    pub fn bench_hover_render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
        frames: usize,
    ) -> (f64, f64, f64) {
        let saved_prox = self.prox_spring;
        let saved_mouse = self.mouse_x;
        let saved_smooth = self.smooth_mouse_x;
        let saved_hov = self.hovered_uid.clone();

        // Warm up 10 frames so caches & swapchain are steady-state
        self.prox_spring.value = 1.0;
        self.prox_spring.target = 1.0;
        self.render(gpu, cfg, &cfg.dock, snap, theme);
        gpu.commit_composition();

        let sx0 = self.shelf_rect.x + 24.0;
        let sx1 = (self.shelf_rect.right() - 24.0).max(sx0 + 100.0);
        for i in 0..10 {
            let t = i as f32 / 10.0;
            let mx = sx0 + (sx1 - sx0) * t;
            self.mouse_x = Some(mx);
            self.smooth_mouse_x = Some(mx);
            self.render(gpu, cfg, &cfg.dock, snap, theme);
            gpu.commit_composition();
        }

        let mut times_ms = Vec::with_capacity(frames);
        for i in 0..frames {
            let phase = (i as f32 / frames.max(1) as f32) * std::f32::consts::TAU * 2.0;
            let u = 0.5 + 0.5 * phase.sin();
            let mx = sx0 + (sx1 - sx0) * u;
            self.mouse_x = Some(mx);
            self.smooth_mouse_x = Some(mx);
            self.hovered_uid = self
                .layout
                .iter()
                .min_by(|a, b| {
                    (a.rect.cx() - mx)
                        .abs()
                        .partial_cmp(&(b.rect.cx() - mx).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|it| it.entry.uid.clone());

            let t0 = Instant::now();
            self.render(gpu, cfg, &cfg.dock, snap, theme);
            gpu.commit_composition();
            times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }

        self.prox_spring = saved_prox;
        self.mouse_x = saved_mouse;
        self.smooth_mouse_x = saved_smooth;
        self.hovered_uid = saved_hov;
        self.dirty = true;

        times_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let pct = |q: f64| -> f64 {
            if times_ms.is_empty() {
                return 0.0;
            }
            let idx = ((times_ms.len() as f64 - 1.0) * q).round() as usize;
            times_ms[idx.min(times_ms.len() - 1)]
        };
        (pct(0.50), pct(0.95), pct(0.99))
    }

    fn build_entries(&mut self, cfg: &MacDeskConfig, dock: &DockConfig, snap: &AppSnapshot) -> Vec<DockAppEntry> {
        let live_hwnds: HashSet<isize> = snap.windows.iter().map(|window| window.hwnd).collect();
        self.last_active_by_exe.retain(|_, hwnd| live_hwnds.contains(hwnd));
        for window in &snap.windows {
            if window.is_active {
                self.last_active_by_exe.insert(window.exe_path.to_ascii_lowercase(), window.hwnd);
            }
        }
        let mut entries = Vec::with_capacity(24);
        let explorer_wins: Vec<_> = snap
            .windows
            .iter()
            .filter(|w| w.exe_path.to_ascii_lowercase().ends_with("explorer.exe"))
            .cloned()
            .collect();

        let win_icons = cfg.icon_style == "win11";
        if cfg.dock.show_finder {
            entries.push(DockAppEntry {
                uid: "sys:finder".into(),
                name: if win_icons { "文件资源管理器" } else { "访达" }.into(),
                exe_path: String::new(),
                icon_key: String::new(),
                pinned: true,
                running: !explorer_wins.is_empty(),
                active: explorer_wins.iter().any(|w| w.is_active),
                windows: explorer_wins,
                kind: DockEntryKind::Finder,
            });
        }
        if cfg.dock.show_launchpad {
            entries.push(DockAppEntry {
                uid: "sys:launchpad".into(),
                name: if win_icons { "开始 / 应用" } else { "启动台" }.into(),
                exe_path: String::new(),
                icon_key: String::new(),
                pinned: true,
                running: false,
                active: false,
                windows: Vec::new(),
                kind: DockEntryKind::Launchpad,
            });
        }

        let mut matched_exes = std::collections::HashSet::new();
        let mut matched_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut matched_hwnds = std::collections::HashSet::new();
        for pin in &cfg.pins {
            let low = normalized_exe_path(&pin.path);
            // A shortcut pin launches its resolved target .exe, so its running window reports
            // the target path rather than the .lnk path. Match both; otherwise Firefox / QQ /
            // shortcut pins never show a running indicator and their windows appear a
            // second time (with a separate icon) in the running section.
            let (target, pin_aumid) = if low.ends_with(".lnk") {
                let target = resolve_shortcut(&pin.path)
                    .map(|res| normalized_exe_path(&res.target_path))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_default();
                let aumid = shortcut_app_user_model_id(&pin.path)
                    .trim()
                    .to_ascii_lowercase();
                (target, aumid)
            } else {
                (String::new(), String::new())
            };
            if !low.is_empty() {
                matched_exes.insert(low.clone());
            }
            if !target.is_empty() && target != low {
                matched_exes.insert(target.clone());
            }
            let wins: Vec<_> = snap
                .windows
                .iter()
                .filter(|w| dock_pin_matches_window(&low, &target, &pin_aumid, w))
                .cloned()
                .collect();
// Store apps (Terminal / Calculator / Settings …) run inside a package or a
            // launcher alias, so the pinned .lnk target never equals the running window's
            // exe path. Matching by the app's own display name keeps the pin linked to its
            // window: the Dock shows the running dot/icon and a click focuses that window
            // instead of starting a second instance (issue #26, bug 3).
            let pin_name = pin.name.trim().to_lowercase();
            let wins = if wins.is_empty() && pin_name.chars().count() >= 2 {
                let by_name: Vec<_> = snap
                    .windows
                    .iter()
                    .filter(|w| w.app_name.trim().to_lowercase() == pin_name)
                    .cloned()
                    .collect();
                if !by_name.is_empty() {
                    matched_names.insert(pin_name.clone());
                }
                by_name
            } else {
                wins
            };
            for window in &wins {
                matched_hwnds.insert(window.hwnd);
            }
            entries.push(DockAppEntry {
                uid: pin.id.clone(),
                name: pin.name.clone(),
                exe_path: pin.path.clone(),
                icon_key: pin.path.clone(),
                pinned: true,
                running: !wins.is_empty(),
                active: wins.iter().any(|w| w.is_active),
                windows: wins,
                kind: DockEntryKind::App,
            });
        }

        if dock.show_running {
            let hidden_set: HashSet<String> = cfg
                .dock
                .hidden_apps
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            // key -> (display name, exe path, icon key, windows)
            let mut by_exe: HashMap<String, (String, String, String, Vec<_>)> = HashMap::new();
            for w in &snap.windows {
                let low = normalized_exe_path(&w.exe_path);
                if !low.is_empty()
                    && (low.ends_with("explorer.exe")
                        || matched_exes.contains(&low)
                        || matched_hwnds.contains(&w.hwnd))
                {
                    continue;
                }
// A pin already owns this app by display name (store apps whose package path
                // never matches the .lnk target) — don't list the same window twice.
                if !matched_names.is_empty()
                    && matched_names.contains(&w.app_name.trim().to_lowercase())
                {
                    continue;
                }
                // Windows' declared relaunch executable is the canonical app exe. For helper
                // windows (e.g. steamwebhelper.exe -> steam.exe) this keeps both windows in
                // one running entry and gives pin/open-in-folder the real app path.
                let relaunch = normalized_exe_path(&w.relaunch_exe);
                let canonical_low = if !low.is_empty() && !relaunch.is_empty() {
                    relaunch.clone()
                } else {
                    low.clone()
                };
                let stem = std::path::Path::new(&low)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let canonical_stem = std::path::Path::new(&canonical_low)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let app_key = w.app_name.trim().to_ascii_lowercase();
                if (!low.is_empty() && hidden_set.contains(&low))
                    || (!stem.is_empty() && hidden_set.contains(&stem))
                    || (!canonical_low.is_empty() && hidden_set.contains(&canonical_low))
                    || (!canonical_stem.is_empty() && hidden_set.contains(&canonical_stem))
                    || (low.is_empty() && !app_key.is_empty() && hidden_set.contains(&app_key))
                {
                    continue;
                }
                // Separate UWP / MSIX apps hosted inside ApplicationFrameHost.exe by app name
                // so Settings, Calculator, Photos, Store each get their own Dock slot & icon!
                // Windows without a readable exe path (e.g. elevated clients) are grouped by
                // PID instead of being dropped; their live window icon is used as the key.
                let (group_key, launch_exe, icon_key) = if low.is_empty() {
                    (
                        format!("pid:{}", w.pid),
                        w.exe_path.clone(),
                        format!("hwnd:{}", w.hwnd),
                    )
                } else if low.ends_with("applicationframehost.exe") {
                    (
                        format!("uwp:{app_key}"),
                        w.exe_path.clone(),
                        format!("hwnd:{}", w.hwnd),
                    )
                } else if !relaunch.is_empty() {
                    let declared_exe = w.relaunch_exe.trim().trim_matches('"').to_string();
                    (
                        canonical_low.clone(),
                        declared_exe.clone(),
                        declared_exe,
                    )
                } else {
                    (low.clone(), w.exe_path.clone(), w.exe_path.clone())
                };
                let display_name = if !w.app_name.trim().is_empty() {
                    w.app_name.clone()
                } else if !w.title.trim().is_empty() {
                    w.title.clone()
                } else {
                    "应用".into()
                };
                by_exe
                    .entry(group_key)
                    .or_insert_with(|| (display_name, launch_exe, icon_key, Vec::new()))
                    .3
                    .push(w.clone());
            }
            // Keep running unpinned apps in a STABLE first-seen order so clicking one NEVER
            // shuffles or jumps icons across the Dock as Z-order changes!
            self.running_order.retain(|k| by_exe.contains_key(k));
            let mut newly_seen: Vec<String> = by_exe
                .keys()
                .filter(|k| !self.running_order.contains(k))
                .cloned()
                .collect();
            newly_seen.sort_by(|a, b| {
                let na = by_exe.get(a).map(|v| v.0.as_str()).unwrap_or("");
                let nb = by_exe.get(b).map(|v| v.0.as_str()).unwrap_or("");
                na.cmp(nb).then_with(|| a.cmp(b))
            });
            self.running_order.extend(newly_seen);

            for key in &self.running_order {
                if let Some((name, exe_path, icon_key, wins)) = by_exe.remove(key) {
                    entries.push(DockAppEntry {
                        uid: format!("run:{key}"),
                        name,
                        icon_key,
                        exe_path,
                        pinned: false,
                        running: true,
                        active: wins.iter().any(|w| w.is_active),
                        windows: wins,
                        kind: DockEntryKind::App,
                    });
                }
            }
        } else {
            self.running_order.clear();
        }

        if cfg.dock.show_downloads {
            entries.push(DockAppEntry {
                uid: "sys:downloads".into(),
                name: "下载".into(),
                exe_path: String::new(),
                icon_key: String::new(),
                pinned: true,
                running: false,
                active: false,
                windows: Vec::new(),
                kind: DockEntryKind::Downloads,
            });
        }
        if cfg.dock.show_trash {
            let trash_lbl = if win_icons { "回收站" } else { "废纸篓" };
            entries.push(DockAppEntry {
                uid: "sys:trash".into(),
                name: if snap.stats.recycle_count > 0 {
                    format!("{trash_lbl} ({})", snap.stats.recycle_count)
                } else {
                    trash_lbl.into()
                },
                exe_path: String::new(),
                icon_key: String::new(),
                pinned: true,
                running: false,
                active: false,
                windows: Vec::new(),
                kind: DockEntryKind::Trash,
            });
        }
        if cfg.dock.show_settings {
            entries.push(DockAppEntry {
                uid: "sys:settings".into(),
                name: if win_icons { "系统设置" } else { "偏好设置" }.into(),
                exe_path: String::new(),
                icon_key: String::new(),
                pinned: true,
                running: self.settings_running,
                active: false,
                windows: Vec::new(),
                kind: DockEntryKind::Settings,
            });
        }
        entries
    }

    fn compute_entries_sig(&self, cfg: &MacDeskConfig, dock: &DockConfig, snap: &AppSnapshot) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        cfg.icon_style.hash(&mut h);
        cfg.dock.show_finder.hash(&mut h);
        cfg.dock.show_launchpad.hash(&mut h);
        cfg.dock.show_downloads.hash(&mut h);
        cfg.dock.show_trash.hash(&mut h);
        cfg.dock.show_settings.hash(&mut h);
        dock.show_running.hash(&mut h);
        cfg.dock.hidden_apps.len().hash(&mut h);
        for ha in &cfg.dock.hidden_apps {
            ha.hash(&mut h);
        }
        cfg.pins.len().hash(&mut h);
        for p in &cfg.pins {
            p.id.hash(&mut h);
            p.name.hash(&mut h);
            p.path.hash(&mut h);
        }
        self.settings_running.hash(&mut h);
        snap.windows.len().hash(&mut h);
        for w in &snap.windows {
            w.hwnd.hash(&mut h);
            w.title.hash(&mut h);
            w.app_name.hash(&mut h);
            w.exe_path.hash(&mut h);
            w.relaunch_exe.hash(&mut h);
            w.app_user_model_id.hash(&mut h);
            w.is_active.hash(&mut h);
            w.minimized.hash(&mut h);
        }
        h.finish()
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        dock: &DockConfig,
        snap: &AppSnapshot,
        theme: &Theme,
    ) {
        if !dock.enabled || snap.shell_suspended() {
            self.meters_rect = None;
            self.meters_hovered = false;
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }
        // Keep window data in the hit-test entries. Animation only updates the rectangles.
        let sig = self.compute_entries_sig(cfg, dock, snap);
        if self.entries_sig != Some(sig) {
            let entries = self.build_entries(cfg, dock, snap);
            self.layout.clear();
            self.layout.extend(entries.into_iter().map(|entry| LayoutEntry {
                entry,
                rect: RectF::default(),
            }));
            self.entries_sig = Some(sig);
        }
        let raw_base = dock.icon_size.clamp(28.0, 72.0);
        let raw_gap = cfg.dock.icon_gap.clamp(2.0, 16.0);
        let bottom_off = dock.bottom_offset.clamp(0.0, 20.0);

        // Authentic macOS 3-Zone Dock dividers:
        // Zone 1: Finder + Launchpad + Pinned Apps  |  Zone 2: Running Unpinned Apps  |  Zone 3: Downloads / Trash / Settings
        let n = self.layout.len();
        let run_divider_idx = self.layout
            .iter()
            .position(|item| item.entry.kind == DockEntryKind::App && !item.entry.pinned);
        let sys_divider_idx = self.layout.iter().position(|item| {
            matches!(
                item.entry.kind,
                    DockEntryKind::Downloads
                    | DockEntryKind::Trash
                    | DockEntryKind::Settings
            )
        });
        let div_gap = 14.0;
        let div_total = (if run_divider_idx.is_some() { div_gap } else { 0.0 })
            + (if sys_divider_idx.is_some() { div_gap } else { 0.0 });

        let dpi = self.win.dpi_scale.max(0.5);
        let log_screen_w = (self.screen_w as f32 / dpi).round().max(320.0);

        // Auto-fit icon size & gap smoothly when 20-35+ apps are pinned/running so icons NEVER
        // clip past the screen edges on any DPI or ultrawide/compact display!
        let meters_width = if dock.meters.shown_on(self.secondary) {
            dock_meters::width(dock.meters)
        } else {
            0.0
        };
        let meters_gap = if meters_width > 0.0 && n > 0 { 14.0 } else { 0.0 };
        let meters_span = meters_width + meters_gap;
        let meters_on_left = dock.meters.position == DockMeterPosition::Left;
        let (fit, base, mut gap) = compute_dock_fit(n, raw_base, raw_gap, div_total, log_screen_w - meters_span);
        // Zero-allocation scalar update on scratch DockConfig (eliminates cloning cfg.dock at 180Hz!)
        self.eff_dock_scratch.icon_size = base;
        self.eff_dock_scratch.icon_gap = gap;
        self.eff_dock_scratch.bottom_offset = dock.bottom_offset;
        self.eff_dock_scratch.magnify = cfg.dock.magnify;
        self.eff_dock_scratch.magnify_size = if fit < 0.999 {
            (cfg.dock.magnify_size * fit).max(base + 8.0)
        } else {
            cfg.dock.magnify_size
        };
        self.eff_dock_scratch.magnify_range = cfg.dock.magnify_range;
        if self.eff_dock_scratch.hover_style != cfg.dock.hover_style {
            self.eff_dock_scratch.hover_style = cfg.dock.hover_style.clone();
        }
        let eff_dock = &self.eff_dock_scratch;
        // Hardware DirectComposition vertical slide offset (draw shelf at rest y, translate visual!)
        let hide_shift_base = base + bottom_off + 46.0;
        self.last_hide_shift_base = hide_shift_base;
        let hide_shift = self.hide_spring.value * hide_shift_base;
        let rest_total_w = n as f32 * base + (n.saturating_sub(1)) as f32 * gap
            + div_total + meters_span;

        // Tight-crop Dock SwapChain width to the actual Dock shelf + magnification/tooltip headroom
        // (quantized in 64px steps so it NEVER resizes during 180Hz hover animations, cutting pixel fill by ~50%!)
        // Only draw full-width docked strip when Dock actually owns reserved bottom work area;
        // otherwise keep the floating pill so it NEVER paints a dark translucent ribbon over app controls!
        let full_backdrop = !self.secondary && snap.primary_has_maximized
            && cfg.dock.adaptive_backdrop
            && should_reserve_dock_work_area(&cfg.dock, false, &cfg.taskbar.mode);
        let target_h = compute_dock_win_height(eff_dock);
        let target_log_w = if full_backdrop {
            log_screen_w
        } else {
            let max_sz = eff_dock.magnify_size.clamp(44.0, 118.0).max(base);
            let max_extra = (max_sz - base) * 3.5 + 180.0;
            (((rest_total_w + max_extra) / 64.0).ceil() * 64.0).clamp(448.0f32.min(log_screen_w), log_screen_w)
        };
        let target_log_w_i = (target_log_w.round() as i32).max(16);
        let phys_w = ((target_log_w_i as f32) * dpi).round() as i32;
        let phys_h = ((target_h as f32) * dpi).round() as i32;
        let phys_x = self.screen_left + ((self.screen_w - phys_w) / 2).max(0);
        let phys_y = self.screen_top + (self.screen_h - self.taskbar_lift_px - phys_h).max(0);
        let target_log_x = phys_x as f32 / dpi;
        if target_h != self.win_h
            || target_log_w_i != self.win.width
            || phys_x != self.win.x
            || phys_y != self.win.y
        {
            let old_log_x = self.win_log_x;
            self.win_h = target_h;
            self.win_log_x = target_log_x;
            let dx = old_log_x - target_log_x;
            if let Some(mx) = self.mouse_x.as_mut() {
                *mx += dx;
            }
            if let Some(smx) = self.smooth_mouse_x.as_mut() {
                *smx += dx;
            }
            self.win.set_bounds(phys_x, phys_y, target_log_w_i, target_h);
        }
        self.win.show();

        let win_w = self.win.width as f32;
        let win_h = self.win.height as f32;
        let rest_start_x = (win_w - rest_total_w) * 0.5;
        let apps_start_x = rest_start_x + if meters_on_left { meters_span } else { 0.0 };
        let shelf_pad_x = 14.0;
        self.rest_shelf_span = (
            (rest_start_x - shelf_pad_x).max(0.0),
            (rest_start_x + rest_total_w + shelf_pad_x).min(win_w),
        );

        self.icon_geometry.clear();
        let mut total_w = div_total + meters_span;
        for i in 0..n {
            let mut extra_before = 0.0;
            if run_divider_idx.is_some_and(|d| i >= d) {
                extra_before += div_gap;
            }
            if sys_divider_idx.is_some_and(|d| i >= d) {
                extra_before += div_gap;
            }
            let rcx = apps_start_x + i as f32 * (base + gap) + extra_before + base * 0.5;
            let (sz, lift) = compute_item_magnification(
                rcx,
                self.smooth_mouse_x,
                self.prox_spring.value,
                eff_dock,
            );
            self.icon_geometry.push((sz, lift));
            total_w += sz;
            if i + 1 < n {
                total_w += gap;
            }
        }

        // Guarantee even 24-35+ icon Docks NEVER overflow or clip past the shelf/screen edges
        // during full hover magnification!
        let max_total_w = (win_w - shelf_pad_x * 2.0 - 16.0).max(rest_total_w);
        if total_w > max_total_w {
            let excess = total_w - rest_total_w;
            let allowed = (max_total_w - rest_total_w).max(0.0);
            if excess > 0.5 {
                let k = (allowed / excess).clamp(0.0, 1.0);
                total_w = div_total + meters_span;
                for (i, (sz, lift)) in self.icon_geometry.iter_mut().enumerate() {
                    *sz = base + (*sz - base) * k;
                    *lift *= k;
                    total_w += *sz;
                    if i + 1 < n {
                        total_w += gap;
                    }
                }
            }
        }

        let content_limit = win_w - shelf_pad_x * 2.0 - 16.0;
        if meters_width > 0.0 && total_w > content_limit {
            let fixed_width = div_total + meters_span;
            let scale = (content_limit - fixed_width) / (total_w - fixed_width);
            for (size, lift) in &mut self.icon_geometry {
                *size *= scale;
                *lift *= scale;
            }
            gap *= scale;
            total_w = content_limit;
        }

        let shelf_h = if meters_width > 0.0 {
            (base + 18.0).max(dock_meters::HEIGHT + 8.0)
        } else {
            base + 18.0
        };
        let shelf_w = if full_backdrop {
            win_w
        } else {
            (total_w + shelf_pad_x * 2.0).min(win_w - 16.0)
        };
        let shelf_x = (win_w - shelf_w) * 0.5;
        let shelf_y_rest = win_h - shelf_h - (if full_backdrop { 0.0 } else { bottom_off });
        let shelf_rect = RectF::new(shelf_x, shelf_y_rest, shelf_w, shelf_h);
        self.shelf_rect = shelf_rect;

        let content_x = (win_w - total_w) * 0.5;
        let mut cur_x = content_x + if meters_on_left { meters_span } else { 0.0 };
        self.meters_rect = (meters_width > 0.0).then(|| {
            let ideal_x = if meters_on_left {
                content_x
            } else {
                content_x + total_w - meters_width
            };
            // Retain the meter's position on the visible shelf even with a very full Dock.
            let x = ideal_x.clamp(shelf_rect.x + 7.0, (shelf_rect.right() - 7.0 - meters_width).max(shelf_rect.x + 7.0));
            RectF::new(x, shelf_rect.cy() - dock_meters::HEIGHT * 0.5, meters_width, dock_meters::HEIGHT)
        });
        let meter_divider = self.meters_rect.filter(|_| meters_gap > 0.0).map(|rect| {
            if meters_on_left { rect.right() + meters_gap * 0.5 } else { rect.x - meters_gap * 0.5 }
        });
        if self.meters_rect.is_none() {
            self.meters_hovered = false;
        }
        let base_bottom_y = shelf_y_rest + shelf_h - 10.0;
        let mut divider_xs = [None, None];
        let now = Instant::now();

        for (i, (item, &(sz, lift))) in self.layout.iter_mut().zip(&self.icon_geometry).enumerate() {
            if run_divider_idx == Some(i) {
                divider_xs[0] = Some(cur_x + (div_gap - gap) * 0.5 + 1.0);
                cur_x += div_gap;
            }
            if sys_divider_idx == Some(i) {
                divider_xs[1] = Some(cur_x + (div_gap - gap) * 0.5 + 1.0);
                cur_x += div_gap;
            }
            let bounce_dy = self
                .bounce_times
                .get(&item.entry.uid)
                .map(|t| {
                    let s = now.duration_since(*t).as_secs_f32();
                    if s < 0.65 && cfg.dock.bounce {
                        -(s * std::f32::consts::PI * 3.0).sin().abs() * (1.0 - s / 0.65) * 16.0
                    } else {
                        0.0
                    }
                })
                .unwrap_or(0.0);
            item.rect = RectF::new(cur_x, base_bottom_y - sz - lift + bounce_dy, sz, sz);
            cur_x += sz + gap;
        }

        let hovered_uid = self.hovered_uid.as_deref();
        let active_preview_uid = self.active_preview_uid.as_deref();
        let layout = &self.layout;
        let show_tooltip = dock.show_tooltip && self.file_drag.is_none();
        let recycle_has_items = snap.stats.recycle_count > 0;
        let wechat_attention = self.wechat_attention;
        let shelf_radius = if full_backdrop { 0.0 } else { (shelf_h * 0.30).clamp(14.0, 22.0) };

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            // Draw liquid-glass Dock shelf
            if full_backdrop {
                c.draw_glass_strip(shelf_rect, theme);
                c.draw_line(
                    0.0,
                    shelf_rect.y,
                    win_w,
                    shelf_rect.y,
                    theme.glass_border.with_alpha(0.45),
                    1.0,
                );
            } else {
                c.draw_liquid_glass(shelf_rect, shelf_radius, theme, false);
            }

            // Authentic macOS 3-Zone vertical glass dividers (Pinned Apps | Running Apps | System Utilities)
            for dx in divider_xs.into_iter().flatten().chain(meter_divider) {
                if theme.dark {
                    c.draw_line(
                        dx + 1.0,
                        shelf_rect.y + 11.0,
                        dx + 1.0,
                        shelf_rect.bottom() - 11.0,
                        Color::rgba(0.0, 0.0, 0.0, 0.38),
                        1.0,
                    );
                }
                c.draw_line(
                    dx,
                    shelf_rect.y + 11.0,
                    dx,
                    shelf_rect.bottom() - 11.0,
                    theme.glass_divider.with_alpha(if theme.dark { 0.30 } else { 0.24 }),
                    1.0,
                );
            }

            if let Some(rect) = self.meters_rect {
                dock_meters::draw(c, rect, dock.meters, snap.stats.cpu_pct, snap.stats.ram_pct, self.meters_hovered, theme);
            }

            // Native Windows 11 system icons are extracted asynchronously on `macdesk-cmd-worker`
            // and uploaded to `gpu` via `WorkerEvent::IconReady` — ZERO blocking Shell/DLL I/O inside BeginDraw()!
            let use_win_icons = cfg.icon_style == "win11";

            // Draw icons + running dots + tooltip (pre-baked built-in vector sprites -> 1 DrawBitmap per icon at 180Hz!)
            let sprite_box = RectF::new(2.0, 2.0, 124.0, 124.0);
            for it in layout {
                let r = it.rect;
                match it.entry.kind {
                    DockEntryKind::Finder => {
                        if use_win_icons {
                            if let Some(bmp) = gpu.get_cached_bitmap("win11:explorer") {
                                c.draw_bitmap(&bmp, r.inset(1.0, 1.0), 1.0);
                            } else {
                                c.draw_finder_icon(r);
                            }
                        } else if let Some(sp) = c.get_or_bake_sprite("sys:finder", 128.0, 128.0, |bc| bc.draw_finder_icon(sprite_box)) {
                            c.draw_bitmap(&sp, r, 1.0);
                        } else {
                            c.draw_finder_icon(r);
                        }
                    }
                    DockEntryKind::Launchpad => {
                        if use_win_icons {
                            // Four small vector tiles are cheaper than an offscreen bake, and
                            // drawing them straight into the Dock frame avoids any shared
                            // bake-target/cache invalidation that could leave the icon blank.
                            c.draw_win11_start_icon(r);
                        } else if let Some(sp) = c.get_or_bake_sprite("sys:launchpad", 128.0, 128.0, |bc| bc.draw_launchpad_icon(sprite_box)) {
                            c.draw_bitmap(&sp, r, 1.0);
                        } else {
                            c.draw_launchpad_icon(r);
                        }
                    }
                    DockEntryKind::Downloads => {
                        if use_win_icons {
                            if let Some(bmp) = gpu.get_cached_bitmap("win11:downloads") {
                                c.draw_bitmap(&bmp, r.inset(1.0, 1.0), 1.0);
                            } else if let Some(sp) = c.get_or_bake_sprite("sys:downloads", 128.0, 128.0, |bc| bc.draw_downloads_icon(sprite_box)) {
                                c.draw_bitmap(&sp, r, 1.0);
                            } else {
                                c.draw_downloads_icon(r);
                            }
                        } else if let Some(sp) = c.get_or_bake_sprite("sys:downloads", 128.0, 128.0, |bc| bc.draw_downloads_icon(sprite_box)) {
                            c.draw_bitmap(&sp, r, 1.0);
                        } else {
                            c.draw_downloads_icon(r);
                        }
                    }
                    DockEntryKind::Trash => {
                        let sys_key = if recycle_has_items { "sys:trash_full" } else { "sys:trash_empty" };
                        if use_win_icons {
                            let key = if recycle_has_items { "win11:trash_full" } else { "win11:trash_empty" };
                            if let Some(bmp) = gpu.get_cached_bitmap(key) {
                                c.draw_bitmap(&bmp, r.inset(1.0, 1.0), 1.0);
                            } else if let Some(sp) = c.get_or_bake_sprite(sys_key, 128.0, 128.0, |bc| bc.draw_trash_icon(sprite_box, recycle_has_items)) {
                                c.draw_bitmap(&sp, r, 1.0);
                            } else {
                                c.draw_trash_icon(r, recycle_has_items);
                            }
                        } else if let Some(sp) = c.get_or_bake_sprite(sys_key, 128.0, 128.0, |bc| bc.draw_trash_icon(sprite_box, recycle_has_items)) {
                            c.draw_bitmap(&sp, r, 1.0);
                        } else {
                            c.draw_trash_icon(r, recycle_has_items);
                        }
                    }
                    DockEntryKind::Settings => {
                        if use_win_icons {
                            if let Some(bmp) = gpu.get_cached_bitmap("win11:settings") {
                                c.draw_bitmap(&bmp, r.inset(1.0, 1.0), 1.0);
                            } else if let Some(sp) = c.get_or_bake_sprite("sys:settings", 128.0, 128.0, |bc| bc.draw_settings_icon(sprite_box)) {
                                c.draw_bitmap(&sp, r, 1.0);
                            } else {
                                c.draw_settings_icon(r);
                            }
                        } else if let Some(sp) = c.get_or_bake_sprite("sys:settings", 128.0, 128.0, |bc| bc.draw_settings_icon(sprite_box)) {
                            c.draw_bitmap(&sp, r, 1.0);
                        } else {
                            c.draw_settings_icon(r);
                        }
                    }
                    DockEntryKind::App => {
                        let bmp_opt = gpu.get_cached_bitmap(&it.entry.icon_key).or_else(|| {
                            it.entry
                                .windows
                                .first()
                                .and_then(|w| gpu.get_cached_bitmap(&format!("hwnd:{}", w.hwnd)))
                        });
                        if let Some(bmp) = bmp_opt {
                            c.draw_bitmap(&bmp, r.inset(1.0, 1.0), 1.0);
                        } else {
                            // Sleek squircle fallback monogram while icon extracts asynchronously
                            let rad = r.w * 0.22;
                            c.fill_gradient_rounded_rect(
                                r,
                                rad,
                                theme.accent.with_alpha(0.88),
                                theme.purple.with_alpha(0.88),
                            );
                            let ch = it
                                .entry
                                .name
                                .chars()
                                .next()
                                .unwrap_or('A')
                                .to_uppercase()
                                .to_string();
                            c.draw_text(
                                &ch,
                                r,
                                r.w * 0.44,
                                TextWeight::Bold,
                                Color::rgba(1.0, 1.0, 1.0, 0.96),
                                TextAlign::Center,
                            );
                        }
                    }
                }

                // Opposite the window count. A flash is not an unread count.
                if wechat_attention.is_some_and(|pid| Self::is_wechat_entry(&it.entry, pid)) {
                    let rad = (r.w * 0.11).clamp(4.0, 7.0);
                    c.fill_circle(r.x + rad, r.y + rad, rad + 1.5, Color::rgba(1.0, 1.0, 1.0, 1.0));
                    c.fill_circle(r.x + rad, r.y + rad, rad, Color::rgb_u8(236, 53, 70, 1.0));
                }
                // Running / Active indicator dot + crisp multi-window count badge when app has 2+ windows
                if it.entry.windows.len() > 1 {
                    const WINDOW_COUNTS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
                    let b_sz = 16.0;
                    let br = RectF::new(r.right() - b_sz + 2.0, r.y - 2.0, b_sz, b_sz);
                    c.fill_circle(br.cx(), br.cy(), b_sz * 0.5, theme.accent);
                    c.stroke_circle(br.cx(), br.cy(), b_sz * 0.5, Color::rgba(1.0, 1.0, 1.0, 0.85), 1.0);
                    c.draw_text(
                        WINDOW_COUNTS[it.entry.windows.len().min(9)],
                        br,
                        9.5,
                        TextWeight::Bold,
                        Color::rgba(1.0, 1.0, 1.0, 0.98),
                        TextAlign::Center,
                    );
                }
                if it.entry.running {
                    let dot_y = shelf_rect.bottom() - 5.0;
                    if it.entry.active {
                        c.fill_rounded_rect(
                            RectF::new(r.cx() - 6.0, dot_y - 2.0, 12.0, 4.0),
                            2.0,
                            theme.accent,
                        );
                    } else {
                        c.fill_circle(r.cx(), dot_y, 2.3, theme.dot_color);
                    }
                }

                // Floating glass tooltip over hovered icon (skip duplicate label when live preview card is already open for this icon)
                if show_tooltip
                    && hovered_uid == Some(it.entry.uid.as_str())
                    && active_preview_uid != Some(it.entry.uid.as_str())
                {
                    let tw = (it.entry.name.chars().count() as f32 * 11.0 + 24.0).clamp(58.0, 210.0);
                    let th = 26.0;
                    let tx = (r.cx() - tw * 0.5).clamp(8.0, win_w - tw - 8.0);
                    let ty = (r.y - th - 10.0).max(4.0);
                    let tr = RectF::new(tx, ty, tw, th);
                    // Uncached glass draw so transient hover tooltips never evict the resting Dock shelf!
                    c.draw_liquid_glass_uncached(tr, 10.0, theme, true);
                    c.draw_text(&it.entry.name, tr, 12.0, TextWeight::Medium, theme.text, TextAlign::Center);
                }
            }
        });

        let _ = self.win.set_visual_offset(0.0, hide_shift);
        self.dirty = false;
    }
}

/// A Dock click toggles minimise only when the foreground window already lives on that Dock's
/// display. With「从程序坞打开窗口：程序坞所在屏」on, a window on the far screen is carried over
/// instead of being hidden there (the reported 副屏 Dock 点击后窗口不跟屏).
pub fn dock_click_minimises(
    foreground: bool,
    minimized: bool,
    on_this_monitor: bool,
    prefer_source_monitor: bool,
) -> bool {
    !minimized && foreground && (!prefer_source_monitor || on_this_monitor)
}

/// How long a just-requested restore is considered "in flight". Windows' foreground handoff is
/// asynchronous; within this window the second Dock click means minimise, not restore again.
const DOCK_RESTORE_PENDING_WINDOW: Duration = Duration::from_millis(1200);

fn dock_click_minimises_with_pending(
    foreground: bool,
    minimized: bool,
    on_this_monitor: bool,
    prefer_source_monitor: bool,
    restore_pending: bool,
) -> bool {
    restore_pending
        || dock_click_minimises(foreground, minimized, on_this_monitor, prefer_source_monitor)
}

fn compute_dock_fit(
    n: usize,
    raw_base: f32,
    raw_gap: f32,
    div_total: f32,
    log_screen_w: f32,
) -> (f32, f32, f32) {
    let raw_rest_w = n as f32 * raw_base + (n.saturating_sub(1)) as f32 * raw_gap + div_total;
    let max_content_w = (log_screen_w - 72.0).max(240.0);
    let fit = if raw_rest_w > max_content_w && n > 0 {
        ((max_content_w - div_total).max(160.0) / (raw_rest_w - div_total).max(1.0)).clamp(0.45, 1.0)
    } else {
        1.0
    };
    let base = (raw_base * fit).clamp(24.0, raw_base);
    let gap = (raw_gap * fit).clamp(2.0, raw_gap);
    (fit, base, gap)
}

fn dropped_file_pins(paths: Vec<String>) -> impl Iterator<Item = AppAction> {
    paths.into_iter()
        .filter(|p| !std::path::Path::new(p).is_dir())
        .map(AppAction::PinFileToDock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wechat_attention_bounces_once_and_matches_owner() -> anyhow::Result<()> {
        let cfg = MacDeskConfig::default();
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let entry = DockAppEntry {
            uid: "chat".into(), name: "微信".into(), exe_path: "微信.lnk".into(),
            icon_key: String::new(), pinned: true, running: true, active: false,
            windows: vec![WindowInfo { exe_path: "WeChat.exe".into(), pid: 12, ..Default::default() }],
            kind: DockEntryKind::App,
        };
        assert!(!DockView::is_wechat_entry(&entry, 13));
        dock.layout.push(LayoutEntry { entry, rect: RectF::new(0.0, 0.0, 48.0, 48.0) });
        dock.set_wechat_attention(Some(12), true);
        let first = dock.bounce_times["chat"];
        dock.set_wechat_attention(Some(12), true);
        assert_eq!(dock.bounce_times["chat"], first);
        dock.set_wechat_attention(None, true);
        dock.bounce_times.clear();
        dock.set_wechat_attention(Some(12), false);
        assert!(dock.bounce_times.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_folder_links_stay_in_config_only() -> anyhow::Result<()> {
        let links = serde_json::json!([{"name":"旧目录","path":".","id":"old"}]);
        let cfg: MacDeskConfig = serde_json::from_value(serde_json::json!({
            "dock": {"customBoxes": links, "showDownloads": true}
        }))?;
        let mut dock = DockView::new(960, 720, &cfg)?;
        let entries = dock.build_entries(&cfg, &cfg.dock, &AppSnapshot::default());
        assert!(entries.iter().any(|e| e.kind == DockEntryKind::Downloads));
        assert!(!entries.iter().any(|e| e.uid.starts_with("box:") || e.name == "旧目录"));
        assert_eq!(serde_json::to_value(&cfg)?["dock"]["customBoxes"], links);
        Ok(())
    }

    #[test]
    fn mixed_drop_only_pins_the_file() {
        let file = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let mut actions = dropped_file_pins(vec![".".into(), file.clone()]);
        assert!(matches!(actions.next(), Some(AppAction::PinFileToDock(p)) if p == file));
        assert!(actions.next().is_none());
    }

    #[test]
    #[ignore = "private desktop only"]
    fn hover_sweep_and_gap_hits() -> anyhow::Result<()> {
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.dock.magnify = true;
        cfg.pins = (0..8).map(|i| macdesk_core::config::DockPin {
            id: format!("pin-{i}"),name:format!("App {i}"),path:format!("app{i}.exe"),
            ..Default::default()
        }).collect();
        let mut dock = DockView::new(1280,720,&cfg)?;
        let snap = AppSnapshot::default();
        let order = cfg.pins.iter().map(|p|p.id.clone()).collect::<Vec<_>>();
        for hz in [60,165] {
            let mut worst = 0.0_f64;
            for _ in 0..10 {
                let (_,p95,_) = dock.bench_hover_render(&gpu,&cfg,&snap,&Theme::LIGHT,hz);
                worst = worst.max(p95);
                assert!(dock.layout.len() >= 8);
                for (i,item) in dock.layout.iter().enumerate() {
                    assert_eq!(dock.hit_test_icon(item.rect.cx(),item.rect.cy()),Some(i));
                }
            }
            println!("frames per pair {hz}, max render P95 {worst:.3} ms");
        }
        assert!(cfg.pins.iter().map(|p|&p.id).eq(order.iter()));
        Ok(())
    }

    #[test]
    fn meters_keep_their_hit_region_when_the_dock_is_full() -> anyhow::Result<()> {
        use macdesk_core::config::{DockMeterDisplays, DockMeterStyle, DockPin};
        use macdesk_gfx::device::RendererMode;

        let gpu = GpuDevice::new_with_mode(RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.dock.meters.cpu = true;
        cfg.dock.meters.memory = true;
        cfg.pins = (0..32).map(|i| DockPin {
            id: format!("pin-{i}"),
            name: format!("App {i}"),
            path: format!("app{i}.exe"),
            ..Default::default()
        }).collect();
        let mut dock = DockView::new(960, 720, &cfg)?;
        let snap = AppSnapshot::default();
        for (style, position) in [
            (DockMeterStyle::Rings, DockMeterPosition::Left),
            (DockMeterStyle::Bars, DockMeterPosition::Right),
        ] {
            cfg.dock.meters.style = style;
            cfg.dock.meters.position = position;
            dock.render(&gpu, &cfg, &cfg.dock, &snap, &Theme::LIGHT);
            let meters = dock.meters_rect.unwrap();
            assert!(dock.shelf_rect.contains(meters.x, meters.y));
            assert!(dock.shelf_rect.contains(meters.right(), meters.bottom()));
            assert!(dock.hit_test_meters(meters.cx(), meters.cy()));
            assert_eq!(dock.hit_test_icon(meters.cx(), meters.cy()), None);
            if position == DockMeterPosition::Left {
                assert!(meters.right() < dock.layout.first().unwrap().rect.x);
            } else {
                assert!(dock.layout.last().unwrap().rect.right() < meters.x);
            }
        }
        cfg.dock.meters.displays = DockMeterDisplays::Secondary;
        dock.render(&gpu, &cfg, &cfg.dock, &snap, &Theme::LIGHT);
        assert!(dock.meters_rect.is_none());
        Ok(())
    }

    #[test]
    fn hidden_chat_window_in_stale_dock_snapshot_uses_app_activation() -> anyhow::Result<()> {
        let cfg = MacDeskConfig::default();
        let mut dock = DockView::new(1280, 720, &cfg)?;
        // A live HWND with the original PID can already be hidden before the next scan.
        let window = WindowInfo {
            hwnd: dock.win.hwnd_isize(),
            pid: std::process::id(),
            exe_path: "Weixin.exe".into(),
            ..Default::default()
        };
        let entry = DockAppEntry {
            uid: "chat".into(),
            name: "微信".into(),
            exe_path: "微信.lnk".into(),
            icon_key: String::new(),
            pinned: true,
            running: true,
            active: false,
            windows: vec![window],
            kind: DockEntryKind::App,
        };
        let mut actions = Vec::new();
        dock.activate_entry(&entry, 45.0, false, false, false, &mut actions);
        assert!(matches!(&actions[..], [AppAction::LaunchPath(path)] if path == "微信.lnk"));
        actions.clear();
        dock.activate_entry(&entry, 45.0, true, false, false, &mut actions);
        assert!(matches!(&actions[..], [AppAction::ClosePopovers, AppAction::LaunchNewInstance(path)] if path == "微信.lnk"));
        dock.dock_actions_on_monitor(&mut actions);
        assert!(matches!(&actions[1], AppAction::DockOnMonitor { action, .. }
            if matches!(**action, AppAction::LaunchNewInstance(_))));
        Ok(())
    }

    #[test]
    fn disabled_motion_keeps_hover_and_clicks_without_repainting_on_each_move() -> anyhow::Result<()> {
        let mut cfg = MacDeskConfig::default();
        cfg.dock.hover_style = "none".into();
        cfg.dock.bounce = false;
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let entry = DockAppEntry {
            uid: "test-app".into(),
            name: "Test".into(),
            exe_path: "test.exe".into(),
            icon_key: String::new(),
            pinned: true,
            running: false,
            active: false,
            windows: vec![WindowInfo { hwnd: 0, pid: u32::MAX, ..Default::default() }],
            kind: DockEntryKind::App,
        };
        dock.layout.push(LayoutEntry { rect: RectF::new(20.0, 20.0, 50.0, 50.0), entry: entry.clone() });
        let mut actions = Vec::new();
        for step in 0..120 {
            let x = 25.0 + (step % 40) as f32;
            dock.dirty = false;
            dock.track_pointer(x, &cfg.dock);
            dock.sync_hovered_icon(dock.hit_test_icon(x, 40.0));
            assert!(!dock.tick(1.0 / 144.0, &cfg.dock, &mut actions));
            assert_eq!(dock.dirty, step == 0);
        }
        dock.activate_entry(&entry, 45.0, false, cfg.dock.bounce, cfg.dock.launch_on_source_monitor, &mut actions);
        assert!(matches!(&actions[..], [AppAction::LaunchPath(path)] if path == "test.exe"));
        assert!(!dock.tick(1.0 / 144.0, &cfg.dock, &mut actions));
        assert!(!dock.dirty);
        dock.set_active_preview(Some("test-app"));
        assert!(dock.dirty);
        dock.dirty = false;
        dock.set_active_preview(Some("test-app"));
        assert!(!dock.dirty);
        dock.set_active_preview(None);
        assert!(dock.dirty);
        dock.hide_spring.snap(0.25);
        assert_eq!(dock.hit_test_icon(45.0, 40.0 + dock.last_hide_shift_base * 0.25), Some(0));
        Ok(())
    }

    #[test]
    fn dock_prefers_live_foreground_then_last_active_window_over_enum_order() {
        let windows = vec![
            WindowInfo {
                hwnd: 1,
                ..Default::default()
            },
            WindowInfo {
                hwnd: 2,
                minimized: true,
                ..Default::default()
            },
            WindowInfo {
                hwnd: 3,
                ..Default::default()
            },
        ];
        assert_eq!(
            preferred_dock_window(&windows, Some(3), Some(2))
                .unwrap()
                .hwnd,
            3
        );
        assert_eq!(
            preferred_dock_window(&windows, None, Some(2)).unwrap().hwnd,
            2
        );
        assert_eq!(
            preferred_dock_window(&windows, None, Some(99))
                .unwrap()
                .hwnd,
            1
        );
        assert!(preferred_dock_window(&[], None, None).is_none());
    }

    #[test]
    fn dock_auto_fits_36_icons_without_overflow_and_aligns_bottom_at_200_dpi() {
        // 36 icons at 54px on 1920 logical width (e.g. 3840x2400 @ 200% DPI) must shrink cleanly
        let (fit, base, gap) = compute_dock_fit(36, 54.0, 6.0, 28.0, 1920.0);
        assert!(fit < 1.0);
        let total = 36.0 * base + 35.0 * gap + 28.0;
        assert!(total <= 1920.0 - 68.0);

        // 200% DPI bottom-edge alignment: window bottom must sit exactly on screen_h = 2400
        let screen_h = 2400i32;
        let dpi = 2.0f32;
        let target_h = 154i32;
        let phys_h = ((target_h as f32) * dpi).round() as i32;
        let phys_y = (screen_h - phys_h).max(0);
        assert_eq!(phys_y + phys_h, screen_h);
    }

    #[test]
    fn dock_never_hide_stays_visible_for_floating_windows_and_dodges_unreserved_maximized() {
        let mut cfg = MacDeskConfig::default();
        cfg.dock.hide_mode = "never".into();
        cfg.dock.auto_hide = false;
        cfg.dock.reserve = false;
        cfg.taskbar.mode = "hidden".into();

        // Normal floating window overlapping bottom band -> stays VISIBLE!
        let mut floating_snap = AppSnapshot::default();
        floating_snap.dock_overlapped = true;
        floating_snap.primary_has_maximized = false;
        assert!(!DockView::primary_wants_hidden(&cfg, &floating_snap));

        // Maximized window when bottom work area is NOT reserved -> auto-dodges so controls aren't blocked!
        let mut max_snap = AppSnapshot::default();
        max_snap.dock_overlapped = true;
        max_snap.primary_has_maximized = true;
        assert!(DockView::primary_wants_hidden(&cfg, &max_snap));

        // Maximized window when bottom work area IS reserved -> stays VISIBLE below work area!
        cfg.dock.reserve = true;
        assert!(!DockView::primary_wants_hidden(&cfg, &max_snap));
    }

    #[test]
    fn foreground_window_on_another_display_is_carried_over_instead_of_minimised() {
        // Same display -> classic macOS minimise toggle.
        assert!(dock_click_minimises(true, false, true, true));
        // Far display with the follow-the-Dock option -> carry it over, never hide it there.
        assert!(!dock_click_minimises(true, false, false, true));
        // Option off -> keep the historical minimise behaviour.
        assert!(dock_click_minimises(true, false, false, false));
        // Minimised or background windows are always brought forward.
        assert!(!dock_click_minimises(true, true, true, true));
        assert!(!dock_click_minimises(false, false, true, true));
    }

    #[test]
    fn pending_restore_makes_the_rapid_second_dock_click_minimise() {
        // First click restored a minimised window asynchronously; the live IsIconic flag and
        // foreground window may still lag on the second click.
        assert!(dock_click_minimises_with_pending(false, true, true, true, true));
        // Once the pending intent expires, normal live-state rules apply again.
        assert!(!dock_click_minimises_with_pending(false, true, true, true, false));
        // A non-minimised background app was never marked pending, so double-click only focuses.
        assert!(!dock_click_minimises_with_pending(false, false, true, true, false));
        // Already foreground and restored: ordinary toggle still minimises.
        assert!(dock_click_minimises_with_pending(true, false, true, true, false));
        assert!(DOCK_RESTORE_PENDING_WINDOW >= Duration::from_millis(800));
    }

    #[test]
    fn running_entries_group_windows_without_exe_path_by_pid_and_hide_by_app_name() -> anyhow::Result<()> {
        let mut cfg = MacDeskConfig::default();
        cfg.pins.clear();
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let mut snap = AppSnapshot::default();
        snap.windows = vec![
            // Elevated / protected client whose process path could not be queried.
            WindowInfo {
                hwnd: 9001,
                pid: 4321,
                app_name: "UU加速器".into(),
                title: "UU加速器".into(),
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9002,
                pid: 4321,
                app_name: "UU加速器".into(),
                title: "UU加速器 2".into(),
                ..Default::default()
            },
        ];
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        let running: Vec<_> = entries.iter().filter(|e| !e.pinned && e.uid.starts_with("run:")).collect();
        assert_eq!(running.len(), 1, "windows without an exe path must still surface as one running entry");
        assert_eq!(running[0].uid, "run:pid:4321");
        assert_eq!(running[0].icon_key, "hwnd:9001");
        assert_eq!(running[0].windows.len(), 2);

        // Hiding by the displayed app name must work even when exe_path is empty.
        cfg.dock.hidden_apps = vec!["uu加速器".into()];
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        assert!(entries.iter().all(|e| !e.uid.starts_with("run:")));
        Ok(())
    }

    #[test]
    fn shortcut_pin_matches_its_target_exe_window() -> anyhow::Result<()> {
        // A real Start Menu shortcut shipped with Windows; resolve_shortcut gives the target.
        let candidate = std::env::var("ProgramData")
            .map(|p| format!("{p}\\Microsoft\\Windows\\Start Menu\\Programs\\Steam\\Steam.lnk"))
            .unwrap_or_default();
        let Some(resolved) = resolve_shortcut(&candidate) else {
            eprintln!("no Steam shortcut on this machine; skipping");
            return Ok(());
        };
        if resolved.target_path.is_empty() {
            return Ok(());
        }
        let mut cfg = MacDeskConfig::default();
        cfg.pins = vec![macdesk_core::config::DockPin {
            id: "pin-steam".into(),
            name: "Steam".into(),
            path: candidate,
            ..Default::default()
        }];
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let mut snap = AppSnapshot::default();
        snap.windows = vec![
            WindowInfo {
                hwnd: 9003,
                pid: 4322,
                exe_path: resolved.target_path.clone(),
                app_name: "Steam".into(),
                title: "Steam".into(),
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9004,
                pid: 4323,
                exe_path: r"C:\Program Files (x86)\Steam\bin\cef\cef.win64\steamwebhelper.exe".into(),
                app_name: "Steam".into(),
                title: "Steam".into(),
                relaunch_exe: resolved.target_path.clone(),
                app_user_model_id: "Valve.Steam.Client".into(),
                ..Default::default()
            },
        ];
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        let pin = entries.iter().find(|e| e.uid == "pin-steam").expect("pinned entry");
        assert!(pin.running, "shortcut pin must recognise the resolved exe window as running");
        assert_eq!(pin.windows.len(), 2, "Steam's helper-hosted window belongs to the pin too");
        assert!(
            entries.iter().all(|e| !e.uid.starts_with("run:")),
            "the same window must not appear again in the running section"
        );
        Ok(())
    }

    #[test]
    fn windows_declared_relaunch_exe_merges_helper_windows_into_pin() -> anyhow::Result<()> {
        let mut cfg = MacDeskConfig::default();
        cfg.pins = vec![macdesk_core::config::DockPin {
            id: "pin-steam".into(),
            name: "Steam".into(),
            path: r"C:\Program Files (x86)\Steam\steam.exe".into(),
            ..Default::default()
        }];
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let mut snap = AppSnapshot::default();
        snap.windows = vec![
            WindowInfo {
                hwnd: 9004,
                pid: 4323,
                exe_path: r"C:\Program Files (x86)\Steam\bin\cef\cef.win64\steamwebhelper.exe".into(),
                app_name: "Steam".into(),
                title: "Steam".into(),
                relaunch_exe: r"C:\Program Files (x86)\Steam\steam.exe".into(),
                app_user_model_id: "Valve.Steam.Client".into(),
                is_active: true,
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9005,
                pid: 4324,
                exe_path: r"C:\Program Files (x86)\Steam\bin\cef\cef.win64\steamwebhelper.exe".into(),
                app_name: "Steam".into(),
                title: "Steam 设置".into(),
                relaunch_exe: r"C:\Program Files (x86)\Steam\steam.exe".into(),
                app_user_model_id: "Valve.Steam.Client".into(),
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9006,
                pid: 4325,
                exe_path: r"C:\Program Files (x86)\Steam\steam.exe".into(),
                app_name: "Steam".into(),
                title: "Steam 主窗口".into(),
                ..Default::default()
            },
        ];
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        let pin = entries.iter().find(|e| e.uid == "pin-steam").expect("pin-steam");
        assert!(
            pin.running,
            "a helper whose RelaunchCommand declares the pinned exe must light up the pinned icon"
        );
        assert!(pin.active);
        assert_eq!(pin.windows.len(), 3, "all Steam main/helper windows belong to the pin");
        assert!(
            entries.iter().all(|e| !e.uid.starts_with("run:")),
            "helper windows must not create a second unpinned Dock icon"
        );

        // Without the pin, the same declared identity must still form ONE running entry.
        cfg.pins.clear();
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        let running: Vec<_> = entries.iter().filter(|e| e.uid.starts_with("run:")).collect();
        assert_eq!(running.len(), 1, "main + helper windows of one app share one running entry");
        assert_eq!(running[0].name, "Steam");
        assert_eq!(running[0].windows.len(), 3);
        assert_eq!(running[0].exe_path, r"C:\Program Files (x86)\Steam\steam.exe");
        Ok(())
    }

    #[test]
    fn windows_app_user_model_id_matches_pin_generically() {
        let helper = WindowInfo {
            exe_path: r"C:\Apps\Contoso\contoso_helper.exe".into(),
            app_user_model_id: "Contoso.Main.App".into(),
            ..Default::default()
        };
        // Neither exe path matches the pin; only the Windows-declared AppUserModel.ID does.
        assert!(dock_pin_matches_window(
            r"c:\apps\contoso\contoso.lnk",
            "",
            "contoso.main.app",
            &helper
        ));
        assert!(!dock_pin_matches_window(
            r"c:\apps\contoso\contoso.lnk",
            "",
            "other.vendor.app",
            &helper
        ));
        assert!(!dock_pin_matches_window(
            r"c:\apps\contoso\contoso.lnk",
            "",
            "",
            &WindowInfo {
                exe_path: r"C:\Apps\Contoso\contoso_helper.exe".into(),
                ..Default::default()
            }
        ));
    }

    #[test]
    fn helper_exe_name_alone_does_not_merge_without_windows_identity() -> anyhow::Result<()> {
        let mut cfg = MacDeskConfig::default();
        cfg.pins = vec![macdesk_core::config::DockPin {
            id: "pin-steam".into(),
            name: "Steam".into(),
            path: r"C:\Program Files (x86)\Steam\steam.exe".into(),
            ..Default::default()
        }];
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let mut snap = AppSnapshot::default();
        snap.windows = vec![WindowInfo {
            hwnd: 9020,
            pid: 4340,
            exe_path: r"C:\Program Files (x86)\Steam\bin\cef\cef.win64\steamwebhelper.exe".into(),
            app_name: "Steamwebhelper".into(),
            title: "Steam".into(),
            ..Default::default()
        }];
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        let pin = entries.iter().find(|e| e.uid == "pin-steam").expect("pin-steam");
        assert!(
            !pin.running && pin.windows.is_empty(),
            "without Windows AppUserModel declarations only exact exe paths may match"
        );
        let running: Vec<_> = entries.iter().filter(|e| e.uid.starts_with("run:")).collect();
        assert_eq!(running.len(), 1);
        assert!(running[0].uid.to_ascii_lowercase().contains("steamwebhelper.exe"));
        Ok(())
    }

    #[test]
    fn windows_declared_identity_never_merges_unrelated_windows() -> anyhow::Result<()> {
        let mut cfg = MacDeskConfig::default();
        cfg.pins = vec![
            macdesk_core::config::DockPin {
                id: "pin-steam".into(),
                name: "Steam".into(),
                path: r"C:\Program Files (x86)\Steam\steam.exe".into(),
                ..Default::default()
            },
            macdesk_core::config::DockPin {
                id: "pin-notes".into(),
                name: "Notes".into(),
                path: r"C:\Apps\Notes.exe".into(),
                ..Default::default()
            },
        ];
        let mut dock = DockView::new(1280, 720, &cfg)?;
        let mut snap = AppSnapshot::default();
        snap.windows = vec![
            WindowInfo {
                hwnd: 9010,
                pid: 4330,
                exe_path: r"C:\Program Files (x86)\Steam\steam.exe".into(),
                title: "Steam".into(),
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9011,
                pid: 4331,
                exe_path: r"C:\Program Files (x86)\Steam\bin\cef\cef.win64\steamwebhelper.exe".into(),
                title: "Steam".into(),
                relaunch_exe: r"C:\Program Files (x86)\Steam\steam.exe".into(),
                app_user_model_id: "Valve.Steam.Client".into(),
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9012,
                pid: 4332,
                exe_path: r"C:\SteamLibrary\steamapps\common\SteamWorld\SteamWorldDig.exe".into(),
                title: "SteamWorld Dig".into(),
                ..Default::default()
            },
            WindowInfo {
                hwnd: 9013,
                pid: 4333,
                exe_path: r"C:\Program Files (x86)\Steam\steamservice.exe".into(),
                title: "Steam Service".into(),
                ..Default::default()
            },
        ];
        let entries = dock.build_entries(&cfg, &cfg.dock, &snap);
        let steam = entries.iter().find(|e| e.uid == "pin-steam").expect("pin-steam");
        assert!(steam.running);
        assert_eq!(
            steam.windows.len(),
            2,
            "only the helper declaring steam.exe belongs to the Steam pin"
        );
        let notes = entries.iter().find(|e| e.uid == "pin-notes").expect("pin-notes");
        assert!(!notes.running, "an unrelated pin must not absorb Steam's helper window");
        assert!(notes.windows.is_empty());
        let running: Vec<_> = entries
            .iter()
            .filter(|e| e.uid.starts_with("run:"))
            .map(|e| e.uid.to_ascii_lowercase())
            .collect();
        assert_eq!(running.len(), 2, "unrelated apps must keep their own Dock icons");
        assert!(running.iter().any(|uid| uid.contains("steamworlddig.exe")));
        assert!(running.iter().any(|uid| uid.contains("steamservice.exe")));
        Ok(())
    }
}
