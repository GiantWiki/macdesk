use crate::actions::AppAction;
use crate::views::widgets::{accent_color_opt, battery_level_color, draw_peripheral_glyph};
use chrono::{Datelike, Local, NaiveDate};
use macdesk_core::config::MacDeskConfig;
use macdesk_core::dock_metrics::ScreenRect;
use macdesk_core::lunar::solar_to_lunar;
use macdesk_core::state::{AppSnapshot, DockAppEntry, DockEntryKind, WindowInfo};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_gfx::widgets_ui::{
    capsule_slider_value_from_x, draw_mac_capsule_slider, draw_pill_button, draw_power_glyph,
    draw_tile_toggle, PowerGlyph, SliderGlyph, TileGlyph,
};
use macdesk_win32::dwm_thumb::DwmThumbManager;
use macdesk_win32::windows::{focus_window, get_current_username};
use std::path::Path;
use std::time::{Duration, Instant};

/// Chromium-based browsers keep a last composited surface that DWM can thumbnail even after
/// the window is minimized, so a minimized Chrome/Edge window with no captured frame can still
/// show its real content instead of a titlebar-only PrintWindow stub.
fn supports_minimized_dwm_thumbnail(window: &WindowInfo) -> bool {
    let exe = window.exe_path.trim().to_ascii_lowercase();
    [
        "chrome.exe",
        "msedge.exe",
        "brave.exe",
        "opera.exe",
        "vivaldi.exe",
        "chromium.exe",
    ]
    .iter()
    .any(|name| exe.ends_with(name))
}

#[derive(Debug, Clone)]
pub enum ActivePopover {
    None,
    ControlCenter { anchor_x: f32 },
    Calendar { anchor_x: f32 },
    Notifications { anchor_x: f32 },
    Tray { anchor_x: f32 },
    Battery { anchor_x: f32 },
    AiQuota { anchor_x: f32 },
    Downloads { anchor_x: f32 },
    FolderBox {
        title: String,
        path: String,
        anchor_x: f32,
        items: Vec<(String, bool)>,
    },
    PowerMenu { centered: bool },
    AppMenu { anchor_x: f32, entry: DockAppEntry },
    DockContextMenu {
        anchor_x: f32,
        entry: Option<DockAppEntry>,
    },
    WidgetContextMenu {
        widget_id: String,
        anchor_x_phys: i32,
        anchor_y_phys: i32,
        work: ScreenRect,
    },
    DockPreview {
        source_uid: String,
        anchor_x: f32,
        app_name: String,
        hwnds: Vec<(isize, String, bool)>,
    },
    Onboarding,
}

impl ActivePopover {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

enum DragSlider {
    MasterVol,
    Brightness,
    AppVol(String),
}

struct Hit {
    rect: RectF,
    action: AppAction,
}

enum CtxRow {
    Header(String),
    Divider,
    Item {
        label: String,
        danger: bool,
        active_dot: bool,
        action: AppAction,
    },
}

/// Shared lazy-allocated DirectComposition popover host:
/// Only ONE popover is visible at a time -> hides & releases SwapChain immediately when dismissed ->
/// ZERO idle VRAM/RAM overhead across all 9 popovers!
pub struct PopoverHost {
    dock_monitor: Option<(ScreenRect, i32)>,
    // Declare `dwm_thumbs` BEFORE `win` so Rust drops thumbnails BEFORE destroying the destination HWND!
    dwm_thumbs: DwmThumbManager,
    pub win: ComposedWindow,
    pub active: ActivePopover,
    pub opened_at: Option<Instant>,
    needs_focus: bool,
    screen_w: i32,
    screen_h: i32,
    taskbar_lift_px: i32,
    hits: Vec<Hit>,
    right_hits: Vec<Hit>,
    tray_right_down: Option<String>,
    tray_context_started: Option<Instant>,
    power_confirm_hits: Vec<(RectF, &'static str)>,
    confirm_power: Option<&'static str>,
    vol_slider: Option<RectF>,
    bri_slider: Option<RectF>,
    app_sliders: Vec<(RectF, String)>,
    dragging: Option<DragSlider>,
    last_drag_val: Option<u8>,
    hover_pos: Option<(f32, f32)>,
    last_hover_sig: Option<(u8, usize)>,
    cal_month_offset: i32,
    tray_scroll: f32,
    tray_max_scroll: f32,
    notif_scroll: f32,
    notif_max_scroll: f32,
    dock_preview_hide_at: Option<Instant>,
    username: String,
    pub dirty: bool,
}

impl PopoverHost {
    pub fn new(screen_w: i32, screen_h: i32) -> anyhow::Result<Self> {
        let win = ComposedWindow::new(
            "MacDesk Popover",
            WindowSpec {
                x: 0,
                y: 40,
                width: 340,
                height: 400,
                topmost: true,
                no_activate: false,
                accept_drops: false,
                desktop_layer: false,
            },
        )?;
        Ok(Self {
            dock_monitor: None,
            win,
            active: ActivePopover::None,
            opened_at: None,
            needs_focus: false,
            screen_w,
            screen_h,
            taskbar_lift_px: 0,
            hits: Vec::new(),
            right_hits: Vec::new(),
            tray_right_down: None,
            tray_context_started: None,
            power_confirm_hits: Vec::new(),
            confirm_power: None,
            vol_slider: None,
            bri_slider: None,
            app_sliders: Vec::new(),
            dragging: None,
            last_drag_val: None,
            hover_pos: None,
            last_hover_sig: None,
            cal_month_offset: 0,
            tray_scroll: 0.0,
            tray_max_scroll: 0.0,
            notif_scroll: 0.0,
            notif_max_scroll: 0.0,
            dock_preview_hide_at: None,
            dwm_thumbs: DwmThumbManager::default(),
            username: get_current_username(),
            dirty: false,
        })
    }

    pub fn set_taskbar_lift_px(&mut self, lift_px: i32) {
        let lift_px = lift_px.max(0);
        if self.taskbar_lift_px != lift_px {
            self.taskbar_lift_px = lift_px;
            if !self.active.is_none() {
                self.dirty = true;
            }
        }
    }

    pub fn toggle(&mut self, next: ActivePopover) {
        self.toggle_on_dock_monitor(next, None);
    }

    pub fn dock_monitor(&self) -> Option<ScreenRect> {
        self.dock_monitor.map(|(rect, _)| rect)
    }

    /// Dock preview decks and Dock right-click menus activate windows too, so the window they pick
    /// must follow the Dock's display — not only the Dock icons themselves carry that context.
    pub fn dock_window_menu_target(&self) -> Option<(ScreenRect, i32)> {
        match self.active {
            ActivePopover::DockPreview { .. } | ActivePopover::DockContextMenu { .. } => {
                self.dock_monitor
            }
            _ => None,
        }
    }

    pub fn toggle_on_dock_monitor(&mut self, next: ActivePopover, monitor: Option<(ScreenRect, i32)>) {
        let same_kind = match (&self.active, &next) {
            (
                ActivePopover::FolderBox { path: p1, .. },
                ActivePopover::FolderBox { path: p2, .. },
            ) => p1.eq_ignore_ascii_case(p2),
            _ => std::mem::discriminant(&self.active) == std::mem::discriminant(&next),
        };
        if same_kind && self.dock_monitor == monitor
            && !matches!(
                next,
                ActivePopover::DockPreview { .. }
                    | ActivePopover::DockContextMenu { .. }
                    | ActivePopover::WidgetContextMenu { .. }
            )
        {
            self.close();
            return;
        }
        if !matches!(next, ActivePopover::DockPreview { .. }) {
            self.dwm_thumbs.clear();
            self.needs_focus = true;
        } else {
            self.needs_focus = false;
        }
        self.tray_right_down = None;
        self.tray_context_started = None;
        self.cal_month_offset = 0;
        self.tray_scroll = 0.0;
        self.notif_scroll = 0.0;
        self.confirm_power = None;
        if self.dragging.is_some() {
            self.win.release_capture();
        }
        self.dragging = None;
        self.last_drag_val = None;
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.dock_preview_hide_at = None;
        self.opened_at = Some(Instant::now());
        if self.dock_monitor != monitor {
            let (x, y) = monitor.map_or((0, 0), |(rect, _)| {
                let size = self.win.screen_rect();
                (
                    rect.left + (rect.width() - (size.right - size.left)).max(0) / 2,
                    rect.top + (rect.height() - (size.bottom - size.top)).max(0) / 2,
                )
            });
            self.win.set_bounds(x, y, self.win.width, self.win.height);
            self.win.refresh_dpi_scale();
        } else if matches!(next, ActivePopover::WidgetContextMenu { .. }) {
            self.win.refresh_dpi_scale();
        }
        self.dock_monitor = monitor;
        self.active = next;
        self.dirty = true;
    }

    pub fn close(&mut self) {
        self.dwm_thumbs.clear();
        self.active = ActivePopover::None;
        self.tray_right_down = None;
        self.tray_context_started = None;
        self.opened_at = None;
        self.needs_focus = false;
        self.confirm_power = None;
        if self.dragging.is_some() {
            self.win.release_capture();
        }
        self.dragging = None;
        self.last_drag_val = None;
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.dock_preview_hide_at = None;
        self.win.hide_and_release();
        self.dirty = false;
    }

    pub fn update_folder_box(&mut self, loaded_path: &str, entries: Vec<(String, bool)>) {
        if let ActivePopover::FolderBox { path, items, .. } = &mut self.active {
            if path.eq_ignore_ascii_case(loaded_path) {
                *items = entries;
                self.dirty = true;
            }
        }
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32, screen_h: i32) {
        self.win.refresh_dpi_scale();
        self.screen_w = screen_w;
        self.screen_h = screen_h;
        if !self.active.is_none() {
            self.dirty = true;
        }
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging.is_some()
    }

    pub fn is_top_popover_open(&self) -> bool {
        matches!(
            self.active,
            ActivePopover::ControlCenter { .. }
                | ActivePopover::Calendar { .. }
                | ActivePopover::Notifications { .. }
                | ActivePopover::Tray { .. }
                | ActivePopover::Battery { .. }
                | ActivePopover::AiQuota { .. }
                | ActivePopover::PowerMenu { centered: false }
                | ActivePopover::AppMenu { .. }
        )
    }

    pub fn keep_tray_open_for_context_menu(&mut self) {
        if matches!(self.active, ActivePopover::Tray { .. }) {
            self.tray_context_started = Some(Instant::now());
            self.needs_focus = false;
        }
    }

    pub fn contains_screen_point(&self, gx_phys: i32, gy_phys: i32) -> bool {
        if self.active.is_none() {
            return false;
        }
        let rect = self.win.screen_rect();
        let inside_panel = (rect.left..rect.right).contains(&gx_phys)
            && (rect.top..rect.bottom).contains(&gy_phys);
        inside_panel || self.tray_context_started.is_some_and(|start| {
            // Native menus can change mouse capture and post input before their window appears.
            // Once visible, let the native menu consume the click that dismisses it.
            start.elapsed() < Duration::from_millis(350)
                || macdesk_win32::traybridge::has_open_context_menu()
        })
    }

    pub fn dock_preview_source_uid(&self) -> Option<&str> {
        match &self.active {
            ActivePopover::DockPreview { source_uid, .. } => Some(source_uid.as_str()),
            _ => None,
        }
    }

    /// Hover-bridge manager for DockPreview:
    /// - Keeps preview open while cursor is on the preview card itself, on its owner Dock icon,
    ///   or moving up through the narrow vertical bridge directly above the owner icon.
    /// - Immediately dismisses when hovering a different non-window Dock icon (e.g. Settings/Trash).
    /// - Arms a crisp 180ms auto-dismiss once the cursor leaves both the Dock and preview card,
    ///   which `tick()` fires reliably even if the mouse stops moving completely!
    pub fn update_dock_preview_hover(
        &mut self,
        gx: f32,
        gy: f32,
        hovered_uid: Option<&str>,
        hovered_has_windows: bool,
        dock_hidden: bool,
    ) {
        let (source_uid, anchor_x) = match &self.active {
            ActivePopover::DockPreview {
                source_uid,
                anchor_x,
                ..
            } => (source_uid.as_str(), *anchor_x),
            _ => return,
        };
        let scale = self.win.dpi_scale.max(0.5);
        let px = self.win.x as f32 / scale;
        let py = self.win.y as f32 / scale;
        let pw = self.win.width as f32;
        let ph = self.win.height as f32;

        // 1. Inside the preview window itself -> stay rock-solid open
        let in_preview_card =
            gx >= px - 8.0 && gx <= px + pw + 8.0 && gy >= py - 6.0 && gy <= py + ph + 8.0;
        if in_preview_card {
            self.dock_preview_hide_at = None;
            return;
        }

        // 2. If Dock itself is hiding/hidden and pointer is outside the preview -> close immediately
        if dock_hidden {
            self.close();
            return;
        }

        // 3. Still hovering the exact owner Dock icon -> keep open
        if hovered_uid == Some(source_uid) {
            self.dock_preview_hide_at = None;
            return;
        }

        // 4. Moved onto a DIFFERENT Dock icon
        if hovered_uid.is_some() {
            if !hovered_has_windows {
                // Non-running app / Settings / Trash / Downloads / Launchpad -> dismiss stale preview immediately!
                self.close();
            } else {
                // Another running app -> brief grace while DockView switches to its preview
                let now = Instant::now();
                self.dock_preview_hide_at
                    .get_or_insert(now + Duration::from_millis(160));
            }
            return;
        }

        // 5. Narrow vertical travel corridor directly between the owner icon and preview card bottom
        let in_vertical_bridge =
            (gx - anchor_x).abs() <= 46.0 && gy >= py + ph - 4.0 && gy <= py + ph + 44.0;
        if in_vertical_bridge {
            self.dock_preview_hide_at = None;
            return;
        }

        // 6. Left both Dock and preview -> crisp 180ms auto-dismiss (completed by `tick()` even when stationary)
        let now = Instant::now();
        match self.dock_preview_hide_at {
            None => self.dock_preview_hide_at = Some(now + Duration::from_millis(180)),
            Some(deadline) if now >= deadline => self.close(),
            _ => {}
        }
    }

    /// Fires pending popover timers (such as DockPreview auto-dismiss) even when mouse is motionless!
    pub fn tick(&mut self) {
        if matches!(self.active, ActivePopover::DockPreview { .. }) {
            if let Some(deadline) = self.dock_preview_hide_at {
                if Instant::now() >= deadline {
                    self.close();
                }
            }
        }
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        if matches!(self.active, ActivePopover::DockPreview { .. }) {
            if let Some(deadline) = self.dock_preview_hide_at {
                let rem = deadline.saturating_duration_since(Instant::now());
                return Some(rem.as_millis().clamp(10, 500) as u32);
            }
        }
        None
    }

    pub fn handle_events(&mut self, snap: &AppSnapshot, actions: &mut Vec<AppAction>, logger: &macdesk_core::logger::Logger) {
        for ev in self.win.drain_events() {
            if matches!(self.active, ActivePopover::AppMenu { .. }) {
                match &ev {
                    WindowEvent::PointerDown { x, y, .. } => logger.debug("app-menu", format!(
                        "click ({x:.1},{y:.1}), hit={}, foreground={}",
                        self.hits.iter().any(|h| h.rect.contains(*x, *y)),
                        macdesk_win32::windows::is_window_foreground(self.win.hwnd_isize()))),
                    WindowEvent::Deactivated => logger.debug("app-menu", format!(
                        "deactivated, foreground={}",
                        macdesk_win32::windows::is_window_foreground(self.win.hwnd_isize()))),
                    _ => {}
                }
            }
            match ev {
                WindowEvent::DisplayChanged => {
                    self.win.refresh_dpi_scale();
                    if let ActivePopover::WidgetContextMenu {
                        anchor_x_phys,
                        anchor_y_phys,
                        work,
                        ..
                    } = &mut self.active
                    {
                        let (monitor, area) = macdesk_win32::windows::monitor_rects_at(
                            *anchor_x_phys,
                            *anchor_y_phys,
                        );
                        *work = area;
                        self.dock_monitor = Some((monitor, (monitor.bottom - area.bottom).max(0)));
                    }
                    self.dirty = !self.active.is_none();
                }
                WindowEvent::Deactivated => {
                    // Activation can change again before a queued event is drained.
                    // Do not discard a menu click because of an older focus-loss event.
                    if self.tray_context_started.is_none()
                        && !macdesk_win32::windows::is_window_foreground(self.win.hwnd_isize())
                        && !matches!(
                        self.active,
                        ActivePopover::DockPreview { .. } | ActivePopover::Onboarding
                    ) && self.dragging.is_none()
                        && self
                            .opened_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(160))
                    {
                        self.close();
                    }
                }
                WindowEvent::CaptureLost => {
                    self.dragging = None;
                    self.last_drag_val = None;
                }
                WindowEvent::KeyDown { vk } => {
                    if vk == 0x1B {
                        if matches!(self.active, ActivePopover::Onboarding) {
                            actions.push(AppAction::CompleteOnboarding);
                        }
                        self.close();
                    } else if matches!(self.active, ActivePopover::PowerMenu { .. }) {
                        // Convenient single-key shortcuts inside minimal Power Menu
                        if vk == b'L' as u16 {
                            actions.push(AppAction::PowerAction("lock"));
                            self.close();
                        } else if vk == b'S' as u16 {
                            actions.push(AppAction::PowerAction("sleep"));
                            self.close();
                        }
                    }
                }
                WindowEvent::Wheel { x, y, delta } => {
                    let notches = (delta as f32 / 120.0).round() as i32;
                    let step = -(delta as f32 / 120.0) * 44.0;
                    if matches!(self.active, ActivePopover::ControlCenter { .. }) && notches != 0 {
                        if let Some(r) = self.vol_slider {
                            if r.inset(-8.0, -14.0).contains(x, y) {
                                let next = (snap.audio.volume as i32 + notches * 4).clamp(0, 100) as u8;
                                actions.push(AppAction::SetMasterVolume(next));
                                self.dirty = true;
                                continue;
                            }
                        }
                        if let Some(r) = self.bri_slider {
                            if r.inset(-8.0, -14.0).contains(x, y) {
                                let cur = if snap.stats.brightness >= 0 {
                                    snap.stats.brightness
                                } else {
                                    75
                                };
                                let next = (cur + notches * 5).clamp(0, 100) as u8;
                                actions.push(AppAction::SetBrightness(next));
                                self.dirty = true;
                                continue;
                            }
                        }
                        if let Some((_, key)) = self
                            .app_sliders
                            .iter()
                            .find(|(r, _)| r.inset(-8.0, -8.0).contains(x, y))
                            .cloned()
                        {
                            let cur = snap
                                .audio
                                .sessions
                                .iter()
                                .find(|s| s.key == key)
                                .map(|s| s.volume as i32)
                                .unwrap_or(50);
                            let next = (cur + notches * 5).clamp(0, 100) as u8;
                            actions.push(AppAction::SetAppVolume { key, volume: next });
                            self.dirty = true;
                            continue;
                        }
                    } else if matches!(self.active, ActivePopover::Tray { .. }) && self.tray_max_scroll > 0.0 {
                        self.tray_scroll = (self.tray_scroll + step).clamp(0.0, self.tray_max_scroll);
                        self.dirty = true;
                    } else if matches!(self.active, ActivePopover::Notifications { .. })
                        && self.notif_max_scroll > 0.0
                    {
                        self.notif_scroll =
                            (self.notif_scroll + step).clamp(0.0, self.notif_max_scroll);
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerMove { x, y } => {
                    self.hover_pos = Some((x, y));
                    if let Some(ref drag) = self.dragging {
                        let mut changed = false;
                        match drag {
                            DragSlider::MasterVol => {
                                if let Some(r) = self.vol_slider {
                                    let v = capsule_slider_value_from_x(r, x);
                                    if self.last_drag_val != Some(v) {
                                        self.last_drag_val = Some(v);
                                        actions.push(AppAction::SetMasterVolume(v));
                                        changed = true;
                                    }
                                }
                            }
                            DragSlider::Brightness => {
                                if let Some(r) = self.bri_slider {
                                    let v = capsule_slider_value_from_x(r, x);
                                    if self.last_drag_val != Some(v) {
                                        self.last_drag_val = Some(v);
                                        actions.push(AppAction::SetBrightness(v));
                                        changed = true;
                                    }
                                }
                            }
                            DragSlider::AppVol(key) => {
                                if let Some((r, _)) = self.app_sliders.iter().find(|(_, k)| k == key) {
                                    let v = capsule_slider_value_from_x(*r, x);
                                    if self.last_drag_val != Some(v) {
                                        self.last_drag_val = Some(v);
                                        actions.push(AppAction::SetAppVolume {
                                            key: key.clone(),
                                            volume: v,
                                        });
                                        changed = true;
                                    }
                                }
                            }
                        }
                        if changed {
                            self.dirty = true;
                        }
                    } else {
                        let sig = if let Some(idx) =
                            self.hits.iter().position(|h| h.rect.contains(x, y))
                        {
                            (1u8, idx)
                        } else if let Some(idx) = self
                            .power_confirm_hits
                            .iter()
                            .position(|(r, _)| r.contains(x, y))
                        {
                            (2u8, idx)
                        } else if matches!(self.active, ActivePopover::Calendar { .. })
                            && RectF::new(220.0, 18.0, 30.0, 26.0).contains(x, y)
                        {
                            (3u8, 0)
                        } else if matches!(self.active, ActivePopover::Calendar { .. })
                            && RectF::new(258.0, 18.0, 30.0, 26.0).contains(x, y)
                        {
                            (3u8, 1)
                        } else {
                            (0u8, 0)
                        };
                        if self.last_hover_sig != Some(sig) {
                            self.last_hover_sig = Some(sig);
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerLeave => {
                    if self.dragging.is_none() {
                        self.hover_pos = None;
                        if self.last_hover_sig.take().is_some_and(|(k, _)| k != 0) {
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerUp {
                    button: MouseButton::Left,
                    ..
                } => {
                    if self.dragging.is_some() {
                        self.win.release_capture();
                    }
                    self.dragging = None;
                    self.last_drag_val = None;
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Right,
                } => {
                    if matches!(self.active, ActivePopover::Tray { .. }) {
                        self.tray_right_down = self.right_hits.iter().find_map(|hit| {
                            match &hit.action {
                                AppAction::TrayClick { item, right_click: true } if hit.rect.contains(x, y) => Some(item.id.clone()),
                                _ => None,
                            }
                        });
                    } else if let Some(hit) = self.right_hits.iter().find(|h| h.rect.contains(x, y)) {
                        let action = hit.action.clone();
                        self.close();
                        actions.push(action);
                    }
                }
                WindowEvent::PointerUp { x, y, button: MouseButton::Right } => {
                    if let Some(id) = self.tray_right_down.take() {
                        let action = self.right_hits.iter().find(|hit| {
                            hit.rect.contains(x, y) && matches!(&hit.action,
                                AppAction::TrayClick { item, right_click: true } if item.id == id)
                        }).map(|hit| hit.action.clone());
                        if let Some(action) = action {
                            // Guard immediately, before handling any more queued window events.
                            self.keep_tray_open_for_context_menu();
                            actions.push(action);
                        }
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                } => {
                    if let Some(r) = self.vol_slider {
                        if r.inset(-8.0, -7.0).contains(x, y) {
                            let v = capsule_slider_value_from_x(r, x);
                            self.dragging = Some(DragSlider::MasterVol);
                            self.last_drag_val = Some(v);
                            self.win.set_capture();
                            actions.push(AppAction::SetMasterVolume(v));
                            self.dirty = true;
                            continue;
                        }
                    }
                    if let Some(r) = self.bri_slider {
                        if r.inset(-8.0, -7.0).contains(x, y) {
                            let v = capsule_slider_value_from_x(r, x);
                            self.dragging = Some(DragSlider::Brightness);
                            self.last_drag_val = Some(v);
                            self.win.set_capture();
                            actions.push(AppAction::SetBrightness(v));
                            self.dirty = true;
                            continue;
                        }
                    }
                    if let Some((r, key)) = self
                        .app_sliders
                        .iter()
                        .find(|(r, _)| r.inset(-8.0, -7.0).contains(x, y))
                        .cloned()
                    {
                        let v = capsule_slider_value_from_x(r, x);
                        self.dragging = Some(DragSlider::AppVol(key.clone()));
                        self.last_drag_val = Some(v);
                        self.win.set_capture();
                        actions.push(AppAction::SetAppVolume { key, volume: v });
                        self.dirty = true;
                        continue;
                    }
                    // 2-step safety confirmation for Restart / Shutdown inside PowerMenu
                    if let Some((_, kind)) =
                        self.power_confirm_hits.iter().find(|(r, _)| r.contains(x, y))
                    {
                        let kind = *kind;
                        if self.confirm_power == Some(kind) {
                            self.confirm_power = None;
                            actions.push(AppAction::PowerAction(kind));
                            self.close();
                        } else {
                            self.confirm_power = Some(kind);
                            self.dirty = true;
                        }
                        continue;
                    } else if self.confirm_power.is_some() {
                        self.confirm_power = None;
                        self.dirty = true;
                    }

                    // Calendar prev/next month hits
                    if matches!(self.active, ActivePopover::Calendar { .. }) {
                        if RectF::new(220.0, 18.0, 30.0, 26.0).contains(x, y) {
                            self.cal_month_offset -= 1;
                            self.dirty = true;
                            continue;
                        }
                        if RectF::new(258.0, 18.0, 30.0, 26.0).contains(x, y) {
                            self.cal_month_offset += 1;
                            self.dirty = true;
                            continue;
                        }
                    }

                    if let Some(hit) = self.hits.iter().find(|h| h.rect.contains(x, y)) {
                        let act = hit.action.clone();
                        let should_close = action_closes_popover(&act);
                        let is_popover_switch = matches!(
                            act,
                            AppAction::ToggleControlCenter(_)
                                | AppAction::ToggleNotifications(_)
                                | AppAction::ToggleDownloadsPopover(_)
                                | AppAction::ToggleAiQuotaPopover(_)
                                | AppAction::ToggleBatteryPopover(_)
                        );
                        // Close popover BEFORE emitting FocusWindow so hiding our topmost popover never steals focus back!
                        if should_close && !is_popover_switch {
                            self.close();
                            actions.push(act);
                        } else {
                            actions.push(act);
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::DoubleClick { x, y } => {
                    let dbl = self
                        .hits
                        .iter()
                        .find(|h| h.rect.contains(x, y))
                        .and_then(|hit| match &hit.action {
                            AppAction::TrayClick { item, right_click: false } => Some(item.clone()),
                            _ => None,
                        });
                    if let Some(item) = dbl {
                        self.close();
                        actions.push(AppAction::TrayDoubleClick { item });
                    }
                }
                _ => {}
            }
        }
    }

    fn build_app_menu_rows(entry: &DockAppEntry) -> Vec<CtxRow> {
        let mut rows = vec![CtxRow::Header(entry.name.clone())];
        let mut item = |label: &str, action: AppAction| rows.push(CtxRow::Item {
            label: label.into(), danger: false, active_dot: false, action,
        });
        if entry.kind == DockEntryKind::Finder {
            item("新建文件资源管理器窗口", AppAction::OpenFinder);
            item("此电脑", AppAction::LaunchPath("shell:MyComputerFolder".into()));
            item("桌面", AppAction::LaunchPath("shell:Desktop".into()));
            item("文档", AppAction::LaunchPath("shell:Personal".into()));
            item("下载", AppAction::OpenDownloadsFolder);
            item("回收站", AppAction::OpenRecycleBin);
        } else {
            if !entry.exe_path.is_empty() {
                item("打开应用", AppAction::LaunchPath(entry.exe_path.clone()));
                item("在文件夹中显示", AppAction::ShowInFolder(entry.exe_path.clone()));
            }
        }
        if !entry.windows.is_empty() {
            rows.push(CtxRow::Divider);
            for window in entry.windows.iter().take(6) {
                rows.push(CtxRow::Item {
                    label: window.title.clone(), danger: false, active_dot: window.is_active,
                    action: AppAction::FocusWindow(window.hwnd),
                });
            }
        }
        rows
    }

    fn build_dock_context_rows(entry: Option<&DockAppEntry>, cfg: &MacDeskConfig) -> Vec<CtxRow> {
        let mut rows = Vec::new();
        match entry {
            Some(e) => match e.kind {
                DockEntryKind::App => {
                    let hdr = if e.windows.is_empty() {
                        e.name.clone()
                    } else {
                        format!("{} · {} 个窗口", e.name, e.windows.len())
                    };
                    rows.push(CtxRow::Header(hdr));

                    if !e.windows.is_empty() {
                        for w in e.windows.iter().take(4) {
                            rows.push(CtxRow::Item {
                                label: w.title.clone(),
                                danger: false,
                                active_dot: w.is_active,
                                action: AppAction::FocusWindow(w.hwnd),
                            });
                        }
                        rows.push(CtxRow::Divider);
                    }

                    if !e.exe_path.is_empty() {
                        rows.push(CtxRow::Item {
                            label: if e.running {
                                "新建窗口 / 打开".into()
                            } else {
                                "打开".into()
                            },
                            danger: false,
                            active_dot: false,
                            action: AppAction::LaunchPath(e.exe_path.clone()),
                        });
                    }

                    if !e.windows.is_empty() {
                        let all_hwnds: Vec<isize> = e.windows.iter().map(|w| w.hwnd).collect();
                        rows.push(CtxRow::Item {
                            label: if all_hwnds.len() > 1 {
                                "最小化全部窗口".into()
                            } else {
                                "最小化窗口".into()
                            },
                            danger: false,
                            active_dot: false,
                            action: AppAction::MinimizeAllWindows(all_hwnds.clone()),
                        });
                        rows.push(CtxRow::Item {
                            label: if all_hwnds.len() > 1 {
                                "关闭全部窗口".into()
                            } else {
                                "退出 / 关闭窗口".into()
                            },
                            danger: true,
                            active_dot: false,
                            action: AppAction::CloseAllWindows(all_hwnds),
                        });
                    }

                    rows.push(CtxRow::Divider);
                    if e.pinned {
                        rows.push(CtxRow::Item {
                            label: "从程序坞中移除".into(),
                            danger: false,
                            active_dot: false,
                            action: AppAction::UnpinDockItem(e.uid.clone()),
                        });
                    } else if !e.exe_path.is_empty() {
                        rows.push(CtxRow::Item {
                            label: "在程序坞中保留 (固定)".into(),
                            danger: false,
                            active_dot: false,
                            action: AppAction::PinFileToDock(e.exe_path.clone()),
                        });
                        if !e.exe_path.to_ascii_lowercase().ends_with("applicationframehost.exe") {
                            rows.push(CtxRow::Item {
                                label: "不在程序坞中显示此应用".into(),
                                danger: false,
                                active_dot: false,
                                action: AppAction::HideAppFromDock(e.exe_path.clone()),
                            });
                        }
                    }
                    if !e.exe_path.is_empty() {
                        let app_path = e.windows.first().map(|window| window.exe_path.clone())
                            .unwrap_or_else(|| e.exe_path.clone());
                        let native = macdesk_core::compatibility::native_compatibility_app(&cfg.compatibility, &app_path);
                        rows.push(CtxRow::Item {
                            label: if native { "退出原生兼容模式" } else { "为此应用启用原生兼容模式" }.into(),
                            danger: false,
                            active_dot: native,
                            action: AppAction::ToggleAppCompatibility(app_path),
                        });
                        rows.push(CtxRow::Item {
                            label: "在资源管理器中显示".into(),
                            danger: false,
                            active_dot: false,
                            action: AppAction::ShowInFolder(e.exe_path.clone()),
                        });
                    }
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "任务管理器".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::LaunchSystemTool("taskmgr"),
                    });
                    rows.push(CtxRow::Item {
                        label: "程序坞偏好设置...".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenSettings(2),
                    });
                }
                DockEntryKind::Finder => {
                    rows.push(CtxRow::Header("访达 - 文件资源管理器".into()));
                    rows.push(CtxRow::Item {
                        label: "新建资源管理器窗口".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenFinder,
                    });
                    rows.push(CtxRow::Item {
                        label: "打开终端 / PowerShell".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::LaunchSystemTool("terminal"),
                    });
                    rows.push(CtxRow::Item {
                        label: "任务管理器".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::LaunchSystemTool("taskmgr"),
                    });
                    rows.push(CtxRow::Item {
                        label: "显示桌面".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ShowDesktop,
                    });
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "隐藏「访达」图标".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleDockSystemIcon("finder"),
                    });
                    rows.push(CtxRow::Item {
                        label: "程序坞偏好设置...".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenSettings(2),
                    });
                }
                DockEntryKind::Launchpad => {
                    rows.push(CtxRow::Header("启动台".into()));
                    rows.push(CtxRow::Item {
                        label: "打开启动台 (Alt+F1)".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleLaunchpad,
                    });
                    rows.push(CtxRow::Item {
                        label: "打开台前驾驶舱 (Alt+Space)".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleStageWall,
                    });
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "隐藏「启动台」图标".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleDockSystemIcon("launchpad"),
                    });
                    rows.push(CtxRow::Item {
                        label: "程序坞偏好设置...".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenSettings(2),
                    });
                }
                DockEntryKind::FolderBox => {
                    let box_id = e.uid.strip_prefix("box:").unwrap_or(&e.uid).to_string();
                    rows.push(CtxRow::Header(format!("收纳盒 · {}", e.name)));
                    rows.push(CtxRow::Item {
                        label: "展开收纳盒".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleFolderBox {
                            title: e.name.clone(),
                            path: e.exe_path.clone(),
                            anchor_x: 0.0,
                        },
                    });
                    rows.push(CtxRow::Item {
                        label: "在资源管理器打开目录".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::LaunchPath(e.exe_path.clone()),
                    });
                    rows.push(CtxRow::Item {
                        label: "新建收纳盒…".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::NewDockBox,
                    });
                    rows.push(CtxRow::Item {
                        label: "使用已有文件夹…".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::PickFolderBoxForDock,
                    });
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "移除此收纳盒".into(),
                        danger: true,
                        active_dot: false,
                        action: AppAction::RemoveDockBox(box_id),
                    });
                }
                DockEntryKind::Downloads => {
                    rows.push(CtxRow::Header("最近下载".into()));
                    rows.push(CtxRow::Item {
                        label: "查看最近下载列表".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleDownloadsPopover(0.0),
                    });
                    rows.push(CtxRow::Item {
                        label: "打开「下载」文件夹".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenDownloadsFolder,
                    });
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "新建收纳盒…".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::NewDockBox,
                    });
                    rows.push(CtxRow::Item {
                        label: "使用已有文件夹…".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::PickFolderBoxForDock,
                    });
                    rows.push(CtxRow::Item {
                        label: "隐藏「下载」图标".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleDockSystemIcon("downloads"),
                    });
                }
                DockEntryKind::Trash => {
                    rows.push(CtxRow::Header("废纸篓".into()));
                    rows.push(CtxRow::Item {
                        label: "打开废纸篓".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenRecycleBin,
                    });
                    rows.push(CtxRow::Item {
                        label: "隐藏「废纸篓」图标".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::ToggleDockSystemIcon("trash"),
                    });
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "清倒废纸篓".into(),
                        danger: true,
                        active_dot: false,
                        action: AppAction::EmptyRecycleBin,
                    });
                }
                DockEntryKind::Settings => {
                    rows.push(CtxRow::Header("MacDesk 偏好设置".into()));
                    rows.push(CtxRow::Item {
                        label: "打开偏好设置...".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenSettings(0),
                    });
                    rows.push(CtxRow::Item {
                        label: "任务管理器".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::LaunchSystemTool("taskmgr"),
                    });
                    rows.push(CtxRow::Item {
                        label: "Windows 系统设置".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::LaunchSystemTool("settings"),
                    });
                    rows.push(CtxRow::Item {
                        label: "打开桌面小组件库...".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenWidgetGallery,
                    });
                    rows.push(CtxRow::Item {
                        label: "检查更新 / GitHub 主页".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenSettings(8),
                    });
                    rows.push(CtxRow::Item {
                        label: "查看运行日志...".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::OpenSettings(9),
                    });
                    rows.push(CtxRow::Divider);
                    rows.push(CtxRow::Item {
                        label: "恢复 Windows 默认".into(),
                        danger: false,
                        active_dot: false,
                        action: AppAction::RestoreWindowsDefaults,
                    });
                    rows.push(CtxRow::Item {
                        label: "退出 MacDesk".into(),
                        danger: true,
                        active_dot: false,
                        action: AppAction::Quit,
                    });
                }
            },
            None => {
                rows.push(CtxRow::Header("系统快捷工具".into()));
                rows.push(CtxRow::Item {
                    label: "任务管理器".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::LaunchSystemTool("taskmgr"),
                });
                rows.push(CtxRow::Item {
                    label: "终端 / PowerShell".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::LaunchSystemTool("terminal"),
                });
                rows.push(CtxRow::Item {
                    label: "显示桌面".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::ShowDesktop,
                });
                rows.push(CtxRow::Item {
                    label: "Windows 系统设置".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::LaunchSystemTool("settings"),
                });
                rows.push(CtxRow::Item {
                    label: "临时显示 / 隐藏原生任务栏".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::ToggleTaskbarTemp,
                });
                rows.push(CtxRow::Divider);
                rows.push(CtxRow::Header("程序坞选项".into()));
                rows.push(CtxRow::Item {
                    label: if cfg.dock.hide_mode == "always" {
                        "关闭自动隐藏程序坞".into()
                    } else {
                        "开启自动隐藏程序坞".into()
                    },
                    danger: false,
                    active_dot: false,
                    action: AppAction::ToggleDockAutoHide,
                });
                rows.push(CtxRow::Item {
                    label: "固定本地应用到程序坞...".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::PickCustomAppForDock,
                });
                rows.push(CtxRow::Item {
                    label: "新建收纳盒…".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::NewDockBox,
                });
                rows.push(CtxRow::Item {
                    label: "使用已有文件夹…".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::PickFolderBoxForDock,
                });
                let cur_glass = macdesk_gfx::GlassStyle::from_config_str(&cfg.glass_style);
                let next_glass = cur_glass.next();
                rows.push(CtxRow::Item {
                    label: format!("材质：{} → 切换为{}", cur_glass.display_name_zh(), next_glass.display_name_zh()),
                    danger: false,
                    active_dot: false,
                    action: AppAction::ToggleGlassStyle,
                });
                rows.push(CtxRow::Item {
                    label: "打开桌面小组件库...".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::OpenWidgetGallery,
                });
                rows.push(CtxRow::Item {
                    label: "打开台前驾驶舱".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::ToggleStageWall,
                });
                rows.push(CtxRow::Item {
                    label: "程序坞偏好设置...".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::OpenSettings(2),
                });
                rows.push(CtxRow::Divider);
                rows.push(CtxRow::Item {
                    label: "恢复 Windows 默认".into(),
                    danger: false,
                    active_dot: false,
                    action: AppAction::RestoreWindowsDefaults,
                });
                rows.push(CtxRow::Item {
                    label: "退出 MacDesk".into(),
                    danger: true,
                    active_dot: false,
                    action: AppAction::Quit,
                });
            }
        }
        rows
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
    ) {
        if self.active.is_none() {
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }

        let ctx_rows = match &self.active {
            ActivePopover::AppMenu { entry, .. } => Self::build_app_menu_rows(entry),
            ActivePopover::DockContextMenu { entry, .. } => {
                Self::build_dock_context_rows(entry.as_ref(), cfg)
            }
            _ => Vec::new(),
        };

        let scale = self.win.dpi_scale.max(0.5);
        let (screen_w, screen_h, shift_x, shift_y, lift) = self.dock_monitor
            .map(|(rect, lift)| (rect.width(), rect.height(), rect.left, rect.top, lift))
            .unwrap_or((self.screen_w, self.screen_h, 0, 0, self.taskbar_lift_px));
        let log_screen_w = screen_w as f32 / scale;
        let top_y = (36.0 * scale).round() as i32;
        let anchor_px = |anchor_log_x: f32, log_w: i32| -> i32 {
            compute_popover_anchor_px(screen_w, scale, anchor_log_x - shift_x as f32 / scale, log_w)
        };
        let center_px = |log_w: i32| -> i32 {
            let pw = (log_w as f32 * scale).round() as i32;
            ((screen_w - pw) / 2).max(0)
        };
        let bottom_py = |log_h: i32, gap_log: f32| -> i32 {
            let ph = (log_h as f32 * scale).round() as i32;
            let gap_phys = (gap_log * scale).round() as i32;
            (screen_h - lift - ph - gap_phys).max(top_y)
        };

        let mut widget_zoom = 1.0;
        let (w, h, px, py) = match &self.active {
            ActivePopover::None => return,
            ActivePopover::ControlCenter { anchor_x } => {
                let dev_rows = if snap.audio.devices.len() > 2 { 2 } else { 1 };
                let dev_extra = (dev_rows - 1) * 33;
                let sess_count = snap.audio.sessions.len().min(4) as i32;
                let mixer_extra = if sess_count > 0 { 47 + sess_count * 28 } else { 0 };
                let h = 436 + dev_extra + mixer_extra;
                let w = 356;
                (w, h, anchor_px(*anchor_x, w), top_y)
            }
            ActivePopover::Calendar { anchor_x } => {
                let w = 312;
                let h = 354;
                (w, h, anchor_px(*anchor_x, w), top_y)
            }
            ActivePopover::Notifications { anchor_x } => {
                let w = 344;
                let h = 388;
                (w, h, anchor_px(*anchor_x, w), top_y)
            }
            ActivePopover::Tray { anchor_x } => {
                let is_grid = cfg.tray.view_mode == "grid";
                let w = if is_grid { 336 } else { 324 };
                let h = if is_grid { 356 } else { 386 };
                (w, h, anchor_px(*anchor_x, w), top_y)
            }
            ActivePopover::Battery { anchor_x } => {
                let w = 342;
                let base_h = if snap.stats.has_battery { 116 } else { 86 };
                let conn_cnt = snap.peripherals.iter().filter(|p| p.connected).count() as i32;
                let off_cnt = snap.peripherals.iter().filter(|p| !p.connected).count().min(3) as i32;
                let periph_h = if conn_cnt == 0 && off_cnt == 0 {
                    92
                } else {
                    let c_h = if conn_cnt > 0 { 22 + conn_cnt.min(5) * 56 } else { 0 };
                    let o_h = if off_cnt > 0 { 24 + off_cnt * 40 } else { 0 };
                    c_h + o_h
                };
                let h = (base_h + periph_h + 26).clamp(210, 468);
                (w, h, anchor_px(*anchor_x, w), top_y)
            }
            ActivePopover::AiQuota { anchor_x } => {
                let shown = snap.ai_quota.providers.iter().take(6);
                let mut cards_h = 0i32;
                let mut count = 0i32;
                for p in shown {
                    cards_h += if p.used_pct.is_some() { 74 } else { 58 };
                    count += 1;
                }
                if count > 1 {
                    cards_h += (count - 1) * 8;
                }
                let w = 488;
                let h = if count == 0 {
                    184
                } else {
                    (86 + cards_h + 18).clamp(184, 520)
                };
                (w, h, anchor_px(*anchor_x, w), top_y)
            }
            ActivePopover::Downloads { anchor_x } => {
                let w = 316;
                let h = 344;
                let ax = if self.dock_monitor.is_none() && *anchor_x <= 1.0 {
                    log_screen_w * 0.72
                } else {
                    *anchor_x
                };
                (w, h, anchor_px(ax, w), bottom_py(h, 90.0))
            }
            ActivePopover::FolderBox { anchor_x, items, .. } => {
                let w = 340;
                // 收纳盒一页最多 12 项：原来只显示 8 项，目录稍大就"看不到后面的东西"。
                let rows = items.len().clamp(2, 12) as i32;
                let h = (rows * 36 + 78).clamp(186, 528);
                let ax = if self.dock_monitor.is_none() && *anchor_x <= 1.0 {
                    log_screen_w * 0.74
                } else {
                    *anchor_x
                };
                (w, h, anchor_px(ax, w), bottom_py(h, 90.0))
            }
            ActivePopover::PowerMenu { centered } => {
                let w = 368;
                let h = 258;
                if *centered {
                    // Hug snugly right above the Dock shelf (centered horizontally above the Dock!)
                    (w, h, center_px(w), bottom_py(h, 86.0))
                } else {
                    (w, h, (12.0 * scale).round() as i32, top_y)
                }
            }
            ActivePopover::DockContextMenu { anchor_x, .. } | ActivePopover::AppMenu { anchor_x, .. } => {
                let mut content_h = 26.0f32;
                for r in &ctx_rows {
                    content_h += match r {
                        CtxRow::Header(_) => 24.0,
                        CtxRow::Divider => 9.0,
                        CtxRow::Item { .. } => 29.0,
                    };
                }
                let w = if matches!(self.active, ActivePopover::AppMenu { .. }) { 280 } else { 238 };
                let h = (content_h.ceil() as i32).clamp(90, 560);
                let y = if matches!(self.active, ActivePopover::AppMenu { .. }) { top_y } else { bottom_py(h, 84.0) };
                (w, h, anchor_px(*anchor_x, w), y)
            }
            ActivePopover::WidgetContextMenu {
                widget_id,
                anchor_x_phys,
                anchor_y_phys,
                work,
            } => {
                let item_opt = cfg.widgets.items.iter().find(|w| w.id == *widget_id);
                let has_primary = item_opt.is_some_and(|it| {
                    matches!(
                        it.kind.as_str(),
                        "note" | "todo" | "weather" | "countdown" | "battery" | "ai_quota"
                    )
                });
                let show_bar = if (shift_x, shift_y) == (0, 0) {
                    cfg.menubar.enabled
                } else {
                    cfg.menubar.secondary.enabled
                };
                let mut area = *work;
                if show_bar {
                    area.top = area.top.max(shift_y + top_y);
                }
                let layout =
                    widget_menu_layout(area, (*anchor_x_phys, *anchor_y_phys), scale, has_primary);
                widget_zoom = layout.zoom;
                (
                    layout.width,
                    layout.height,
                    layout.x - shift_x,
                    layout.y - shift_y,
                )
            }
            ActivePopover::DockPreview { anchor_x, hwnds, .. } => {
                let count = hwnds.len().clamp(1, 5) as i32;
                let max_log_w = (log_screen_w.round() as i32 - 24).max(240);
                let w = (count * 224 + 28).min(max_log_w);
                let h = 192;
                (w, h, anchor_px(*anchor_x, w), bottom_py(h, 84.0))
            }
            ActivePopover::Onboarding => {
                let w = 468;
                let h = 382;
                let ph = (h as f32 * scale).round() as i32;
                let py = ((self.screen_h - ph) / 2).max(top_y + 12);
                (w, h, center_px(w), py)
            }
        };

        self.win.set_bounds(px + shift_x, py + shift_y, w, h);
        self.win.show();
        if self.needs_focus {
            self.needs_focus = false;
            focus_window(self.win.hwnd_isize());
        }

        let mut hits = Vec::new();
        let mut right_hits = Vec::new();
        let mut power_confirm_hits = Vec::new();
        let mut vol_slider = None;
        let mut bri_slider = None;
        let mut app_sliders = Vec::new();
        let mut thumb_slots: Vec<(isize, ScreenRect)> = Vec::new();
        let mut tray_max_scroll = 0.0f32;
        let mut notif_max_scroll = 0.0f32;

        let hover_pos = self.hover_pos;
        let active_clone = self.active.clone();
        let cal_offset = self.cal_month_offset;
        let tray_scroll = self.tray_scroll;
        let notif_scroll = self.notif_scroll;
        let confirm_power = self.confirm_power;
        let username = self.username.clone();
        let dpi = scale;

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            let panel = RectF::new(6.0, 6.0, w as f32 - 12.0, h as f32 - 12.0);
            c.draw_liquid_glass(panel, 18.0, theme, true);

            match &active_clone {
                ActivePopover::None => {}
                ActivePopover::ControlCenter { .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    c.draw_text(
                        "控制中心",
                        RectF::new(inner.x, inner.y, 140.0, 22.0),
                        14.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let set_btn = RectF::new(inner.right() - 72.0, inner.y - 1.0, 72.0, 24.0);
                    draw_pill_button(
                        c,
                        set_btn,
                        "偏好设置",
                        false,
                        hover_pos.is_some_and(|(x, y)| set_btn.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: set_btn,
                        action: AppAction::OpenSettings(0),
                    });

                    // 2x2 Quick Toggles with crisp vector glyphs
                    let gy = inner.y + 32.0;
                    let tw = (inner.w - 10.0) * 0.5;
                    let th = 48.0;
                    let tiles: &[(&str, &str, bool, Color, TileGlyph, AppAction)] = &[
                        (
                            "深色外观",
                            if theme.dark { "已开启" } else { "浅色模式" },
                            theme.dark,
                            theme.accent,
                            TileGlyph::Moon,
                            AppAction::ToggleDarkMode,
                        ),
                        (
                            "护眼夜览",
                            if cfg.night_shift.enabled { "暖色护眼" } else { "已关闭" },
                            cfg.night_shift.enabled,
                            theme.warn,
                            TileGlyph::SunWarm,
                            AppAction::ToggleNightShift,
                        ),
                        (
                            "勿扰模式",
                            if cfg.notifications.dnd { "静默通知" } else { "正常接收" },
                            cfg.notifications.dnd,
                            theme.purple,
                            TileGlyph::BellOff,
                            AppAction::ToggleDnd,
                        ),
                        (
                            "屏幕常亮",
                            if snap.keep_awake { "阻止休眠" } else { "默认策略" },
                            snap.keep_awake,
                            theme.success,
                            TileGlyph::Bolt,
                            AppAction::ToggleKeepAwake,
                        ),
                    ];
                    for (idx, (t, sub, on, acc, glyph, act)) in tiles.iter().enumerate() {
                        let r = RectF::new(
                            inner.x + (idx % 2) as f32 * (tw + 10.0),
                            gy + (idx / 2) as f32 * (th + 10.0),
                            tw,
                            th,
                        );
                        let hov = hover_pos.is_some_and(|(x, y)| r.contains(x, y));
                        draw_tile_toggle(c, r, t, sub, *on, hov, *acc, *glyph, theme);
                        hits.push(Hit {
                            rect: r,
                            action: act.clone(),
                        });
                    }

                    let draw_cc_module = |c: &GlassCanvas<'_>, rect: RectF| {
                        if theme.dark {
                            c.fill_rounded_rect(rect, 14.0, Color::rgba(1.0, 1.0, 1.0, 0.068));
                            c.stroke_rounded_rect(
                                rect.inset(0.4, 0.4),
                                14.0,
                                Color::rgba(1.0, 1.0, 1.0, 0.115),
                                0.85,
                            );
                        } else {
                            c.fill_rounded_rect(rect, 14.0, Color::rgba(1.0, 1.0, 1.0, 0.56));
                            c.stroke_rounded_rect(
                                rect.inset(0.4, 0.4),
                                14.0,
                                Color::rgba(0.0, 0.0, 0.0, 0.075),
                                0.85,
                            );
                        }
                    };

                    // Module 2: Sound Card (Apple thick capsule slider + speaker glyph)
                    let snd_y = gy + 116.0;
                    let snd_card = RectF::new(inner.x, snd_y, inner.w, 64.0);
                    draw_cc_module(c, snd_card);
                    let cw = snd_card.w - 24.0;
                    c.draw_text_ex(
                        &format!("声音 - {}", snap.audio.device_name),
                        RectF::new(snd_card.x + 12.0, snd_y + 8.0, cw - 92.0, 18.0),
                        11.5,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    c.draw_text(
                        &format!("{}%", snap.audio.volume),
                        RectF::new(snd_card.right() - 96.0, snd_y + 8.0, 34.0, 18.0),
                        11.0,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Right,
                    );
                    let mute_r = RectF::new(snd_card.right() - 56.0, snd_y + 7.5, 44.0, 19.0);
                    draw_pill_button(
                        c,
                        mute_r,
                        if snap.audio.muted { "已静音" } else { "静音" },
                        snap.audio.muted,
                        hover_pos.is_some_and(|(x, y)| mute_r.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: mute_r,
                        action: AppAction::ToggleMasterMute,
                    });

                    let vs = RectF::new(snd_card.x + 12.0, snd_y + 32.0, cw, 22.0);
                    draw_mac_capsule_slider(
                        c,
                        vs,
                        snap.audio.volume as f32,
                        if snap.audio.muted { Some(theme.danger) } else { None },
                        if snap.audio.muted { SliderGlyph::SpeakerMuted } else { SliderGlyph::Speaker },
                        theme,
                    );
                    vol_slider = Some(vs);

                    // Module 3: Display Brightness Card (Apple thick capsule slider + sun glyph)
                    let disp_y = snd_y + 73.0;
                    let disp_card = RectF::new(inner.x, disp_y, inner.w, 62.0);
                    draw_cc_module(c, disp_card);
                    let bri_val = if snap.stats.brightness >= 0 {
                        snap.stats.brightness as u8
                    } else {
                        75
                    };
                    c.draw_text(
                        "显示器亮度",
                        RectF::new(disp_card.x + 12.0, disp_y + 8.0, cw - 50.0, 18.0),
                        11.5,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        &format!("{bri_val}%"),
                        RectF::new(disp_card.right() - 52.0, disp_y + 8.0, 40.0, 18.0),
                        11.0,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Right,
                    );
                    let bs = RectF::new(disp_card.x + 12.0, disp_y + 31.0, cw, 22.0);
                    draw_mac_capsule_slider(c, bs, bri_val as f32, None, SliderGlyph::Sun, theme);
                    bri_slider = Some(bs);

                    // Module 4: Output Devices & Segmented Taskbar Control Card
                    let out_y = disp_y + 71.0;
                    let dev_count = snap.audio.devices.len().min(4);
                    let dev_rows = if dev_count > 2 { 2 } else { 1 };
                    let dev_block_h = if dev_rows == 2 { 60.0 } else { 27.0 };
                    let out_h = 31.0 + dev_block_h + 46.0;
                    let out_card = RectF::new(inner.x, out_y, inner.w, out_h);
                    draw_cc_module(c, out_card);
                    c.draw_text(
                        "输出设备与任务栏",
                        RectF::new(out_card.x + 12.0, out_y + 9.0, cw, 16.0),
                        11.2,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let dev_col_w = (cw - 8.0) * 0.5;
                    for (idx, dev) in snap.audio.devices.iter().take(4).enumerate() {
                        let col = idx % 2;
                        let row = idx / 2;
                        let r = RectF::new(
                            out_card.x + 12.0 + col as f32 * (dev_col_w + 8.0),
                            out_y + 31.0 + row as f32 * 33.0,
                            dev_col_w,
                            27.0,
                        );
                        draw_pill_button(
                            c,
                            r,
                            &dev.name,
                            dev.is_default,
                            hover_pos.is_some_and(|(x, y)| r.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: r,
                            action: AppAction::SetAudioDevice(dev.id.clone()),
                        });
                    }

                    // Recessed macOS Segmented Control for Taskbar Mode
                    let seg_y = out_y + 31.0 + dev_block_h + 8.0;
                    let seg_track = RectF::new(out_card.x + 12.0, seg_y, cw, 28.0);
                    c.fill_rounded_rect(
                        seg_track,
                        9.5,
                        if theme.dark {
                            Color::rgba(0.0, 0.0, 0.0, 0.28)
                        } else {
                            Color::rgba(0.0, 0.0, 0.0, 0.065)
                        },
                    );
                    let modes = [
                        ("原生显示", "normal"),
                        ("自动隐藏", "autohide"),
                        ("隐藏任务栏", "hidden"),
                    ];
                    let seg_w = (seg_track.w - 4.0) / 3.0;
                    for (i, (lbl, m)) in modes.iter().enumerate() {
                        let r = RectF::new(seg_track.x + 2.0 + i as f32 * seg_w, seg_track.y + 2.0, seg_w, 24.0);
                        let active = cfg.taskbar.mode == *m;
                        let hov = hover_pos.is_some_and(|(x, y)| r.contains(x, y));
                        if active {
                            if theme.dark {
                                c.fill_rounded_rect(r, 7.5, Color::rgba(1.0, 1.0, 1.0, 0.18));
                                c.stroke_gradient_rounded_rect(
                                    r.inset(0.4, 0.4),
                                    7.5,
                                    Color::rgba(1.0, 1.0, 1.0, 0.26),
                                    Color::rgba(1.0, 1.0, 1.0, 0.06),
                                    0.8,
                                );
                            } else {
                                c.fill_rounded_rect(r, 7.5, Color::rgba(1.0, 1.0, 1.0, 0.96));
                                c.stroke_rounded_rect(r, 7.5, Color::rgba(0.0, 0.0, 0.0, 0.08), 0.75);
                            }
                        } else if hov {
                            c.fill_rounded_rect(r, 7.5, theme.glass_hover);
                        }
                        c.draw_text_ex(
                            lbl,
                            r.inset(4.0, 0.0),
                            11.3,
                            if active { TextWeight::SemiBold } else { TextWeight::Medium },
                            if active { theme.text } else { theme.text_muted },
                            TextAlign::Center,
                            false,
                            true,
                        );
                        hits.push(Hit {
                            rect: r,
                            action: AppAction::SetTaskbarMode((*m).into()),
                        });
                    }

                    // Module 5: Per-App Audio Mixer Card (sleek 14px pill capsule sliders)
                    if !snap.audio.sessions.is_empty() {
                        let mix_y = out_y + out_h + 9.0;
                        let sess_n = snap.audio.sessions.len().min(4);
                        let mix_h = 38.0 + sess_n as f32 * 28.0;
                        let mix_card = RectF::new(inner.x, mix_y, inner.w, mix_h);
                        draw_cc_module(c, mix_card);
                        c.draw_text(
                            "独立应用混音器",
                            RectF::new(mix_card.x + 12.0, mix_y + 9.0, cw, 16.0),
                            11.2,
                            TextWeight::SemiBold,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                        for (idx, sess) in snap.audio.sessions.iter().take(4).enumerate() {
                            let sy = mix_y + 30.0 + idx as f32 * 28.0;
                            let m_btn = RectF::new(mix_card.x + 10.0, sy, 82.0, 22.0);
                            let m_hov = hover_pos.is_some_and(|(x, y)| m_btn.contains(x, y));
                            if sess.muted {
                                c.fill_rounded_rect(m_btn, 7.0, theme.danger.with_alpha(0.16));
                            } else if m_hov {
                                c.fill_rounded_rect(m_btn, 7.0, theme.surface_card_hover);
                            }
                            c.draw_text_ex(
                                &sess.name,
                                m_btn.inset(4.0, 0.0),
                                11.2,
                                TextWeight::Medium,
                                if sess.muted { theme.danger } else { theme.text },
                                TextAlign::Left,
                                false,
                                true,
                            );
                            hits.push(Hit {
                                rect: m_btn,
                                action: AppAction::ToggleAppMute {
                                    key: sess.key.clone(),
                                    muted: !sess.muted,
                                },
                            });
                            let pct_w = 34.0;
                            let sr = RectF::new(
                                mix_card.x + 96.0,
                                sy + 4.0,
                                cw - 84.0 - pct_w - 6.0,
                                14.0,
                            );
                            draw_mac_capsule_slider(
                                c,
                                sr,
                                if sess.muted { 0.0 } else { sess.volume as f32 },
                                if sess.muted { Some(theme.danger) } else { Some(theme.success) },
                                SliderGlyph::None,
                                theme,
                            );
                            app_sliders.push((sr, sess.key.clone()));
                            let pct_lbl = if sess.muted {
                                "静音".to_string()
                            } else {
                                format!("{}%", sess.volume)
                            };
                            c.draw_text_ex(
                                &pct_lbl,
                                RectF::new(mix_card.right() - 12.0 - pct_w, sy, pct_w, 22.0),
                                10.6,
                                TextWeight::SemiBold,
                                if sess.muted { theme.danger } else { theme.text_muted },
                                TextAlign::Right,
                                false,
                                true,
                            );
                        }
                    }
                }
                ActivePopover::Calendar { .. } => {
                    let inner = panel.inset(16.0, 14.0);
                    let today = Local::now().date_naive();
                    let total_months = today.year() * 12 + (today.month() as i32 - 1) + cal_offset;
                    let year = total_months.div_euclid(12);
                    let month = (total_months.rem_euclid(12) + 1) as u32;

                    c.draw_text(
                        &format!("{year}年 {month}月"),
                        RectF::new(inner.x, inner.y, 180.0, 26.0),
                        16.0,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let prev_r = RectF::new(220.0, 18.0, 30.0, 26.0);
                    let next_r = RectF::new(258.0, 18.0, 30.0, 26.0);
                    draw_pill_button(
                        c,
                        prev_r,
                        "‹",
                        false,
                        hover_pos.is_some_and(|(x, y)| prev_r.contains(x, y)),
                        theme,
                    );
                    draw_pill_button(
                        c,
                        next_r,
                        "›",
                        false,
                        hover_pos.is_some_and(|(x, y)| next_r.contains(x, y)),
                        theme,
                    );

                    if let Some(l) = solar_to_lunar(today) {
                        c.draw_text(
                            &l.full_text,
                            RectF::new(inner.x, inner.y + 28.0, inner.w, 18.0),
                            11.5,
                            TextWeight::Medium,
                            theme.accent,
                            TextAlign::Left,
                        );
                    }

                    let weekdays = ["一", "二", "三", "四", "五", "六", "日"];
                    let cw = inner.w / 7.0;
                    for (i, wd) in weekdays.iter().enumerate() {
                        c.draw_text(
                            wd,
                            RectF::new(inner.x + i as f32 * cw, inner.y + 52.0, cw, 20.0),
                            11.5,
                            TextWeight::SemiBold,
                            theme.text_muted,
                            TextAlign::Center,
                        );
                    }

                    if let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) {
                        let start_col = first.weekday().num_days_from_monday() as i32;
                        let next_m = if month == 12 {
                            NaiveDate::from_ymd_opt(year + 1, 1, 1)
                        } else {
                            NaiveDate::from_ymd_opt(year, month + 1, 1)
                        };
                        let days_in_month = next_m
                            .map(|nm| (nm - first).num_days() as u32)
                            .unwrap_or(30);

                        for d in 1..=days_in_month {
                            let idx = start_col + (d as i32 - 1);
                            let row = idx / 7;
                            let col = idx % 7;
                            let cell = RectF::new(
                                inner.x + col as f32 * cw,
                                inner.y + 76.0 + row as f32 * 40.0,
                                cw,
                                38.0,
                            );
                            let cur_date = NaiveDate::from_ymd_opt(year, month, d);
                            let is_today = cur_date == Some(today);
                            if is_today {
                                c.fill_rounded_rect(cell.inset(2.0, 2.0), 10.0, theme.accent);
                            }
                            let tc = if is_today {
                                Color::rgba(1.0, 1.0, 1.0, 0.98)
                            } else {
                                theme.text
                            };
                            c.draw_text(
                                &d.to_string(),
                                RectF::new(cell.x, cell.y + 3.0, cell.w, 18.0),
                                13.0,
                                if is_today { TextWeight::Bold } else { TextWeight::Medium },
                                tc,
                                TextAlign::Center,
                            );
                            if cfg.calendar.show_lunar {
                                if let Some(ld) = cur_date.and_then(solar_to_lunar) {
                                    let lc = if is_today {
                                        Color::rgba(1.0, 1.0, 1.0, 0.85)
                                    } else if ld.festival.is_some() {
                                        theme.danger
                                    } else {
                                        theme.text_tertiary
                                    };
                                    c.draw_text(
                                        &ld.short_label,
                                        RectF::new(cell.x, cell.y + 20.0, cell.w, 14.0),
                                        9.5,
                                        TextWeight::Normal,
                                        lc,
                                        TextAlign::Center,
                                    );
                                }
                            }
                        }
                    }
                }
                ActivePopover::Notifications { .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    c.draw_text(
                        "通知中心",
                        RectF::new(inner.x, inner.y, 100.0, 22.0),
                        14.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let clr_r = RectF::new(inner.right() - 156.0, inner.y - 1.0, 72.0, 24.0);
                    let dnd_r = RectF::new(inner.right() - 78.0, inner.y - 1.0, 78.0, 24.0);
                    if !snap.notifications.is_empty() {
                        draw_pill_button(
                            c,
                            clr_r,
                            "全部清除",
                            false,
                            hover_pos.is_some_and(|(x, y)| clr_r.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: clr_r,
                            action: AppAction::NotifClearAll,
                        });
                    }
                    draw_pill_button(
                        c,
                        dnd_r,
                        if cfg.notifications.dnd { "勿扰中" } else { "勿扰模式" },
                        cfg.notifications.dnd,
                        hover_pos.is_some_and(|(x, y)| dnd_r.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: dnd_r,
                        action: AppAction::ToggleDnd,
                    });

                    let list_top = inner.y + 34.0;
                    let list_h = inner.h - 36.0;
                    if snap.notifications.is_empty() {
                        c.draw_text(
                            "暂无未读系统通知",
                            RectF::new(inner.x, inner.y + 135.0, inner.w, 30.0),
                            13.0,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Center,
                        );
                    } else {
                        let total_h = snap.notifications.len() as f32 * 54.0;
                        notif_max_scroll = (total_h - list_h).max(0.0);
                        let scroll = notif_scroll.clamp(0.0, notif_max_scroll);

                        for (idx, n) in snap.notifications.iter().enumerate() {
                            let y = list_top + idx as f32 * 54.0 - scroll;
                            if y + 48.0 < list_top || y > inner.bottom() - 4.0 {
                                continue;
                            }
                            let row = RectF::new(inner.x, y, inner.w - 4.0, 48.0);
                            let hov = hover_pos.is_some_and(|(px, py)| row.contains(px, py));
                            c.fill_rounded_rect(
                                row,
                                12.0,
                                if hov { theme.surface_card_hover } else { theme.surface_card },
                            );
                            c.draw_text_ex(
                                &format!("{} · {}", n.app_name, n.title),
                                RectF::new(row.x + 11.0, row.y + 6.0, row.w - 42.0, 18.0),
                                12.0,
                                TextWeight::SemiBold,
                                theme.text,
                                TextAlign::Left,
                                false,
                                true,
                            );
                            c.draw_text_ex(
                                &n.body,
                                RectF::new(row.x + 11.0, row.y + 25.0, row.w - 42.0, 16.0),
                                11.0,
                                TextWeight::Normal,
                                theme.text_muted,
                                TextAlign::Left,
                                false,
                                true,
                            );
                            let x_btn = RectF::new(row.right() - 28.0, row.cy() - 10.0, 20.0, 20.0);
                            let hov_x = hover_pos.is_some_and(|(px, py)| x_btn.contains(px, py));
                            c.fill_circle(
                                x_btn.cx(),
                                x_btn.cy(),
                                9.0,
                                if hov_x { theme.danger } else { theme.surface_card_hover },
                            );
                            c.draw_text(
                                "×",
                                x_btn,
                                12.0,
                                TextWeight::Bold,
                                if hov_x {
                                    Color::rgba(1.0, 1.0, 1.0, 0.98)
                                } else {
                                    theme.text_muted
                                },
                                TextAlign::Center,
                            );
                            hits.push(Hit {
                                rect: x_btn.inset(-6.0, -6.0),
                                action: AppAction::NotifDismiss(n.id),
                            });
                        }
                    }
                }
                ActivePopover::Tray { .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    let is_grid = cfg.tray.view_mode == "grid";

                    // Header: Title + live count pill + List/Grid toggle + Refresh
                    c.draw_text(
                        "后台托盘",
                        RectF::new(inner.x, inner.y, 72.0, 24.0),
                        14.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let cnt_r = RectF::new(inner.x + 70.0, inner.y + 3.0, 30.0, 18.0);
                    c.fill_rounded_rect(cnt_r, 9.0, theme.accent.with_alpha(if theme.dark { 0.25 } else { 0.14 }));
                    c.draw_text(
                        &snap.tray_items.len().to_string(),
                        cnt_r,
                        10.5,
                        TextWeight::Bold,
                        theme.accent,
                        TextAlign::Center,
                    );

                    let native_btn = RectF::new(inner.right() - 168.0, inner.y, 44.0, 23.0);
                    let list_btn = RectF::new(inner.right() - 120.0, inner.y, 44.0, 23.0);
                    let grid_btn = RectF::new(inner.right() - 72.0, inner.y, 44.0, 23.0);
                    let ref_btn = RectF::new(inner.right() - 24.0, inner.y, 24.0, 23.0);
                    draw_pill_button(
                        c,
                        native_btn,
                        "原生",
                        false,
                        hover_pos.is_some_and(|(x, y)| native_btn.contains(x, y)),
                        theme,
                    );
                    draw_pill_button(
                        c,
                        list_btn,
                        "列表",
                        !is_grid,
                        hover_pos.is_some_and(|(x, y)| list_btn.contains(x, y)),
                        theme,
                    );
                    draw_pill_button(
                        c,
                        grid_btn,
                        "网格",
                        is_grid,
                        hover_pos.is_some_and(|(x, y)| grid_btn.contains(x, y)),
                        theme,
                    );
                    draw_pill_button(
                        c,
                        ref_btn,
                        "↻",
                        false,
                        hover_pos.is_some_and(|(x, y)| ref_btn.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: native_btn,
                        action: AppAction::OpenNativeTray,
                    });
                    hits.push(Hit {
                        rect: list_btn,
                        action: AppAction::SetTrayViewMode("list".into()),
                    });
                    hits.push(Hit {
                        rect: grid_btn,
                        action: AppAction::SetTrayViewMode("grid".into()),
                    });
                    hits.push(Hit {
                        rect: ref_btn,
                        action: AppAction::RefreshAll,
                    });

                    let vp_top = inner.y + 32.0;
                    let vp_bottom = inner.bottom() - 24.0;
                    let vp_h = (vp_bottom - vp_top).max(60.0);
                    let mut hovered_tip: Option<String> = None;

                    // Partition tray items: hidden (unpinned) apps FIRST so clicking the tray chevron
                    // surfaces hidden icons immediately, followed by pinned MenuBar icons so users
                    // can unpin any icon in one click!
                    let mut hidden_items = Vec::new();
                    let mut pinned_items = Vec::new();
                    for it in &snap.tray_items {
                        if cfg.tray.is_pinned(&it.pin_key()) {
                            pinned_items.push(it);
                        } else {
                            hidden_items.push(it);
                        }
                    }

                    if snap.tray_items.is_empty() {
                        c.draw_text(
                            "暂无后台托盘应用",
                            RectF::new(inner.x, vp_top + 88.0, inner.w, 26.0),
                            12.5,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Center,
                        );
                    } else if is_grid {
                        // 4-column sleek macOS icon grid (hidden icons first, pinned icons marked with accent badge)
                        let ordered: Vec<(&macdesk_core::state::TrayAppItem, bool)> = hidden_items
                            .iter()
                            .map(|&it| (it, false))
                            .chain(pinned_items.iter().map(|&it| (it, true)))
                            .collect();
                        let cols = 4usize;
                        let gap = 7.0f32;
                        let tile_w = (inner.w - 8.0 - gap * (cols as f32 - 1.0)) / cols as f32;
                        let tile_h = 68.0f32;
                        let rows_cnt = ordered.len().div_ceil(cols);
                        let total_h = rows_cnt as f32 * (tile_h + gap);
                        tray_max_scroll = (total_h - vp_h).max(0.0);
                        let scroll = tray_scroll.clamp(0.0, tray_max_scroll);

                        for (idx, (it, is_pinned)) in ordered.iter().enumerate() {
                            let row = idx / cols;
                            let col = idx % cols;
                            let r = RectF::new(
                                inner.x + col as f32 * (tile_w + gap),
                                vp_top + row as f32 * (tile_h + gap) - scroll,
                                tile_w,
                                tile_h,
                            );
                            if r.bottom() < vp_top + 4.0 || r.y > vp_bottom - 4.0 {
                                continue;
                            }
                            let hov = hover_pos.is_some_and(|(x, y)| r.contains(x, y));
                            let pin_r = RectF::new(r.right() - 22.0, r.y + 3.0, 19.0, 15.0);
                            let hov_pin = hover_pos.is_some_and(|(x, y)| pin_r.contains(x, y));
                            if hov {
                                hovered_tip = Some(if hov_pin {
                                    if *is_pinned {
                                        format!("取消顶栏常驻：{}", it.title)
                                    } else {
                                        format!("常驻到顶部菜单栏右侧：{}", it.title)
                                    }
                                } else {
                                    it.tooltip.clone()
                                });
                            }
                            c.fill_rounded_rect(
                                r,
                                12.0,
                                if hov { theme.surface_card_hover } else { theme.surface_card },
                            );
                            if hov || *is_pinned {
                                c.stroke_rounded_rect(
                                    r,
                                    12.0,
                                    theme.accent.with_alpha(if hov { 0.55 } else { 0.28 }),
                                    1.0,
                                );
                            }
                            let icon_r = RectF::new(r.cx() - 13.0, r.y + 12.0, 26.0, 26.0);
                            draw_tray_icon(c, gpu, icon_r, &it.icon_key, &it.title, it.is_system, theme);
                            c.draw_text_ex(
                                &it.title,
                                RectF::new(r.x + 4.0, r.y + 44.0, r.w - 8.0, 18.0),
                                10.5,
                                TextWeight::Medium,
                                theme.text,
                                TextAlign::Center,
                                false,
                                true,
                            );

                            // Compact top-right Pin/Unpin badge (always visible when pinned or hovered)
                            if *is_pinned || hov {
                                let pbg = if *is_pinned {
                                    theme.accent.with_alpha(if hov_pin { 0.95 } else { 0.80 })
                                } else if hov_pin {
                                    theme.accent.with_alpha(0.32)
                                } else {
                                    theme.glass_hover
                                };
                                let pfg = if *is_pinned {
                                    Color::rgba(1.0, 1.0, 1.0, 0.98)
                                } else {
                                    theme.text_muted
                                };
                                c.fill_rounded_rect(pin_r, 5.0, pbg);
                                c.draw_text(
                                    "顶",
                                    pin_r,
                                    9.0,
                                    TextWeight::Bold,
                                    pfg,
                                    TextAlign::Center,
                                );
                            }
                            // Push pin button hit BEFORE tile hit so clicking `顶` toggles pin cleanly!
                            hits.push(Hit {
                                rect: pin_r.inset(-2.0, -2.0),
                                action: AppAction::TogglePinTrayItem(it.pin_key()),
                            });
                            hits.push(Hit {
                                rect: r,
                                action: AppAction::TrayClick {
                                    item: (*it).clone(),
                                    right_click: false,
                                },
                            });
                            right_hits.push(Hit {
                                rect: r,
                                action: AppAction::TrayClick {
                                    item: (*it).clone(),
                                    right_click: true,
                                },
                            });
                        }

                        // Thin macOS scrollbar thumb if scrollable
                        if tray_max_scroll > 1.0 {
                            let sb_h = (vp_h * (vp_h / total_h)).clamp(24.0, vp_h * 0.8);
                            let sb_y = vp_top + (scroll / tray_max_scroll) * (vp_h - sb_h);
                            c.fill_rounded_rect(
                                RectF::new(inner.right() - 3.0, sb_y, 3.0, sb_h),
                                1.5,
                                theme.text_tertiary.with_alpha(0.45),
                            );
                        }
                    } else {
                        // Grouped List view: hidden icons first, then a crisp section for MenuBar-pinned icons
                        enum TrayEntry<'a> {
                            Section(String),
                            App(&'a macdesk_core::state::TrayAppItem, bool),
                        }
                        let mut list_rows: Vec<TrayEntry<'_>> =
                            Vec::with_capacity(snap.tray_items.len() + 2);
                        if !pinned_items.is_empty() && !hidden_items.is_empty() {
                            list_rows.push(TrayEntry::Section(format!(
                                "隐藏托盘 ({})",
                                hidden_items.len()
                            )));
                        }
                        for &it in &hidden_items {
                            list_rows.push(TrayEntry::App(it, false));
                        }
                        if !pinned_items.is_empty() {
                            list_rows.push(TrayEntry::Section(format!(
                                "已常驻顶栏右侧 ({})",
                                pinned_items.len()
                            )));
                            for &it in &pinned_items {
                                list_rows.push(TrayEntry::App(it, true));
                            }
                        }

                        let mut total_h = 0.0f32;
                        for entry in &list_rows {
                            total_h += match entry {
                                TrayEntry::Section(_) => 22.0,
                                TrayEntry::App(_, _) => 40.0,
                            };
                        }
                        tray_max_scroll = (total_h - vp_h).max(0.0);
                        let scroll = tray_scroll.clamp(0.0, tray_max_scroll);

                        let mut cur_y = vp_top - scroll;
                        for entry in &list_rows {
                            match entry {
                                TrayEntry::Section(label) => {
                                    let sec_h = 22.0f32;
                                    if cur_y + sec_h >= vp_top && cur_y <= vp_bottom - 4.0 {
                                        c.draw_text(
                                            label,
                                            RectF::new(inner.x + 4.0, cur_y + 2.0, inner.w - 12.0, 16.0),
                                            10.2,
                                            TextWeight::SemiBold,
                                            theme.text_muted,
                                            TextAlign::Left,
                                        );
                                    }
                                    cur_y += sec_h;
                                }
                                TrayEntry::App(it, is_pinned) => {
                                    let row_h = 36.0f32;
                                    let y = cur_y;
                                    cur_y += row_h + 4.0;
                                    if y + row_h < vp_top + 4.0 || y > vp_bottom - 4.0 {
                                        continue;
                                    }
                                    let row = RectF::new(inner.x, y, inner.w - 6.0, row_h);
                                    let pin_r = RectF::new(row.right() - 56.0, row.cy() - 10.5, 50.0, 21.0);
                                    let hov = hover_pos.is_some_and(|(x, y)| row.contains(x, y));
                                    let hov_pin = hover_pos.is_some_and(|(x, y)| pin_r.contains(x, y));
                                    if hov {
                                        hovered_tip = Some(if hov_pin {
                                            if *is_pinned {
                                                format!("点击取消顶栏常驻：{}", it.title)
                                            } else {
                                                format!("点击将「{}」常驻到顶栏右侧", it.title)
                                            }
                                        } else {
                                            it.tooltip.clone()
                                        });
                                    }
                                    c.fill_rounded_rect(
                                        row,
                                        10.0,
                                        if hov { theme.surface_card_hover } else { theme.surface_card },
                                    );
                                    if hov {
                                        c.stroke_rounded_rect(row, 10.0, theme.accent.with_alpha(0.42), 0.9);
                                    }
                                    let icon_r = RectF::new(row.x + 9.0, row.cy() - 10.5, 21.0, 21.0);
                                    draw_tray_icon(
                                        c,
                                        gpu,
                                        icon_r,
                                        &it.icon_key,
                                        &it.title,
                                        it.is_system,
                                        theme,
                                    );

                                    let text_w = (row.w - 38.0 - 62.0).max(60.0);
                                    if it.status.is_empty() {
                                        c.draw_text_ex(
                                            &it.title,
                                            RectF::new(row.x + 38.0, row.y, text_w, row.h),
                                            12.2,
                                            TextWeight::Medium,
                                            theme.text,
                                            TextAlign::Left,
                                            false,
                                            true,
                                        );
                                    } else {
                                        c.draw_text_ex(
                                            &it.title,
                                            RectF::new(row.x + 38.0, row.y + 3.0, text_w, 16.0),
                                            11.8,
                                            TextWeight::SemiBold,
                                            theme.text,
                                            TextAlign::Left,
                                            false,
                                            true,
                                        );
                                        c.draw_text_ex(
                                            &it.status,
                                            RectF::new(row.x + 38.0, row.y + 19.0, text_w, 14.0),
                                            10.2,
                                            TextWeight::Normal,
                                            theme.text_muted,
                                            TextAlign::Left,
                                            false,
                                            true,
                                        );
                                    }

                                    // 1-click Pin to MenuBar / Unpin pill button
                                    let pbg = if *is_pinned {
                                        theme.accent.with_alpha(if hov_pin { 0.92 } else { 0.78 })
                                    } else if hov_pin {
                                        theme.accent.with_alpha(0.24)
                                    } else {
                                        theme.glass_hover
                                    };
                                    let pfg = if *is_pinned {
                                        Color::rgba(1.0, 1.0, 1.0, 0.98)
                                    } else if hov_pin {
                                        theme.accent
                                    } else {
                                        theme.text_muted
                                    };
                                    c.fill_rounded_rect(pin_r, 8.0, pbg);
                                    c.draw_text(
                                        if *is_pinned { "已顶栏" } else { "置顶栏" },
                                        pin_r,
                                        10.0,
                                        TextWeight::SemiBold,
                                        pfg,
                                        TextAlign::Center,
                                    );

                                    // Pin hit BEFORE row hit!
                                    hits.push(Hit {
                                        rect: pin_r,
                                        action: AppAction::TogglePinTrayItem(it.pin_key()),
                                    });
                                    hits.push(Hit {
                                        rect: row,
                                        action: AppAction::TrayClick {
                                            item: (*it).clone(),
                                            right_click: false,
                                        },
                                    });
                                    right_hits.push(Hit {
                                        rect: row,
                                        action: AppAction::TrayClick {
                                            item: (*it).clone(),
                                            right_click: true,
                                        },
                                    });
                                }
                            }
                        }

                        if tray_max_scroll > 1.0 {
                            let sb_h = (vp_h * (vp_h / total_h)).clamp(24.0, vp_h * 0.8);
                            let sb_y = vp_top + (scroll / tray_max_scroll) * (vp_h - sb_h);
                            c.fill_rounded_rect(
                                RectF::new(inner.right() - 3.0, sb_y, 3.0, sb_h),
                                1.5,
                                theme.text_tertiary.with_alpha(0.45),
                            );
                        }
                    }

                    // Bottom clean status/hint line
                    c.draw_line(
                        inner.x,
                        inner.bottom() - 20.0,
                        inner.right(),
                        inner.bottom() - 20.0,
                        theme.glass_divider.with_alpha(0.45),
                        0.7,
                    );
                    let footer = hovered_tip.unwrap_or_else(|| {
                        if tray_max_scroll > 1.0 {
                            "左键打开 | 右键菜单 | 点「置顶栏」常驻顶栏 | 滚轮翻页".into()
                        } else {
                            "左键打开应用 | 右键原托盘菜单 | 点「置顶栏」常驻顶栏".into()
                        }
                    });
                    c.draw_text_ex(
                        &footer,
                        RectF::new(inner.x, inner.bottom() - 17.0, inner.w, 16.0),
                        10.5,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Center,
                        false,
                        true,
                    );
                }
                ActivePopover::Battery { .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    c.draw_text(
                        "电池与外设电量",
                        RectF::new(inner.x, inner.y, 160.0, 24.0),
                        14.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let ref_btn = RectF::new(inner.right() - 26.0, inner.y, 26.0, 23.0);
                    draw_pill_button(
                        c,
                        ref_btn,
                        "↻",
                        false,
                        hover_pos.is_some_and(|(x, y)| ref_btn.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: ref_btn,
                        action: AppAction::RefreshPeripherals,
                    });

                    let mut ry = inner.y + 32.0;
                    // 1. Host Power / Laptop Battery card
                    if snap.stats.has_battery {
                        let card = RectF::new(inner.x, ry, inner.w, 60.0);
                        c.fill_rounded_rect(card, 12.0, theme.surface_card);
                        let col = battery_level_color(
                            snap.stats.battery_pct,
                            snap.stats.battery_charging,
                            true,
                            theme,
                        );
                        let icon_box = RectF::new(card.x + 10.0, card.cy() - 15.0, 30.0, 30.0);
                        c.fill_rounded_rect(icon_box, 9.0, col.with_alpha(0.16));
                        draw_peripheral_glyph(
                            c,
                            icon_box.cx(),
                            icon_box.cy(),
                            macdesk_core::state::PeripheralKind::Laptop,
                            col,
                        );
                        let st_txt = if snap.stats.battery_charging {
                            "本机电池 (正在充电)"
                        } else {
                            "本机电池 (电池供电)"
                        };
                        c.draw_text(
                            st_txt,
                            RectF::new(card.x + 48.0, card.y + 9.0, card.w - 110.0, 18.0),
                            12.2,
                            TextWeight::SemiBold,
                            theme.text,
                            TextAlign::Left,
                        );
                        c.draw_text(
                            &format!("{}%", snap.stats.battery_pct),
                            RectF::new(card.right() - 62.0, card.y + 8.0, 50.0, 20.0),
                            13.5,
                            TextWeight::Bold,
                            col,
                            TextAlign::Right,
                        );
                        let pb = RectF::new(card.x + 48.0, card.y + 38.0, card.w - 60.0, 6.0);
                        c.fill_rounded_rect(pb, 3.0, theme.slider_track);
                        c.fill_rounded_rect(
                            RectF::new(
                                pb.x,
                                pb.y,
                                pb.w * (snap.stats.battery_pct as f32 / 100.0).clamp(0.02, 1.0),
                                pb.h,
                            ),
                            3.0,
                            col,
                        );
                        ry += 68.0;
                    } else {
                        let ac = RectF::new(inner.x, ry, inner.w, 30.0);
                        c.fill_rounded_rect(ac, 9.0, theme.surface_card);
                        c.draw_text(
                            "⚡ 本机电源：桌面交流电源供电",
                            RectF::new(ac.x + 12.0, ac.y, ac.w - 24.0, ac.h),
                            11.5,
                            TextWeight::Medium,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                        ry += 38.0;
                    }

                    // 2. Connected wireless peripherals
                    let connected: Vec<_> =
                        snap.peripherals.iter().filter(|p| p.connected).collect();
                    let offline: Vec<_> =
                        snap.peripherals.iter().filter(|p| !p.connected).collect();

                    if connected.is_empty() && offline.is_empty() {
                        let empty_r = RectF::new(inner.x, ry + 6.0, inner.w, 72.0);
                        c.fill_rounded_rect(empty_r, 12.0, theme.surface_card);
                        c.draw_text(
                            "暂未检测到无线外设电量",
                            RectF::new(empty_r.x + 12.0, empty_r.y + 14.0, empty_r.w - 24.0, 20.0),
                            12.5,
                            TextWeight::SemiBold,
                            theme.text,
                            TextAlign::Center,
                        );
                        c.draw_text_ex(
                            "连接蓝牙、2.4G 无线键鼠、耳机或手柄后将自动显示",
                            RectF::new(empty_r.x + 12.0, empty_r.y + 38.0, empty_r.w - 24.0, 20.0),
                            10.6,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Center,
                            false,
                            true,
                        );
                    } else {
                        if !connected.is_empty() {
                            c.draw_text(
                                &format!("已连接无线外设 ({})", connected.len()),
                                RectF::new(inner.x + 2.0, ry, inner.w - 4.0, 16.0),
                                10.5,
                                TextWeight::SemiBold,
                                theme.text_muted,
                                TextAlign::Left,
                            );
                            ry += 20.0;
                            for dev in connected.iter().take(5) {
                                let card = RectF::new(inner.x, ry, inner.w, 50.0);
                                c.fill_rounded_rect(card, 11.0, theme.surface_card);
                                let col = battery_level_color(dev.percent, dev.charging, true, theme);
                                let icon_box = RectF::new(card.x + 10.0, card.cy() - 14.0, 28.0, 28.0);
                                c.fill_rounded_rect(icon_box, 8.0, col.with_alpha(0.16));
                                draw_peripheral_glyph(c, icon_box.cx(), icon_box.cy(), dev.kind, col);
                                c.draw_text_ex(
                                    &dev.name,
                                    RectF::new(card.x + 46.0, card.y + 7.0, card.w - 134.0, 18.0),
                                    12.0,
                                    TextWeight::SemiBold,
                                    theme.text,
                                    TextAlign::Left,
                                    false,
                                    true,
                                );
                                let badge_r = RectF::new(card.right() - 84.0, card.y + 8.0, 32.0, 16.0);
                                c.fill_rounded_rect(badge_r, 5.0, theme.glass_hover);
                                c.draw_text(
                                    &dev.source,
                                    badge_r,
                                    9.5,
                                    TextWeight::Medium,
                                    theme.text_muted,
                                    TextAlign::Center,
                                );
                                c.draw_text(
                                    &format!("{}%", dev.percent),
                                    RectF::new(card.right() - 48.0, card.y + 7.0, 38.0, 18.0),
                                    12.5,
                                    TextWeight::Bold,
                                    col,
                                    TextAlign::Right,
                                );
                                let pb = RectF::new(card.x + 46.0, card.y + 33.0, card.w - 56.0, 5.5);
                                c.fill_rounded_rect(pb, 2.75, theme.slider_track);
                                c.fill_rounded_rect(
                                    RectF::new(
                                        pb.x,
                                        pb.y,
                                        pb.w * (dev.percent as f32 / 100.0).clamp(0.02, 1.0),
                                        pb.h,
                                    ),
                                    2.75,
                                    col,
                                );
                                ry += 56.0;
                            }
                        }
                        if !offline.is_empty() {
                            c.draw_text(
                                "休眠 / 未连接（上次记录电量）",
                                RectF::new(inner.x + 2.0, ry + 2.0, inner.w - 4.0, 16.0),
                                10.2,
                                TextWeight::SemiBold,
                                theme.text_tertiary,
                                TextAlign::Left,
                            );
                            ry += 22.0;
                            for dev in offline.iter().take(3) {
                                let row = RectF::new(inner.x, ry, inner.w, 34.0);
                                c.fill_rounded_rect(row, 9.0, theme.surface_card.with_alpha(0.65));
                                draw_peripheral_glyph(
                                    c,
                                    row.x + 20.0,
                                    row.cy(),
                                    dev.kind,
                                    theme.text_tertiary,
                                );
                                c.draw_text_ex(
                                    &format!("{} ({})", dev.name, dev.source),
                                    RectF::new(row.x + 36.0, row.y, row.w - 110.0, row.h),
                                    11.2,
                                    TextWeight::Medium,
                                    theme.text_muted,
                                    TextAlign::Left,
                                    false,
                                    true,
                                );
                                c.draw_text(
                                    &format!("上次 {}%", dev.percent),
                                    RectF::new(row.right() - 72.0, row.y, 62.0, row.h),
                                    10.5,
                                    TextWeight::Medium,
                                    theme.text_tertiary,
                                    TextAlign::Right,
                                );
                                ry += 40.0;
                            }
                        }
                    }

                    c.draw_line(
                        inner.x,
                        inner.bottom() - 19.0,
                        inner.right(),
                        inner.bottom() - 19.0,
                        theme.glass_divider.with_alpha(0.45),
                        0.7,
                    );
                    c.draw_text(
                        "纯原生零冲突读取 | 低于 15% 灵动岛自动提醒",
                        RectF::new(inner.x, inner.bottom() - 16.0, inner.w, 15.0),
                        10.2,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Center,
                    );
                }
                ActivePopover::AiQuota { .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    let customize = RectF::new(inner.x + 164.0, inner.y - 1.0, 58.0, 24.0);
                    draw_pill_button(c, customize, "自定义", false, hover_pos.is_some_and(|(x,y)| customize.contains(x,y)), theme);
                    hits.push(Hit { rect: customize, action: AppAction::OpenAiDisplaySettings });
                    c.draw_text(
                        "✦ AI 额度监控中心",
                        RectF::new(inner.x, inner.y, 160.0, 22.0),
                        14.2,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let add_r = RectF::new(inner.right() - 208.0, inner.y - 1.0, 72.0, 24.0);
                    draw_pill_button(
                        c,
                        add_r,
                        "+ 中转站",
                        false,
                        hover_pos.is_some_and(|(x, y)| add_r.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: add_r,
                        action: AppAction::OpenRelayEditor(None),
                    });

                    let mode_r = RectF::new(inner.right() - 130.0, inner.y - 1.0, 62.0, 24.0);
                    let mode_lbl = if cfg.ai_quota.show_used_pct {
                        "已用%"
                    } else {
                        "剩余%"
                    };
                    draw_pill_button(
                        c,
                        mode_r,
                        mode_lbl,
                        !cfg.ai_quota.show_used_pct,
                        hover_pos.is_some_and(|(x, y)| mode_r.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: mode_r,
                        action: AppAction::ToggleAiShowUsedPct,
                    });

                    let ref_r = RectF::new(inner.right() - 62.0, inner.y - 1.0, 62.0, 24.0);
                    draw_pill_button(
                        c,
                        ref_r,
                        "刷新",
                        false,
                        hover_pos.is_some_and(|(x, y)| ref_r.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: ref_r,
                        action: AppAction::RefreshAll,
                    });

                    c.draw_text_ex(
                        "自动识别本机已登录 AGY / Codex / Claude / Copilot，支持添加 New-API 等中转站余额",
                        RectF::new(inner.x, inner.y + 25.0, inner.w, 16.0),
                        10.0,
                        TextWeight::Normal,
                        theme.text_tertiary,
                        TextAlign::Left,
                        false,
                        true,
                    );

                    if snap.ai_quota.providers.is_empty() {
                        c.draw_text_ex(
                            if snap.ai_quota.all_providers.is_empty() {
                                "暂未发现本机已登录的 Claude / Codex / Antigravity / Copilot。\n在对应 CLI 或客户端登录后将自动识别并读取本地额度。"
                            } else { "额度来源均已隐藏。\n点击上方「自定义」可恢复显示。" },
                            RectF::new(inner.x, inner.y + 66.0, inner.w, 72.0),
                            11.8,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Center,
                            true,
                            true,
                        );
                    } else {
                        let mut cy = inner.y + 48.0;
                        for p in snap.ai_quota.providers.iter().take(6) {
                            let has_bar = p.used_pct.is_some();
                            let card_h = if has_bar { 74.0 } else { 58.0 };
                            let card = RectF::new(inner.x, cy, inner.w, card_h);
                            c.fill_rounded_rect(card, 12.0, theme.surface_card);

                            let (badge_txt, badge_col) = if p.source_kind == "relay" {
                                if p.status == "error" {
                                    ("失败".into(), theme.danger)
                                } else if let Some(rem) = p.remaining_usd {
                                    let sym = if p.plan_type == "CNY" { "¥" } else { "$" };
                                    (
                                        format!("余 {sym}{rem:.2}"),
                                        if p.status == "low" { theme.danger } else { theme.success },
                                    )
                                } else {
                                    ("中转站".into(), theme.accent)
                                }
                            } else if p.logged_in {
                                let txt = if !p.plan_type.is_empty()
                                    && p.plan_type != "已登录"
                                    && p.plan_type != "LOCAL"
                                {
                                    format!("已登录 {}", p.plan_type)
                                } else {
                                    "已登录".into()
                                };
                                (txt, theme.success)
                            } else if !p.plan_type.is_empty() {
                                (p.plan_type.clone(), theme.accent)
                            } else {
                                ("就绪".into(), theme.accent)
                            };
                            let badge_w = (badge_txt.chars().count() as f32 * 8.6 + 16.0).clamp(48.0, 114.0);
                            let badge_r = RectF::new(card.right() - badge_w - 10.0, card.y + 8.0, badge_w, 18.0);
                            c.fill_rounded_rect(badge_r, 9.0, badge_col.with_alpha(0.16));
                            c.draw_text(
                                &badge_txt,
                                badge_r,
                                9.8,
                                TextWeight::SemiBold,
                                badge_col,
                                TextAlign::Center,
                            );

                            let title_txt = if !p.model.is_empty() && p.model != p.label {
                                format!("{} | {}", p.label, p.model)
                            } else {
                                p.label.clone()
                            };
                            c.draw_text_ex(
                                &title_txt,
                                RectF::new(card.x + 12.0, card.y + 8.0, card.w - badge_w - 28.0, 18.0),
                                12.4,
                                TextWeight::SemiBold,
                                theme.text,
                                TextAlign::Left,
                                false,
                                true,
                            );
                            c.draw_text_ex(
                                &p.detail,
                                RectF::new(card.x + 12.0, card.y + 29.0, card.w - 24.0, 17.0),
                                10.8,
                                TextWeight::Normal,
                                theme.text_muted,
                                TextAlign::Left,
                                false,
                                true,
                            );

                            if let Some(u) = p.used_pct {
                                let rem = p.remaining_pct.unwrap_or((100.0 - u).clamp(0.0, 100.0));
                                let (disp_pct, bar_col, pct_lbl) = if cfg.ai_quota.show_used_pct {
                                    (
                                        u,
                                        if p.status == "low" { theme.danger } else { theme.purple },
                                        format!("已用 {:.0}%", u),
                                    )
                                } else {
                                    let col = if p.status == "low" || rem <= 20.0 {
                                        theme.danger
                                    } else if rem <= 50.0 {
                                        theme.warn
                                    } else {
                                        theme.success
                                    };
                                    (rem, col, format!("剩余 {:.0}%", rem))
                                };
                                let pb = RectF::new(card.x + 12.0, card.y + 54.0, card.w - 86.0, 5.0);
                                c.fill_rounded_rect(pb, 2.5, theme.slider_track);
                                c.fill_rounded_rect(
                                    RectF::new(
                                        pb.x,
                                        pb.y,
                                        pb.w * (disp_pct as f32 / 100.0).clamp(0.0, 1.0),
                                        pb.h,
                                    ),
                                    2.5,
                                    bar_col,
                                );
                                c.draw_text(
                                    &pct_lbl,
                                    RectF::new(pb.right() + 6.0, card.y + 48.0, 60.0, 16.0),
                                    10.2,
                                    TextWeight::SemiBold,
                                    bar_col,
                                    TextAlign::Right,
                                );
                            }
                            cy += card_h + 8.0;
                        }
                    }
                }
                ActivePopover::Downloads { .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    c.draw_text(
                        "最近下载",
                        RectF::new(inner.x, inner.y, 120.0, 22.0),
                        14.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let open_dir = RectF::new(inner.right() - 80.0, inner.y - 1.0, 80.0, 24.0);
                    draw_pill_button(
                        c,
                        open_dir,
                        "打开目录",
                        false,
                        hover_pos.is_some_and(|(x, y)| open_dir.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: open_dir,
                        action: AppAction::OpenDownloadsFolder,
                    });

                    for (idx, p) in snap.downloads.iter().take(7).enumerate() {
                        let row =
                            RectF::new(inner.x, inner.y + 34.0 + idx as f32 * 38.0, inner.w, 34.0);
                        let hov = hover_pos.is_some_and(|(x, y)| row.contains(x, y));
                        c.fill_rounded_rect(
                            row,
                            10.0,
                            if hov { theme.surface_card_hover } else { theme.surface_card },
                        );
                        let name = Path::new(p).file_name().and_then(|s| s.to_str()).unwrap_or(p);
                        c.draw_text_ex(
                            name,
                            row.inset(12.0, 0.0),
                            12.0,
                            TextWeight::Medium,
                            theme.text,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        hits.push(Hit {
                            rect: row,
                            action: AppAction::LaunchPath(p.clone()),
                        });
                    }
                }
                ActivePopover::FolderBox { title, path, items, .. } => {
                    let inner = panel.inset(14.0, 14.0);
                    // 标题带上条目数，一眼就知道这个文件夹里有多少东西（最多列出 12 项）。
                    let head = if items.is_empty() {
                        title.clone()
                    } else {
                        format!("{title} · {} 项", items.len())
                    };
                    c.draw_text_ex(
                        &head,
                        RectF::new(inner.x, inner.y, inner.w - 92.0, 22.0),
                        14.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    let open_dir = RectF::new(inner.right() - 82.0, inner.y - 1.0, 82.0, 24.0);
                    draw_pill_button(
                        c,
                        open_dir,
                        "打开目录",
                        false,
                        hover_pos.is_some_and(|(x, y)| open_dir.contains(x, y)),
                        theme,
                    );
                    hits.push(Hit {
                        rect: open_dir,
                        action: AppAction::LaunchPath(path.clone()),
                    });

                    if items.is_empty() {
                        c.draw_text(
                            "该收纳盒目录当前为空",
                            RectF::new(inner.x, inner.y + 44.0, inner.w, 60.0),
                            12.0,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Center,
                        );
                    } else {
                        for (idx, (p, is_dir)) in items.iter().take(12).enumerate() {
                            let is_dir = *is_dir;
                            let row = RectF::new(inner.x, inner.y + 34.0 + idx as f32 * 36.0, inner.w, 32.0);
                            let hov = hover_pos.is_some_and(|(x, y)| row.contains(x, y));
                            c.fill_rounded_rect(
                                row,
                                9.0,
                                if hov { theme.surface_card_hover } else { theme.surface_card },
                            );
                            let badge = RectF::new(row.x + 8.0, row.cy() - 9.0, 28.0, 18.0);
                            c.fill_rounded_rect(
                                badge,
                                5.0,
                                if is_dir {
                                    theme.accent.with_alpha(0.18)
                                } else {
                                    theme.purple.with_alpha(0.16)
                                },
                            );
                            c.draw_text(
                                if is_dir { "夹" } else { "件" },
                                badge,
                                9.8,
                                TextWeight::Bold,
                                if is_dir { theme.accent } else { theme.purple },
                                TextAlign::Center,
                            );
                            let name = Path::new(p).file_name().and_then(|s| s.to_str()).unwrap_or(p);
                            c.draw_text_ex(
                                name,
                                RectF::new(badge.right() + 8.0, row.y, row.w - 48.0, row.h),
                                11.8,
                                TextWeight::Medium,
                                theme.text,
                                TextAlign::Left,
                                false,
                                true,
                            );
                            hits.push(Hit {
                                rect: row,
                                action: AppAction::LaunchPath(p.clone()),
                            });
                            right_hits.push(Hit {
                                rect: row,
                                action: AppAction::ShowInFolder(p.clone()),
                            });
                        }
                    }
                }
                ActivePopover::PowerMenu { .. } => {
                    let inner = panel.inset(16.0, 15.0);
                    let now = Local::now();
                    let wd = match now.format("%u").to_string().as_str() {
                        "1" => "周一",
                        "2" => "周二",
                        "3" => "周三",
                        "4" => "周四",
                        "5" => "周五",
                        "6" => "周六",
                        _ => "周日",
                    };

                    // 1. Minimal User & Clock Header
                    let av_cx = inner.x + 17.0;
                    let av_cy = inner.y + 18.0;
                    c.fill_circle(av_cx, av_cy, 17.0, theme.accent);
                    let initial = username
                        .chars()
                        .next()
                        .unwrap_or('U')
                        .to_uppercase()
                        .to_string();
                    c.draw_text(
                        &initial,
                        RectF::new(av_cx - 17.0, av_cy - 17.0, 34.0, 34.0),
                        14.0,
                        TextWeight::Bold,
                        Color::rgba(1.0, 1.0, 1.0, 0.98),
                        TextAlign::Center,
                    );

                    c.draw_text_ex(
                        &username,
                        RectF::new(inner.x + 44.0, inner.y + 1.0, 160.0, 19.0),
                        14.0,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    c.draw_text_ex(
                        &format!("{} {}  ·  {}", now.format("%m月%d日"), wd, now.format("%H:%M")),
                        RectF::new(inner.x + 44.0, inner.y + 20.0, 175.0, 16.0),
                        11.0,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                        false,
                        true,
                    );

                    if !snap.notifications.is_empty() {
                        let nb = RectF::new(inner.right() - 78.0, inner.y + 6.0, 78.0, 24.0);
                        draw_pill_button(
                            c,
                            nb,
                            &format!("通知 · {}", snap.notifications.len()),
                            false,
                            hover_pos.is_some_and(|(x, y)| nb.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: nb,
                            action: AppAction::ToggleNotifications(log_screen_w - 220.0),
                        });
                    } else {
                        let badge = RectF::new(inner.right() - 70.0, inner.y + 7.0, 70.0, 22.0);
                        c.fill_rounded_rect(badge, 11.0, theme.surface_card);
                        c.draw_text(
                            "快捷电源",
                            badge,
                            10.5,
                            TextWeight::Medium,
                            theme.text_muted,
                            TextAlign::Center,
                        );
                    }

                    // 2. Power Tiles: Lock / Sleep / Hibernate / Restart / Shutdown
                    // (Hibernate only when Windows actually offers it, like the native power menu.)
                    let py_row = inner.y + 48.0;
                    let gap = 9.0;
                    let th = 82.0;

                    let mut power_tiles: Vec<(&str, &str, &str, Color, PowerGlyph, bool)> = vec![
                        ("锁屏", "L", "lock", Color::rgb_u8(10, 132, 255, 1.0), PowerGlyph::Lock, false),
                        ("睡眠", "S", "sleep", Color::rgb_u8(94, 92, 230, 1.0), PowerGlyph::Sleep, false),
                    ];
                    if snap.hibernate_available {
                        power_tiles.push(("休眠", "H", "hibernate", Color::rgb_u8(72, 164, 236, 1.0), PowerGlyph::Hibernate, false));
                    }
                    power_tiles.push(("重启", "再次确认", "restart", Color::rgb_u8(255, 159, 10, 1.0), PowerGlyph::Restart, true));
                    power_tiles.push(("关机", "再次确认", "shutdown", Color::rgb_u8(255, 69, 58, 1.0), PowerGlyph::Shutdown, true));
                    let tw = (inner.w - gap * (power_tiles.len() as f32 - 1.0)) / power_tiles.len() as f32;

                    for (i, &(label, sub, key, col, glyph, needs_confirm)) in power_tiles.iter().enumerate() {
                        let r = RectF::new(inner.x + i as f32 * (tw + gap), py_row, tw, th);
                        let hov = hover_pos.is_some_and(|(x, y)| r.contains(x, y));
                        let armed = confirm_power == Some(key);
                        let card_bg = if armed {
                            col.with_alpha(0.92)
                        } else if hov {
                            col.with_alpha(if theme.dark { 0.24 } else { 0.14 })
                        } else {
                            theme.surface_card
                        };
                        c.fill_rounded_rect(r, 14.0, card_bg);
                        if armed || hov {
                            c.stroke_rounded_rect(r, 14.0, col.with_alpha(0.75), 1.1);
                        }

                        let circ_cx = r.cx();
                        let circ_cy = r.y + 29.0;
                        let circ_bg = if armed {
                            Color::rgba(1.0, 1.0, 1.0, 0.24)
                        } else {
                            col
                        };
                        c.fill_circle(circ_cx, circ_cy, 16.5, circ_bg);
                        draw_power_glyph(
                            c,
                            circ_cx,
                            circ_cy,
                            glyph,
                            Color::rgba(1.0, 1.0, 1.0, 0.98),
                            circ_bg,
                        );

                        let title_txt = if armed {
                            if key == "restart" { "确认重启?" } else { "确认关机?" }
                        } else {
                            label
                        };
                        c.draw_text(
                            title_txt,
                            RectF::new(r.x + 2.0, r.y + 52.0, r.w - 4.0, 16.0),
                            12.0,
                            TextWeight::SemiBold,
                            if armed { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.text },
                            TextAlign::Center,
                        );
                        let hint_txt = if armed {
                            "再次点击"
                        } else if needs_confirm {
                            "点击确认"
                        } else {
                            sub
                        };
                        c.draw_text(
                            hint_txt,
                            RectF::new(r.x + 2.0, r.y + 66.0, r.w - 4.0, 12.0),
                            9.5,
                            TextWeight::Normal,
                            if armed {
                                Color::rgba(1.0, 1.0, 1.0, 0.85)
                            } else {
                                theme.text_tertiary
                            },
                            TextAlign::Center,
                        );

                        if needs_confirm {
                            let static_key: &'static str = if key == "restart" { "restart" } else { "shutdown" };
                            power_confirm_hits.push((r, static_key));
                        } else {
                            let static_key: &'static str = match key {
                                "lock" => "lock",
                                "hibernate" => "hibernate",
                                _ => "sleep",
                            };
                            hits.push(Hit {
                                rect: r,
                                action: AppAction::PowerAction(static_key),
                            });
                        }
                    }

                    // 3. Divider + 4 Minimal Quick Utility Pills
                    let div_y = py_row + th + 12.0;
                    c.draw_line(
                        inner.x,
                        div_y,
                        inner.right(),
                        div_y,
                        theme.glass_divider.with_alpha(0.5),
                        0.7,
                    );

                    let qy = div_y + 10.0;
                    let qw = (inner.w - 18.0) / 4.0;
                    let quick_items: &[(&str, AppAction)] = &[
                        ("偏好设置", AppAction::OpenSettings(0)),
                        ("更换壁纸", AppAction::OpenSettings(1)),
                        ("台前调度", AppAction::ToggleStageWall),
                        ("显示桌面", AppAction::ShowDesktop),
                    ];
                    for (i, (lbl, act)) in quick_items.iter().enumerate() {
                        let qr = RectF::new(inner.x + i as f32 * (qw + 6.0), qy, qw, 29.0);
                        draw_pill_button(
                            c,
                            qr,
                            lbl,
                            false,
                            hover_pos.is_some_and(|(x, y)| qr.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: qr,
                            action: act.clone(),
                        });
                    }

                    // 4. Clean Bottom Footer Row
                    let fy = qy + 39.0;
                    let rest_r = RectF::new(inner.x, fy, 118.0, 26.0);
                    let quit_r = RectF::new(inner.right() - 104.0, fy, 104.0, 26.0);
                    let hov_rest = hover_pos.is_some_and(|(x, y)| rest_r.contains(x, y));
                    let hov_quit = hover_pos.is_some_and(|(x, y)| quit_r.contains(x, y));
                    if hov_rest {
                        c.fill_rounded_rect(rest_r, 8.0, theme.surface_card_hover);
                    }
                    c.draw_text(
                        "恢复原生任务栏",
                        rest_r,
                        11.2,
                        TextWeight::Medium,
                        theme.text_muted,
                        TextAlign::Center,
                    );
                    hits.push(Hit {
                        rect: rest_r,
                        action: AppAction::RestoreWindowsDefaults,
                    });

                    c.fill_rounded_rect(
                        quit_r,
                        8.0,
                        if hov_quit {
                            theme.danger
                        } else {
                            theme.danger.with_alpha(if theme.dark { 0.16 } else { 0.10 })
                        },
                    );
                    c.draw_text(
                        "退出 MacDesk",
                        quit_r,
                        11.2,
                        TextWeight::SemiBold,
                        if hov_quit {
                            Color::rgba(1.0, 1.0, 1.0, 0.98)
                        } else {
                            theme.danger
                        },
                        TextAlign::Center,
                    );
                    hits.push(Hit {
                        rect: quit_r,
                        action: AppAction::Quit,
                    });
                }
                ActivePopover::DockContextMenu { .. } | ActivePopover::AppMenu { .. } => {
                    let inner = panel.inset(8.0, 8.0);
                    let mut ry = inner.y;
                    for row in &ctx_rows {
                        match row {
                            CtxRow::Header(txt) => {
                                c.draw_text_ex(
                                    txt,
                                    RectF::new(inner.x + 10.0, ry + 2.0, inner.w - 20.0, 19.0),
                                    11.0,
                                    TextWeight::SemiBold,
                                    theme.text_tertiary,
                                    TextAlign::Left,
                                    false,
                                    true,
                                );
                                ry += 24.0;
                            }
                            CtxRow::Divider => {
                                c.draw_line(
                                    inner.x + 8.0,
                                    ry + 4.5,
                                    inner.right() - 8.0,
                                    ry + 4.5,
                                    theme.glass_divider.with_alpha(0.6),
                                    0.7,
                                );
                                ry += 9.0;
                            }
                            CtxRow::Item {
                                label,
                                danger,
                                active_dot,
                                action,
                            } => {
                                let r = RectF::new(inner.x, ry, inner.w, 27.0);
                                let hov = hover_pos.is_some_and(|(x, y)| r.contains(x, y));
                                if hov {
                                    c.fill_rounded_rect(
                                        r,
                                        7.0,
                                        if *danger { theme.danger } else { theme.accent },
                                    );
                                }
                                let col = if hov {
                                    Color::rgba(1.0, 1.0, 1.0, 0.98)
                                } else if *danger {
                                    theme.danger
                                } else {
                                    theme.text
                                };
                                let txt = if *active_dot {
                                    format!("● {label}")
                                } else {
                                    label.clone()
                                };
                                c.draw_text_ex(
                                    &txt,
                                    r.inset(10.0, 0.0),
                                    12.2,
                                    if *active_dot { TextWeight::SemiBold } else { TextWeight::Medium },
                                    col,
                                    TextAlign::Left,
                                    false,
                                    true,
                                );
                                hits.push(Hit {
                                    rect: r,
                                    action: action.clone(),
                                });
                                ry += 29.0;
                            }
                        }
                    }
                }
                ActivePopover::WidgetContextMenu { widget_id, .. } => c.draw_scaled(widget_zoom, |c| {
                    let hover_pos = hover_pos.map(|(x, y)| (x / widget_zoom, y / widget_zoom));
                    let inner = RectF::new(0.0, 0.0, w as f32 / widget_zoom, h as f32 / widget_zoom)
                        .inset(16.0, 16.0);
                    let Some(item) = cfg.widgets.items.iter().find(|w| w.id == *widget_id) else {
                        c.draw_text(
                            "小组件已移除",
                            inner,
                            12.0,
                            TextWeight::Medium,
                            theme.text_muted,
                            TextAlign::Center,
                        );
                        return;
                    };
                    let kind_label = match item.kind.as_str() {
                        "clock" => "数字时钟",
                        "calendar" => "农历日历",
                        "stats" => "性能监测环",
                        "media" => "媒体播放卡",
                        "ai_quota" => "AI 额度监控",
                        "countdown" => "倒数日",
                        "todo" => "待办清单",
                        "note" => "桌面备忘录",
                        "weather" => "实时天气",
                        "battery" => "电池与外设",
                        _ => "桌面小组件",
                    };
                    let mut ry = inner.y;

                    // Header title
                    c.draw_text_ex(
                        kind_label,
                        RectF::new(inner.x + 8.0, ry + 1.0, inner.w - 16.0, 20.0),
                        11.2,
                        TextWeight::SemiBold,
                        theme.text_tertiary,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    ry += 23.0;

                    // Helper closure for crisp macOS context menu rows
                    let draw_row = |c: &GlassCanvas<'_>,
                                    hits: &mut Vec<Hit>,
                                    y: f32,
                                    label: &str,
                                    danger: bool,
                                    action: AppAction|
                     -> f32 {
                        let r = RectF::new(inner.x, y, inner.w, 28.0);
                        let hov = hover_pos.is_some_and(|(hx, hy)| r.contains(hx, hy));
                        if hov {
                            c.fill_rounded_rect(
                                r,
                                7.5,
                                if danger { theme.danger } else { theme.accent },
                            );
                        }
                        let fg = if hov {
                            Color::rgba(1.0, 1.0, 1.0, 0.98)
                        } else if danger {
                            theme.danger
                        } else {
                            theme.text
                        };
                        c.draw_text_ex(
                            label,
                            r.inset(10.0, 0.0),
                            12.2,
                            TextWeight::Medium,
                            fg,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        hits.push(Hit { rect: r, action });
                        y + 30.0
                    };

                    // Primary contextual action (Edit / Refresh / Detail)
                    match item.kind.as_str() {
                        "note" | "todo" | "weather" | "countdown" => {
                            let lbl = match item.kind.as_str() {
                                "weather" => "✎ 切换城市...",
                                "todo" => "✎ 编辑待办清单...",
                                "countdown" => "✎ 编辑倒数日...",
                                _ => "✎ 编辑备忘录内容...",
                            };
                            ry = draw_row(
                                c,
                                &mut hits,
                                ry,
                                lbl,
                                false,
                                AppAction::OpenWidgetEditor(item.id.clone()),
                            );
                            c.draw_line(
                                inner.x + 8.0,
                                ry + 3.5,
                                inner.right() - 8.0,
                                ry + 3.5,
                                theme.glass_divider.with_alpha(0.6),
                                0.7,
                            );
                            ry += 8.0;
                        }
                        "battery" => {
                            ry = draw_row(
                                c,
                                &mut hits,
                                ry,
                                "↻ 立即刷新外设电量",
                                false,
                                AppAction::RefreshPeripherals,
                            );
                            c.draw_line(
                                inner.x + 8.0,
                                ry + 3.5,
                                inner.right() - 8.0,
                                ry + 3.5,
                                theme.glass_divider.with_alpha(0.6),
                                0.7,
                            );
                            ry += 8.0;
                        }
                        "ai_quota" => {
                            ry = draw_row(
                                c,
                                &mut hits,
                                ry,
                                "✦ 打开 AI 额度面板",
                                false,
                                AppAction::ToggleAiQuotaPopover(0.0),
                            );
                            c.draw_line(
                                inner.x + 8.0,
                                ry + 3.5,
                                inner.right() - 8.0,
                                ry + 3.5,
                                theme.glass_divider.with_alpha(0.6),
                                0.7,
                            );
                            ry += 8.0;
                        }
                        _ => {}
                    }

                    // Direct 3-size segmented picker (NO blind cycling!)
                    c.draw_text(
                        "卡片尺寸",
                        RectF::new(inner.x + 8.0, ry, inner.w - 16.0, 16.0),
                        10.2,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    ry += 18.0;
                    let sz_gap = 6.0f32;
                    let sz_w = (inner.w - 8.0 - sz_gap * 2.0) / 3.0;
                    for (idx, (lbl, val)) in
                        [("小号 1×1", "small"), ("宽幅 2×1", "wide"), ("大号 2×2", "large")]
                            .iter()
                            .enumerate()
                    {
                        let br = RectF::new(
                            inner.x + 4.0 + idx as f32 * (sz_w + sz_gap),
                            ry,
                            sz_w,
                            26.0,
                        );
                        draw_pill_button(
                            c,
                            br,
                            lbl,
                            item.size == *val,
                            hover_pos.is_some_and(|(hx, hy)| br.contains(hx, hy)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: br,
                            action: AppAction::WidgetSetSize {
                                id: item.id.clone(),
                                size: (*val).into(),
                            },
                        });
                    }
                    ry += 34.0;

                    // Direct 7-swatch glass tint picker (NO blind cycling!)
                    c.draw_text(
                        "玻璃配色",
                        RectF::new(inner.x + 8.0, ry, inner.w - 16.0, 16.0),
                        10.2,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    ry += 18.0;
                    let swatches: &[&str] = &["", "blue", "purple", "green", "amber", "rose", "teal"];
                    let sw_step = (inner.w - 16.0) / swatches.len() as f32;
                    for (idx, &code) in swatches.iter().enumerate() {
                        let cx = inner.x + 8.0 + sw_step * (idx as f32 + 0.5);
                        let cy = ry + 11.0;
                        let hit_r = RectF::new(cx - 12.0, cy - 12.0, 24.0, 24.0);
                        let selected = item.accent == code;
                        let hov = hover_pos.is_some_and(|(hx, hy)| hit_r.contains(hx, hy));
                        let dot_col = accent_color_opt(code, theme).unwrap_or_else(|| {
                            if theme.dark {
                                Color::rgba(0.86, 0.90, 0.96, 0.80)
                            } else {
                                Color::rgba(0.75, 0.80, 0.88, 0.92)
                            }
                        });
                        if selected {
                            c.stroke_circle(cx, cy, 10.5, theme.accent, 1.8);
                        } else if hov {
                            c.fill_circle(cx, cy, 10.5, theme.glass_hover);
                        }
                        c.fill_circle(cx, cy, 7.2, dot_col);
                        c.stroke_circle(
                            cx,
                            cy,
                            7.2,
                            Color::rgba(1.0, 1.0, 1.0, if theme.dark { 0.45 } else { 0.78 }),
                            0.85,
                        );
                        hits.push(Hit {
                            rect: hit_r,
                            action: AppAction::WidgetSetAccent {
                                id: item.id.clone(),
                                accent: code.into(),
                            },
                        });
                    }
                    ry += 28.0;

                    c.draw_line(
                        inner.x + 8.0,
                        ry + 3.5,
                        inner.right() - 8.0,
                        ry + 3.5,
                        theme.glass_divider.with_alpha(0.6),
                        0.7,
                    );
                    ry += 8.0;

                    // Layout & lock controls
                    let lock_lbl = if cfg.widgets.locked {
                        "✓ 已锁定小组件位置（点击解锁）"
                    } else {
                        "锁定全部小组件位置（防误拖）"
                    };
                    ry = draw_row(c, &mut hits, ry, lock_lbl, false, AppAction::WidgetToggleLock);
                    ry = draw_row(
                        c,
                        &mut hits,
                        ry,
                        "⊞ 一键整齐排布全部小组件",
                        false,
                        AppAction::WidgetResetPosition,
                    );
                    ry = draw_row(
                        c,
                        &mut hits,
                        ry,
                        "+ 添加更多小组件...",
                        false,
                        AppAction::OpenWidgetGallery,
                    );
                    ry = draw_row(
                        c,
                        &mut hits,
                        ry,
                        "MacDesk 偏好设置…",
                        false,
                        AppAction::OpenSettings(0),
                    );

                    c.draw_line(
                        inner.x + 8.0,
                        ry + 3.5,
                        inner.right() - 8.0,
                        ry + 3.5,
                        theme.glass_divider.with_alpha(0.6),
                        0.7,
                    );
                    ry += 8.0;

                    let _ = draw_row(
                        c,
                        &mut hits,
                        ry,
                        "× 移除此小组件",
                        true,
                        AppAction::WidgetRemove(item.id.clone()),
                    );
                    // Pointer events already use client DIPs. Only apply the extra fit factor.
                    for hit in &mut hits {
                        let r = hit.rect;
                        hit.rect = RectF::new(r.x * widget_zoom, r.y * widget_zoom, r.w * widget_zoom, r.h * widget_zoom);
                    }
                }),
                ActivePopover::DockPreview { app_name, hwnds, .. } => {
                    c.draw_text_ex(
                        &format!("{app_name} · {} 个窗口（点击切换）", hwnds.len()),
                        RectF::new(18.0, 12.0, w as f32 - 36.0, 20.0),
                        12.0,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                        false,
                        true,
                    );

                    let count = hwnds.len().clamp(1, 5);
                    let card_w =
                        ((w as f32 - 28.0 - (count as f32 - 1.0) * 10.0) / count as f32).min(218.0);
                    let start_x =
                        (w as f32 - (count as f32 * card_w + (count as f32 - 1.0) * 10.0)) * 0.5;

                    for (idx, (hwnd, title, is_active)) in hwnds.iter().take(5).enumerate() {
                        let card =
                            RectF::new(start_x + idx as f32 * (card_w + 10.0), 36.0, card_w, 142.0);
                        let hov = hover_pos.is_some_and(|(x, y)| card.contains(x, y));
                        let bg = if hov {
                            theme.accent.with_alpha(0.18)
                        } else if *is_active {
                            theme.accent.with_alpha(0.10)
                        } else {
                            theme.surface_card
                        };
                        c.fill_rounded_rect(card, 12.0, bg);
                        if *is_active || hov {
                            c.stroke_rounded_rect(
                                card,
                                12.0,
                                theme.accent.with_alpha(if hov { 0.95 } else { 0.65 }),
                                1.5,
                            );
                        }

                        let close_r = RectF::new(card.right() - 24.0, card.y + 4.0, 18.0, 18.0);
                        let hov_close = hover_pos.is_some_and(|(x, y)| close_r.contains(x, y));
                        c.fill_circle(
                            close_r.cx(),
                            close_r.cy(),
                            8.0,
                            if hov_close { theme.danger } else { theme.surface_card_hover },
                        );
                        c.draw_text(
                            "×",
                            close_r,
                            11.5,
                            TextWeight::Bold,
                            if hov_close {
                                Color::rgba(1.0, 1.0, 1.0, 0.98)
                            } else {
                                theme.text_muted
                            },
                            TextAlign::Center,
                        );
                        hits.push(Hit {
                            rect: close_r.inset(-2.0, -2.0),
                            action: AppAction::CloseWindow(*hwnd),
                        });

                        let title_prefix = if *is_active { "● " } else { "" };
                        c.draw_text_ex(
                            &format!("{title_prefix}{title}"),
                            RectF::new(card.x + 8.0, card.y + 4.0, card.w - 36.0, 20.0),
                            11.0,
                            if *is_active { TextWeight::Bold } else { TextWeight::SemiBold },
                            if *is_active { theme.accent } else { theme.text },
                            TextAlign::Left,
                            false,
                            true,
                        );

                        let thumb_box = RectF::new(
                            card.x + 8.0,
                            card.y + 28.0,
                            card.w - 16.0,
                            card.h - 36.0,
                        );
                        c.fill_rounded_rect(
                            thumb_box,
                            8.0,
                            if theme.dark {
                                Color::rgba(0.05, 0.06, 0.09, 0.45)
                            } else {
                                Color::rgba(0.0, 0.0, 0.0, 0.06)
                            },
                        );
                        let thumb_inner = thumb_box.inset(3.0, 3.0);
                        let thumb_rect = ScreenRect {
                            left: (thumb_inner.x * dpi).round() as i32,
                            top: (thumb_inner.y * dpi).round() as i32,
                            right: (thumb_inner.right() * dpi).round() as i32,
                            bottom: (thumb_inner.bottom() * dpi).round() as i32,
                        };
                        let source = snap.windows.iter().find(|window| window.hwnd == *hwnd);
                        let native_only = source.is_some_and(|window| {
                            macdesk_core::compatibility::native_compatibility_app(&cfg.compatibility, &window.exe_path)
                        });
                        if native_only || source.is_some_and(|window| window.minimized) {
                            if !native_only && cfg.dock.minimized_preview {
                                // Prefer the last visible frame captured by the worker. If it
                                // was never captured (e.g. Chrome windows already minimized at
                                // startup), Chromium can still supply DWM's last composited
                                // surface; the placeholder stays underneath as a fallback.
                                if let Some(bmp) = gpu.get_window_preview(*hwnd) {
                                    let sz = unsafe { bmp.GetSize() };
                                    if sz.width > 0.0 && sz.height > 0.0 {
                                        let aspect = sz.width / sz.height;
                                        let mut tw = thumb_inner.w;
                                        let mut th = tw / aspect;
                                        if th > thumb_inner.h {
                                            th = thumb_inner.h;
                                            tw = th * aspect;
                                        }
                                        let dst = RectF::new(
                                            thumb_inner.cx() - tw * 0.5,
                                            thumb_inner.cy() - th * 0.5,
                                            tw,
                                            th,
                                        );
                                        c.draw_bitmap_rounded(&bmp, dst, 6.0, 1.0);
                                        c.stroke_rounded_rect(dst, 6.0, theme.glass_border.with_alpha(0.55), 1.0);
                                    }
                                } else {
                                    c.draw_text("正在准备最小化前预览…",
                                        thumb_inner, 11.0, TextWeight::Medium, theme.text_muted, TextAlign::Center);
                                    if source.is_some_and(supports_minimized_dwm_thumbnail) {
                                        thumb_slots.push((*hwnd, thumb_rect));
                                    }
                                }
                            } else {
                                c.draw_text(if native_only { "原生窗口 · 点击打开" } else { "窗口已最小化 · 点击恢复" },
                                    thumb_inner, 11.0, TextWeight::Medium, theme.text_muted, TextAlign::Center);
                            }
                        } else {
                            thumb_slots.push((*hwnd, thumb_rect));
                        }
                        hits.push(Hit {
                            rect: RectF::new(card.x, card.y + 24.0, card.w, card.h - 24.0),
                            action: AppAction::FocusWindow(*hwnd),
                        });
                        hits.push(Hit {
                            rect: RectF::new(card.x, card.y, card.w - 28.0, 24.0),
                            action: AppAction::FocusWindow(*hwnd),
                        });
                    }
                }
                ActivePopover::Onboarding => {
                    // Calm opaque backdrop on top of glass panel so onboarding text is always razor-sharp
                    let bg = if theme.dark {
                        Color::rgba(0.11, 0.12, 0.15, 0.96)
                    } else {
                        Color::rgba(0.97, 0.98, 0.99, 0.97)
                    };
                    c.fill_rounded_rect(panel, 18.0, bg);
                    c.stroke_rounded_rect(panel, 18.0, theme.glass_border, 1.0);

                    let inner = panel.inset(20.0, 18.0);
                    // Header with logo + title + close button
                    let logo_r = RectF::new(inner.x, inner.y, 28.0, 28.0);
                    c.fill_rounded_rect(logo_r, 8.0, theme.accent.with_alpha(0.18));
                    c.draw_macdesk_logo(logo_r.cx(), logo_r.cy(), 17.0, theme.accent);
                    c.draw_text(
                        "欢迎使用 MacDesk",
                        RectF::new(inner.x + 36.0, inner.y - 1.0, inner.w - 72.0, 20.0),
                        15.5,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "3 秒完成初始偏好，之后可随时在偏好设置中调整",
                        RectF::new(inner.x + 36.0, inner.y + 18.0, inner.w - 72.0, 16.0),
                        11.0,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let close_r = RectF::new(inner.right() - 24.0, inner.y + 2.0, 24.0, 24.0);
                    let hov_x = hover_pos.is_some_and(|(x, y)| close_r.contains(x, y));
                    if hov_x {
                        c.fill_rounded_rect(close_r, 8.0, theme.glass_hover);
                    }
                    c.draw_text("×", close_r, 15.0, TextWeight::Bold, theme.text_muted, TextAlign::Center);
                    hits.push(Hit {
                        rect: close_r,
                        action: AppAction::CompleteOnboarding,
                    });

                    // Helper to render a neat choice card
                    let mut ry = inner.y + 48.0;

                    // Card 1: Windows Native Taskbar (solves #1 newcomer overlap question!)
                    let card1 = RectF::new(inner.x, ry, inner.w, 86.0);
                    c.fill_rounded_rect(card1, 12.0, theme.surface_card);
                    c.draw_text(
                        "Windows 原生任务栏",
                        RectF::new(card1.x + 12.0, card1.y + 8.0, card1.w - 24.0, 18.0),
                        12.5,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let tb_opts: &[(&str, &str)] = &[
                        ("完全隐藏 (推荐)", "hidden"),
                        ("自动隐藏", "autohide"),
                        ("保持显示", "normal"),
                    ];
                    let tb_gap = 8.0f32;
                    let tb_bw = (card1.w - 24.0 - tb_gap * 2.0) / 3.0;
                    for (i, (lbl, val)) in tb_opts.iter().enumerate() {
                        let br = RectF::new(
                            card1.x + 12.0 + i as f32 * (tb_bw + tb_gap),
                            card1.y + 31.0,
                            tb_bw,
                            28.0,
                        );
                        draw_pill_button(
                            c,
                            br,
                            lbl,
                            cfg.taskbar.mode == *val,
                            hover_pos.is_some_and(|(x, y)| br.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: br,
                            action: AppAction::SetTaskbarMode((*val).to_string()),
                        });
                    }
                    c.draw_text(
                        "退出或异常关闭会自动还原原生任务栏，按 Alt+T 可随时切换",
                        RectF::new(card1.x + 12.0, card1.y + 64.0, card1.w - 24.0, 16.0),
                        10.2,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    ry += 96.0;

                    // Card 2: Visual Style Preset
                    let card2 = RectF::new(inner.x, ry, inner.w, 68.0);
                    c.fill_rounded_rect(card2, 12.0, theme.surface_card);
                    c.draw_text(
                        "桌面视觉风格（实时预览）",
                        RectF::new(card2.x + 12.0, card2.y + 8.0, card2.w - 24.0, 18.0),
                        12.5,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let style_opts: &[(&str, &str, bool)] = &[
                        ("液态玻璃", "macos_liquid", cfg.glass_style == "liquid"),
                        ("经典磨砂", "macos_frosted", cfg.glass_style == "frosted"),
                        ("Win11 云母", "win11_mica", cfg.glass_style == "mica"),
                        ("Win11 亚克力", "win11_acrylic", cfg.glass_style == "acrylic"),
                    ];
                    let st_gap = 6.0f32;
                    let st_bw = (card2.w - 24.0 - st_gap * 3.0) / 4.0;
                    for (i, (lbl, val, active)) in style_opts.iter().enumerate() {
                        let br = RectF::new(
                            card2.x + 12.0 + i as f32 * (st_bw + st_gap),
                            card2.y + 32.0,
                            st_bw,
                            27.0,
                        );
                        draw_pill_button(
                            c,
                            br,
                            lbl,
                            *active,
                            hover_pos.is_some_and(|(x, y)| br.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: br,
                            action: AppAction::ApplyStylePreset((*val).to_string()),
                        });
                    }
                    ry += 78.0;

                    // Card 3: System Icon Style
                    let card3 = RectF::new(inner.x, ry, inner.w, 64.0);
                    c.fill_rounded_rect(card3, 12.0, theme.surface_card);
                    c.draw_text(
                        "系统图标风格",
                        RectF::new(card3.x + 12.0, card3.y + 8.0, card3.w - 24.0, 18.0),
                        12.5,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    let ic_opts: &[(&str, &str)] = &[
                        ("macOS 经典图标", "macos"),
                        ("Windows 11 原生图标", "win11"),
                    ];
                    let ic_gap = 8.0f32;
                    let ic_bw = (card3.w - 24.0 - ic_gap) / 2.0;
                    for (i, (lbl, val)) in ic_opts.iter().enumerate() {
                        let br = RectF::new(
                            card3.x + 12.0 + i as f32 * (ic_bw + ic_gap),
                            card3.y + 30.0,
                            ic_bw,
                            26.0,
                        );
                        draw_pill_button(
                            c,
                            br,
                            lbl,
                            cfg.icon_style == *val,
                            hover_pos.is_some_and(|(x, y)| br.contains(x, y)),
                            theme,
                        );
                        hits.push(Hit {
                            rect: br,
                            action: AppAction::SetIconStyle((*val).to_string()),
                        });
                    }

                    // Bottom primary CTA button
                    let cta = RectF::new(inner.x, inner.bottom() - 36.0, inner.w, 36.0);
                    let hov_cta = hover_pos.is_some_and(|(x, y)| cta.contains(x, y));
                    c.fill_rounded_rect(
                        cta,
                        11.0,
                        theme.accent.with_alpha(if hov_cta { 1.0 } else { 0.90 }),
                    );
                    c.draw_text(
                        "开始使用 MacDesk",
                        cta,
                        13.5,
                        TextWeight::Bold,
                        Color::rgba(1.0, 1.0, 1.0, 0.98),
                        TextAlign::Center,
                    );
                    hits.push(Hit {
                        rect: cta,
                        action: AppAction::CompleteOnboarding,
                    });
                }
            }
        });

        if !thumb_slots.is_empty() {
            self.dwm_thumbs.sync_slots(self.win.hwnd_isize(), &thumb_slots);
        } else {
            self.dwm_thumbs.clear();
        }

        self.hits = hits;
        self.right_hits = right_hits;
        self.power_confirm_hits = power_confirm_hits;
        self.vol_slider = vol_slider;
        self.bri_slider = bri_slider;
        self.app_sliders = app_sliders;
        self.tray_max_scroll = tray_max_scroll;
        self.notif_max_scroll = notif_max_scroll;
        self.dirty = false;
    }
}

fn draw_tray_icon(
    c: &GlassCanvas<'_>,
    gpu: &GpuDevice,
    rect: RectF,
    icon_key: &str,
    title: &str,
    is_system: bool,
    theme: &Theme,
) {
    if let Some(bmp) = gpu.get_cached_bitmap(icon_key) {
        c.draw_bitmap(&bmp, rect, 1.0);
        return;
    }
    // Crisp fallback monogram/device badge (never an ugly Explorer yellow folder!)
    let badge_col = if is_system {
        theme.accent.with_alpha(0.85)
    } else {
        theme.purple.with_alpha(0.82)
    };
    c.fill_rounded_rect(rect, rect.w * 0.28, badge_col);
    let ch = title
        .chars()
        .find(|ch| ch.is_alphanumeric() || !ch.is_ascii())
        .unwrap_or('•')
        .to_uppercase()
        .to_string();
    c.draw_text(
        &ch,
        rect,
        rect.h * 0.52,
        TextWeight::Bold,
        Color::rgba(1.0, 1.0, 1.0, 0.98),
        TextAlign::Center,
    );
}

struct WidgetMenuLayout {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    zoom: f32,
}

// Position in physical desktop pixels. ComposedWindow accepts integer DIP sizes.
fn widget_menu_layout(
    work: ScreenRect,
    anchor: (i32, i32),
    dpi: f32,
    primary: bool,
) -> WidgetMenuLayout {
    let margin = (8.0 * dpi).round() as i32;
    let max_dip = |extent: i32| (((extent - 2 * margin) as f32 / dpi).floor() as i32).max(16);
    let natural_h = if primary { 364.0 } else { 326.0 };
    let zoom = (max_dip(work.width()) as f32 / 242.0)
        .min(max_dip(work.height()) as f32 / natural_h)
        .min(1.0);
    let width = (242.0 * zoom).round() as i32;
    let height = (natural_h * zoom).round() as i32;
    let place = |point: i32, start: i32, end: i32, dip: i32| {
        let size = (dip as f32 * dpi).round() as i32;
        let last = (end - margin - size).max(start + margin);
        let pos = if point <= last { point } else { point - size };
        pos.clamp(start + margin, last)
    };
    WidgetMenuLayout {
        x: place(anchor.0, work.left, work.right, width),
        y: place(anchor.1, work.top, work.bottom, height),
        width,
        height,
        zoom,
    }
}

fn compute_popover_anchor_px(screen_w: i32, scale: f32, anchor_log_x: f32, log_w: i32) -> i32 {
    let scale = scale.max(0.5);
    let margin = (10.0 * scale).round() as i32;
    let pw = (log_w as f32 * scale).round() as i32;
    let ax_phys = (anchor_log_x * scale).round() as i32;
    let max_x = (screen_w - pw - margin).max(margin);
    (ax_phys - pw / 2).clamp(margin, max_x)
}

/// Which context-menu / popover rows dismiss the popover the moment they are chosen.
///
/// A dock context-menu row that launches an external tool (任务管理器 / 终端 / 系统设置) must
/// close the menu itself: leaving it to a focus change is racy, and on a busy machine the
/// menu stayed on screen for seconds after the tool had already opened (issue #26, bug 4).
fn action_closes_popover(act: &AppAction) -> bool {
    matches!(
        act,
        AppAction::FocusWindow(_)
            | AppAction::LaunchPath(_)
            | AppAction::ShowInFolder(_)
            | AppAction::OpenSettings(_)
            | AppAction::OpenSettingsLast
            | AppAction::LaunchSystemTool(_)
            | AppAction::OpenFinder
            | AppAction::OpenDownloadsFolder
            | AppAction::OpenRecycleBin
            | AppAction::EmptyRecycleBin
            | AppAction::OpenWidgetGallery
            | AppAction::OpenWidgetEditor(_)
            | AppAction::WidgetRemove(_)
            | AppAction::WidgetResetPosition
            | AppAction::WidgetToggleLock
            | AppAction::RefreshPeripherals
            | AppAction::OpenRelayEditor(_)
            | AppAction::ToggleLaunchpad
            | AppAction::ToggleStageWall
            | AppAction::ShowDesktop
            | AppAction::PowerAction(_)
            | AppAction::TrayClick { .. }
            | AppAction::OpenNativeTray
            | AppAction::UnpinDockItem(_)
            | AppAction::HideAppFromDock(_)
            | AppAction::PinFileToDock(_)
            | AppAction::PickCustomAppForDock
            | AppAction::NewDockBox
            | AppAction::PickFolderBoxForDock
            | AppAction::RestoreRecommendedPins
            | AppAction::MinimizeAllWindows(_)
            | AppAction::CloseAllWindows(_)
            | AppAction::ToggleDockAutoHide
            | AppAction::ToggleDockSystemIcon(_)
            | AppAction::ToggleFolderBox { .. }
            | AppAction::RemoveDockBox(_)
            | AppAction::ToggleTaskbarTemp
            | AppAction::ToggleGlassStyle
            | AppAction::ToggleAppCompatibility(_)
            | AppAction::CompleteOnboarding
            | AppAction::RestoreWindowsDefaults
            | AppAction::Quit
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_context_rows_dismiss_the_menu_immediately() {
        for act in [
            AppAction::LaunchSystemTool("taskmgr"),
            AppAction::LaunchSystemTool("terminal"),
            AppAction::LaunchSystemTool("settings"),
            AppAction::OpenSettingsLast,
            AppAction::OpenSettings(0),
            AppAction::OpenFinder,
            AppAction::OpenRecycleBin,
            AppAction::ToggleFolderBox {
                title: "收纳盒".into(),
                path: "C:\\Temp".into(),
                anchor_x: 0.0,
            },
            AppAction::RemoveDockBox("box-1".into()),
            AppAction::ToggleDockSystemIcon("trash"),
            AppAction::ToggleTaskbarTemp,
        ] {
            assert!(action_closes_popover(&act), "{act:?} should close the popover");
        }
        // In-place toggles keep the panel open on purpose.
        for act in [
            AppAction::ToggleControlCenter(0.0),
            AppAction::SetMasterVolume(40),
            AppAction::CopyText("x".into()),
        ] {
            assert!(!action_closes_popover(&act), "{act:?} should keep the popover open");
        }
    }

    #[test]
    fn chromium_browser_windows_can_use_minimized_dwm_thumbnail_fallback() {
        let mut window = WindowInfo::default();
        for exe in [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Apps\Brave\brave.exe",
        ] {
            window.exe_path = exe.into();
            assert!(supports_minimized_dwm_thumbnail(&window), "{exe}");
        }
        window.exe_path = r"C:\Windows\System32\notepad.exe".into();
        assert!(!supports_minimized_dwm_thumbnail(&window));
    }

    #[test]
    fn widget_menu_fits_work_areas_and_preserves_desktop_coordinates() {
        for (left, top, width, height) in [
            (0, 0, 1280, 720),
            (-1366, -120, 1366, 768),
            (0, -1080, 1920, 1080),
            (1920, 50, 720, 1280),
        ] {
            for inset in [0, 48] {
                let area = ScreenRect {
                    left: left + inset,
                    top: top + inset,
                    right: left + width - inset,
                    bottom: top + height - inset,
                };
                for dpi in [1.0, 1.25, 1.5, 2.0, 3.0] {
                    for primary in [false, true] {
                        for x in [left + 1, left + 100, left + width - 1] {
                            for y in [top + 1, top + 100, top + height - 1] {
                                let m = widget_menu_layout(area, (x, y), dpi, primary);
                                let pw = (m.width as f32 * dpi).round() as i32;
                                let ph = (m.height as f32 * dpi).round() as i32;
                                assert!(m.x >= area.left && m.x + pw <= area.right);
                                assert!(m.y >= area.top && m.y + ph <= area.bottom);
                                if (x, y, dpi) == (left + 100, top + 100, 1.0) {
                                    assert_eq!((m.x, m.y, m.width, m.zoom), (x, y, 242, 1.0));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn widget_menu_keeps_preferences_and_remove_inside_every_card_layout() -> anyhow::Result<()> {
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.menubar.enabled = false;
        cfg.dock.enabled = false;
        cfg.taskbar.mode = "hidden".into();
        cfg.widgets.locked = true;
        let mut host = PopoverHost::new(1280, 720)?;
        for kind in [
            "clock",
            "calendar",
            "stats",
            "media",
            "ai_quota",
            "countdown",
            "todo",
            "note",
            "weather",
            "battery",
        ] {
            cfg.widgets.items = vec![macdesk_core::config::WidgetItemConfig {
                id: kind.into(),
                kind: kind.into(),
                ..Default::default()
            }];
            for bottom in [720, 300] {
                let work = ScreenRect {
                    left: 40,
                    top: 32,
                    right: 1280,
                    bottom,
                };
                host.toggle(ActivePopover::WidgetContextMenu {
                    widget_id: kind.into(),
                    anchor_x_phys: 1278,
                    anchor_y_phys: bottom - 2,
                    work,
                });
                host.render(&gpu, &cfg, &AppSnapshot::default(), &Theme::LIGHT);
                let settings = host
                    .hits
                    .iter()
                    .find(|hit| matches!(hit.action, AppAction::OpenSettings(0)))
                    .unwrap_or_else(|| panic!("missing preferences for {kind}"));
                let remove = host
                    .hits
                    .iter()
                    .find(|hit| matches!(hit.action, AppAction::WidgetRemove(_)))
                    .unwrap();
                assert!(settings.rect.bottom() < remove.rect.y, "{kind}");
                let bounds = host.win.screen_rect();
                assert!(bounds.left >= work.left && bounds.right <= work.right);
                assert!(bounds.top >= work.top && bounds.bottom <= work.bottom);
                for hit in &host.hits {
                    let r = hit.rect;
                    assert!(r.x >= 0.0 && r.right() <= host.win.width as f32, "{kind}");
                    assert!(
                        r.y >= 0.0 && r.bottom() <= host.win.height as f32 - 6.0,
                        "clipped {kind}"
                    );
                    assert_eq!(
                        host.hits
                            .iter()
                            .filter(|h| h.rect.contains(r.cx(), r.cy()))
                            .count(),
                        1
                    );
                }
                host.close();
            }
        }
        Ok(())
    }

    #[test]
    fn finder_menu_opens_files_and_keeps_window_actions() {
        let entry = DockAppEntry {
            uid: "test".into(), name: "访达".into(), exe_path: "explorer.exe".into(),
            icon_key: String::new(), pinned: false, running: true, active: true,
            windows: vec![macdesk_core::state::WindowInfo { hwnd: 42, title: "文档".into(), ..Default::default() }],
            kind: DockEntryKind::Finder,
        };
        let rows = PopoverHost::build_app_menu_rows(&entry);
        assert!(rows.iter().any(|r| matches!(r, CtxRow::Item { action: AppAction::OpenFinder, .. })));
        assert!(rows.iter().any(|r| matches!(r, CtxRow::Item { action: AppAction::OpenDownloadsFolder, .. })));
        assert!(rows.iter().any(|r| matches!(r, CtxRow::Item { action: AppAction::FocusWindow(42), .. })));
        assert!(!rows.iter().any(|r| matches!(r, CtxRow::Item { action: AppAction::OpenSettings(_), .. })));
    }

    #[test]
    fn high_dpi_4k_and_ultrawide_5120_popovers_align_to_anchor() {
        // Issue #1: 3840x2400 @ 200% DPI (logical width = 1920), ControlCenter button near right edge
        let px_4k = compute_popover_anchor_px(3840, 2.0, 1860.0, 356);
        let pw_4k = (356.0f32 * 2.0).round() as i32;
        assert_eq!(px_4k + pw_4k, 3840 - 20);

        // Issue #2: 5120x1440 @ 150% DPI (logical width = 3413), ControlCenter button near right edge
        let px_uw = compute_popover_anchor_px(5120, 1.5, 3340.0, 356);
        let pw_uw = (356.0f32 * 1.5).round() as i32;
        assert_eq!(px_uw + pw_uw, 5120 - 15);

        // Issue #2: Dock right-click menu on icon at logical X = 2100 on 5120x1440 @ 150% DPI
        let ctx_x = compute_popover_anchor_px(5120, 1.5, 2100.0, 236);
        let ctx_pw = (236.0f32 * 1.5).round() as i32;
        assert_eq!(ctx_x + ctx_pw / 2, (2100.0 * 1.5) as i32);
    }
}
