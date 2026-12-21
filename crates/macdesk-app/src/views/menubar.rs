use crate::actions::AppAction;
use chrono::Local;
use macdesk_core::config::MacDeskConfig;
use macdesk_core::dock_metrics::{ScreenRect, Spring};
use macdesk_core::island_model::{centered_island_lane, format_net_speed_short, is_island_visible};
use macdesk_core::state::{AppSnapshot, PeripheralKind, TrayAppItem};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_win32::windows::is_any_mouse_button_down;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct HitZone {
    rect: RectF,
    action: AppAction,
}

/// Evaluates whether the top MenuBar wants to auto-hide given its configured `hide_mode`
/// (`"never"` | `"dodge"` | `"always"`) and whether a maximized window is present on the primary monitor.
pub fn should_hide_menubar(hide_mode: &str, primary_has_maximized: bool) -> bool {
    match hide_mode {
        "always" => true,
        "dodge" => primary_has_maximized,
        _ => false,
    }
}

fn menubar_obstructs_foreground(cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
    snap.foreground_overlaps_menubar
        && macdesk_core::config::should_reserve_menubar_work_area(&cfg.menubar)
}

fn cjk_text_width(s: &str, ascii_w: f32, wide_w: f32) -> f32 {
    s.chars()
        .map(|ch| if ch.is_ascii() { ascii_w } else { wide_w })
        .sum()
}

pub struct MenuBarView {
    pub win: ComposedWindow,
    screen_w: i32,
    screen_h: i32,
    monitor: Option<ScreenRect>,
    secondary_maximized: bool,
    hits: Vec<HitZone>,
    right_hits: Vec<HitZone>,
    tray_right_down: Option<String>,
    hover_idx: Option<usize>,
    /// Tray icon that currently has an active native hover (entered, not yet left).
    hover_tray_item: Option<TrayAppItem>,
    /// Timestamp of the last legacy-callback hover pulse, throttled to ~30 Hz.
    hover_tray_pulse_at: Option<Instant>,
    left_wing_rect: RectF,
    right_wing_rect: RectF,
    is_split: bool,
    hide_spring: Spring, // 0.0 = visible, 1.0 = smoothly slid off-screen above top edge
    edge_dwell_since: Option<Instant>,
    edge_dwell_ms: u64,
    pointer_in_aura: bool,
    last_popover_open: bool,
    pub dirty: bool,
}

impl MenuBarView {
    pub fn new(screen_w: i32, screen_h: i32) -> anyhow::Result<Self> {
        Self::new_at(screen_w, screen_h, None)
    }

    pub fn new_for_monitor(monitor: ScreenRect) -> anyhow::Result<Self> {
        Self::new_at(monitor.width(), monitor.height(), Some(monitor))
    }

    fn new_at(screen_w: i32, screen_h: i32, monitor: Option<ScreenRect>) -> anyhow::Result<Self> {
        let (x, y) = monitor.map_or((0, 0), |rect| (rect.left + rect.width() / 2, rect.top));
        let mut win = ComposedWindow::new(
            if monitor.is_some() { "MacDesk Secondary MenuBar" } else { "MacDesk MenuBar" },
            WindowSpec {
                x, y, width: 32, height: 32, topmost: true, no_activate: true,
                accept_drops: false, desktop_layer: false,
            },
        )?;
        win.refresh_dpi_scale();
        let dpi = win.dpi_scale.max(0.5);
        let log_w = ((screen_w as f32 / dpi).round() as i32).max(320);
        win.set_bounds(monitor.map_or(0, |rect| rect.left), y, log_w, 32);
        // Start click-through by default so MenuBar NEVER blocks clicks before first cursor sync
        win.set_click_through(true);
        // Single-buffered IDCompositionSurface cuts MenuBar pixel memory by 50%!
        win.set_single_buffered(true);
        Ok(Self {
            win,
            screen_w,
            screen_h,
            monitor,
            secondary_maximized: false,
            hits: Vec::new(),
            right_hits: Vec::new(),
            tray_right_down: None,
            hover_idx: None,
            hover_tray_item: None,
            hover_tray_pulse_at: None,
            left_wing_rect: RectF::default(),
            right_wing_rect: RectF::default(),
            is_split: true,
            hide_spring: Spring::new(0.0, 340.0, 29.0),
            edge_dwell_since: None,
            edge_dwell_ms: 70,
            pointer_in_aura: false,
            last_popover_open: false,
            dirty: true,
        })
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32, screen_h: i32) {
        self.win.refresh_dpi_scale();
        self.screen_w = screen_w;
        self.screen_h = screen_h;
        let dpi = self.win.dpi_scale.max(0.5);
        let log_w = ((screen_w as f32 / dpi).round() as i32).max(320);
        let (x, y) = self.monitor.map_or((0, 0), |rect| (rect.left, rect.top));
        self.win.set_bounds(x, y, log_w, 32);
        self.dirty = true;
    }

    pub fn monitor_rect(&self) -> Option<ScreenRect> {
        self.monitor
    }

    fn available(&self, cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
        !snap.shell_suspended()
            && if self.monitor.is_some() {
                cfg.menubar.secondary.enabled
            } else {
                cfg.menubar.enabled && !menubar_obstructs_foreground(cfg, snap)
            }
    }

    fn has_maximized(&self, snap: &AppSnapshot) -> bool {
        if self.monitor.is_some() { self.secondary_maximized } else { snap.primary_has_maximized }
    }

    fn wants_hidden(&self, cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
        let mode = if self.monitor.is_some() {
            &cfg.menubar.secondary.hide_mode
        } else {
            &cfg.menubar.hide_mode
        };
        should_hide_menubar(mode, self.has_maximized(snap))
    }

    pub fn is_over_monitor_wing(&self, x: i32, y: i32) -> bool {
        let scale = self.win.dpi_scale.max(0.5);
        let local_x = (x - self.win.x) as f32 / scale;
        let local_y = (y - self.win.y) as f32 / scale;
        local_x >= 0.0 && local_x < self.win.width as f32
            && local_y >= 0.0 && local_y <= 32.0
            && self.is_over_wing(local_x, local_y)
    }

    pub fn is_hidden_or_hiding(&self) -> bool {
        self.hide_spring.target > 0.5 || self.hide_spring.value > 0.15
    }

    pub fn sync_hide_target(
        &mut self,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        top_popover_open: bool,
    ) {
        if !self.available(cfg, snap) {
            self.hide_spring.snap(1.0);
            self.edge_dwell_since = None;
            self.pointer_in_aura = false;
            self.hover_idx = None;
            self.win.set_click_through(true);
            self.dirty = true;
            return;
        }
        if let Some(rect) = self.monitor {
            let maximized = snap.windows.iter().any(|window| {
                window.maximized && !window.minimized && window.rect.is_some_and(|window_rect| {
                    let x = window_rect.left + window_rect.width() / 2;
                    let y = window_rect.top + window_rect.height() / 2;
                    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
                })
            });
            self.dirty |= maximized != self.secondary_maximized;
            self.secondary_maximized = maximized;
        }
        let wants_hidden = self.wants_hidden(cfg, snap);
        let target = if wants_hidden && !self.pointer_in_aura && !top_popover_open {
            1.0
        } else {
            0.0
        };
        if (self.hide_spring.target - target).abs() > 0.01 {
            self.hide_spring.set_target(target);
            if target > 0.5 {
                self.edge_dwell_since = None;
                self.hover_idx = None;
                self.win.set_click_through(true);
            }
            self.dirty = true;
        }
    }

    pub fn update_global_cursor(
        &mut self,
        gx: f32,
        gy: f32,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        top_popover_open: bool,
    ) {
        if !self.available(cfg, snap) {
            self.edge_dwell_since = None;
            self.pointer_in_aura = false;
            self.win.set_click_through(true);
            return;
        }

        let scale = self.win.dpi_scale.max(0.5);
        let gx = gx - self.win.x as f32 / scale;
        let gy = gy - self.win.y as f32 / scale;
        let log_screen_w = self.screen_w as f32 / scale;
        let log_screen_h = self.screen_h as f32 / scale;
        let on_primary =
            gx >= -1.0 && gx <= log_screen_w + 1.0 && gy >= -1.0 && gy <= log_screen_h + 1.0;

        let revealed_or_revealing = self.hide_spring.target < 0.5;
        let in_aura = on_primary && revealed_or_revealing && gy >= -1.0 && gy <= 42.0;
        self.pointer_in_aura = in_aura;

        let wants_hidden = self.wants_hidden(cfg, snap);
        let mut edge_triggered = false;

        if wants_hidden && !in_aura && !top_popover_open {
            // Smart top-right browser caption safety zone: when a maximized app's `- [] X` buttons
            // sit at the top-right corner, require a deliberate 260ms rest at y <= 1.5px so quick
            // clicks on Close/Maximize/Minimize NEVER summon MenuBar over those buttons!
            let over_caption_btns =
                self.has_maximized(snap) && gx >= (log_screen_w - 156.0).max(0.0);
            let (edge_margin, req_ms) = if over_caption_btns {
                (1.5f32, 260u64)
            } else {
                (2.5f32, 70u64)
            };
            let at_top_edge = on_primary
                && gy >= -1.0
                && gy <= edge_margin
                && !is_any_mouse_button_down();
            if at_top_edge {
                self.edge_dwell_ms = req_ms;
                let started = *self.edge_dwell_since.get_or_insert_with(Instant::now);
                edge_triggered = started.elapsed().as_millis() >= req_ms as u128;
            } else {
                self.edge_dwell_since = None;
            }
        } else {
            self.edge_dwell_since = None;
        }

        let should_hide = wants_hidden && !in_aura && !top_popover_open && !edge_triggered;
        let target = if should_hide { 1.0 } else { 0.0 };
        if (self.hide_spring.target - target).abs() > 0.01 {
            self.hide_spring.set_target(target);
            if target < 0.5 {
                self.edge_dwell_since = None;
            }
            self.dirty = true;
        }

        let on_bar_y = on_primary && gy >= 0.0 && gy <= 31.0;
        let click_through = if !on_bar_y
            || !self.win.visible
            || self.hide_spring.target > 0.5
            || self.hide_spring.value > 0.15
        {
            true
        } else if !self.is_split {
            false
        } else {
            // In split-wing mode, pass ALL clicks outside the two compact wings directly through to apps/Island!
            let in_wing = self.left_wing_rect.contains(gx, gy)
                || self.right_wing_rect.contains(gx, gy);
            !in_wing
        };
        self.win.set_click_through(click_through);
        // Drive hover from the global cursor sample, not only from WM_MOUSEMOVE. While the
        // bar is click-through that message is never delivered, so a cursor entering the bar
        // used to produce no hover at all until a click/extra movement re-enabled hit testing.
        let next_hover = if click_through {
            None
        } else {
            self.hits.iter().position(|h| h.rect.contains(gx, gy))
        };
        if next_hover != self.hover_idx {
            self.hover_idx = next_hover;
            self.dirty = true;
        }
    }

    pub fn tick(
        &mut self,
        dt: f32,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        top_popover_open: bool,
    ) -> bool {
        if self.last_popover_open != top_popover_open {
            self.last_popover_open = top_popover_open;
            self.sync_hide_target(cfg, snap, top_popover_open);
        }

        if let Some(started) = self.edge_dwell_since {
            if self.hide_spring.target > 0.5
                && started.elapsed().as_millis() >= self.edge_dwell_ms as u128
            {
                self.edge_dwell_since = None;
                self.hide_spring.set_target(0.0);
                if !self.win.has_live_surface() {
                    self.dirty = true;
                }
            }
        }

        let animating = self.hide_spring.step(dt);
        if animating {
            // Pure hardware DirectComposition vertical translation (0.00ms D2D redraw during 180Hz slide!)
            let slide_y = -36.0 * self.hide_spring.value;
            if !self.win.set_visual_offset(0.0, slide_y) {
                self.dirty = true;
            }
        }
        animating
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        if let Some(started) = self.edge_dwell_since {
            if self.hide_spring.target > 0.5 {
                let rem = std::time::Duration::from_millis(self.edge_dwell_ms)
                    .saturating_sub(started.elapsed());
                return Some(rem.as_millis().clamp(10, self.edge_dwell_ms as u128) as u32);
            }
        }
        None
    }

    pub fn is_over_wing(&self, cursor_x: f32, cursor_y: f32) -> bool {
        if self.is_hidden_or_hiding() {
            return false;
        }
        if !self.is_split {
            return cursor_y <= 32.0;
        }
        self.left_wing_rect.contains(cursor_x, cursor_y)
            || self.right_wing_rect.contains(cursor_x, cursor_y)
    }

    pub fn handle_events(&mut self, actions: &mut Vec<AppAction>) {
        let start = actions.len();
        for ev in self.win.drain_events() {
            match ev {
                WindowEvent::PointerMove { x, y } => {
                    let next = self.hits.iter().position(|h| h.rect.contains(x, y));
                    if next != self.hover_idx {
                        self.hover_idx = next;
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerLeave => {
                    if self.hover_idx.is_some() {
                        self.hover_idx = None;
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some(hit) = self.hits.iter().find(|h| h.rect.contains(x, y)) {
                        actions.push(hit.action.clone());
                    } else {
                        actions.push(AppAction::ClosePopovers);
                    }
                }
                WindowEvent::DoubleClick { x, y } => {
                    if let Some(hit) = self.hits.iter().find(|h| h.rect.contains(x, y)) {
                        if let AppAction::TrayClick { item, right_click: false } = &hit.action {
                            actions.push(AppAction::TrayDoubleClick { item: item.clone() });
                        }
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Right,
                    ..
                } => {
                    self.tray_right_down = self.right_hits.iter().find_map(|hit| match &hit.action {
                        AppAction::TrayClick { item, right_click: true } if hit.rect.contains(x, y) => Some(item.id.clone()),
                        _ => None,
                    });
                    if self.tray_right_down.is_none() {
                        actions.push(AppAction::OpenSettings(3));
                    }
                }
                WindowEvent::PointerUp { x, y, button: MouseButton::Right } => {
                    if let Some(id) = self.tray_right_down.take() {
                        if let Some(hit) = self.right_hits.iter().find(|hit| {
                            hit.rect.contains(x, y) && matches!(&hit.action,
                                AppAction::TrayClick { item, right_click: true } if item.id == id)
                        }) {
                            actions.push(hit.action.clone());
                        }
                    }
                }
                WindowEvent::TrayClick { right } => {
                    if right {
                        actions.push(AppAction::TogglePowerMenu { centered: false });
                    } else {
                        actions.push(AppAction::OpenSettings(0));
                    }
                }
                WindowEvent::SettingChanged => {
                    actions.push(AppAction::OsSettingChanged);
                }
                WindowEvent::DisplayChanged => {
                    actions.push(AppAction::DisplayMetricsChanged);
                }
                WindowEvent::TaskbarCreated => {
                    actions.push(AppAction::ExplorerRestarted);
                }
                WindowEvent::SessionLocked(locked) => {
                    actions.push(AppAction::SessionLocked(locked));
                }
                WindowEvent::PowerResume => {
                    actions.push(AppAction::PowerResume);
                }
                WindowEvent::PowerStatusChanged => {
                    actions.push(AppAction::PowerStatusChanged);
                }
                WindowEvent::DevicesChanged => {
                    actions.push(AppAction::DevicesChanged);
                }
                WindowEvent::EndSession => {
                    actions.push(AppAction::EndSession);
                }
                _ => {}
            }
        }
        if let Some(monitor) = self.monitor {
            for action in &mut actions[start..] {
                if matches!(action, AppAction::ToggleTrayPopover(_) | AppAction::ToggleCalendar(_)
                    | AppAction::ToggleNotifications(_) | AppAction::ToggleControlCenter(_)
                    | AppAction::ToggleBatteryPopover(_) | AppAction::ToggleAiQuotaPopover(_)
                    | AppAction::ToggleAppMenu(_) | AppAction::TogglePowerMenu { .. }
                    | AppAction::ToggleStageWall)
                {
                    let inner = std::mem::replace(action, AppAction::ClosePopovers);
                    *action = AppAction::DockOnMonitor { monitor, bottom_inset: 0, action: Box::new(inner) };
                }
            }
        }
    }

    /// Emits `TrayHover` actions when the pointer enters or leaves a pinned tray icon.
    /// Called once per frame after `update_global_cursor` and `handle_events`, because the
    /// highlight can also be cleared without a pointer event (click-through toggling,
    /// auto-hide, window hidden).
    pub fn sync_tray_hover(&mut self, actions: &mut Vec<AppAction>) {
        let desired: Option<TrayAppItem> = self
            .hover_idx
            .and_then(|idx| self.hits.get(idx))
            .and_then(|hit| match &hit.action {
                AppAction::TrayClick { item, right_click: false }
                    if !item.is_system && item.hwnd != 0 && item.callback_msg != 0 =>
                {
                    Some(item.clone())
                }
                _ => None,
            });
        let same = match (&self.hover_tray_item, &desired) {
            (Some(old), Some(new)) => {
                old.id == new.id
                    && old.hwnd == new.hwnd
                    && old.uid == new.uid
                    && old.callback_msg == new.callback_msg
            }
            (None, None) => true,
            _ => false,
        };
        if same {
            let Some(active) = &self.hover_tray_item else { return; };
            // Version 4 icons use NIN_POPUPOPEN once; legacy icons rely on a continuous
            // WM_MOUSEMOVE stream while hovered (QQ ignores a single synthetic move after
            // its first popup). Keep pulsing at about 30 Hz until the pointer leaves.
            if active.u_version == 4 {
                return;
            }
            if let Some(last) = self.hover_tray_pulse_at {
                if last.elapsed() < Duration::from_millis(33) {
                    return;
                }
            }
            if let Some(item) = desired {
                actions.push(AppAction::TrayHoverPulse { item });
                self.hover_tray_pulse_at = Some(Instant::now());
            }
            return;
        }
        self.hover_tray_pulse_at = None;
        if let Some(old) = self.hover_tray_item.take() {
            actions.push(AppAction::TrayHover { item: old, entered: false });
        }
        if let Some(new) = desired {
            actions.push(AppAction::TrayHover { item: new.clone(), entered: true });
            self.hover_tray_item = Some(new);
            self.hover_tray_pulse_at = Some(Instant::now());
        }
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
    ) {
        if !self.available(cfg, snap) {
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }
        self.win.show();

        // Fully auto-hidden: translate visual off-screen via hardware DComp (0ms redraw, zero RawInput/Tray disruption!)
        if self.hide_spring.value >= 0.99 && self.hide_spring.target > 0.5 {
            self.win.set_click_through(true);
            self.hits.clear();
            self.right_hits.clear();
            if !self.win.set_visual_offset(0.0, -40.0) {
                let _ = self.win.render(gpu, |_| {});
                let _ = self.win.set_visual_offset(0.0, -40.0);
            }
            self.dirty = false;
            return;
        }

        let slide_y = -36.0 * self.hide_spring.value;
        let w = self.win.width as f32;
        let secondary = self.monitor.map(|_| &cfg.menubar.secondary);
        let anchor_origin = self.win.x as f32 / self.win.dpi_scale.max(0.5);
        let lane = if secondary.is_none() && is_island_visible(&cfg.island) && cfg.island.placement != "below" {
            centered_island_lane(w)
        } else {
            0.0
        };
        let split = lane > 0.0;
        let adaptive = self.has_maximized(snap) && cfg.menubar.adaptive_backdrop;
        self.is_split = split;

        let wing_padding = 8.0;
        let left_limit = if split { (w - lane) * 0.5 - 2.0 * wing_padding } else { w * 0.37 };
        let bar_h = 28.0;
        let top_y = if split || adaptive { 2.0 } else { 0.0 };
        let _ = self.win.set_visual_offset(0.0, slide_y);
        let mut hits = Vec::with_capacity(24);
        let mut right_hits = Vec::with_capacity(12);

        let now = Local::now();
        let clock_str = if secondary.map_or(cfg.menubar.show_date, |bar| bar.show_date) {
            let wd = match now.format("%u").to_string().as_str() {
                "1" => "周一",
                "2" => "周二",
                "3" => "周三",
                "4" => "周四",
                "5" => "周五",
                "6" => "周六",
                _ => "周日",
            };
            let fmt = if cfg.menubar.show_seconds {
                "%m月%d日 %H:%M:%S"
            } else {
                "%m月%d日 %H:%M"
            };
            if cfg.menubar.show_week {
                format!("{} {wd}", now.format(fmt))
            } else {
                now.format(fmt).to_string()
            }
        } else {
            now.format(if cfg.menubar.show_seconds {
                "%H:%M:%S"
            } else {
                "%H:%M"
            })
            .to_string()
        };

        let left_btns = [
            ("启动台", true, AppAction::ToggleLaunchpad),
            ("台前", cfg.stage_wall.show_in_menu_bar, AppAction::ToggleStageWall),
            ("设置", true, AppAction::OpenSettings(0)),
        ];
        let left_link_count = left_btns.iter().filter(|(_, show, _)| *show).count();
        let left_links_fit = (((left_limit - 96.0) / 48.0).floor().max(0.0) as usize).min(left_link_count);
        let app_w = (cjk_text_width(&snap.active_app_name, 7.4, 11.2) + 16.0)
            .clamp(44.0, (left_limit - 48.0 - 48.0 * left_links_fit as f32).clamp(44.0, 155.0));
        let left_w = 48.0 + app_w + 48.0 * left_links_fit as f32;
        let left_wing = RectF::new(wing_padding, top_y, left_w, bar_h);
        let right_limit = if split {
            (w - lane) * 0.5 - 2.0 * wing_padding
        } else {
            w - left_wing.right() - 3.0 * wing_padding
        };
        let compact = right_limit < 560.0;

        // Collect live pinned tray items in user's pinned order (for Issue #12 right-side MenuBar pinning!)
        let mut pinned_tray_live: Vec<TrayAppItem> = Vec::new();
        if !cfg.tray.pinned_apps.is_empty() && !snap.tray_items.is_empty() {
            for pk in &cfg.tray.pinned_apps {
                if let Some(it) = snap
                    .tray_items
                    .iter()
                    .find(|t| t.pin_key().eq_ignore_ascii_case(pk))
                {
                    if !pinned_tray_live.iter().any(|x| x.id == it.id) {
                        pinned_tray_live.push(it.clone());
                    }
                }
            }
        }
        enum RightGlyph {
            Tray,
            Notifications(usize),
            ControlCenter,
        }

        enum RightBlock {
            Text {
                w: f32,
                label: String,
                color: Color,
                emphasize: bool,
                action: AppAction,
            },
            Glyph {
                w: f32,
                glyph: RightGlyph,
                action: AppAction,
            },
            PinnedTray {
                w: f32,
                item: TrayAppItem,
            },
            Divider {
                w: f32,
            },
        }
        impl RightBlock {
            fn width(&self) -> f32 {
                match self {
                    Self::Text { w, .. }
                    | Self::Glyph { w, .. }
                    | Self::PinnedTray { w, .. }
                    | Self::Divider { w } => *w,
                }
            }
        }
        const RIGHT_GAP: f32 = 3.0;
        const RIGHT_PADDING: f32 = 8.0;
        let row_width = |items: &[RightBlock]| -> f32 {
            items.iter().map(|b| b.width() + RIGHT_GAP).sum::<f32>()
        };

        let mut right_blocks: Vec<RightBlock> = Vec::with_capacity(12);
        if cfg.ai_quota.enabled && secondary.map_or(cfg.ai_quota.show_in_menu_bar, |bar| bar.show_ai) {
            let mut label = if snap.ai_quota.compact_text.is_empty() {
                "AI 额度".to_string()
            } else {
                snap.ai_quota.compact_text.clone()
            };
            if right_limit < 300.0 {
                label = "AI".into();
            }
            let low = snap.ai_quota.primary_is_low;
            right_blocks.push(RightBlock::Text {
                w: (cjk_text_width(&label, 6.7, 10.8) + 10.0).clamp(34.0, 145.0),
                label,
                color: if low { theme.danger } else { theme.text },
                emphasize: low,
                action: AppAction::ToggleAiQuotaPopover(0.0),
            });
        }
        if cfg.stage_wall.show_proxy_in_menu_bar && snap.proxy.active {
            let label = snap.proxy.delay_ms.map_or_else(|| snap.proxy.mode_label.clone(), |ms| format!("{ms} ms"));
            right_blocks.push(RightBlock::Text {
                w: (cjk_text_width(&label, 6.1, 10.8) + 10.0).clamp(34.0, 64.0),
                label,
                color: theme.text_muted,
                emphasize: false,
                action: AppAction::ToggleStageWall,
            });
        }
        let show_net_speed = secondary.map_or(cfg.menubar.show_net_speed, |bar| bar.show_net_speed);
        let show_stats = secondary.map_or(cfg.menubar.show_stats, |bar| bar.show_stats);
        if show_net_speed || show_stats {
            let speed = show_net_speed
                .then(|| format!("↓ {}", format_net_speed_short(snap.stats.net_rx_bps)));
            let usage = show_stats.then(|| {
                if compact {
                    format!("CPU {}% · RAM {}%", snap.stats.cpu_pct, snap.stats.ram_pct)
                } else {
                    format!("CPU {}% · 内存 {}%", snap.stats.cpu_pct, snap.stats.ram_pct)
                }
            });
            let label = match (speed, usage) {
                (Some(speed), Some(usage)) => format!("{speed}  ·  {usage}"),
                (Some(label), None) | (None, Some(label)) => label,
                (None, None) => unreachable!(),
            };
            right_blocks.push(RightBlock::Text {
                w: (cjk_text_width(&label, 6.2, 10.8) + 12.0).clamp(48.0, 235.0),
                label,
                color: theme.text_muted,
                emphasize: false,
                action: AppAction::OpenSettings(8),
            });
        }
        if secondary.map_or(cfg.menubar.show_battery, |bar| bar.show_battery) {
            let conn_periph = if cfg.menubar.show_peripheral_battery {
                snap.peripherals.iter().find(|p| p.connected)
            } else {
                None
            };
            let any_periph = cfg.menubar.show_peripheral_battery && !snap.peripherals.is_empty();
            if snap.stats.has_battery {
                let icon = if snap.stats.battery_charging { "⚡" } else { "" };
                let (txt, w_bat, accent) = if let Some(p) = conn_periph.filter(|_| !compact) {
                    let s = format!("{icon}{}% · 外{}%", snap.stats.battery_pct, p.percent);
                    let w_s = (cjk_text_width(&s, 6.6, 11.2) + 12.0).clamp(70.0, 126.0);
                    let col = if (snap.stats.battery_pct <= 20 && !snap.stats.battery_charging)
                        || p.percent <= 15
                    {
                        Some(theme.danger)
                    } else if p.percent <= 25 {
                        Some(theme.warn)
                    } else {
                        None
                    };
                    (s, w_s, col)
                } else {
                    let s = format!("{icon}{}%", snap.stats.battery_pct);
                    let col = if snap.stats.battery_pct <= 20 && !snap.stats.battery_charging {
                        Some(theme.danger)
                    } else {
                        None
                    };
                    (s, 50.0, col)
                };
                right_blocks.push(RightBlock::Text {
                    w: w_bat,
                    label: txt,
                    color: accent.unwrap_or(theme.text),
                    emphasize: accent.is_some(),
                    action: AppAction::ToggleBatteryPopover(0.0),
                });
            } else if let Some(p) = conn_periph {
                let kind_lbl = match p.kind {
                    PeripheralKind::Mouse => "鼠标",
                    PeripheralKind::Keyboard => "键盘",
                    PeripheralKind::Headphones => "耳机",
                    PeripheralKind::Speaker => "音箱",
                    PeripheralKind::Gamepad => "手柄",
                    PeripheralKind::Stylus => "触控笔",
                    _ => "外设",
                };
                let s = format!("{kind_lbl} {}%", p.percent);
                let w_s = (cjk_text_width(&s, 7.2, 11.2) + 16.0).clamp(62.0, 96.0);
                let col = if p.percent <= 15 {
                    Some(theme.danger)
                } else if p.percent <= 25 {
                    Some(theme.warn)
                } else {
                    None
                };
                right_blocks.push(RightBlock::Text {
                    w: w_s,
                    label: s,
                    color: col.unwrap_or(theme.text),
                    emphasize: col.is_some(),
                    action: AppAction::ToggleBatteryPopover(0.0),
                });
            } else if any_periph {
                right_blocks.push(RightBlock::Text {
                    w: 44.0,
                    label: "外设".into(),
                    color: theme.text_muted,
                    emphasize: false,
                    action: AppAction::ToggleBatteryPopover(0.0),
                });
            }
        }

        let clock_label = if right_limit >= 430.0 {
            clock_str
        } else if cfg.menubar.show_seconds && right_limit >= 220.0 {
            now.format("%H:%M:%S").to_string()
        } else {
            now.format("%H:%M").to_string()
        };
        let unread = if right_limit >= 200.0 { snap.notifications.len().min(99) } else { 0 };
        let tray = RightBlock::Glyph {
            w: 26.0,
            glyph: RightGlyph::Tray,
            action: AppAction::ToggleTrayPopover(0.0),
        };
        let tail = [
            RightBlock::Glyph {
                w: if unread == 0 { 26.0 } else { 40.0 },
                glyph: RightGlyph::Notifications(unread),
                action: AppAction::ToggleNotifications(0.0),
            },
            RightBlock::Glyph {
                w: 30.0,
                glyph: RightGlyph::ControlCenter,
                action: AppAction::ToggleControlCenter(0.0),
            },
            RightBlock::Text {
                w: (cjk_text_width(&clock_label, 6.7, 11.2) + 10.0).clamp(48.0, 172.0),
                label: clock_label,
                color: theme.text,
                emphasize: false,
                action: AppAction::ToggleCalendar(0.0),
            },
        ];
        let controls_width = tray.width() + RIGHT_GAP + row_width(&tail);
        let items_limit = (right_limit - 2.0 * RIGHT_PADDING + RIGHT_GAP).max(controls_width);
        // Reserve space for explicitly pinned apps before optional statistics.
        const PIN_WIDTH: f32 = 22.0;
        let pin_step = PIN_WIDTH + RIGHT_GAP;
        let pin_slots = ((items_limit - controls_width) / pin_step).floor().max(0.0) as usize;
        let pinned_count = pinned_tray_live.len().min(pin_slots);
        let fixed_width = controls_width + pinned_count as f32 * pin_step;
        for optional in [
            AppAction::ToggleStageWall,
            AppAction::OpenSettings(8),
            AppAction::ToggleBatteryPopover(0.0),
            AppAction::ToggleAiQuotaPopover(0.0),
        ] {
            if row_width(&right_blocks) + fixed_width <= items_limit {
                break;
            }
            if let Some(i) = right_blocks.iter().position(|block| {
                matches!(block, RightBlock::Text { action, .. }
                    if std::mem::discriminant(action) == std::mem::discriminant(&optional))
            }) {
                right_blocks.remove(i);
            }
        }
        if !right_blocks.is_empty() && row_width(&right_blocks) + fixed_width + 9.0 <= items_limit {
            right_blocks.push(RightBlock::Divider { w: 6.0 });
        }
        right_blocks.push(tray);
        right_blocks.extend(pinned_tray_live.into_iter().take(pinned_count).map(|item| {
            RightBlock::PinnedTray { w: PIN_WIDTH, item }
        }));
        right_blocks.extend(tail);

        let right_width = row_width(&right_blocks) + 2.0 * RIGHT_PADDING - RIGHT_GAP;
        let right_wing = RectF::new(w - right_width - wing_padding, top_y, right_width, bar_h);
        self.left_wing_rect = left_wing;
        self.right_wing_rect = right_wing;

        let hover_idx = self.hover_idx;

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            if split {
                for wing in [left_wing, right_wing] {
                    if adaptive {
                        let opacity = (theme.glass_bg_strong.a + 0.08).min(1.0);
                        c.fill_rounded_rect(wing, 10.0, theme.glass_bg_strong.with_alpha(opacity));
                        c.stroke_rounded_rect(wing.inset(0.5, 0.5), 9.5, theme.glass_divider, 0.8);
                    } else {
                        c.draw_liquid_glass(wing, 13.0, theme, false);
                    }
                }
            } else {
                c.draw_glass_strip(RectF::new(0.0, 0.0, w, 32.0), theme);
                c.draw_line(0.0, 31.5, w, 31.5, theme.glass_divider, 0.8);
            }

            // ---- Left Wing Items ----
            let mut lx = left_wing.x + 8.0;
            let iy = top_y + 3.0;
            let ih = bar_h - 6.0;

            // Logo -> Power Menu
            let logo_r = RectF::new(lx, iy, 28.0, ih);
            if hover_idx == Some(hits.len()) {
                c.fill_rounded_rect(logo_r, 8.0, theme.glass_hover);
            }
            if cfg.menubar.logo_style == "win11" {
                c.draw_win11_logo(logo_r.cx(), logo_r.cy(), 13.0, theme.text);
            } else {
                c.draw_macdesk_logo(logo_r.cx(), logo_r.cy(), 15.0, theme.text);
            }
            hits.push(HitZone {
                rect: logo_r,
                action: AppAction::TogglePowerMenu { centered: false },
            });
            lx += 30.0;

            // Active app name opens that application's real actions.
            let app_r = RectF::new(lx, iy, app_w, ih);
            if hover_idx == Some(hits.len()) {
                c.fill_rounded_rect(app_r, 8.0, theme.glass_hover);
            }
            c.draw_text(
                &snap.active_app_name,
                app_r,
                12.5,
                TextWeight::Bold,
                theme.text,
                TextAlign::Center,
            );
            hits.push(HitZone {
                rect: app_r,
                action: AppAction::ToggleAppMenu(app_r.cx() + anchor_origin),
            });
            lx += app_w + 2.0;

            for (label, _, action) in left_btns.into_iter().filter(|(_, show, _)| *show).take(left_links_fit) {
                let r = RectF::new(lx, iy, 46.0, ih);
                if hover_idx == Some(hits.len()) {
                    c.fill_rounded_rect(r, 8.0, theme.glass_hover);
                }
                c.draw_text(label, r, 12.0, TextWeight::Medium, theme.text_muted, TextAlign::Center);
                hits.push(HitZone { rect: r, action });
                lx += 48.0;
            }

            // ---- Right Wing Items ----
            let mut rx = right_wing.x + RIGHT_PADDING;
            for block in right_blocks {
                let bw = block.width();
                let r = RectF::new(rx, iy, bw, ih);
                let anchor = r.cx() + anchor_origin;
                match block {
                    RightBlock::Divider { .. } => {
                        c.draw_line(
                            r.cx(),
                            iy + 4.0,
                            r.cx(),
                            iy + ih - 4.0,
                            theme.glass_divider.with_alpha(0.65),
                            0.9,
                        );
                    }
                    RightBlock::Glyph { glyph, mut action, .. } => {
                        match &mut action {
                            AppAction::ToggleControlCenter(ax)
                            | AppAction::ToggleNotifications(ax)
                            | AppAction::ToggleTrayPopover(ax) => *ax = anchor,
                            _ => unreachable!(),
                        }
                        if hover_idx == Some(hits.len()) {
                            c.fill_rounded_rect(r, 7.0, theme.glass_hover);
                        }
                        let color = theme.text;
                        let x = r.cx();
                        let y = r.cy();
                        match glyph {
                            RightGlyph::Tray => {
                                c.draw_line(x - 4.2, y + 0.8, x, y - 3.4, color, 1.4);
                                c.draw_line(x, y - 3.4, x + 4.2, y + 0.8, color, 1.4);
                                c.draw_line(x - 5.0, y + 4.3, x + 5.0, y + 4.3, color, 1.2);
                            }
                            RightGlyph::Notifications(count) => {
                                let bell_x = if count == 0 { x } else { r.x + 10.0 };
                                let outline = [
                                    (-5.6, 3.0), (-4.2, 0.8), (-4.2, -1.8), (-3.4, -4.0),
                                    (-1.7, -5.4), (1.7, -5.4), (3.4, -4.0), (4.2, -1.8),
                                    (4.2, 0.8), (5.6, 3.0), (-5.6, 3.0),
                                ];
                                for segment in outline.windows(2) {
                                    let [(x0, y0), (x1, y1)] = [segment[0], segment[1]];
                                    c.draw_line(bell_x + x0, y + y0, bell_x + x1, y + y1, color, 1.15);
                                }
                                c.fill_circle(bell_x, y + 5.0, 1.0, color);
                                if count != 0 {
                                    c.draw_text(&count.to_string(), RectF::new(r.x + 18.0, iy, 19.0, ih),
                                        10.2, TextWeight::Medium, theme.text_muted, TextAlign::Center);
                                }
                            }
                            RightGlyph::ControlCenter => c.draw_control_center_glyph(x, y, color),
                        }
                        hits.push(HitZone { rect: r, action });
                    }
                    RightBlock::PinnedTray { item, .. } => {
                        if hover_idx == Some(hits.len()) {
                            c.fill_rounded_rect(r, 7.0, theme.glass_hover);
                        }
                        let icon_r = RectF::new(r.cx() - 8.5, r.cy() - 8.5, 17.0, 17.0);
                        let bmp_opt = gpu.get_cached_bitmap(&item.icon_key).or_else(|| {
                            if !item.exe_path.is_empty() {
                                gpu.get_cached_bitmap(&item.exe_path)
                            } else {
                                None
                            }
                        });
                        if let Some(bmp) = bmp_opt {
                            c.draw_bitmap(&bmp, icon_r, 1.0);
                        } else {
                            c.fill_rounded_rect(
                                icon_r,
                                4.5,
                                theme.accent.with_alpha(if theme.dark { 0.34 } else { 0.20 }),
                            );
                            let ch = item
                                .title
                                .chars()
                                .next()
                                .unwrap_or('A')
                                .to_uppercase()
                                .to_string();
                            c.draw_text(
                                &ch,
                                icon_r,
                                10.0,
                                TextWeight::Bold,
                                theme.text,
                                TextAlign::Center,
                            );
                        }
                        hits.push(HitZone {
                            rect: r,
                            action: AppAction::TrayClick {
                                item: item.clone(),
                                right_click: false,
                            },
                        });
                        right_hits.push(HitZone {
                            rect: r,
                            action: AppAction::TrayClick {
                                item,
                                right_click: true,
                            },
                        });
                    }
                    RightBlock::Text {
                        label,
                        color,
                        emphasize,
                        mut action,
                        ..
                    } => {
                        match &mut action {
                            AppAction::ToggleControlCenter(ax)
                            | AppAction::ToggleCalendar(ax)
                            | AppAction::ToggleNotifications(ax)
                            | AppAction::ToggleTrayPopover(ax)
                            | AppAction::ToggleBatteryPopover(ax)
                            | AppAction::ToggleAiQuotaPopover(ax) => *ax = anchor,
                            _ => {}
                        }
                        if hover_idx == Some(hits.len()) {
                            c.fill_rounded_rect(r, 8.0, theme.glass_hover);
                        }
                        c.draw_text(
                            &label,
                            r,
                            11.5,
                            if emphasize { TextWeight::SemiBold } else { TextWeight::Medium },
                            color,
                            TextAlign::Center,
                        );
                        hits.push(HitZone { rect: r, action });
                    }
                }
                rx += bw + RIGHT_GAP;
            }
        });

        self.hits = hits;
        self.right_hits = right_hits;
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macdesk_core::config::{should_reserve_menubar_work_area, MenuBarConfig};

    #[test]
    fn crowded_status_items_stay_outside_the_island_and_keep_controls_clickable() -> anyhow::Result<()> {
        use macdesk_core::state::NotificationItem;
        use macdesk_gfx::device::RendererMode;

        let gpu = GpuDevice::new_with_mode(RendererMode::Warp)?;
        let mut bar = MenuBarView::new(1920, 1080)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.placement = "split".into();
        cfg.menubar.show_seconds = true;
        cfg.menubar.show_net_speed = true;
        cfg.menubar.show_stats = true;
        cfg.stage_wall.show_proxy_in_menu_bar = true;
        let mut snap = AppSnapshot {
            active_app_name: "一个比较长的前台应用名称".into(),
            primary_has_maximized: true,
            ..Default::default()
        };
        snap.ai_quota.compact_text = "Codex 余100%/100%".into();
        snap.stats.has_battery = true;
        snap.stats.battery_pct = 100;
        snap.stats.net_rx_bps = 52_428_800;
        snap.stats.cpu_pct = 100;
        snap.stats.ram_pct = 100;
        snap.proxy.active = true;
        snap.proxy.delay_ms = Some(999);
        snap.notifications.resize(99, NotificationItem::default());
        for i in 0..8 {
            let item = TrayAppItem { id: i.to_string(), ..Default::default() };
            cfg.tray.pinned_apps.push(item.pin_key());
            snap.tray_items.push(item);
        }
        for width in [1920, 1536, 960, 640, 320] {
            bar.win.set_bounds(0, 0, width, 32);
            bar.render(&gpu, &cfg, &snap, &Theme::LIGHT);
            let w = width as f32;
            assert!(bar.right_wing_rect.right() <= w);
            assert!(bar.left_wing_rect.right() < bar.right_wing_rect.x);
            if width == 1920 {
                assert_eq!(
                    bar.right_hits.iter().filter_map(|hit| match &hit.action {
                        AppAction::TrayClick { item, right_click: true } => Some(item.id.as_str()),
                        _ => None,
                    }).collect::<Vec<_>>(),
                    ["0", "1", "2", "3", "4", "5", "6", "7"],
                );
            }
            if width >= 560 {
                let lane = centered_island_lane(w);
                assert!(bar.left_wing_rect.right() <= (w - lane) / 2.0);
                assert!(bar.right_wing_rect.x >= (w + lane) / 2.0);
                assert!(!bar.is_over_wing(w / 2.0, 16.0));
            }
            for action in [
                AppAction::ToggleTrayPopover(0.0),
                AppAction::ToggleNotifications(0.0),
                AppAction::ToggleControlCenter(0.0),
                AppAction::ToggleCalendar(0.0),
            ] {
                let hit = bar.hits.iter().find(|h| {
                    std::mem::discriminant(&h.action) == std::mem::discriminant(&action)
                }).unwrap();
                assert!(bar.right_wing_rect.contains(hit.rect.cx(), hit.rect.cy()));
                assert!(bar.is_over_wing(hit.rect.cx(), hit.rect.cy()));
            }
        }
        Ok(())
    }

    #[test]
    fn menubar_hide_modes_and_work_area_reservation() {
        let mut cfg = MenuBarConfig::default();
        assert_eq!(cfg.hide_mode, "never");
        assert!(should_reserve_menubar_work_area(&cfg));
        assert!(!should_hide_menubar(&cfg.hide_mode, false));
        assert!(!should_hide_menubar(&cfg.hide_mode, true));

        // Smart dodge: visible on desktop, auto-hides for maximized windows & reclaims 32px work area
        cfg.hide_mode = "dodge".into();
        assert!(!should_reserve_menubar_work_area(&cfg));
        assert!(!should_hide_menubar(&cfg.hide_mode, false));
        assert!(should_hide_menubar(&cfg.hide_mode, true));

        // Always auto-hide: hides everywhere, reclaims 32px work area, reveals on top-edge hover
        cfg.hide_mode = "always".into();
        assert!(!should_reserve_menubar_work_area(&cfg));
        assert!(should_hide_menubar(&cfg.hide_mode, false));
        assert!(should_hide_menubar(&cfg.hide_mode, true));
    }
}
