use super::dock_meters;
use super::hotkeys::{HotkeyEdit, HotkeySlot};
use crate::actions::{AppAction, BEAUTIFY_PRESET_ID};
use macdesk_core::config::{
    format_hotkey_combo_with_win, DockMeterDisplays, DockMeterPosition, DockMeterStyle, KeysConfig,
    MacDeskConfig, SecondaryTaskbarMode,
};
use macdesk_core::state::AppSnapshot;
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_gfx::widgets_ui::{draw_mac_slider, draw_mac_switch, draw_pill_button, slider_value_from_x};
use macdesk_win32::keyhook::{current_modifier_state, current_modifier_state_with_win, set_hotkey_recording};
use macdesk_win32::updater::{GITHUB_ISSUES_URL, GITHUB_RELEASES_URL, GITHUB_REPO, GITHUB_URL};
use std::path::Path;

#[derive(Clone)]
#[allow(dead_code)]
enum SettingHit {
    Tab(usize),
    FocusSearch,
    ClearSearch,
    DisplayBarTab(bool),
    DockMetersTab(bool),
    Close,
    Minimize,
    ToggleMaximize,
    Toggle(&'static str),
    ToggleResizeBlacklist(String),
    ClearResizeBlacklist,
    Choice(&'static str, String),
    FrameRateChoice(String, String),
    RecordHotkey(HotkeySlot),
    EditHotkey(HotkeyEdit),
    ResetHotkeys,
    Action(AppAction),
}

struct SliderHit {
    rect: RectF,
    key: &'static str,
    min: f32,
    max: f32,
}

/// State captured when the user starts dragging a window edge to resize Settings.
#[derive(Clone, Copy)]
struct ResizeDrag {
    start_gx: i32,
    start_gy: i32,
    start_x: i32,
    start_y: i32,
    start_w_px: i32,
    start_h_px: i32,
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
    min_w_px: i32,
    min_h_px: i32,
    max_w_px: i32,
    max_h_px: i32,
}

/// Full Native Direct2D + DirectWrite Liquid Glass Preferences Window (zero WebView / zero Electron!):
/// Sidebar tabs covering Appearance, Wallpaper, Dock, Displays, MenuBar, Dynamic Island,
/// Widgets, Stage Wall & AI Quota, Shortcuts & Hot Corners, and Live Diagnostics.
pub struct SettingsView {
    pub win: ComposedWindow,
    pub open: bool,
    pub minimized: bool,
    pub active_tab: usize,
    island_preview: Option<macdesk_core::config::IslandAppearance>,
    display_bar_tab: bool,
    dock_meters_tab: bool,
    needs_front: bool,
    maximized: bool,
    content_scale: f32,
    quick_scroll: f32,
    quick_max_scroll: f32,
    /// Index range in `hits` produced by the scrollable quick-settings form.
    /// Chrome hits (sidebar tabs, title buttons, search) sit outside this range and
    /// must never be clipped by the form viewport.
    quick_hit_range: std::ops::Range<usize>,
    /// User-chosen logical size of the normal (non-maximized) window.
    normal_size: (i32, i32),
    resizing: Option<ResizeDrag>,
    /// Grab offset inside the quick-settings scroll thumb while it is being dragged.
    quick_scroll_drag: Option<f32>,
    /// (track top, track height, thumb height) from the last painted quick-settings scrollbar.
    quick_scroll_track: Option<(f32, f32, f32)>,
    wall_scroll: f32,
    wall_max_scroll: f32,
    log_scroll: f32,
    log_max_scroll: f32,
    ai_scroll: usize,
    hits: Vec<(RectF, SettingHit)>,
    sliders: Vec<SliderHit>,
    dragging_window: bool,
    drag_offset: (f32, f32),
    last_drag_paint: std::time::Instant,
    dragging_slider: Option<&'static str>,
    recording_hotkey: Option<HotkeySlot>,
    hotkey_notice: Option<String>,
    search_query: String,
    search_preedit: String,
    search_selected: usize,
    search_focused: bool,
    hover_pos: Option<(f32, f32)>,
    last_hover_sig: Option<(usize, bool)>,
    pub dirty: bool,
}

impl SettingsView {
    const AI_PROVIDER_ROWS: usize = 6;
    const W: i32 = 960;
    const H: i32 = 720;
    const MIN_W: i32 = 860;
    const MIN_H: i32 = 640;
    const TAB_COUNT: usize = 13;

    fn tab_labels() -> [&'static str; Self::TAB_COUNT] {
        [
            "快速设置", "壁纸与桌面", "程序坞 Dock", "顶部菜单栏", "灵动岛",
            "桌面小组件", "台前与 AI", "快捷键与触发角", "更新与关于", "运行日志",
            "应用兼容性", "AI 显示与排序", "主副屏",
        ]
    }

    fn tab_subtitles() -> [&'static str; Self::TAB_COUNT] {
        [
            "选择桌面方案，常用开关一键完成", "管理壁纸、桌面图标与显示层级", "调整程序坞的外观、行为与唤起方式",
            "配置顶部菜单栏和状态信息", "管理灵动岛模块与交互反馈", "安排桌面小组件与信息卡片",
            "组织台前驾驶舱和 AI 状态显示", "设置全局快捷键和屏幕触发角", "检查版本、更新渠道与项目链接",
            "查看运行状态和诊断日志", "管理应用兼容模式和窗口策略", "整理 AI 来源、顺序与显示方式",
            "配置副屏显示和组件跟随策略",
        ]
    }

    /// Additional searchable control names that do not appear in the tab title/subtitle.
    fn tab_keywords() -> [&'static str; Self::TAB_COUNT] {
        [
            "帧率 帧率上限 动画帧率 刷新率 FPS 限帧 省电 后台 多屏 多显示器 跟随屏幕 每屏 分别设置", "", "窗口预览 静态截图 动态预览 动态预览帧率 截屏帧率 临时还原 实时预览 预览大小 最小化 预览窗口大小 卡片宽度 卡片高度 窗口高度 悬停", "", "Dynamic Island 接管音量 亮度 OSD 自动匹配歌词 来源白名单 白名单 未知应用 隐私 字幕接口 外部字幕 字幕 API HTTP 灵动岛形态 悬停 宽度 圆角 速度 动画 减少动态效果", "",
            "台前 连锁 连锁启动 连锁模式 联动 分离启动 独立启动 自定义规则 主屏启动 副屏启动 切换主屏 切换副屏 动态监控 多窗口实时预览 实时预览 动态预览 实验性",
            "", "", "", "", "", "",
        ]
    }

    fn search_matches(query: &str) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let tabs = Self::tab_labels();
        let subtitles = Self::tab_subtitles();
        let keywords = Self::tab_keywords();
        tabs.iter()
            .enumerate()
            .filter(|(idx, name)| {
                name.to_lowercase().contains(&q)
                    || subtitles[*idx].to_lowercase().contains(&q)
                    || keywords[*idx].to_lowercase().contains(&q)
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    pub fn new() -> anyhow::Result<Self> {
        let win = ComposedWindow::new(
            "MacDesk 偏好设置",
            WindowSpec {
                x: 0,
                y: 0,
                width: Self::W,
                height: Self::H,
                topmost: false,
                no_activate: false,
                accept_drops: false,
                desktop_layer: false,
            },
        )?;
        let mut view = Self {
            win,
            open: false,
            minimized: false,
            active_tab: 0,
            island_preview: None,
            display_bar_tab: false,
            dock_meters_tab: false,
            needs_front: false,
            maximized: false,
            content_scale: 1.0,
            quick_scroll: 0.0,
            quick_max_scroll: 0.0,
            quick_hit_range: 0..0,
            normal_size: (Self::W, Self::H),
            resizing: None,
            quick_scroll_drag: None,
            quick_scroll_track: None,
            wall_scroll: 0.0,
            wall_max_scroll: 0.0,
            log_scroll: 0.0,
            log_max_scroll: 0.0,
            ai_scroll: 0,
            hits: Vec::new(),
            sliders: Vec::new(),
            dragging_window: false,
            drag_offset: (0.0, 0.0),
            last_drag_paint: std::time::Instant::now() - std::time::Duration::from_secs(1),
            dragging_slider: None,
            recording_hotkey: None,
            hotkey_notice: None,
            search_query: String::new(),
            search_preedit: String::new(),
            search_selected: 0,
            search_focused: false,
            hover_pos: None,
            last_hover_sig: None,
            dirty: false,
        };
        view.fit_monitor(true);
        Ok(view)
    }

    /// Opens or restores Settings and ALWAYS raises it cleanly to the foreground Z-order!
    pub fn open_tab(&mut self, tab: usize) {
        self.stop_recording();
        if tab.min(Self::TAB_COUNT - 1) != 4 { self.island_preview = None; }
        self.active_tab = tab.min(Self::TAB_COUNT - 1);
        self.search_query.clear();
        self.search_preedit.clear();
        self.search_selected = 0;
        self.search_focused = false;
        self.open = true;
        self.minimized = false;
        self.needs_front = true;
        self.quick_scroll = 0.0;
        self.fit_monitor(false);
        self.last_hover_sig = None;
        self.dirty = true;
    }

    pub fn open_dock_meters(&mut self) {
        self.open_tab(2);
        self.dock_meters_tab = true;
    }

    /// True only while the update/about page (which owns the live telemetry line)
    /// is actually on screen. Minimized or closed Settings must not trigger repaints.
    pub fn telemetry_visible(&self) -> bool {
        self.open && !self.minimized && self.active_tab == 8
    }

    fn stop_recording(&mut self) {
        if self.hotkey_notice.take().is_some() {
            self.dirty = true;
        }
        if self.recording_hotkey.take().is_some() {
            set_hotkey_recording(false);
            self.dirty = true;
        }
    }

    pub fn minimize(&mut self) {
        self.stop_recording();
        self.minimized = true;
        if self.dragging_window || self.dragging_slider.is_some() || self.resizing.is_some() {
            self.win.release_capture();
        }
        self.dragging_window = false;
        self.dragging_slider = None;
        self.quick_scroll_drag = None;
        self.resizing = None;
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.win.hide_and_release();
        self.dirty = false;
    }

    pub fn close(&mut self) {
        self.stop_recording();
        self.island_preview = None;
        self.open = false;
        self.minimized = false;
        self.needs_front = false;
        if self.dragging_window || self.dragging_slider.is_some() || self.resizing.is_some() {
            self.win.release_capture();
        }
        self.dragging_window = false;
        self.dragging_slider = None;
        self.quick_scroll_drag = None;
        self.resizing = None;
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.win.hide_and_release();
        self.dirty = false;
    }

    pub fn update_screen_metrics(&mut self) {
        self.fit_monitor(false);
    }

    /// Restores the last size the user dragged the Settings window to.
    pub fn restore_window_size(&mut self, cfg: &MacDeskConfig) {
        let (w, h) = (cfg.settings_win_w, cfg.settings_win_h);
        self.normal_size = (
            if w >= Self::MIN_W { w } else { Self::W },
            if h >= Self::MIN_H { h } else { Self::H },
        );
        self.maximized = false;
        self.fit_monitor(true);
    }

    /// Visible viewport of the scrollable quick-settings page, in window logical coords.
    /// Mirrors the `root` → sidebar → `content` → `workspace` geometry used by `render`.
    fn quick_viewport(&self) -> RectF {
        let root = RectF::new(
            8.0,
            8.0,
            (self.win.width as f32 - 16.0).max(100.0),
            (self.win.height as f32 - 16.0).max(100.0),
        );
        let content = RectF::new(
            root.x + 232.0 + 26.0,
            root.y + 18.0,
            root.w - 232.0 - 52.0,
            root.h - 36.0,
        );
        RectF::new(
            content.x,
            content.y + 92.0,
            content.w,
            (content.bottom() - content.y - 92.0).max(100.0),
        )
    }

    /// Maps the pointer (or thumb grab point) to a scroll offset for the quick-settings bar.
    fn quick_scroll_from_drag(track: (f32, f32, f32), grab: f32, y: f32, max_scroll: f32) -> f32 {
        let (top, height, thumb_h) = track;
        let travel = (height - thumb_h).max(1.0);
        ((y - grab - top) / travel).clamp(0.0, 1.0) * max_scroll.max(0.0)
    }

    /// Scroll range for the quick-settings page. `unscrolled_bottom` must be measured without
    /// the current scroll offset, otherwise the range shrinks while scrolling and springs back.
    fn quick_scroll_limit(unscrolled_bottom: f32, workspace_bottom: f32) -> f32 {
        (unscrolled_bottom - workspace_bottom + 6.0).max(0.0)
    }

    /// Tabs whose form is taller than the workspace reuse the scrollable-form machinery.
    fn form_scroll_tab(tab: usize) -> bool {
        matches!(tab, 0 | 4 | 6)
    }

    /// The experimental Dock live-preview frame-rate row only belongs to
    /// "最小化窗口动态预览（实验性）" and is hidden while that switch is off.
    fn dock_live_fps_row_visible(cfg: &MacDeskConfig) -> bool {
        cfg.dock.experimental_live_minimized
    }

    /// Lyric-source privacy rows and the local subtitle endpoint entry are shown only after
    /// "自动匹配歌词" is switched on, so turning it off does not leave orphaned controls behind.
    fn lyrics_advanced_rows_visible(cfg: &MacDeskConfig) -> bool {
        cfg.island.auto_lyrics
    }

    /// The window is a borderless popup, so it lays itself out at its real logical
    /// size (content_scale stays 1.0) and clamps to the current monitor's work area.
    /// Maximizing fills the work area; restoring brings back `normal_size`.
    fn fit_monitor(&mut self, recenter: bool) {
        self.win.refresh_dpi_scale();
        let work = macdesk_win32::windows::window_monitor_work_area(self.win.hwnd_isize());
        let dpi = self.win.dpi_scale.max(0.5);
        let work_lw = ((work.width() as f32) / dpi).floor() as i32;
        let work_lh = ((work.height() as f32) / dpi).floor() as i32;
        let max_w = work_lw.max(480);
        let max_h = work_lh.max(480);
        let min_w = Self::MIN_W.min(max_w);
        let min_h = Self::MIN_H.min(max_h);
        let (width, height) = if self.maximized {
            (max_w, max_h)
        } else {
            (self.normal_size.0.clamp(min_w, max_w), self.normal_size.1.clamp(min_h, max_h))
        };
        self.content_scale = 1.0;
        let pw = (width as f32 * dpi).round() as i32;
        let ph = (height as f32 * dpi).round() as i32;
        let (x, y) = if self.maximized {
            (work.left, work.top)
        } else if recenter {
            (work.left + (work.width() - pw) / 2, work.top + (work.height() - ph) / 2)
        } else {
            (self.win.x.clamp(work.left, (work.right - pw).max(work.left)),
                self.win.y.clamp(work.top, (work.bottom - ph).max(work.top)))
        };
        self.win.set_bounds(x, y, width, height);
        if self.open && !self.minimized {
            self.dirty = true;
        }
    }

    /// Persists the current logical size as the user's preferred (restored) size.
    fn remember_current_size(&mut self, cfg: &mut MacDeskConfig, actions: &mut Vec<AppAction>) {
        let w = self.win.width.max(Self::MIN_W);
        let h = self.win.height.max(Self::MIN_H);
        self.normal_size = (w, h);
        if cfg.settings_win_w != w || cfg.settings_win_h != h {
            cfg.settings_win_w = w;
            cfg.settings_win_h = h;
            actions.push(AppAction::SaveConfig);
        }
    }

    pub fn handle_events(&mut self, cfg: &mut MacDeskConfig, actions: &mut Vec<AppAction>) {
        for ev in self.win.drain_events() {
            match ev {
                WindowEvent::CloseRequested => {
                    self.close();
                }
                WindowEvent::Deactivated => {
                    self.stop_recording();
                }
                WindowEvent::DisplayChanged => self.fit_monitor(false),
                WindowEvent::KeyDown { vk } => {
                    if let Some(slot) = self.recording_hotkey {
                        if vk == 0x1B {
                            // Esc cancels shortcut recording without closing Settings
                            self.stop_recording();
                        } else if vk == 0x08 || vk == 0x2E {
                            // Backspace / Delete disables this shortcut cleanly
                            slot.binding_mut(&mut cfg.keys).enabled = false;
                            self.stop_recording();
                            actions.push(AppAction::SaveConfig);
                        } else {
                            let (win, ctrl, alt, shift) = current_modifier_state_with_win();
                            if let Some(combo) =
                                format_hotkey_combo_with_win(win, ctrl, alt, shift, vk)
                            {
                                match HotkeyEdit::Record(slot, combo).apply(&mut cfg.keys, actions) {
                                    Ok(()) => self.stop_recording(),
                                    Err(notice) => {
                                        self.hotkey_notice = Some(notice);
                                        self.dirty = true;
                                    }
                                }
                            }
                        }
                    } else if self.search_focused {
                        match vk {
                            0x08 => {
                                self.search_query.pop();
                                self.search_selected = 0;
                                self.dirty = true;
                            }
                            0x1B => {
                                self.search_query.clear();
                                self.search_preedit.clear();
                                self.search_selected = 0;
                                self.search_focused = false;
                                self.dirty = true;
                            }
                            0x26 | 0x28 => {
                                let query = format!("{}{}", self.search_query, self.search_preedit);
                                let count = Self::search_matches(&query).len().min(6);
                                if count > 0 {
                                    self.search_selected = if vk == 0x26 {
                                        (self.search_selected + count - 1) % count
                                    } else {
                                        (self.search_selected + 1) % count
                                    };
                                    self.dirty = true;
                                }
                            }
                            0x0D => {
                                let query = format!("{}{}", self.search_query, self.search_preedit);
                                let matches = Self::search_matches(&query);
                                if let Some(&tab) = matches.get(self.search_selected.min(5)) {
                                    if tab != 4 { self.island_preview = None; }
                                    self.active_tab = tab;
                                    self.search_query.clear();
                                    self.search_preedit.clear();
                                    self.search_selected = 0;
                                    self.search_focused = false;
                                    self.quick_scroll = 0.0;
                                    self.wall_scroll = 0.0;
                                    self.log_scroll = 0.0;
                                    self.dirty = true;
                                }
                            }
                            _ => {}
                        }
                    } else if vk == 0x1B {
                        self.close();
                    } else if vk == 0x4B {
                        let (ctrl, _, _) = current_modifier_state();
                        if ctrl {
                            self.search_focused = true;
                            self.search_selected = 0;
                            self.win.focus_for_typing();
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::Char { ch } if self.search_focused && !ch.is_control() => {
                    if self.search_query.chars().count() < 48 {
                        self.search_query.push(ch);
                    }
                    self.search_selected = 0;
                    self.dirty = true;
                }
                WindowEvent::ImePreedit(pre) if self.search_focused => {
                    if self.search_preedit != pre {
                        self.search_preedit = pre;
                        self.search_selected = 0;
                        self.dirty = true;
                    }
                }
                WindowEvent::ImeCommit(committed) if self.search_focused => {
                    self.search_preedit.clear();
                    self.search_selected = 0;
                    for ch in committed.chars().filter(|ch| !ch.is_control()) {
                        if self.search_query.chars().count() >= 48 {
                            break;
                        }
                        self.search_query.push(ch);
                    }
                    self.dirty = true;
                }
                WindowEvent::CaptureLost => {
                    if self.dragging_slider.is_some() {
                        actions.push(AppAction::SaveConfig);
                    }
                    if self.resizing.take().is_some() {
                        self.remember_current_size(cfg, actions);
                        self.dirty = true;
                    }
                    self.dragging_window = false;
                    self.dragging_slider = None;
                    self.quick_scroll_drag = None;
                }
                WindowEvent::Wheel { delta, .. } => {
                    if self.active_tab == 11 {
                        self.ai_scroll = if delta > 0 { self.ai_scroll.saturating_sub(1) } else { self.ai_scroll.saturating_add(1) };
                        self.dirty = true;
                    }
                    let step = -(delta as f32 / 120.0) * 56.0;
                    if Self::form_scroll_tab(self.active_tab) && self.quick_max_scroll > 0.0 {
                        self.quick_scroll = (self.quick_scroll + step).clamp(0.0, self.quick_max_scroll);
                        self.dirty = true;
                    } else if self.active_tab == 1 && self.wall_max_scroll > 0.0 {
                        self.wall_scroll = (self.wall_scroll + step).clamp(0.0, self.wall_max_scroll);
                        self.dirty = true;
                    } else if self.active_tab == 9 && self.log_max_scroll > 0.0 {
                        self.log_scroll = (self.log_scroll + step).clamp(0.0, self.log_max_scroll);
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerMove { x, y } => {
                    let (x, y) = (x / self.content_scale, y / self.content_scale);
                    self.hover_pos = Some((x, y));
                    if let Some(grab) = self.quick_scroll_drag {
                        if let Some(track) = self.quick_scroll_track {
                            let target = Self::quick_scroll_from_drag(track, grab, y, self.quick_max_scroll);
                            if (target - self.quick_scroll).abs() > 0.01 {
                                self.quick_scroll = target;
                                self.dirty = true;
                            }
                        }
                    } else if let Some(rd) = self.resizing {
                        let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                        let dx = gx - rd.start_gx;
                        let dy = gy - rd.start_gy;
                        let dpi = self.win.dpi_scale.max(0.5);
                        let mut wpx = rd.start_w_px;
                        let mut hpx = rd.start_h_px;
                        let mut nx = rd.start_x;
                        let mut ny = rd.start_y;
                        if rd.right {
                            wpx = (rd.start_w_px + dx).clamp(rd.min_w_px, rd.max_w_px);
                        }
                        if rd.left {
                            wpx = (rd.start_w_px - dx).clamp(rd.min_w_px, rd.max_w_px);
                            nx = rd.start_x + (rd.start_w_px - wpx);
                        }
                        if rd.bottom {
                            hpx = (rd.start_h_px + dy).clamp(rd.min_h_px, rd.max_h_px);
                        }
                        if rd.top {
                            hpx = (rd.start_h_px - dy).clamp(rd.min_h_px, rd.max_h_px);
                            ny = rd.start_y + (rd.start_h_px - hpx);
                        }
                        let nw = (((wpx as f32) / dpi).round() as i32).max(Self::MIN_W);
                        let nh = (((hpx as f32) / dpi).round() as i32).max(Self::MIN_H);
                        if nw != self.win.width
                            || nh != self.win.height
                            || nx != self.win.x
                            || ny != self.win.y
                        {
                            self.win.set_bounds(nx, ny, nw, nh);
                            self.normal_size = (nw, nh);
                            self.hover_pos = None;
                            self.dirty = true;
                        }
                    } else if self.dragging_window {
                        let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                        let scale = self.win.dpi_scale * self.content_scale;
                        let nx = gx - (self.drag_offset.0 * scale).round() as i32;
                        let ny = gy - (self.drag_offset.1 * scale).round() as i32;
                        if nx != self.win.x || ny != self.win.y {
                            self.win.set_bounds(nx, ny, self.win.width, self.win.height);
                            if self.win.refresh_dpi_scale() {
                                self.fit_monitor(false);
                            }
                            // Opaque Settings backdrop doesn't depend on wallpaper position -> zero drag repaint!
                            if !cfg.solid_settings
                                && self.last_drag_paint.elapsed() >= std::time::Duration::from_millis(16)
                            {
                                self.last_drag_paint = std::time::Instant::now();
                                self.dirty = true;
                            }
                        }
                    } else if let Some(skey) = self.dragging_slider {
                        if let Some(sh) = self.sliders.iter().find(|s| s.key == skey) {
                            let pct = slider_value_from_x(sh.rect, x) as f32 / 100.0;
                            let val = sh.min + (sh.max - sh.min) * pct;
                            Self::apply_slider(cfg, skey, val, actions);
                            self.dirty = true;
                        }
                    } else {
                        // Controls in the quick-settings form are laid out in scrolled
                        // screen coordinates; only the visible viewport is interactive.
                        let clip = Self::form_scroll_tab(self.active_tab).then(|| self.quick_viewport());
                        let hit_idx = self
                            .hits
                            .iter()
                            .enumerate()
                            .rev()
                            .find(|(idx, (r, _))| {
                                r.contains(x, y)
                                    && clip.map_or(true, |v| {
                                        !self.quick_hit_range.contains(idx) || v.contains(x, y)
                                    })
                            })
                            .map(|(idx, _)| idx)
                            .unwrap_or(usize::MAX);
                        let tl_hov = RectF::new(20.0, 20.0, 62.0, 18.0).contains(x, y);
                        let sig = Some((hit_idx, tl_hov));
                        if sig != self.last_hover_sig {
                            self.last_hover_sig = sig;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerLeave => {
                    self.hover_pos = None;
                    if self
                        .last_hover_sig
                        .take()
                        .is_some_and(|(idx, tl)| idx != usize::MAX || tl)
                    {
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerUp {
                    button: MouseButton::Left,
                    ..
                } => {
                    let was_scrolling = self.quick_scroll_drag.take().is_some();
                    let was_resizing = self.resizing.take().is_some();
                    if was_scrolling || was_resizing || self.dragging_window || self.dragging_slider.is_some() {
                        self.win.release_capture();
                    }
                    if was_resizing {
                        self.remember_current_size(cfg, actions);
                        self.dirty = true;
                    }
                    if self.dragging_slider.is_some() {
                        actions.push(AppAction::SaveConfig);
                    }
                    self.dragging_window = false;
                    self.dragging_slider = None;
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    ..
                } => {
                    let (x, y) = (x / self.content_scale, y / self.content_scale);
                    // Only invoke SetWindowPos if Settings is not already foreground!
                    if !macdesk_win32::windows::is_window_foreground(self.win.hwnd_isize()) {
                        self.win.bring_to_front();
                    }

                    // Window edge resize (the borderless popup has no native sizing frame).
                    // The quick-settings scrollbar is grabbed from a wider invisible lane before
                    // window resizing so the tiny painted thumb is easy to drag to the very end.
                    if Self::form_scroll_tab(self.active_tab) && self.quick_max_scroll > 0.0 {
                        if let Some(track @ (top, height, thumb_h)) = self.quick_scroll_track {
                            let lane = RectF::new(self.quick_viewport().right() - 10.0, top - 4.0, 18.0, height + 8.0);
                            if lane.contains(x, y) {
                                let travel = (height - thumb_h).max(1.0);
                                let thumb_y = top + travel * (self.quick_scroll / self.quick_max_scroll).clamp(0.0, 1.0);
                                let grab = if y >= thumb_y - 4.0 && y <= thumb_y + thumb_h + 4.0 {
                                    y - thumb_y
                                } else {
                                    thumb_h * 0.5
                                };
                                self.quick_scroll = Self::quick_scroll_from_drag(track, grab, y, self.quick_max_scroll);
                                self.quick_scroll_drag = Some(grab);
                                self.win.set_capture();
                                self.dirty = true;
                                continue;
                            }
                        }
                    }
                    if !self.maximized {
                        let lw = self.win.width as f32;
                        let lh = self.win.height as f32;
                        // The borderless popup's outer 8px is rounded/transparent and never
                        // receives pointer messages on a layered window, so listen inside the
                        // visible rim instead (x/y 8..16) rather than in the dead transparent band.
                        let edge = 16.0f32;
                        let on_l = x <= edge;
                        let on_r = x >= lw - edge;
                        let on_t = y <= edge;
                        let on_b = y >= lh - edge;
                        if on_l || on_r || on_t || on_b {
                            let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                            let work = macdesk_win32::windows::window_monitor_work_area(self.win.hwnd_isize());
                            let dpi = self.win.dpi_scale.max(0.5);
                            let s = |v: i32| ((v as f32) * dpi).round() as i32;
                            self.resizing = Some(ResizeDrag {
                                start_gx: gx,
                                start_gy: gy,
                                start_x: self.win.x,
                                start_y: self.win.y,
                                start_w_px: s(self.win.width),
                                start_h_px: s(self.win.height),
                                left: on_l,
                                right: on_r,
                                top: on_t,
                                bottom: on_b,
                                min_w_px: s(Self::MIN_W),
                                min_h_px: s(Self::MIN_H),
                                max_w_px: work.width().max(s(Self::MIN_W)),
                                max_h_px: work.height().max(s(Self::MIN_H)),
                            });
                            self.win.set_capture();
                            self.dragging_window = false;
                            self.hover_pos = None;
                            self.last_hover_sig = None;
                            self.dirty = true;
                            continue;
                        }
                    }

                    // Sliders
                    let clip = Self::form_scroll_tab(self.active_tab).then(|| self.quick_viewport());
                    let can_hit_slider = |rect: RectF| {
                        rect.contains(x, y) && clip.map_or(true, |v| v.contains(x, y))
                    };
                    if let Some(sh) = self
                        .sliders
                        .iter()
                        .find(|s| can_hit_slider(s.rect.inset(-8.0, -7.0)))
                    {
                        let key = sh.key;
                        let pct = slider_value_from_x(sh.rect, x) as f32 / 100.0;
                        let val = sh.min + (sh.max - sh.min) * pct;
                        self.dragging_slider = Some(key);
                        self.win.set_capture();
                        Self::apply_slider(cfg, key, val, actions);
                        self.dirty = true;
                        continue;
                    }
                    // Interactive hits
                    let hit = self
                        .hits
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(idx, (r, _))| {
                            r.contains(x, y)
                                && clip.map_or(true, |v| {
                                    !self.quick_hit_range.contains(idx) || v.contains(x, y)
                                })
                        })
                        .map(|(_, (_, hit))| hit.clone());
                    if let Some(hit) = hit {
                        match hit {
                            SettingHit::Tab(idx) => {
                                self.stop_recording();
                                if idx != 4 { self.island_preview = None; }
                                self.active_tab = idx;
                                self.search_query.clear();
                                self.search_preedit.clear();
                                self.search_selected = 0;
                                self.search_focused = false;
                                self.quick_scroll = 0.0;
                                self.quick_scroll_drag = None;
                                self.wall_scroll = 0.0;
                                self.log_scroll = 0.0;
                                self.last_hover_sig = None;
                                self.dirty = true;
                            }
                            SettingHit::FocusSearch => {
                                self.search_focused = true;
                                self.win.focus_for_typing();
                                self.dirty = true;
                            }
                            SettingHit::ToggleResizeBlacklist(exe_path) => {
                                self.stop_recording();
                                let list = &mut cfg
                                    .stage_wall
                                    .experimental_live_resize_blacklist;
                                let already = list.iter().any(|entry| {
                                    super::stage_wall::resize_blacklist_entry_matches_exe(
                                        &exe_path, entry,
                                    )
                                });
                                if already {
                                    list.retain(|entry| {
                                        !super::stage_wall::resize_blacklist_entry_matches_exe(
                                            &exe_path, entry,
                                        )
                                    });
                                } else if let Some(name) = std::path::Path::new(&exe_path)
                                    .file_name()
                                    .and_then(|name| name.to_str())
                                {
                                    list.push(name.to_string());
                                }
                                actions.push(AppAction::SaveConfig);
                                self.dirty = true;
                            }
                            SettingHit::ClearResizeBlacklist => {
                                self.stop_recording();
                                cfg.stage_wall
                                    .experimental_live_resize_blacklist
                                    .clear();
                                actions.push(AppAction::SaveConfig);
                                self.dirty = true;
                            }
                            SettingHit::ClearSearch => {
                                self.search_query.clear();
                                self.search_preedit.clear();
                                self.search_focused = false;
                                self.dirty = true;
                            }
                            SettingHit::DisplayBarTab(enabled) => {
                                self.display_bar_tab = enabled;
                                self.dirty = true;
                            }
                            SettingHit::DockMetersTab(open) => {
                                self.dock_meters_tab = open;
                                self.dirty = true;
                            }
                            SettingHit::Close => self.close(),
                            SettingHit::Minimize => self.minimize(),
                            SettingHit::ToggleMaximize => {
                                self.maximized = !self.maximized;
                                self.fit_monitor(true);
                            }
                            SettingHit::Toggle(k) => {
                                self.stop_recording();
                                Self::apply_toggle(cfg, k, actions);
                                actions.push(AppAction::SaveConfig);
                                self.dirty = true;
                            }
                            SettingHit::Choice(k, v) if k.starts_with("preview.") => {
                                let mut draft = self.island_preview.unwrap_or(cfg.island.appearance);
                                self.island_preview = match k {
                                    "preview.apply" => {
                                        if cfg.island.appearance != draft {
                                            cfg.island.appearance = draft;
                                            actions.push(AppAction::SaveConfig);
                                        }
                                        None
                                    }
                                    "preview.cancel" => None,
                                    "preview.defaults" => Some(Default::default()),
                                    _ => {
                                        match k {
                                            "preview.width" => draft.width = v.parse().unwrap_or(draft.width),
                                            "preview.radius" => draft.radius = v.parse().unwrap_or(draft.radius),
                                            "preview.speed" => draft.speed = v.parse().unwrap_or(draft.speed),
                                            "preview.reduce" => draft.reduced_motion = v == "yes",
                                            _ => continue,
                                        }
                                        Some(draft)
                                    }
                                };
                                self.dirty = true;
                            }
                            SettingHit::Choice(k, v) => {
                                self.stop_recording();
                                Self::apply_choice(cfg, k, v, actions);
                                if k != "theme" {
                                    actions.push(AppAction::SaveConfig);
                                }
                                self.dirty = true;
                            }
                            SettingHit::FrameRateChoice(device, value) => {
                                self.stop_recording();
                                cfg.set_frame_rate_limit_for_display(&device, &value);
                                actions.push(AppAction::SaveConfig);
                                self.dirty = true;
                            }
                            SettingHit::RecordHotkey(slot) => {
                                if self.recording_hotkey == Some(slot) {
                                    self.stop_recording();
                                } else {
                                    self.hotkey_notice = None;
                                    self.recording_hotkey = Some(slot);
                                    set_hotkey_recording(true);
                                    self.dirty = true;
                                }
                            }
                            SettingHit::EditHotkey(edit) => {
                                self.stop_recording();
                                self.hotkey_notice = edit.apply(&mut cfg.keys, actions).err();
                                self.dirty = true;
                            }
                            SettingHit::ResetHotkeys => {
                                self.stop_recording();
                                let def = KeysConfig::default();
                                cfg.keys.global_enabled = def.global_enabled;
                                cfg.keys.launchpad = def.launchpad;
                                cfg.keys.switcher = def.switcher;
                                cfg.keys.stage_wall = def.stage_wall;
                                cfg.keys.color_picker = def.color_picker;
                                cfg.keys.toggle_taskbar = def.toggle_taskbar;
                                cfg.keys.window_snap_enabled = def.window_snap_enabled;
                                actions.push(AppAction::SaveConfig);
                                self.dirty = true;
                            }
                            SettingHit::Action(act) => {
                                self.stop_recording();
                                actions.push(act);
                                self.dirty = true;
                            }
                        }
                        continue;
                    }
                    self.stop_recording();
                    // Titlebar drag
                    if y <= 54.0 && !self.maximized {
                        self.dragging_window = true;
                        self.drag_offset = (x, y);
                        self.win.set_capture();
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_slider(cfg: &mut MacDeskConfig, key: &str, val: f32, actions: &mut Vec<AppAction>) {
        match key {
            "dock.iconSize" => cfg.dock.icon_size = val.round().clamp(32.0, 68.0),
            "dock.bottomOffset" => cfg.dock.bottom_offset = val.round().clamp(0.0, 20.0),
            "dock.secondary.iconSize" => cfg.dock.secondary.icon_size = Some(val.round().clamp(32.0, 68.0)),
            "dock.secondary.bottomOffset" => cfg.dock.secondary.bottom_offset = Some(val.round().clamp(0.0, 20.0)),
            "dock.magnifySize" => cfg.dock.magnify_size = val.round().clamp(56.0, 112.0),
            "dock.minimizedPreviewWidth" => {
                cfg.dock.minimized_preview_width = val.round().clamp(160.0, 300.0);
            }
            "dock.minimizedPreviewHeight" => {
                cfg.dock.minimized_preview_height = val.round().clamp(100.0, 260.0);
            }
            "dock.magnifyRange" => cfg.dock.magnify_range = (val * 10.0).round() / 10.0,
            "dock.iconGap" => cfg.dock.icon_gap = val.round().clamp(2.0, 16.0),
            "glass.blur" => {
                let b = val.round().clamp(0.0, 100.0) as u8;
                if cfg.glass_blur != b {
                    cfg.glass_blur = b;
                    actions.push(AppAction::SetGlassBlur(b));
                }
            }
            "glass.opacity" => {
                let o = val.round().clamp(20.0, 100.0) as u8;
                if cfg.glass_opacity != o {
                    cfg.glass_opacity = o;
                    actions.push(AppAction::SetGlassOpacity(o));
                }
            }
            "nightShift.warmth" => {
                let w = val.round().clamp(10.0, 90.0) as u8;
                cfg.night_shift.warmth = w;
                actions.push(AppAction::SetNightShiftWarmth(w));
            }
            _ => {}
        }
    }

    fn apply_toggle(cfg: &mut MacDeskConfig, key: &str, actions: &mut Vec<AppAction>) {
        match key {
            "tray.hookEnabled" => cfg.tray.hook_enabled = !cfg.tray.hook_enabled,
            "compatibility.enabled" => cfg.compatibility.enabled = !cfg.compatibility.enabled,
            "compatibility.autoGlodon" => cfg.compatibility.auto_glodon = !cfg.compatibility.auto_glodon,
            "startAsAdmin" => cfg.start_as_admin = !cfg.start_as_admin,
            "launchAtLogin" => {
                cfg.launch_at_login = !cfg.launch_at_login;
                macdesk_win32::util::set_launch_at_login(cfg.launch_at_login);
            }
            "desktopIcons" => actions.push(AppAction::ToggleDesktopIcons),
            "dock.enabled" => cfg.dock.enabled = !cfg.dock.enabled,
            "dock.meters.cpu" => cfg.dock.meters.cpu = !cfg.dock.meters.cpu,
            "dock.meters.memory" => cfg.dock.meters.memory = !cfg.dock.meters.memory,
            "dock.secondaryEnabled" => cfg.dock.secondary_enabled = !cfg.dock.secondary_enabled,
            "dock.reserve" => cfg.dock.reserve = !cfg.dock.reserve,
            "dock.magnify" => cfg.dock.magnify = !cfg.dock.magnify,
            "dock.bounce" => cfg.dock.bounce = !cfg.dock.bounce,
            "dock.showPreview" => cfg.dock.show_preview = !cfg.dock.show_preview,
            // Static last-frame capture and experimental live preview are mutually exclusive
            // modes; turning off the active one selects the other (never both off).
            "dock.minimizedPreview" => cfg.dock.toggle_preview_mode(false),
            "dock.experimentalLiveMinimized" => cfg.dock.toggle_preview_mode(true),
            "dock.showTooltip" => cfg.dock.show_tooltip = !cfg.dock.show_tooltip,
            "dock.adaptiveBackdrop" => cfg.dock.adaptive_backdrop = !cfg.dock.adaptive_backdrop,
            "dock.showFinder" => cfg.dock.show_finder = !cfg.dock.show_finder,
            "dock.showLaunchpad" => cfg.dock.show_launchpad = !cfg.dock.show_launchpad,
            "dock.showDownloads" => cfg.dock.show_downloads = !cfg.dock.show_downloads,
            "dock.showTrash" => cfg.dock.show_trash = !cfg.dock.show_trash,
            "dock.showSettings" => cfg.dock.show_settings = !cfg.dock.show_settings,
            "menubar.enabled" => cfg.menubar.enabled = !cfg.menubar.enabled,
            "menubar.secondary.enabled" => cfg.menubar.secondary.enabled = !cfg.menubar.secondary.enabled,
            "menubar.secondary.showDate" => cfg.menubar.secondary.show_date = !cfg.menubar.secondary.show_date,
            "menubar.secondary.showBattery" => cfg.menubar.secondary.show_battery = !cfg.menubar.secondary.show_battery,
            "menubar.secondary.showStats" => cfg.menubar.secondary.show_stats = !cfg.menubar.secondary.show_stats,
            "menubar.secondary.showNetSpeed" => cfg.menubar.secondary.show_net_speed = !cfg.menubar.secondary.show_net_speed,
            "menubar.secondary.showAi" => cfg.menubar.secondary.show_ai = !cfg.menubar.secondary.show_ai,
            "menubar.reserve" => cfg.menubar.reserve = !cfg.menubar.reserve,
            "menubar.showDate" => cfg.menubar.show_date = !cfg.menubar.show_date,
            "menubar.showSeconds" => cfg.menubar.show_seconds = !cfg.menubar.show_seconds,
            "menubar.showStats" => cfg.menubar.show_stats = !cfg.menubar.show_stats,
            "menubar.showNetSpeed" => cfg.menubar.show_net_speed = !cfg.menubar.show_net_speed,
            "menubar.showPeripheralBattery" => {
                cfg.menubar.show_peripheral_battery = !cfg.menubar.show_peripheral_battery;
            }
            "menubar.lowBatteryAlert" => {
                cfg.menubar.low_battery_alert = !cfg.menubar.low_battery_alert;
            }
            "island.hoverExpand" => cfg.island.hover_expand = !cfg.island.hover_expand,
            "island.enabled" => cfg.island.enabled = !cfg.island.enabled,
            "island.autoLyrics" => cfg.island.auto_lyrics = !cfg.island.auto_lyrics,
            "island.lyricsWhitelist" => {
                cfg.island.lyrics_whitelist_enabled = !cfg.island.lyrics_whitelist_enabled;
            }
            "island.lyricsAskUnknown" => {
                cfg.island.lyrics_ask_unknown = !cfg.island.lyrics_ask_unknown;
            }
            "subtitleApi.enabled" => {
                cfg.subtitle_api.enabled = !cfg.subtitle_api.enabled;
            }
            "island.takeoverOsd" => cfg.island.takeover_osd = !cfg.island.takeover_osd,
            "widgets.enabled" => cfg.widgets.enabled = !cfg.widgets.enabled,
            "widgets.clock" => cfg.widgets.clock = !cfg.widgets.clock,
            "widgets.stats" => cfg.widgets.stats = !cfg.widgets.stats,
            "widgets.media" => cfg.widgets.media = !cfg.widgets.media,
            "aiQuota.enabled" => cfg.ai_quota.enabled = !cfg.ai_quota.enabled,
            "aiQuota.showInMenuBar" => cfg.ai_quota.show_in_menu_bar = !cfg.ai_quota.show_in_menu_bar,
            "stageWall.experimentalLivePreviews" => {
                cfg.stage_wall.experimental_live_previews = !cfg.stage_wall.experimental_live_previews;
            }
            "stageWall.experimentalLiveResize" if cfg.stage_wall.experimental_live_previews => {
                cfg.stage_wall.experimental_live_resize = !cfg.stage_wall.experimental_live_resize;
            }
            "stageWall.showInMenuBar" => cfg.stage_wall.show_in_menu_bar = !cfg.stage_wall.show_in_menu_bar,
            "stageWall.focusHeroWidthLocked" => {
                cfg.stage_wall.focus_hero_width_locked = !cfg.stage_wall.focus_hero_width_locked;
            }
            "stageWall.focusHeroHeightLocked" => {
                cfg.stage_wall.focus_hero_height_locked = !cfg.stage_wall.focus_hero_height_locked;
            }
            "nightShift.enabled" => actions.push(AppAction::ToggleNightShift),
            "hotCorners.enabled" => cfg.hot_corners.enabled = !cfg.hot_corners.enabled,
            "keys.interceptWinA" => cfg.keys.intercept_win_a = !cfg.keys.intercept_win_a,
            "osd.replaceNative" => cfg.osd.replace_native = !cfg.osd.replace_native,
            "solidSettings" => cfg.solid_settings = !cfg.solid_settings,
            "updates.autoCheck" => cfg.updates.auto_check = !cfg.updates.auto_check,
            "logging.debug" => actions.push(AppAction::ToggleDebugLogging),
            _ => {}
        }
    }

    fn apply_choice(cfg: &mut MacDeskConfig, key: &str, val: String, actions: &mut Vec<AppAction>) {
        match key {
            "theme" => actions.push(AppAction::SetThemeMode(val)),
            "stylePreset" => match val.as_str() {
                "macos_frosted" => {
                    cfg.glass_style = "frosted".into();
                    cfg.glass_blur = 60;
                    cfg.glass_opacity = 78;
                    cfg.icon_style = "macos".into();
                    cfg.menubar.logo_style = "macdesk".into();
                    cfg.solid_settings = true;
                }
                "macos_liquid" => {
                    cfg.glass_style = "liquid".into();
                    cfg.glass_blur = 72;
                    cfg.glass_opacity = 62;
                    cfg.icon_style = "macos".into();
                    cfg.menubar.logo_style = "macdesk".into();
                    cfg.solid_settings = true;
                }
                "win11_mica" => {
                    cfg.glass_style = "mica".into();
                    cfg.glass_blur = 52;
                    cfg.glass_opacity = 84;
                    cfg.icon_style = "win11".into();
                    cfg.menubar.logo_style = "win11".into();
                    cfg.solid_settings = true;
                }
                "win11_acrylic" => {
                    cfg.glass_style = "acrylic".into();
                    cfg.glass_blur = 68;
                    cfg.glass_opacity = 74;
                    cfg.icon_style = "win11".into();
                    cfg.menubar.logo_style = "win11".into();
                    cfg.solid_settings = true;
                }
                _ => {}
            },
            "glassStyle" => cfg.glass_style = val,
            "iconStyle" => cfg.icon_style = val,
            "menubar.logoStyle" => cfg.menubar.logo_style = val,
            "renderer" => cfg.renderer = val,
            "taskbar.mode" => actions.push(AppAction::SetTaskbarMode(val)),
            "taskbar.secondaryMode" => cfg.taskbar.secondary_mode = match val.as_str() {
                "followPrimary" => SecondaryTaskbarMode::FollowPrimary,
                "show" => SecondaryTaskbarMode::Show,
                "hide" => SecondaryTaskbarMode::Hide,
                _ => SecondaryTaskbarMode::WithDock,
            },
            "widgets.display" => cfg.widgets.on_secondary_display = val == "secondary",
            "dock.launchMonitor" => cfg.dock.launch_on_source_monitor = val == "dock",
            "dock.meters.style" => cfg.dock.meters.style = if val == "bars" {
                DockMeterStyle::Bars
            } else {
                DockMeterStyle::Rings
            },
            "dock.meters.position" => cfg.dock.meters.position = if val == "left" {
                DockMeterPosition::Left
            } else {
                DockMeterPosition::Right
            },
            "dock.meters.displays" => cfg.dock.meters.displays = match val.as_str() {
                "secondary" => DockMeterDisplays::Secondary,
                "both" => DockMeterDisplays::Both,
                _ => DockMeterDisplays::Primary,
            },
            "menubar.secondary.hideMode" => cfg.menubar.secondary.hide_mode = val,
            "dock.secondary.hideMode" => cfg.dock.secondary.hide_mode = (val != "inherit").then_some(val),
            "dock.secondary.showRunning" => cfg.dock.secondary.show_running = match val.as_str() {
                "show" => Some(true), "hide" => Some(false), _ => None,
            },
            "dock.secondary.showPreview" => cfg.dock.secondary.show_preview = match val.as_str() {
                "show" => Some(true), "hide" => Some(false), _ => None,
            },
            "dock.secondary.syncSize" => {
                cfg.dock.secondary.icon_size = None;
                cfg.dock.secondary.bottom_offset = None;
            },
            "dock.hoverStyle" => cfg.dock.hover_style = val,
            "dock.revealSensitivity" => cfg.dock.reveal_sensitivity = val,
            "dock.experimentalLiveFps" => {
                cfg.dock.experimental_live_fps = val.parse().unwrap_or(10).clamp(2, 30);
            }
            "dock.hideMode" => {
                cfg.dock.auto_hide = val == "always";
                cfg.dock.hide_mode = val;
            }
            "menubar.hideMode" => cfg.menubar.hide_mode = val,
            "aiQuota.displayMode" => {
                cfg.ai_quota.show_used_pct = val == "used";
                actions.push(AppAction::RefreshAll);
            }
            "aiQuota.compactMode" => cfg.ai_quota.compact_mode = val,
            "stageWall.focusColumns" => {
                cfg.stage_wall.focus_columns = if val == "double" { "double" } else { "single" }.into();
            }
            "stageWall.focusHeroSide" => {
                cfg.stage_wall.focus_hero_side = if val == "right" { "right" } else { "left" }.into();
            }
            "stageWall.focusHeroVertical" => {
                cfg.stage_wall.focus_hero_vertical = if val == "bottom" { "bottom" } else { "top" }.into();
            }
            "stageWall.focusHudVertical" => {
                cfg.stage_wall.focus_hud_vertical = if val == "bottom" { "bottom" } else { "top" }.into();
            }
            "stageWall.focusSecondaryHudVertical" => {
                cfg.stage_wall.focus_secondary_hud_vertical =
                    if val == "bottom" { "bottom" } else { "top" }.into();
            }
            "stageWall.focusRailHeaderVertical" => {
                cfg.stage_wall.focus_rail_header_vertical =
                    if val == "bottom" { "bottom" } else { "top" }.into();
            }
            "stageWall.focusSecondaryRailHeaderVertical" => {
                cfg.stage_wall.focus_secondary_rail_header_vertical =
                    if val == "bottom" { "bottom" } else { "top" }.into();
            }
            "stageWall.chainMode" => {
                cfg.stage_wall.set_chain_mode(&val);
            }
            "island.placement" => cfg.island.placement = val,
            "keys.winKeyAction" => cfg.keys.win_key_action = val,
            "updates.mirror" => cfg.updates.mirror = val,
            _ => {}
        }
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
        fps: f32,
    ) {
        if !self.open || self.minimized {
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }
        if self.needs_front {
            self.needs_front = false;
            self.win.bring_to_front();
        } else {
            self.win.show();
        }

        let tabs = Self::tab_labels();
        let subtitles = Self::tab_subtitles();

        let appearance = self.island_preview.unwrap_or(cfg.island.appearance);
        let active_tab = self.active_tab;
        let display_bar_tab = self.display_bar_tab;
        let dock_meters_tab = self.dock_meters_tab;
        let mut ime_anchor = None;
        let ai_scroll = self.ai_scroll.min(snap.ai_quota.all_providers.len().saturating_sub(Self::AI_PROVIDER_ROWS));
        self.ai_scroll = ai_scroll;
        let hover_pos = self.hover_pos;
        let quick_scroll = self.quick_scroll;
        let mut quick_max_scroll = 0.0f32;
        let mut quick_hit_start = 0usize;
        let mut quick_hit_end = 0usize;
        let mut quick_scrollbar: Option<(f32, f32, f32)> = None;
        let wall_scroll = self.wall_scroll;
        let log_scroll = self.log_scroll;
        let recording_hotkey = self.recording_hotkey;
        let hotkey_notice = self.hotkey_notice.as_deref();
        let search_query = self.search_query.clone();
        let search_preedit = self.search_preedit.clone();
        let search_selected = self.search_selected;
        let search_focused = self.search_focused;
        let mut wall_max_scroll = 0.0f32;
        let mut log_max_scroll = 0.0f32;
        let mut hits = Vec::new();
        let mut sliders = Vec::new();

        let content_scale = self.content_scale;
        let maximized = self.maximized;
        let win_w = self.win.width as f32;
        let win_h = self.win.height as f32;
        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| c.draw_scaled(content_scale, |c| {
            let root = RectF::new(8.0, 8.0, (win_w - 16.0).max(100.0), (win_h - 16.0).max(100.0));
            c.draw_settings_backdrop(root, 22.0, theme, cfg.solid_settings);
            // The settings page has its own visual system. A quiet workspace keeps
            // dense controls readable while the dark rail makes navigation obvious.
            let workspace_top = if theme.dark {
                Color::rgb_u8(25, 31, 48, 0.98)
            } else {
                Color::rgb_u8(248, 250, 253, 0.99)
            };
            let workspace_bottom = if theme.dark {
                Color::rgb_u8(17, 22, 36, 0.98)
            } else {
                Color::rgb_u8(241, 244, 249, 0.99)
            };
            c.fill_gradient_rounded_rect(root.inset(1.0, 1.0), 21.0, workspace_top, workspace_bottom);

            // Sidebar
            let sb = RectF::new(root.x, root.y, 232.0, root.h);
            let rail_top = if theme.dark {
                Color::rgb_u8(12, 18, 33, 0.99)
            } else {
                Color::rgb_u8(239, 242, 248, 0.98)
            };
            let rail_bottom = if theme.dark {
                Color::rgb_u8(8, 13, 26, 0.99)
            } else {
                Color::rgb_u8(230, 234, 242, 0.98)
            };
            c.fill_gradient_rounded_rect(sb, 22.0, rail_top, rail_bottom);
            c.draw_line(
                sb.right(),
                root.y + 10.0,
                sb.right(),
                root.bottom() - 10.0,
                if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.16) } else { Color::rgb_u8(210, 218, 230, 0.92) },
                0.8,
            );

            // macOS Traffic Lights (Red = Close, Yellow = Minimize, Green = Recenter) with hover symbols
            let tl_zone = RectF::new(sb.x + 12.0, sb.y + 12.0, 62.0, 18.0);
            let tl_hov = hover_pos.is_some_and(|(x, y)| tl_zone.contains(x, y));
            let close_dot = RectF::new(sb.x + 14.0, sb.y + 14.0, 14.0, 14.0);
            let min_dot = RectF::new(sb.x + 34.0, sb.y + 14.0, 14.0, 14.0);
            let mid_dot = RectF::new(sb.x + 54.0, sb.y + 14.0, 14.0, 14.0);
            c.fill_circle(close_dot.cx(), close_dot.cy(), 6.5, theme.danger);
            c.fill_circle(min_dot.cx(), min_dot.cy(), 6.5, theme.warn);
            c.fill_circle(mid_dot.cx(), mid_dot.cy(), 6.5, theme.success);
            if tl_hov {
                let sym = Color::rgba(0.18, 0.05, 0.04, 0.85);
                c.draw_text("×", close_dot, 10.5, TextWeight::Bold, sym, TextAlign::Center);
                c.draw_text("−", min_dot, 10.5, TextWeight::Bold, sym, TextAlign::Center);
                c.draw_text("+", mid_dot, 10.0, TextWeight::Bold, sym, TextAlign::Center);
            }
            hits.push((close_dot.inset(-3.0, -3.0), SettingHit::Close));
            hits.push((min_dot.inset(-3.0, -3.0), SettingHit::Minimize));
            hits.push((mid_dot.inset(-3.0, -3.0), SettingHit::ToggleMaximize));

            let rail_text = if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.96) } else { Color::rgb_u8(24, 35, 59, 1.0) };
            let rail_muted = if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.54) } else { Color::rgb_u8(96, 112, 139, 0.96) };
            let rail_tertiary = if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.34) } else { Color::rgb_u8(138, 149, 168, 0.90) };
            c.fill_circle(sb.x + 28.0, sb.y + 56.0, 17.0, theme.accent.with_alpha(if theme.dark { 0.22 } else { 0.12 }));
            c.draw_macdesk_logo(sb.x + 28.0, sb.y + 56.0, 19.0, theme.accent);
            c.draw_text(
                "MacDesk",
                RectF::new(sb.x + 52.0, sb.y + 43.0, sb.w - 66.0, 22.0),
                16.0,
                TextWeight::Bold,
                rail_text,
                TextAlign::Left,
            );
            c.draw_text(
                "偏好设置中心",
                RectF::new(sb.x + 52.0, sb.y + 66.0, sb.w - 66.0, 16.0),
                10.5,
                TextWeight::Medium,
                rail_muted,
                TextAlign::Left,
            );

            let nav_sections: Vec<(&str, Vec<usize>)> = vec![
                ("外观与桌面", vec![0, 1, 2, 12]),
                ("交互与体验", vec![3, 4, 5, 6]),
                ("效率工具", vec![7, 8, 9]),
                ("系统与高级", vec![10, 11]),
            ];
            let mut nav_y = sb.y + 94.0;
            for (section, indices) in nav_sections {
                c.draw_text(
                    section,
                    RectF::new(sb.x + 16.0, nav_y, sb.w - 32.0, 13.0),
                    9.6,
                    TextWeight::SemiBold,
                    rail_tertiary,
                    TextAlign::Left,
                );
                nav_y += 16.0;
                for idx in indices {
                    let name = tabs[idx];
                    let r = RectF::new(sb.x + 12.0, nav_y, sb.w - 24.0, 28.0);
                    let sel = idx == active_tab;
                    let hov = hover_pos.is_some_and(|(x, y)| r.contains(x, y));
                    let nav_matches = search_query.is_empty()
                        || name.to_lowercase().contains(&search_query.to_lowercase())
                        || subtitles[idx].to_lowercase().contains(&search_query.to_lowercase());
                    if sel {
                        c.fill_rounded_rect(r, 10.0, if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.12) } else { Color::rgba(1.0, 1.0, 1.0, 0.96) });
                        if !theme.dark {
                            c.stroke_rounded_rect(r.inset(0.5, 0.5), 10.0, Color::rgb_u8(222, 228, 238, 0.92), 0.8);
                        }
                        c.fill_rounded_rect(RectF::new(r.x, r.y + 5.0, 3.0, r.h - 10.0), 1.5, theme.accent);
                    } else if hov {
                        c.fill_rounded_rect(r, 10.0, if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.07) } else { Color::rgba(1.0, 1.0, 1.0, 0.58) });
                    }
                    let glyph = match idx {
                        0 => "Aa", 1 => "W", 2 => "D", 12 => "2",
                        3 => "M", 4 => "I", 5 => "W", 6 => "AI",
                        7 => "⌘", 8 => "↗", 9 => "≡", 10 => "A", 11 => "AI",
                        _ => "•",
                    };
                    let glyph_r = RectF::new(r.x + 8.0, r.y + 5.0, 24.0, 18.0);
                    c.fill_rounded_rect(glyph_r, 6.0, if sel { theme.accent.with_alpha(0.14) } else { rail_tertiary.with_alpha(0.12) });
                    c.draw_text(glyph, glyph_r, 9.2, TextWeight::Bold, if sel { theme.accent } else { rail_tertiary }, TextAlign::Center);
                    c.draw_text(
                        name,
                        RectF::new(r.x + 40.0, r.y, r.w - 54.0, r.h),
                        12.1,
                        if sel { TextWeight::SemiBold } else { TextWeight::Medium },
                        if sel {
                            if theme.dark { rail_text } else { theme.accent }
                        } else if nav_matches {
                            rail_muted
                        } else {
                            rail_muted.with_alpha(0.32)
                        },
                        TextAlign::Left,
                    );
                    if idx == 8 && snap.update.has_update {
                        c.fill_circle(r.right() - 14.0, r.cy(), 4.2, if sel { theme.accent } else { theme.success });
                    }
                    hits.push((r, SettingHit::Tab(idx)));
                    nav_y += 30.0;
                }
                nav_y += 4.0;
            }

            // Sidebar Bottom Clickable GitHub Repository Card
            let gh_foot = RectF::new(sb.x + 12.0, sb.bottom() - 56.0, sb.w - 24.0, 44.0);
            let hov_gh = hover_pos.is_some_and(|(x, y)| gh_foot.contains(x, y));
            let gh_foot_bg = if hov_gh {
                theme.accent.with_alpha(0.20)
            } else if theme.dark {
                Color::rgba(1.0, 1.0, 1.0, 0.075)
            } else {
                Color::rgba(1.0, 1.0, 1.0, 0.72)
            };
            c.fill_rounded_rect(gh_foot, 11.0, gh_foot_bg);
            c.stroke_rounded_rect(
                gh_foot,
                11.0,
                if hov_gh { theme.accent.with_alpha(0.75) } else if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.14) } else { Color::rgb_u8(213, 220, 231, 0.96) },
                0.9,
            );
            c.draw_text(
                &format!("GitHub · {}", GITHUB_REPO),
                RectF::new(gh_foot.x + 10.0, gh_foot.y + 5.0, gh_foot.w - 20.0, 17.0),
                11.2,
                TextWeight::SemiBold,
                if hov_gh { theme.accent } else { rail_text },
                TextAlign::Left,
            );
            c.draw_text(
                &format!("v{} · 点击打开开源主页", env!("CARGO_PKG_VERSION")),
                RectF::new(gh_foot.x + 10.0, gh_foot.y + 23.0, gh_foot.w - 20.0, 14.0),
                9.8,
                TextWeight::Normal,
                rail_muted,
                TextAlign::Left,
            );
            hits.push((gh_foot, SettingHit::Action(AppAction::OpenUrl(GITHUB_URL.into()))));

            // Content Area + Explicit Top-Right Minimize (−) & Close (×) Window Buttons!
            let content = RectF::new(sb.right() + 26.0, root.y + 18.0, root.w - sb.w - 52.0, root.h - 36.0);
            let header_glyph = match active_tab {
                0 => "Aa", 1 => "W", 2 => "D", 12 => "2", 3 => "M", 4 => "I",
                5 => "W", 6 => "AI", 7 => "⌘", 8 => "↗", 9 => "≡", 10 => "A", 11 => "AI", _ => "•",
            };
            let header_badge = RectF::new(content.x + 14.0, content.y + 2.0, 34.0, 34.0);
            c.fill_rounded_rect(header_badge, 10.0, theme.accent.with_alpha(if theme.dark { 0.20 } else { 0.12 }));
            c.draw_text(header_glyph, header_badge, 11.5, TextWeight::Bold, theme.accent, TextAlign::Center);
            c.draw_text(
                tabs[active_tab],
                RectF::new(content.x + 58.0, content.y + 1.0, content.w - 260.0, 28.0),
                21.0,
                TextWeight::Bold,
                theme.text,
                TextAlign::Left,
            );
            c.draw_text(
                subtitles[active_tab],
                RectF::new(content.x + 58.0, content.y + 29.0, content.w - 260.0, 16.0),
                10.8,
                TextWeight::Normal,
                theme.text_muted,
                TextAlign::Left,
            );
            c.draw_line(
                content.x + 14.0,
                content.y + 82.0,
                content.right(),
                content.y + 82.0,
                if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.13) } else { Color::rgb_u8(225, 231, 240, 1.0) },
                0.8,
            );

            // A dedicated command row keeps search and page-specific controls in
            // one predictable band. The old single-line header made the search
            // field collide with the Dock and monitor segmented controls.
            let command_y = content.y + 54.0;
            let search_rect = RectF::new(content.x + 14.0, command_y, 238.0, 28.0);
            let search_hover = hover_pos.is_some_and(|(x, y)| search_rect.contains(x, y));
            let search_bg = if search_focused {
                theme.accent.with_alpha(if theme.dark { 0.20 } else { 0.11 })
            } else if search_hover {
                theme.accent.with_alpha(if theme.dark { 0.14 } else { 0.08 })
            } else if theme.dark {
                Color::rgba(1.0, 1.0, 1.0, 0.08)
            } else {
                Color::rgb_u8(255, 255, 255, 0.84)
            };
            c.fill_rounded_rect(search_rect, 14.0, search_bg);
            c.stroke_rounded_rect(
                search_rect.inset(0.5, 0.5),
                14.0,
                if search_focused { theme.accent.with_alpha(0.75) } else if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.16) } else { Color::rgb_u8(218, 225, 236, 0.96) },
                0.8,
            );
            ime_anchor = c.draw_editable_text(
                &search_query, &search_preedit, "⌕  搜索设置 · Ctrl K",
                RectF::new(search_rect.x + 12.0, search_rect.y, search_rect.w - 38.0, search_rect.h),
                10.8, TextWeight::SemiBold, theme.text, theme.text_muted, theme.accent,
                search_focused, false, true, false,
            );
            hits.push((RectF::new(search_rect.x, search_rect.y, search_rect.w - 30.0, search_rect.h), SettingHit::FocusSearch));
            if !search_query.is_empty() {
                let clear = RectF::new(search_rect.right() - 28.0, search_rect.y + 4.0, 20.0, 20.0);
                c.fill_circle(clear.cx(), clear.cy(), 8.0, theme.text_muted.with_alpha(0.18));
                c.draw_text("×", clear, 11.0, TextWeight::Bold, theme.text_muted, TextAlign::Center);
                hits.push((clear.inset(-3.0, -3.0), SettingHit::ClearSearch));
            }

            let mut command_has_context = false;
            if active_tab == 2 {
                command_has_context = true;
                for (index, (label, selected, hit)) in [
                    ("外观与图标", !dock_meters_tab, SettingHit::DockMetersTab(false)),
                    ("性能仪表", dock_meters_tab, SettingHit::DockMetersTab(true)),
                ].into_iter().enumerate() {
                    let r = RectF::new(content.right() - 190.0 + index as f32 * 96.0, command_y, 92.0, 28.0);
                    c.fill_rounded_rect(r, 12.0, if selected { theme.accent } else { theme.text.with_alpha(0.06) });
                    c.draw_text(label, r, 14.0, TextWeight::Medium,
                        if selected { Color::rgba(1.0, 1.0, 1.0, 1.0) } else { theme.text }, TextAlign::Center);
                    hits.push((r, hit));
                }
            }
            if active_tab == 12 {
                command_has_context = true;
                for (index, (label, show_bar)) in [
                    ("程序坞与任务栏", false),
                    ("副屏顶栏与组件", true),
                ]
                .into_iter()
                .enumerate()
                {
                    let r = RectF::new(content.right() - 216.0 + index as f32 * 106.0, command_y, 102.0, 28.0);
                    draw_pill_button(c, r, label, display_bar_tab == show_bar,
                        hover_pos.is_some_and(|(x, y)| r.contains(x, y)), theme);
                    hits.push((r, SettingHit::DisplayBarTab(show_bar)));
                }
            }
            if !command_has_context {
                let save_badge = RectF::new(content.right() - 106.0, command_y, 92.0, 28.0);
                c.fill_rounded_rect(save_badge, 14.0, if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.075) } else { Color::rgba(1.0, 1.0, 1.0, 0.72) });
                c.draw_text("●  自动保存", save_badge, 10.2, TextWeight::Medium, theme.success, TextAlign::Center);
            }

            let workspace = RectF::new(
                content.x,
                content.y + 92.0,
                content.w,
                (content.bottom() - content.y - 92.0).max(100.0),
            );
            c.fill_rounded_rect(
                workspace,
                16.0,
                if theme.dark { Color::rgba(0.0, 0.0, 0.0, 0.15) } else { Color::rgb_u8(244, 246, 250, 0.94) },
            );
            c.stroke_rounded_rect(
                workspace.inset(0.5, 0.5),
                16.0,
                if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.08) } else { Color::rgb_u8(225, 231, 240, 0.84) },
                0.8,
            );

            let win_min_btn = RectF::new(content.right() - 102.0, content.y + 2.0, 28.0, 28.0);
            let win_max_btn = RectF::new(content.right() - 66.0, content.y + 2.0, 28.0, 28.0);
            let win_cls_btn = RectF::new(content.right() - 30.0, content.y + 2.0, 28.0, 28.0);
            let hov_min = hover_pos.is_some_and(|(x, y)| win_min_btn.contains(x, y));
            let hov_cls = hover_pos.is_some_and(|(x, y)| win_cls_btn.contains(x, y));

            c.fill_rounded_rect(
                win_min_btn,
                8.0,
                if hov_min { theme.surface_card_hover } else { theme.surface_card },
            );
            c.draw_text("−", win_min_btn, 15.0, TextWeight::SemiBold, theme.text, TextAlign::Center);
            hits.push((win_min_btn, SettingHit::Minimize));
            let hov_max = hover_pos.is_some_and(|(x, y)| win_max_btn.contains(x, y));
            c.fill_rounded_rect(win_max_btn, 8.0,
                if hov_max { theme.surface_card_hover } else { theme.surface_card });
            c.draw_text(if maximized { "❐" } else { "□" }, win_max_btn,
                15.0, TextWeight::SemiBold, theme.text, TextAlign::Center);
            hits.push((win_max_btn, SettingHit::ToggleMaximize));

            c.fill_rounded_rect(
                win_cls_btn,
                8.0,
                if hov_cls { theme.danger } else { theme.surface_card },
            );
            c.draw_text(
                "×",
                win_cls_btn,
                16.0,
                TextWeight::SemiBold,
                if hov_cls { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.text },
                TextAlign::Center,
            );
            hits.push((win_cls_btn, SettingHit::Close));

            fn draw_settings_card(c: &GlassCanvas<'_>, rect: RectF, radius: f32, theme: &Theme, alpha_mul: f32) {
                if theme.dark {
                    c.fill_rounded_rect(rect, radius, Color::rgba(1.0, 1.0, 1.0, 0.068 * alpha_mul));
                    c.stroke_rounded_rect(
                        rect.inset(0.5, 0.5),
                        radius,
                        Color::rgba(1.0, 1.0, 1.0, 0.115 * alpha_mul),
                        0.85,
                    );
                } else {
                    c.fill_rounded_rect(
                        RectF::new(rect.x, rect.y + 1.5, rect.w, rect.h),
                        radius,
                        Color::rgba(0.12, 0.17, 0.25, 0.055 * alpha_mul),
                    );
                    c.fill_rounded_rect(rect, radius, Color::rgb_u8(255, 255, 255, 0.98 * alpha_mul));
                    c.stroke_rounded_rect(
                        rect.inset(0.5, 0.5),
                        radius,
                        Color::rgb_u8(225, 231, 240, 0.96 * alpha_mul),
                        0.9,
                    );
                }
            }

            fn draw_beautify_card(
                c: &GlassCanvas<'_>,
                rect: RectF,
                icon: &str,
                title: &str,
                desc: &str,
                action: AppAction,
                active: bool,
                hovered: bool,
                theme: &Theme,
                hits: &mut Vec<(RectF, SettingHit)>,
            ) {
                let fill = if active {
                    theme.accent.with_alpha(if theme.dark { 0.18 } else { 0.10 })
                } else if hovered {
                    theme.accent.with_alpha(if theme.dark { 0.12 } else { 0.06 })
                } else {
                    theme.surface_card
                };
                c.fill_rounded_rect(rect, 14.0, fill);
                c.stroke_rounded_rect(
                    rect.inset(0.5, 0.5),
                    14.0,
                    if active {
                        theme.accent.with_alpha(0.78)
                    } else if hovered {
                        theme.accent.with_alpha(0.42)
                    } else {
                        theme.glass_divider
                    },
                    if active { 1.25 } else { 0.8 },
                );
                let icon_box = RectF::new(rect.x + 12.0, rect.y + 16.0, 34.0, 34.0);
                c.fill_rounded_rect(icon_box, 11.0, theme.accent.with_alpha(if active { 0.22 } else { 0.13 }));
                c.draw_text(icon, icon_box, 14.0, TextWeight::Bold, theme.accent, TextAlign::Center);
                c.draw_text(
                    title,
                    RectF::new(rect.x + 56.0, rect.y + 10.0, rect.w - 122.0, 19.0),
                    12.8,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Left,
                );
                c.draw_text(
                    desc,
                    RectF::new(rect.x + 56.0, rect.y + 32.0, rect.w - 68.0, 28.0),
                    10.2,
                    TextWeight::Normal,
                    theme.text_muted,
                    TextAlign::Left,
                );
                let badge = RectF::new(rect.right() - 60.0, rect.y + 12.0, 48.0, 22.0);
                c.draw_text(
                    if active { "已应用" } else { "应用" },
                    badge,
                    9.6,
                    TextWeight::SemiBold,
                    if active { theme.accent } else { theme.text_muted },
                    TextAlign::Center,
                );
                hits.push((rect, SettingHit::Action(action)));
            }

            struct FormBuilder<'a, 'b> {
                c: &'a GlassCanvas<'b>,
                content: RectF,
                row_y: f32,
                compact_spacing: f32,
                theme: &'a Theme,
                hover_pos: Option<(f32, f32)>,
                hits: &'a mut Vec<(RectF, SettingHit)>,
                sliders: &'a mut Vec<SliderHit>,
            }
            impl<'a, 'b> FormBuilder<'a, 'b> {
                fn add_toggle(&mut self, title: &str, desc: &str, on: bool, key: &'static str) {
                    let card = RectF::new(self.content.x, self.row_y, self.content.w, 54.0);
                    draw_settings_card(self.c, card, 14.0, self.theme, 1.0);
                    if on {
                        self.c.fill_rounded_rect(
                            RectF::new(card.x + 1.0, card.y + 12.0, 3.0, card.h - 24.0),
                            1.5,
                            self.theme.accent,
                        );
                    }
                    self.c.draw_text(title, RectF::new(card.x + 16.0, card.y + 8.0, card.w - 86.0, 20.0), 13.5, TextWeight::SemiBold, self.theme.text, TextAlign::Left);
                    self.c.draw_text(desc, RectF::new(card.x + 16.0, card.y + 29.0, card.w - 86.0, 16.0), 11.0, TextWeight::Normal, self.theme.text_muted, TextAlign::Left);
                    let sw = RectF::new(card.right() - 56.0, card.cy() - 12.0, 42.0, 24.0);
                    draw_mac_switch(self.c, sw, on, self.theme);
                    self.hits.push((sw.inset(-8.0, -8.0), SettingHit::Toggle(key)));
                    self.row_y += 62.0;
                }

                fn add_action(&mut self, title: &str, desc: &str, btn_label: &str, action: AppAction) {
                    let card = RectF::new(self.content.x, self.row_y, self.content.w, 54.0);
                    draw_settings_card(self.c, card, 14.0, self.theme, 1.0);
                    self.c.draw_text(
                        title,
                        RectF::new(card.x + 16.0, card.y + 8.0, card.w - 132.0, 20.0),
                        13.5,
                        TextWeight::SemiBold,
                        self.theme.text,
                        TextAlign::Left,
                    );
                    self.c.draw_text_ex(
                        desc,
                        RectF::new(card.x + 16.0, card.y + 29.0, card.w - 132.0, 16.0),
                        11.0,
                        TextWeight::Normal,
                        self.theme.text_muted,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    let btn = RectF::new(card.right() - 108.0, card.cy() - 13.0, 96.0, 26.0);
                    draw_pill_button(
                        self.c,
                        btn,
                        btn_label,
                        false,
                        self.hover_pos.is_some_and(|(x, y)| btn.contains(x, y)),
                        self.theme,
                    );
                    self.hits.push((btn, SettingHit::Action(action)));
                    self.row_y += 62.0;
                }

                fn add_note(&mut self, text: &str) {
                    let rect = RectF::new(
                        self.content.x + 6.0,
                        self.row_y,
                        self.content.w - 12.0,
                        36.0,
                    );
                    self.c.draw_text_ex(
                        text,
                        rect,
                        10.8,
                        TextWeight::Normal,
                        self.theme.text_muted,
                        TextAlign::Left,
                        true,
                        true,
                    );
                    self.row_y += 42.0;
                }

                /// Per-source lyric permission list: each row can be forgotten so the
                /// app returns to the undecided state and may be asked again.
                fn add_lyrics_app_list(
                    &mut self,
                    title: &str,
                    empty_hint: &str,
                    apps: &[String],
                    action: impl Fn(&str) -> AppAction,
                ) {
                    self.c.draw_text(
                        &format!("{title}（{}）", apps.len()),
                        RectF::new(self.content.x + 4.0, self.row_y, self.content.w - 8.0, 20.0),
                        12.0,
                        TextWeight::SemiBold,
                        self.theme.text,
                        TextAlign::Left,
                    );
                    self.row_y += 24.0;
                    if apps.is_empty() {
                        self.c.draw_text_ex(
                            empty_hint,
                            RectF::new(self.content.x + 10.0, self.row_y, self.content.w - 20.0, 18.0),
                            11.0,
                            TextWeight::Normal,
                            self.theme.text_muted,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        self.row_y += 26.0;
                        return;
                    }
                    for app in apps {
                        let r = RectF::new(self.content.x, self.row_y, self.content.w, 36.0);
                        draw_settings_card(self.c, r, 11.0, self.theme, 1.0);
                        self.c.draw_text_ex(
                            app,
                            RectF::new(r.x + 14.0, r.y, r.w - 100.0, r.h),
                            12.0,
                            TextWeight::Medium,
                            self.theme.text,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        let btn = RectF::new(r.right() - 76.0, r.cy() - 12.0, 62.0, 24.0);
                        draw_pill_button(
                            self.c,
                            btn,
                            "移除",
                            false,
                            self.hover_pos.is_some_and(|(x, y)| btn.contains(x, y)),
                            self.theme,
                        );
                        let act = action(app);
                        self.hits.push((btn, SettingHit::Action(act)));
                        self.row_y += 42.0;
                    }
                    self.row_y += 4.0;
                }

                /// One source-screen card for the custom chain graph: target chips wrap into
                /// additional rows for wider setups, so every connected screen stays selectable.
                fn add_chain_targets(
                    &mut self,
                    title: &str,
                    targets: &[(&str, bool, AppAction)],
                ) {
                    let gap = 8.0;
                    let chip_w = 94.0;
                    let chip_h = 30.0;
                    let cols = (((self.content.w - 32.0 + gap) / (chip_w + gap)).floor() as usize)
                        .max(1);
                    let rows = targets.len().div_ceil(cols).max(1);
                    let card_h = 44.0 + rows as f32 * (chip_h + 8.0) + 4.0;
                    let card =
                        RectF::new(self.content.x, self.row_y, self.content.w, card_h);
                    draw_settings_card(self.c, card, 14.0, self.theme, 1.0);
                    self.c.draw_text(
                        title,
                        RectF::new(card.x + 16.0, card.y + 10.0, card.w - 32.0, 20.0),
                        12.8,
                        TextWeight::SemiBold,
                        self.theme.text,
                        TextAlign::Left,
                    );
                    if targets.is_empty() {
                        self.c.draw_text(
                            "当前没有其他已连接的显示屏可作为联动目标",
                            RectF::new(card.x + 16.0, card.y + 40.0, card.w - 32.0, 24.0),
                            11.0,
                            TextWeight::Normal,
                            self.theme.text_muted,
                            TextAlign::Left,
                        );
                    } else {
                        for (index, (label, on, action)) in targets.iter().enumerate() {
                            let row = index / cols;
                            let col = index % cols;
                            let rect = RectF::new(
                                card.x + 16.0 + col as f32 * (chip_w + gap),
                                card.y + 40.0 + row as f32 * (chip_h + 8.0),
                                chip_w,
                                chip_h,
                            );
                            draw_pill_button(
                                self.c,
                                rect,
                                label,
                                *on,
                                self.hover_pos.is_some_and(|(x, y)| rect.contains(x, y)),
                                self.theme,
                            );
                            self.hits.push((rect, SettingHit::Action(action.clone())));
                        }
                    }
                    self.row_y = card.bottom() + 8.0;
                }

                fn add_choices(&mut self, title: &str, cur: &str, key: &'static str, opts: &[(&str, &str)]) {
                    let card = RectF::new(self.content.x, self.row_y, self.content.w, 58.0);
                    draw_settings_card(self.c, card, 14.0, self.theme, 1.0);
                    self.c.draw_text(title, RectF::new(card.x + 16.0, card.y, 170.0, card.h), 13.5, TextWeight::SemiBold, self.theme.text, TextAlign::Left);
                    let n = opts.len() as f32;
                    let max_area = if opts.len() >= 4 { 384.0 } else { 340.0 };
                    let area_w = (card.w - 180.0).min(max_area);
                    let bw = (area_w - (n - 1.0) * 6.0) / n;
                    let start_x = card.right() - area_w - 14.0;
                    for (i, (lbl, val)) in opts.iter().enumerate() {
                        let r = RectF::new(start_x + i as f32 * (bw + 6.0), card.cy() - 14.0, bw, 28.0);
                        draw_pill_button(self.c, r, lbl, cur == *val, self.hover_pos.is_some_and(|(x, y)| r.contains(x, y)), self.theme);
                        self.hits.push((r, SettingHit::Choice(key, (*val).into())));
                    }
                    self.row_y += 66.0;
                }

                fn add_compact_choices(&mut self, title: &str, cur: &str, key: &'static str, opts: &[(&str, &str)]) {
                    let card = RectF::new(self.content.x, self.row_y, self.content.w, 42.0);
                    draw_settings_card(self.c, card, 12.0, self.theme, 1.0);
                    self.c.draw_text(title, RectF::new(card.x + 14.0, card.y, 160.0, card.h), 12.6, TextWeight::SemiBold, self.theme.text, TextAlign::Left);
                    let n = opts.len() as f32;
                    let max_area = if opts.len() >= 4 { 404.0 } else { 340.0 };
                    let area_w = (card.w - 174.0).min(max_area);
                    let bw = (area_w - (n - 1.0) * 6.0) / n;
                    let start_x = card.right() - area_w - 12.0;
                    for (i, (lbl, val)) in opts.iter().enumerate() {
                        let r = RectF::new(start_x + i as f32 * (bw + 6.0), card.cy() - 12.5, bw, 25.0);
                        draw_pill_button(self.c, r, lbl, cur == *val, self.hover_pos.is_some_and(|(x, y)| r.contains(x, y)), self.theme);
                        self.hits.push((r, SettingHit::Choice(key, (*val).into())));
                    }
                    self.row_y += self.compact_spacing;
                }

                fn add_monitor_frame_rate(
                    &mut self,
                    title: &str,
                    device: &str,
                    cur: &str,
                    opts: &[(&str, &str)],
                ) {
                    let card = RectF::new(self.content.x, self.row_y, self.content.w, 66.0);
                    draw_settings_card(self.c, card, 12.0, self.theme, 1.0);
                    self.c.draw_text(
                        title,
                        RectF::new(card.x + 14.0, card.y + 6.0, card.w - 28.0, 18.0),
                        12.2,
                        TextWeight::SemiBold,
                        self.theme.text,
                        TextAlign::Left,
                    );
                    let n = opts.len() as f32;
                    let area_w = card.w - 28.0;
                    let bw = (area_w - (n - 1.0) * 6.0) / n;
                    let start_x = card.x + 14.0;
                    for (i, (lbl, val)) in opts.iter().enumerate() {
                        let r = RectF::new(start_x + i as f32 * (bw + 6.0), card.y + 31.0, bw, 26.0);
                        draw_pill_button(
                            self.c,
                            r,
                            lbl,
                            cur == *val,
                            self.hover_pos.is_some_and(|(x, y)| r.contains(x, y)),
                            self.theme,
                        );
                        self.hits.push((
                            r,
                            SettingHit::FrameRateChoice(device.to_string(), (*val).into()),
                        ));
                    }
                    self.row_y += 72.0;
                }
            }

            // Everything pushed into `fb.hits` from here through the tab-0 branch belongs
            // to the scrollable quick-settings form (fixed chrome was registered earlier).
            quick_hit_start = hits.len();
            let mut fb = FormBuilder {
                c,
                content,
                row_y: content.y + 92.0 - if Self::form_scroll_tab(active_tab) { quick_scroll } else { 0.0 },
                compact_spacing: 48.0,
                theme,
                // Form controls already use the scrolled `row_y`, so the pointer must be
                // compared in the same screen-space coordinates (no extra offset).
                hover_pos,
                hits: &mut hits,
                sliders: &mut sliders,
            };

            // Keep page cards inside the rounded workspace when a compact
            // monitor or display-scale fit leaves less vertical room. The
            // hit regions remain based on the same logical layout, while the
            // paint pass cannot leak into the window's rounded bottom edge.
            c.push_clip(workspace.inset(1.0, 1.0));
            quick_hit_end = quick_hit_start;
            match active_tab {
                0 => {
                    let cur_preset = if cfg.icon_style == "win11" && cfg.glass_style == "mica" {
                        "win11_mica"
                    } else if cfg.icon_style == "win11" && cfg.glass_style == "acrylic" {
                        "win11_acrylic"
                    } else if cfg.icon_style == "macos" && cfg.glass_style == "liquid" {
                        "macos_liquid"
                    } else if cfg.icon_style == "macos" && cfg.glass_style == "frosted" {
                        "macos_frosted"
                    } else {
                        ""
                    };
                        let hero = RectF::new(content.x, fb.row_y, content.w, 78.0);
                        draw_settings_card(c, hero, 16.0, theme, 1.0);
                        c.fill_circle(hero.x + 30.0, hero.y + 28.0, 16.0, theme.accent.with_alpha(0.14));
                        c.draw_macdesk_logo(hero.x + 30.0, hero.y + 28.0, 17.0, theme.accent);
                        c.draw_text(
                            "先选一个桌面方案",
                            RectF::new(hero.x + 58.0, hero.y + 10.0, hero.w - 72.0, 22.0),
                            15.5,
                            TextWeight::Bold,
                            theme.text,
                            TextAlign::Left,
                        );
                        c.draw_text(
                            "不用逐项研究，选好后会立即应用并自动保存",
                            RectF::new(hero.x + 58.0, hero.y + 36.0, hero.w - 72.0, 18.0),
                            11.0,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                        c.draw_text(
                            "当前方案",
                            RectF::new(hero.right() - 112.0, hero.y + 24.0, 96.0, 18.0),
                            10.5,
                            TextWeight::SemiBold,
                            theme.accent,
                            TextAlign::Right,
                        );
                        fb.row_y += 88.0;
                        fb.add_compact_choices(
                            "桌面风格",
                            cur_preset,
                            "stylePreset",
                            &[
                                ("macOS 磨砂", "macos_frosted"),
                                ("macOS 液态", "macos_liquid"),
                                ("Win11 现代", "win11_mica"),
                                ("Fluent 亚克力", "win11_acrylic"),
                            ],
                        );
                        let section_title = RectF::new(content.x, fb.row_y, content.w, 18.0);
                        c.draw_text("一键美化", section_title, 12.8, TextWeight::Bold, theme.text, TextAlign::Left);
                        c.draw_text(
                            "开启后自动隐藏桌面图标和 Windows 底部栏，Dock 改为自动隐藏",
                            RectF::new(content.right() - 300.0, fb.row_y, 300.0, 18.0),
                            10.2,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Right,
                        );
                        fb.row_y += 26.0;
                        let card = RectF::new(content.x, fb.row_y, content.w, 78.0);
                        let beautify_active = !snap.desktop_icons_visible
                            && cfg.taskbar.mode == "hidden"
                            && cfg.dock.enabled
                            && !cfg.dock.auto_hide
                            && cfg.dock.hide_mode == "dodge"
                            && !cfg.dock.reserve
                            && cfg.menubar.enabled
                            && cfg.menubar.hide_mode == "dodge";
                        draw_beautify_card(
                            c,
                            card,
                            "✦",
                            "一键美化",
                            "隐藏桌面图标 · 隐藏 Windows 底部栏 · Dock 与顶部栏智能避让",
                            AppAction::ApplyBeautifyPreset(BEAUTIFY_PRESET_ID.into()),
                            beautify_active,
                            fb.hover_pos.is_some_and(|(x, y)| card.contains(x, y)),
                            theme,
                            fb.hits,
                        );
                        fb.row_y += 92.0;
                        let quick = RectF::new(content.x, fb.row_y, content.w, 56.0);
                        draw_settings_card(c, quick, 14.0, theme, 1.0);
                        let half = (quick.w - 36.0) * 0.5;
                        for (i, (label, on, key)) in [
                            ("开机自动启动", cfg.launch_at_login, "launchAtLogin"),
                            ("护眼夜览", cfg.night_shift.enabled, "nightShift.enabled"),
                        ]
                        .iter()
                        .enumerate()
                        {
                            let x = quick.x + 14.0 + i as f32 * (half + 8.0);
                            c.draw_text(label, RectF::new(x, quick.y, half - 52.0, quick.h), 12.2, TextWeight::SemiBold, theme.text, TextAlign::Left);
                            let sw = RectF::new(x + half - 44.0, quick.cy() - 11.0, 38.0, 22.0);
                            draw_mac_switch(c, sw, *on, theme);
                            fb.hits.push((sw.inset(-7.0, -7.0), SettingHit::Toggle(key)));
                        }
                        fb.row_y += 66.0;
                        let hint = RectF::new(content.x + 2.0, fb.row_y, content.w - 4.0, 34.0);
                        c.draw_text(
                            "还想继续调整？从左侧进入壁纸、程序坞、快捷键等常用页面。",
                            hint,
                            11.0,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                        let wall = RectF::new(content.right() - 258.0, fb.row_y + 2.0, 118.0, 28.0);
                        let dock = RectF::new(content.right() - 128.0, fb.row_y + 2.0, 118.0, 28.0);
                        draw_pill_button(c, wall, "壁纸设置", false, fb.hover_pos.is_some_and(|(x, y)| wall.contains(x, y)), theme);
                        draw_pill_button(c, dock, "程序坞设置", false, fb.hover_pos.is_some_and(|(x, y)| dock.contains(x, y)), theme);
                        fb.hits.push((wall, SettingHit::Tab(1)));
                        fb.hits.push((dock, SettingHit::Tab(2)));
                        // Reserve the hint row before the next card so the two never overlap.
                        fb.row_y += 40.0;
                    fb.add_compact_choices("界面主题模式", &cfg.theme, "theme", &[("跟随系统", "auto"), ("浅色模式", "light"), ("深色模式", "dark")]);
                    fb.add_compact_choices(
                        "界面材质风格",
                        &cfg.glass_style,
                        "glassStyle",
                        &[("经典磨砂", "frosted"), ("液态玻璃", "liquid"), ("亚克力", "acrylic"), ("云母", "mica")],
                    );
                    fb.add_compact_choices(
                        "系统图标风格",
                        &cfg.icon_style,
                        "iconStyle",
                        &[("macOS 经典", "macos"), ("Windows 原生", "win11")],
                    );

                    // Side-by-side live Glass Blur & Glass Opacity Sliders
                    let g_card = RectF::new(content.x, fb.row_y, content.w, 52.0);
                    draw_settings_card(c, g_card, 12.0, theme, 1.0);
                    let half = (g_card.w - 36.0) * 0.5;
                    let draw_glass_slider = |x: f32, lbl: &str, val: f32, min: f32, max: f32, key: &'static str, sliders: &mut Vec<SliderHit>| {
                        c.draw_text(lbl, RectF::new(x, g_card.y + 5.0, half - 46.0, 17.0), 11.6, TextWeight::SemiBold, theme.text, TextAlign::Left);
                        c.draw_text(&format!("{}%", val.round() as i32), RectF::new(x + half - 46.0, g_card.y + 5.0, 46.0, 17.0), 11.6, TextWeight::Bold, theme.accent, TextAlign::Right);
                        let tr = RectF::new(x, g_card.y + 30.0, half, 12.0);
                        let pct = (((val - min) / (max - min).max(0.001)).clamp(0.0, 1.0) * 100.0).round();
                        draw_mac_slider(c, tr, pct, theme.accent, theme);
                        sliders.push(SliderHit { rect: tr, key, min, max });
                    };
                    draw_glass_slider(g_card.x + 14.0, "面板模糊强度", cfg.glass_blur as f32, 0.0, 100.0, "glass.blur", fb.sliders);
                    draw_glass_slider(g_card.x + 22.0 + half, "面板不透明度", cfg.glass_opacity as f32, 20.0, 100.0, "glass.opacity", fb.sliders);
                    fb.row_y += 58.0;

                    // Opaque Settings backdrop toggle (launch-at-login lives once in the quick card above).
                    let sw_card = RectF::new(content.x, fb.row_y, content.w, 42.0);
                    draw_settings_card(c, sw_card, 12.0, theme, 1.0);
                    let sw = RectF::new(sw_card.right() - 14.0 - 44.0, sw_card.cy() - 10.5, 38.0, 21.0);
                    c.draw_text("设置窗保持实底 (防透字)", RectF::new(sw_card.x + 14.0, sw_card.y, sw_card.w - 80.0, sw_card.h), 12.2, TextWeight::SemiBold, theme.text, TextAlign::Left);
                    draw_mac_switch(c, sw, cfg.solid_settings, theme);
                    fb.hits.push((sw.inset(-6.0, -6.0), SettingHit::Toggle("solidSettings")));
                    fb.row_y += 48.0;

                    // Night Shift warmth slider (the on/off switch lives once in the quick card above).
                    let ns_card = RectF::new(content.x, fb.row_y, content.w, 48.0);
                    draw_settings_card(c, ns_card, 12.0, theme, 1.0);
                    let ns_rx = ns_card.x + 14.0;
                    let ns_rw = ns_card.w - 28.0;
                    c.draw_text("护眼夜览 · 暖色强度", RectF::new(ns_rx, ns_card.y + 4.0, ns_rw - 42.0, 16.0), 11.6, TextWeight::SemiBold, theme.text, TextAlign::Left);
                    c.draw_text(&format!("{}%", cfg.night_shift.warmth), RectF::new(ns_rx + ns_rw - 42.0, ns_card.y + 4.0, 42.0, 16.0), 11.2, TextWeight::Bold, theme.accent, TextAlign::Right);
                    let ns_tr = RectF::new(ns_rx, ns_card.y + 27.0, ns_rw, 12.0);
                    let ns_pct = ((cfg.night_shift.warmth as f32 - 10.0) / 80.0 * 100.0).clamp(0.0, 100.0);
                    draw_mac_slider(c, ns_tr, ns_pct, theme.accent, theme);
                    fb.sliders.push(SliderHit { rect: ns_tr, key: "nightShift.warmth", min: 10.0, max: 90.0 });
                    fb.row_y += 54.0;

                    fb.add_compact_choices("图形渲染（重启生效）", &cfg.renderer, "renderer", &[
                        ("低内存", "low-memory"), ("软件 WARP", "warp"), ("硬件 GPU", "hw"),
                    ]);
                    let frame_rate_options = [
                        ("30", "30"),
                        ("60", "60"),
                        ("90", "90"),
                        ("120", "120"),
                        ("跟随屏幕", "display"),
                    ];
                    let mut frame_monitors = macdesk_win32::windows::monitor_modes();
                    let primary_rect = macdesk_win32::windows::get_primary_monitor_rects().0;
                    frame_monitors.sort_by_key(|monitor| {
                        (
                            monitor.rect != primary_rect,
                            monitor.rect.left,
                            monitor.rect.top,
                        )
                    });
                    if frame_monitors.is_empty() {
                        fb.add_note("帧率上限：未检测到显示器信息，将在显示器恢复后按“跟随屏幕”生效");
                    } else {
                        let mut secondary_index = 0u32;
                        for monitor in &frame_monitors {
                            let role = if monitor.rect == primary_rect {
                                "主屏".to_string()
                            } else {
                                secondary_index += 1;
                                format!("副屏 {secondary_index}")
                            };
                            let title = format!(
                                "{role} · {}×{} · {}Hz",
                                monitor.rect.width(),
                                monitor.rect.height(),
                                monitor.refresh_hz
                            );
                            fb.add_monitor_frame_rate(
                                &title,
                                &monitor.device,
                                cfg.frame_rate_limit_for_display(&monitor.device),
                                &frame_rate_options,
                            );
                        }
                    }

                    let admin_row = RectF::new(content.x, fb.row_y, content.w, 48.0);
                    draw_settings_card(c, admin_row, 12.0, theme, 1.0);
                    c.draw_text("启动时请求管理员权限", RectF::new(admin_row.x + 14.0, admin_row.y,
                        admin_row.w - 84.0, admin_row.h), 14.0, TextWeight::SemiBold, theme.text, TextAlign::Left);
                    let admin_switch = RectF::new(admin_row.right() - 54.0, admin_row.cy() - 11.0, 38.0, 22.0);
                    draw_mac_switch(c, admin_switch, cfg.start_as_admin, theme);
                    fb.hits.push((admin_switch.inset(-7.0, -7.0), SettingHit::Toggle("startAsAdmin")));
                    fb.row_y += 58.0;

                    // Administrator privilege status + 1-click UAC restart for controlling elevated windows (e.g. AIDA64)
                    let is_admin = macdesk_win32::windows::is_current_process_elevated();
                    let elev_card = RectF::new(
                        content.x,
                        fb.row_y,
                        content.w,
                        if is_admin { 70.0 } else { 48.0 },
                    );
                    draw_settings_card(c, elev_card, 12.0, theme, 1.0);
                    c.draw_text(
                        if is_admin { "运行权限：管理员模式" } else { "运行权限：标准用户" },
                        RectF::new(elev_card.x + 14.0, elev_card.y + 6.0, elev_card.w - 170.0, 18.0),
                        12.4,
                        TextWeight::SemiBold,
                        if is_admin { theme.success } else { theme.text },
                        TextAlign::Left,
                    );
                    c.draw_text(
                        if is_admin {
                            "已启用管理员权限，可正常恢复和控制 AIDA64 / 任务管理器等高权限窗口"
                        } else {
                            "如 AIDA64 等管理员窗口最小化后被系统限制无法恢复，可点右侧提权重启"
                        },
                        RectF::new(elev_card.x + 14.0, elev_card.y + 25.0, elev_card.w - 170.0, 16.0),
                        10.4,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    if is_admin {
                        // Windows UIPI: a standard-privilege tool's low-level keyboard hook never
                        // sees keys while an elevated window owns the focus, so Snipaste-style
                        // screenshot hotkeys look "dead". Say so instead of letting people file bugs.
                        c.draw_text(
                            "提示：管理员模式下，Snipaste 等标准权限工具的全局快捷键会被 Windows 拦截，需同样以管理员启动",
                            RectF::new(elev_card.x + 14.0, elev_card.y + 44.0, elev_card.w - 28.0, 16.0),
                            10.2,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                    }
                    if !is_admin {
                        let btn = RectF::new(elev_card.right() - 146.0, elev_card.cy() - 13.0, 132.0, 26.0);
                        draw_pill_button(
                            c,
                            btn,
                            "以管理员身份重启",
                            true,
                            fb.hover_pos.is_some_and(|(x, y)| btn.contains(x, y)),
                            theme,
                        );
                        fb.hits.push((btn, SettingHit::Action(AppAction::RestartAsAdmin)));
                    }
                    // The quick-settings page scrolls when its cards exceed the workspace.
                    // `fb.row_y` already had `quick_scroll` subtracted, so add it back here:
                    // the maximum offset must be derived from the unscrolled content, otherwise
                    // it shrinks every frame and the page rebounds toward the top.
                    let content_bottom = fb.row_y + quick_scroll + if is_admin { 78.0 } else { 56.0 };
                    quick_max_scroll = Self::quick_scroll_limit(content_bottom, workspace.bottom());
                    if quick_max_scroll > 0.5 {
                        let track = RectF::new(workspace.right() - 8.0, workspace.y + 8.0, 4.0, workspace.h - 16.0);
                        c.fill_rounded_rect(track, 2.0, theme.text_muted.with_alpha(0.18));
                        let thumb_h = (track.h * (workspace.h / content_bottom).clamp(0.15, 1.0)).max(24.0).min(track.h);
                        let ty = track.y + (track.h - thumb_h) * (quick_scroll / quick_max_scroll).clamp(0.0, 1.0);
                        let dragging = self.quick_scroll_drag.is_some();
                        c.fill_rounded_rect(
                            RectF::new(track.x, ty, track.w, thumb_h),
                            2.0,
                            theme.accent.with_alpha(if dragging { 0.95 } else { 0.75 }),
                        );
                        quick_scrollbar = Some((track.y, track.h, thumb_h));
                    }
                    quick_hit_end = fb.hits.len();
                }
                1 => {
                    // ---- Wallpaper & Desktop Studio ----
                    let b_pick = RectF::new(content.x, fb.row_y, 148.0, 32.0);
                    let b_dir = RectF::new(content.x + 158.0, fb.row_y, 118.0, 32.0);
                    let b_rst = RectF::new(content.x + 286.0, fb.row_y, 118.0, 32.0);
                    draw_pill_button(c, b_pick, "+ 选择本地图片...", true, hover_pos.is_some_and(|(x, y)| b_pick.contains(x, y)), theme);
                    draw_pill_button(c, b_dir, "打开壁纸目录", false, hover_pos.is_some_and(|(x, y)| b_dir.contains(x, y)), theme);
                    draw_pill_button(c, b_rst, "还原原壁纸", false, hover_pos.is_some_and(|(x, y)| b_rst.contains(x, y)), theme);
                    fb.hits.push((b_pick, SettingHit::Action(AppAction::PickLocalWallpaper)));
                    fb.hits.push((b_dir, SettingHit::Action(AppAction::OpenWallpapersFolder)));
                    fb.hits.push((b_rst, SettingHit::Action(AppAction::RestoreOriginalWallpaper)));
                    fb.row_y += 42.0;

                    fb.add_toggle(
                        "显示桌面图标",
                        "一键隐藏或显示 Windows 桌面杂乱图标，享受极简 macOS 桌面",
                        snap.desktop_icons_visible,
                        "desktopIcons",
                    );

                    // Local live wallpaper (MP4 / GIF) card
                    {
                        let lw = &cfg.live_wallpaper;
                        let card = RectF::new(content.x, fb.row_y, content.w, 56.0);
                        draw_settings_card(c, card, 12.0, theme, 1.0);
                        c.draw_text(
                            "动态壁纸（本地视频 / GIF）",
                            RectF::new(card.x + 16.0, card.y + 8.0, card.w - 300.0, 18.0),
                            12.5,
                            TextWeight::SemiBold,
                            theme.text,
                            TextAlign::Left,
                        );
                        let sub = if lw.enabled {
                            let name = Path::new(&lw.active_file)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("本地动态壁纸");
                            format!("正在播放：{name}  ·  循环显示在桌面图标后方")
                        } else {
                            "导入本地 MP4 / MOV / GIF，在桌面图标后方循环播放".to_string()
                        };
                        c.draw_text_ex(
                            &sub,
                            RectF::new(card.x + 16.0, card.y + 29.0, card.w - 300.0, 18.0),
                            10.8,
                            TextWeight::Normal,
                            if lw.enabled { theme.accent } else { theme.text_muted },
                            TextAlign::Left,
                            false,
                            true,
                        );
                        let b_w = 142.0;
                        let gap_b = 8.0;
                        let stop_w = 96.0;
                        let imp_x = if lw.enabled {
                            card.right() - 16.0 - stop_w - gap_b - b_w
                        } else {
                            card.right() - 16.0 - b_w
                        };
                        let b_imp = RectF::new(imp_x, card.cy() - 16.0, b_w, 32.0);
                        draw_pill_button(
                            c,
                            b_imp,
                            if lw.enabled { "更换动态壁纸..." } else { "+ 导入本地视频/GIF" },
                            true,
                            hover_pos.is_some_and(|(x, y)| b_imp.contains(x, y)),
                            theme,
                        );
                        fb.hits.push((b_imp, SettingHit::Action(AppAction::PickLiveWallpaper)));
                        if lw.enabled {
                            let b_stop = RectF::new(card.right() - 16.0 - stop_w, card.cy() - 16.0, stop_w, 32.0);
                            draw_pill_button(
                                c,
                                b_stop,
                                "停止播放",
                                false,
                                hover_pos.is_some_and(|(x, y)| b_stop.contains(x, y)),
                                theme,
                            );
                            fb.hits.push((b_stop, SettingHit::Action(AppAction::StopLiveWallpaper)));
                        }
                        fb.row_y += 66.0;
                    }

                    // 3-Column Wallpaper Gallery
                    let grid_top = fb.row_y + 2.0;
                    let grid_h = (content.bottom() - grid_top).max(120.0);
                    let cols = 3usize;
                    let gap = 12.0f32;
                    let card_w = (content.w - gap * (cols as f32 - 1.0)) / cols as f32;
                    let card_h = 132.0f32;
                    let rows_cnt = snap.wallpapers.len().div_ceil(cols);
                    let total_h = rows_cnt as f32 * (card_h + gap);
                    wall_max_scroll = (total_h - grid_h).max(0.0);
                    let scroll = wall_scroll.clamp(0.0, wall_max_scroll);

                    let cur_low = snap.current_wallpaper.to_ascii_lowercase();
                    let grid_rect = RectF::new(content.x, grid_top, content.w, grid_h);
                    // Keep scrolled rows inside the gallery viewport so they never paint over
                    // the controls above or extend below the rounded workspace.
                    c.push_clip(grid_rect);
                    for (idx, w) in snap.wallpapers.iter().enumerate() {
                        let r = idx / cols;
                        let col = idx % cols;
                        let card = RectF::new(
                            content.x + col as f32 * (card_w + gap),
                            grid_top + r as f32 * (card_h + gap) - scroll,
                            card_w,
                            card_h,
                        );
                        if card.bottom() < grid_top + 6.0 || card.y > content.bottom() - 4.0 {
                            continue;
                        }
                        let is_cur = !cur_low.is_empty() && w.path.to_ascii_lowercase() == cur_low;
                        let downloaded = !w.remote || Path::new(&w.path).exists();
                        let hov = hover_pos.is_some_and(|(x, y)| card.contains(x, y));

                        let img_r = RectF::new(card.x, card.y, card.w, card.h - 26.0);
                        if let Some(bmp) = gpu.get_cached_bitmap(&w.thumb_key) {
                            c.draw_bitmap_rounded(&bmp, img_r, 12.0, 1.0);
                        } else {
                            let top_c = Color::rgb_u8(w.accent_top[0], w.accent_top[1], w.accent_top[2], 1.0);
                            let bot_c = Color::rgb_u8(w.accent_bot[0], w.accent_bot[1], w.accent_bot[2], 1.0);
                            let mid_c = Color::rgb_u8(w.accent_mid[0], w.accent_mid[1], w.accent_mid[2], 0.65);
                            c.fill_gradient_rounded_rect(img_r, 12.0, top_c, bot_c);
                            c.fill_circle(img_r.x + img_r.w * 0.68, img_r.y + img_r.h * 0.36, img_r.h * 0.38, mid_c);
                        }
                        let border_c = if is_cur {
                            theme.accent
                        } else if hov {
                            theme.accent.with_alpha(0.7)
                        } else {
                            theme.glass_divider.with_alpha(0.45)
                        };
                        c.stroke_rounded_rect(img_r, 12.0, border_c, if is_cur { 2.4 } else { 1.0 });

                        if is_cur {
                            let badge = RectF::new(img_r.right() - 62.0, img_r.y + 7.0, 55.0, 20.0);
                            c.fill_rounded_rect(badge, 10.0, theme.accent);
                            c.draw_text("当前使用", badge, 9.8, TextWeight::SemiBold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                        } else if hov {
                            let badge_label = if w.remote && !downloaded { "下载" } else { "应用" };
                            let badge_w = if badge_label == "下载" { 45.0 } else { 45.0 };
                            let badge = RectF::new(img_r.right() - badge_w - 7.0, img_r.y + 7.0, badge_w, 20.0);
                            c.fill_rounded_rect(badge, 10.0, Color::rgba(0.0, 0.0, 0.0, 0.58));
                            c.draw_text(badge_label, badge, 10.0, TextWeight::SemiBold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                        }

                        if w.remote && !downloaded {
                            let badge = RectF::new(img_r.x + 7.0, img_r.y + 7.0, 58.0, 20.0);
                            c.fill_rounded_rect(badge, 10.0, theme.accent.with_alpha(0.88));
                            c.draw_text("在线精选", badge, 9.2, TextWeight::SemiBold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                        }

                        c.draw_text_ex(
                            &w.name,
                            RectF::new(card.x + 2.0, img_r.bottom() + 4.0, card.w - 4.0, 20.0),
                            11.5,
                            if is_cur { TextWeight::Bold } else { TextWeight::Medium },
                            if is_cur { theme.accent } else { theme.text },
                            TextAlign::Center,
                            false,
                            true,
                        );
                        let action = if w.remote && !downloaded {
                            AppAction::DownloadWallpaper {
                                id: w.id.clone(),
                                url: w.download_url.clone(),
                                target: w.path.clone(),
                            }
                        } else {
                            AppAction::ApplyWallpaper(w.path.clone())
                        };
                        let vx0 = card.x.max(grid_rect.x);
                        let vy0 = card.y.max(grid_rect.y);
                        let vx1 = card.right().min(grid_rect.right());
                        let vy1 = card.bottom().min(grid_rect.bottom());
                        if vx1 > vx0 && vy1 > vy0 {
                            fb.hits.push((
                                RectF::new(vx0, vy0, vx1 - vx0, vy1 - vy0),
                                SettingHit::Action(action),
                            ));
                        }
                    }
                    c.pop_clip();
                }
                2 if dock_meters_tab => {
                    let meters = cfg.dock.meters;
                    let preview = RectF::new(content.x, fb.row_y, content.w, 122.0);
                    draw_settings_card(c, preview, 14.0, theme, 1.0);
                    c.draw_text("样式预览", RectF::new(preview.x + 16.0, preview.y + 10.0, 128.0, 18.0),
                        11.5, TextWeight::Medium, theme.text_muted, TextAlign::Left);
                    let meter_width = dock_meters::width(meters);
                    let app_width = 126.0;
                    let divider_gap = if meter_width > 0.0 { 16.0 } else { 0.0 };
                    let shelf_width = app_width + meter_width + divider_gap + 26.0;
                    let shelf = RectF::new(preview.cx() - shelf_width * 0.5, preview.y + 42.0, shelf_width, 60.0);
                    c.draw_liquid_glass(shelf, 18.0, theme, false);
                    let on_left = meters.position == DockMeterPosition::Left;
                    let apps_x = shelf.x + 13.0 + if on_left { meter_width + divider_gap } else { 0.0 };
                    c.draw_finder_icon(RectF::new(apps_x, shelf.y + 11.0, 38.0, 38.0));
                    c.draw_launchpad_icon(RectF::new(apps_x + 44.0, shelf.y + 11.0, 38.0, 38.0));
                    c.draw_downloads_icon(RectF::new(apps_x + 88.0, shelf.y + 11.0, 38.0, 38.0));
                    if meter_width > 0.0 {
                        let meter_x = if on_left { shelf.x + 13.0 } else { shelf.right() - 13.0 - meter_width };
                        let rect = RectF::new(meter_x, shelf.cy() - dock_meters::HEIGHT * 0.5, meter_width, dock_meters::HEIGHT);
                        let divider_x = if on_left { rect.right() + 8.0 } else { rect.x - 8.0 };
                        c.draw_line(divider_x, shelf.y + 12.0, divider_x, shelf.bottom() - 12.0, theme.glass_divider, 0.8);
                        dock_meters::draw(c, rect, meters, 37, 64, false, theme);
                    }
                    fb.row_y += 134.0;
                    fb.add_toggle("CPU 使用率", "显示处理器当前占用", meters.cpu, "dock.meters.cpu");
                    fb.add_toggle("内存使用率", "显示物理内存当前占用", meters.memory, "dock.meters.memory");
                    let style = if meters.style == DockMeterStyle::Bars { "bars" } else { "rings" };
                    fb.add_compact_choices("样式", style, "dock.meters.style",
                        &[("环形仪表", "rings"), ("横向条形", "bars")]);
                    let position = if meters.position == DockMeterPosition::Left { "left" } else { "right" };
                    fb.add_compact_choices("在程序坞中的位置", position, "dock.meters.position",
                        &[("最左侧", "left"), ("最右侧", "right")]);
                    let displays = match meters.displays {
                        DockMeterDisplays::Primary => "primary",
                        DockMeterDisplays::Secondary => "secondary",
                        DockMeterDisplays::Both => "both",
                    };
                    fb.add_compact_choices("显示屏幕", displays, "dock.meters.displays",
                        &[("仅主屏", "primary"), ("仅副屏", "secondary"), ("主屏与副屏", "both")]);
                    c.draw_text("点击仪表打开任务管理器，右键返回本页。",
                        RectF::new(content.x + 3.0, fb.row_y + 1.0, content.w - 6.0, 18.0),
                        11.0, TextWeight::Normal, theme.text_muted, TextAlign::Left);
                }
                2 => {
                    let top_card = RectF::new(content.x, fb.row_y, content.w, 46.0);
                    draw_settings_card(c, top_card, 13.0, theme, 1.0);
                    let core_toggles = [
                        ("主屏程序坞", cfg.dock.enabled, "dock.enabled"),
                        ("预留底部工作区", cfg.dock.reserve, "dock.reserve"),
                        ("悬停显示窗口预览", cfg.dock.show_preview, "dock.showPreview"),
                    ];
                    let seg_w = (top_card.w - 24.0) / core_toggles.len() as f32;
                    for (i, (lbl, on, key)) in core_toggles.iter().enumerate() {
                        let sx = top_card.x + 12.0 + i as f32 * seg_w;
                        c.draw_text(
                            lbl,
                            RectF::new(sx, top_card.y, seg_w - 50.0, top_card.h),
                            12.5,
                            TextWeight::SemiBold,
                            theme.text,
                            TextAlign::Left,
                        );
                        let sw = RectF::new(sx + seg_w - 46.0, top_card.cy() - 10.5, 38.0, 21.0);
                        draw_mac_switch(c, sw, *on, theme);
                        fb.hits.push((sw.inset(-6.0, -6.0), SettingHit::Toggle(key)));
                    }
                    fb.row_y += 53.0;
                    let mp_card = RectF::new(content.x, fb.row_y, content.w, 46.0);
                    draw_settings_card(c, mp_card, 13.0, theme, 1.0);
                    c.draw_text(
                        "最小化窗口截图预览",
                        RectF::new(mp_card.x + 14.0, mp_card.y, mp_card.w - 80.0, 24.0),
                        12.8,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "悬停程序坞时显示最小化前最后一帧；与动态预览二选一，开启本项会关闭动态预览",
                        RectF::new(mp_card.x + 14.0, mp_card.y + 24.0, mp_card.w - 80.0, 18.0),
                        11.0,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let mp_sw = RectF::new(mp_card.right() - 52.0, mp_card.cy() - 10.5, 38.0, 21.0);
                    draw_mac_switch(c, mp_sw, cfg.dock.minimized_preview, theme);
                    fb.hits.push((mp_sw.inset(-8.0, -8.0), SettingHit::Toggle("dock.minimizedPreview")));
                    fb.row_y += 53.0;
                    let live_card = RectF::new(content.x, fb.row_y, content.w, 46.0);
                    draw_settings_card(c, live_card, 13.0, theme, 1.0);
                    c.draw_text(
                        "最小化窗口动态预览（实验性）",
                        RectF::new(live_card.x + 14.0, live_card.y, live_card.w - 80.0, 24.0),
                        12.8,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "悬停时临时还原该应用窗口播放实时画面；与截图预览二选一，开启本项会关闭截图预览；默认关闭",
                        RectF::new(live_card.x + 14.0, live_card.y + 24.0, live_card.w - 80.0, 18.0),
                        11.0,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let live_sw = RectF::new(live_card.right() - 52.0, live_card.cy() - 10.5, 38.0, 21.0);
                    draw_mac_switch(c, live_sw, cfg.dock.experimental_live_minimized, theme);
                    fb.hits.push((
                        live_sw.inset(-8.0, -8.0),
                        SettingHit::Toggle("dock.experimentalLiveMinimized"),
                    ));
                    fb.row_y += 53.0;

                    // 2. Compact Choice Cards: Hover Effect / Hide Mode / Reveal Sensitivity
                    let mut draw_compact_choices = |title: &str, cur: &str, key: &'static str, opts: &[(&str, &str)]| {
                        let card = RectF::new(content.x, fb.row_y, content.w, 44.0);
                        draw_settings_card(c, card, 12.0, theme, 1.0);
                        c.draw_text(title, RectF::new(card.x + 14.0, card.y, 160.0, card.h), 12.8, TextWeight::SemiBold, theme.text, TextAlign::Left);
                        let n = opts.len() as f32;
                        let area_w = (card.w - 190.0).min(340.0);
                        let bw = (area_w - (n - 1.0) * 6.0) / n;
                        let start_x = card.right() - area_w - 12.0;
                        for (i, (lbl, val)) in opts.iter().enumerate() {
                            let r = RectF::new(start_x + i as f32 * (bw + 6.0), card.cy() - 13.0, bw, 26.0);
                            draw_pill_button(c, r, lbl, cur == *val, hover_pos.is_some_and(|(x, y)| r.contains(x, y)), theme);
                            fb.hits.push((r, SettingHit::Choice(key, (*val).into())));
                        }
                        fb.row_y += 50.0;
                    };
                    if Self::dock_live_fps_row_visible(cfg) {
                        let live_fps = cfg.dock.experimental_live_fps.clamp(2, 30).to_string();
                        draw_compact_choices(
                            "动态预览帧率",
                            &live_fps,
                            "dock.experimentalLiveFps",
                            &[("5 fps", "5"), ("10 fps", "10"), ("15 fps", "15"), ("20 fps", "20")],
                        );
                    }
                    draw_compact_choices("悬停放大效果", &cfg.dock.hover_style, "dock.hoverStyle", &[("高斯波浪", "wave"), ("轻弹", "pop"), ("微抬", "lift"), ("关闭", "none")]);
                    draw_compact_choices("自动隐藏模式", &cfg.dock.hide_mode, "dock.hideMode", &[("常驻显示", "never"), ("智能避让", "dodge"), ("始终隐藏", "always")]);
                    draw_compact_choices("隐藏呼出灵敏度", &cfg.dock.reveal_sensitivity, "dock.revealSensitivity", &[("灵敏", "sensitive"), ("均衡", "balanced"), ("防误触", "strict")]);
                    let size_card = RectF::new(content.x, fb.row_y, content.w, 54.0);
                    draw_settings_card(c, size_card, 12.0, theme, 1.0);
                    let preview_w = cfg.dock.minimized_preview_width.clamp(160.0, 300.0);
                    c.draw_text(
                        "最小化预览窗口大小（卡片宽度）",
                        RectF::new(size_card.x + 14.0, size_card.y + 6.0, size_card.w - 120.0, 18.0),
                        11.8,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        &format!("{}px", preview_w.round() as i32),
                        RectF::new(size_card.right() - 90.0, size_card.y + 6.0, 76.0, 18.0),
                        11.8,
                        TextWeight::Bold,
                        theme.accent,
                        TextAlign::Right,
                    );
                    let size_track = RectF::new(
                        size_card.x + 22.0,
                        size_card.y + 32.0,
                        size_card.w - 44.0,
                        12.0,
                    );
                    let size_pct = ((preview_w - 160.0) / 140.0 * 100.0).clamp(0.0, 100.0).round();
                    draw_mac_slider(c, size_track, size_pct, theme.accent, theme);
                    fb.sliders.push(SliderHit {
                        rect: size_track,
                        key: "dock.minimizedPreviewWidth",
                        min: 160.0,
                        max: 300.0,
                    });
                    fb.row_y += 60.0;
                    let height_card = RectF::new(content.x, fb.row_y, content.w, 54.0);
                    draw_settings_card(c, height_card, 12.0, theme, 1.0);
                    let preview_h = cfg.dock.minimized_preview_height.clamp(100.0, 260.0);
                    c.draw_text(
                        "最小化预览窗口高度（卡片高度）",
                        RectF::new(height_card.x + 14.0, height_card.y + 6.0, height_card.w - 120.0, 18.0),
                        11.8,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        &format!("{}px", preview_h.round() as i32),
                        RectF::new(height_card.right() - 90.0, height_card.y + 6.0, 76.0, 18.0),
                        11.8,
                        TextWeight::Bold,
                        theme.accent,
                        TextAlign::Right,
                    );
                    let height_track = RectF::new(
                        height_card.x + 22.0,
                        height_card.y + 32.0,
                        height_card.w - 44.0,
                        12.0,
                    );
                    let height_pct = ((preview_h - 100.0) / 160.0 * 100.0)
                        .clamp(0.0, 100.0)
                        .round();
                    draw_mac_slider(c, height_track, height_pct, theme.accent, theme);
                    fb.sliders.push(SliderHit {
                        rect: height_track,
                        key: "dock.minimizedPreviewHeight",
                        min: 100.0,
                        max: 260.0,
                    });
                    fb.row_y += 60.0;

                    // 3. Side-by-side Icon Size & Magnify Size Sliders
                    let sl_card = RectF::new(content.x, fb.row_y, content.w, 54.0);
                    draw_settings_card(c, sl_card, 12.0, theme, 1.0);
                    let half = (sl_card.w - 36.0) * 0.5;
                    let draw_half_slider = |x: f32, lbl: &str, val: f32, min: f32, max: f32, key: &'static str, sliders: &mut Vec<SliderHit>| {
                        c.draw_text(lbl, RectF::new(x, sl_card.y + 6.0, half - 54.0, 18.0), 11.8, TextWeight::SemiBold, theme.text, TextAlign::Left);
                        c.draw_text(&format!("{}px", val.round() as i32), RectF::new(x + half - 54.0, sl_card.y + 6.0, 54.0, 18.0), 11.8, TextWeight::Bold, theme.accent, TextAlign::Right);
                        let tr = RectF::new(x, sl_card.y + 32.0, half, 12.0);
                        let pct = (((val - min) / (max - min).max(0.001)).clamp(0.0, 1.0) * 100.0).round();
                        draw_mac_slider(c, tr, pct, theme.accent, theme);
                        sliders.push(SliderHit { rect: tr, key, min, max });
                    };
                    draw_half_slider(sl_card.x + 14.0, "基础图标大小", cfg.dock.icon_size, 32.0, 68.0, "dock.iconSize", fb.sliders);
                    draw_half_slider(sl_card.x + 22.0 + half, "放大峰值尺寸", cfg.dock.magnify_size, 56.0, 112.0, "dock.magnifySize", fb.sliders);
                    fb.row_y += 60.0;

                    // 4. Customizable Left & Right System Icons Bar
                    let sys_card = RectF::new(content.x, fb.row_y, content.w, 46.0);
                    draw_settings_card(c, sys_card, 12.0, theme, 1.0);
                    c.draw_text("首尾系统图标", RectF::new(sys_card.x + 14.0, sys_card.y, 112.0, sys_card.h), 12.5, TextWeight::SemiBold, theme.text, TextAlign::Left);
                    let sys_chips: [(&str, bool, &'static str); 5] = [
                        ("访达", cfg.dock.show_finder, "dock.showFinder"),
                        ("启动台", cfg.dock.show_launchpad, "dock.showLaunchpad"),
                        ("下载", cfg.dock.show_downloads, "dock.showDownloads"),
                        ("废纸篓", cfg.dock.show_trash, "dock.showTrash"),
                        ("偏好设置", cfg.dock.show_settings, "dock.showSettings"),
                    ];
                    let chip_area = sys_card.w - 138.0;
                    let cw_sys = (chip_area - 4.0 * 6.0) / 5.0;
                    for (i, (lbl, on, key)) in sys_chips.iter().enumerate() {
                        let r = RectF::new(sys_card.x + 126.0 + i as f32 * (cw_sys + 6.0), sys_card.cy() - 13.0, cw_sys, 26.0);
                        draw_pill_button(c, r, lbl, *on, hover_pos.is_some_and(|(x, y)| r.contains(x, y)), theme);
                        fb.hits.push((r, SettingHit::Toggle(key)));
                    }
                    fb.row_y += 53.0;

                    // 5. Pinned Dock Apps Manager
                    let py = fb.row_y;
                    let b_add = RectF::new(content.x, py, 136.0, 28.0);
                    let b_rec = RectF::new(content.x + 144.0, py, 152.0, 28.0);
                    draw_pill_button(c, b_add, "+ 固定本地应用...", false, hover_pos.is_some_and(|(x, y)| b_add.contains(x, y)), theme);
                    draw_pill_button(c, b_rec, "补全推荐常用应用", false, hover_pos.is_some_and(|(x, y)| b_rec.contains(x, y)), theme);
                    fb.hits.push((b_add, SettingHit::Action(AppAction::PickCustomAppForDock)));
                    fb.hits.push((b_rec, SettingHit::Action(AppAction::RestoreRecommendedPins)));
                    c.draw_text(
                        &format!("已固定 {} 个应用（点标签移除，程序坞上直接拖拽排序）", cfg.pins.len()),
                        RectF::new(b_rec.right() + 10.0, py + 5.0, content.w - 306.0, 18.0),
                        10.3,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let mut cx = content.x;
                    let mut cy = py + 34.0;
                    for pin in cfg.pins.iter().take(12) {
                        let lbl = format!("{}  ×", pin.name);
                        let cw = (lbl.chars().count() as f32 * 9.5 + 22.0).clamp(64.0, 152.0);
                        if cx + cw > content.right() {
                            cx = content.x;
                            cy += 27.0;
                        }
                        if cy + 23.0 > content.bottom() {
                            break;
                        }
                        let r = RectF::new(cx, cy, cw, 23.0);
                        draw_pill_button(c, r, &lbl, false, hover_pos.is_some_and(|(x, y)| r.contains(x, y)), theme);
                        fb.hits.push((r, SettingHit::Action(AppAction::UnpinDockItem(pin.id.clone()))));
                        cx += cw + 6.0;
                    }
                    // 7. Hidden / Ignored Dock Apps (e.g. GamePP / HUD overlays hidden via right-click)
                    if !cfg.dock.hidden_apps.is_empty() && cy + 54.0 <= content.bottom() {
                        let hy = cy + 30.0;
                        c.draw_text(
                            &format!("已屏蔽不在程序坞显示的应用（{} 个，点 × 恢复显示）", cfg.dock.hidden_apps.len()),
                            RectF::new(content.x, hy, content.w, 16.0),
                            10.3,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                        let mut hx = content.x;
                        let hcy = hy + 19.0;
                        for app in cfg.dock.hidden_apps.iter().take(6) {
                            let lbl = format!("{app}  ×");
                            let cw = (lbl.chars().count() as f32 * 8.5 + 20.0).clamp(58.0, 140.0);
                            if hx + cw > content.right() {
                                break;
                            }
                            let r = RectF::new(hx, hcy, cw, 22.0);
                            draw_pill_button(c, r, &lbl, false, hover_pos.is_some_and(|(x, y)| r.contains(x, y)), theme);
                            fb.hits.push((r, SettingHit::Action(AppAction::UnhideAppFromDock(app.clone()))));
                            hx += cw + 6.0;
                        }
                    }
                }
                12 if display_bar_tab => {
                    let bar = &cfg.menubar.secondary;
                    fb.add_toggle("启用副屏顶栏", "在每块副屏上显示，主屏顶栏可单独开关", bar.enabled, "menubar.secondary.enabled");
                    fb.add_compact_choices("顶栏显示方式", &bar.hide_mode, "menubar.secondary.hideMode",
                        &[("最大化避让", "dodge"), ("自动隐藏", "always")]);
                    fb.add_toggle("日期", "关闭时只显示时间", bar.show_date, "menubar.secondary.showDate");
                    fb.add_toggle("电池与外设", "显示电池状态并打开电量面板", bar.show_battery, "menubar.secondary.showBattery");
                    fb.add_toggle("CPU 与内存", "在副屏顶栏显示系统占用", bar.show_stats, "menubar.secondary.showStats");
                    fb.add_toggle("下载网速", "在副屏顶栏显示实时网速", bar.show_net_speed, "menubar.secondary.showNetSpeed");
                    fb.add_toggle("AI 额度", "显示当前 AI 来源与额度", bar.show_ai, "menubar.secondary.showAi");
                    fb.add_compact_choices("桌面小组件", if cfg.widgets.on_secondary_display { "secondary" } else { "primary" },
                        "widgets.display", &[("主屏", "primary"), ("副屏优先", "secondary")]);
                }
                12 => {
                    fb.compact_spacing = 45.0;
                    let toggle_card = RectF::new(content.x, fb.row_y, content.w, 48.0);
                    draw_settings_card(c, toggle_card, 12.0, theme, 1.0);
                    let half = (toggle_card.w - 28.0) / 2.0;
                    for (i, (label, on, key)) in [
                        ("主屏程序坞", cfg.dock.enabled, "dock.enabled"),
                        ("副屏程序坞", cfg.dock.secondary_enabled, "dock.secondaryEnabled"),
                    ].into_iter().enumerate() {
                        let x = toggle_card.x + 14.0 + half * i as f32;
                        c.draw_text(label, RectF::new(x, toggle_card.y, half - 60.0, toggle_card.h),
                            12.6, TextWeight::SemiBold, theme.text, TextAlign::Left);
                        let sw = RectF::new(x + half - 54.0, toggle_card.cy() - 12.0, 42.0, 24.0);
                        draw_mac_switch(c, sw, on, theme);
                        fb.hits.push((sw.inset(-8.0, -6.0), SettingHit::Toggle(key)));
                    }
                    fb.row_y += 54.0;

                    let secondary = &cfg.dock.secondary;
                    let settings_card = RectF::new(content.x, fb.row_y, content.w, 112.0);
                    draw_settings_card(c, settings_card, 12.0, theme, 1.0);
                    let slider_column = (settings_card.w - 42.0) / 2.0;
                    for (column, (title, icon, offset, icon_key, offset_key)) in [
                        ("主屏 Dock", cfg.dock.icon_size, cfg.dock.bottom_offset, "dock.iconSize", "dock.bottomOffset"),
                        ("副屏 Dock", secondary.icon_size.unwrap_or(cfg.dock.icon_size),
                            secondary.bottom_offset.unwrap_or(cfg.dock.bottom_offset),
                            "dock.secondary.iconSize", "dock.secondary.bottomOffset"),
                    ].into_iter().enumerate() {
                        let x = settings_card.x + 14.0 + column as f32 * (slider_column + 14.0);
                        c.draw_text(title, RectF::new(x, settings_card.y + 6.0, slider_column - 88.0, 20.0),
                            12.6, TextWeight::SemiBold, theme.text, TextAlign::Left);
                        if column == 1 {
                            let r = RectF::new(x + slider_column - 83.0, settings_card.y + 6.0, 83.0, 20.0);
                            let inherits = secondary.icon_size.is_none() && secondary.bottom_offset.is_none();
                            draw_pill_button(c, r, if inherits { "同步主屏" } else { "恢复同步" }, inherits,
                                hover_pos.is_some_and(|(px, py)| r.contains(px, py)), theme);
                            if !inherits {
                                fb.hits.push((r, SettingHit::Choice("dock.secondary.syncSize", String::new())));
                            }
                        }
                        for (row, (label, value, min, max, key)) in [
                            ("图标大小", icon, 32.0, 68.0, icon_key),
                            ("底部间距", offset, 0.0, 20.0, offset_key),
                        ].into_iter().enumerate() {
                            let y = settings_card.y + 30.0 + row as f32 * 37.0;
                            c.draw_text(label, RectF::new(x, y, slider_column - 50.0, 16.0),
                                11.5, TextWeight::Medium, theme.text, TextAlign::Left);
                            c.draw_text(&format!("{:.0} px", value), RectF::new(x + slider_column - 50.0, y, 50.0, 16.0),
                                11.5, TextWeight::SemiBold, theme.accent, TextAlign::Right);
                            let track = RectF::new(x, y + 18.0, slider_column, 12.0);
                            draw_mac_slider(c, track, ((value - min) / (max - min) * 100.0).clamp(0.0, 100.0), theme.accent, theme);
                            fb.sliders.push(SliderHit { rect: track, key, min, max });
                        }
                    }
                    fb.row_y += 118.0;

                    let hide_choices = [("常驻显示", "never"), ("智能避让", "dodge"), ("始终隐藏", "always")];
                    let primary_hide = if cfg.dock.auto_hide { "always" } else { &cfg.dock.hide_mode };
                    fb.add_compact_choices("主屏 Dock 隐藏", primary_hide, "dock.hideMode", &hide_choices);
                    fb.add_compact_choices("副屏 Dock 隐藏", secondary.hide_mode.as_deref().unwrap_or("inherit"),
                        "dock.secondary.hideMode", &[("跟随主屏", "inherit"), hide_choices[0], hide_choices[1], hide_choices[2]]);
                    let inherited_switch = |value| match value { Some(true) => "show", Some(false) => "hide", None => "inherit" };
                    let switch_choices = [("跟随主屏", "inherit"), ("显示", "show"), ("隐藏", "hide")];
                    fb.add_compact_choices("副屏 Dock 运行区", inherited_switch(secondary.show_running),
                        "dock.secondary.showRunning", &switch_choices);
                    fb.add_compact_choices("副屏 Dock 窗口预览", inherited_switch(secondary.show_preview),
                        "dock.secondary.showPreview", &switch_choices);
                    fb.add_compact_choices("Windows 主屏任务栏", &cfg.taskbar.mode, "taskbar.mode",
                        &[("保持显示", "normal"), ("自动隐藏", "autohide"), ("完全隐藏", "hidden")]);
                    let secondary_taskbar = match cfg.taskbar.secondary_mode {
                        SecondaryTaskbarMode::WithDock => "withDock",
                        SecondaryTaskbarMode::FollowPrimary => "followPrimary",
                        SecondaryTaskbarMode::Show => "show",
                        SecondaryTaskbarMode::Hide => "hide",
                    };
                    fb.add_compact_choices("Windows 副屏任务栏", secondary_taskbar, "taskbar.secondaryMode",
                        &[("Dock 接管", "withDock"), ("跟随主屏", "followPrimary"), ("保持显示", "show"), ("完全隐藏", "hide")]);
                    fb.add_compact_choices("从程序坞打开窗口", if cfg.dock.launch_on_source_monitor { "dock" } else { "app" },
                        "dock.launchMonitor", &[("跟随点击屏幕", "dock"), ("保留应用位置", "app")]);
                    c.draw_text("Dock 接管会在副屏 Dock 启用时隐藏原生任务栏。",
                        RectF::new(content.x + 2.0, fb.row_y - 1.0, content.w - 4.0, 19.0),
                        10.7, TextWeight::Normal, theme.text_muted, TextAlign::Left);
                }
                3 => {
                    fb.add_toggle("启用顶部菜单栏", "分翼悬浮玻璃顶栏，最大化窗口时智能融合", cfg.menubar.enabled, "menubar.enabled");
                    fb.add_compact_choices("顶栏隐藏模式", &cfg.menubar.hide_mode, "menubar.hideMode", &[("常驻显示", "never"), ("最大化避让", "dodge"), ("自动隐藏", "always")]);
                    fb.add_compact_choices("顶栏左上角徽标", &cfg.menubar.logo_style, "menubar.logoStyle", &[("MacDesk 风格", "macdesk"), ("Windows 11", "win11")]);
                    fb.add_toggle("预留顶部工作区 (常驻防遮挡)", "仅「常驻显示」时保留顶部 32px；开启「最大化避让 / 自动隐藏」会自动释放全部高度", cfg.menubar.reserve, "menubar.reserve");

                    // 3 compact dual-toggle cards (saves 246px vertical space -> zero clipping inside 608px!)
                    let dual_rows: &[(&str, bool, &'static str, &str, bool, &'static str)] = &[
                        ("显示日期与星期", cfg.menubar.show_date, "menubar.showDate", "时钟显示秒数", cfg.menubar.show_seconds, "menubar.showSeconds"),
                        ("显示 CPU / 内存", cfg.menubar.show_stats, "menubar.showStats", "显示实时网速", cfg.menubar.show_net_speed, "menubar.showNetSpeed"),
                        ("显示无线外设电量", cfg.menubar.show_peripheral_battery, "menubar.showPeripheralBattery", "灵动岛低电量提醒", cfg.menubar.low_battery_alert, "menubar.lowBatteryAlert"),
                    ];
                    for &(l1, on1, k1, l2, on2, k2) in dual_rows {
                        let sw_card = RectF::new(content.x, fb.row_y, content.w, 40.0);
                        draw_settings_card(c, sw_card, 12.0, theme, 1.0);
                        let seg_w = (sw_card.w - 28.0) * 0.5;
                        for (i, (lbl, on, key)) in [(l1, on1, k1), (l2, on2, k2)].iter().enumerate() {
                            let sx = sw_card.x + 14.0 + i as f32 * (seg_w + 8.0);
                            c.draw_text(lbl, RectF::new(sx, sw_card.y, seg_w - 50.0, sw_card.h), 12.2, TextWeight::SemiBold, theme.text, TextAlign::Left);
                            let sw = RectF::new(sx + seg_w - 46.0, sw_card.cy() - 10.5, 38.0, 21.0);
                            draw_mac_switch(c, sw, *on, theme);
                            fb.hits.push((sw.inset(-6.0, -6.0), SettingHit::Toggle(key)));
                        }
                        fb.row_y += 46.0;
                    }

                    // Pinned Tray Icons summary card (Issue #12)
                    let pin_cnt = cfg.tray.pinned_apps.len();
                    let pin_card = RectF::new(content.x, fb.row_y, content.w, 52.0);
                    draw_settings_card(c, pin_card, 12.0, theme, 1.0);
                    c.draw_text(
                        &format!("顶栏右侧常驻托盘（已固定 {pin_cnt} 个）"),
                        RectF::new(pin_card.x + 14.0, pin_card.y + 7.0, pin_card.w - 170.0, 18.0),
                        12.5,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "点击顶栏右侧「托盘 / ‹」，点任意应用的「置顶栏」即可常驻",
                        RectF::new(pin_card.x + 14.0, pin_card.y + 27.0, pin_card.w - 170.0, 16.0),
                        10.5,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let open_tray_btn = RectF::new(
                        pin_card.right() - if pin_cnt > 0 { 154.0 } else { 88.0 },
                        pin_card.cy() - 13.0,
                        76.0,
                        26.0,
                    );
                    draw_pill_button(
                        c,
                        open_tray_btn,
                        "选择图标",
                        false,
                        hover_pos.is_some_and(|(x, y)| open_tray_btn.contains(x, y)),
                        theme,
                    );
                    fb.hits.push((
                        open_tray_btn,
                        SettingHit::Action(AppAction::ToggleTrayPopover(0.0)),
                    ));
                    if pin_cnt > 0 {
                        let clr_btn = RectF::new(pin_card.right() - 72.0, pin_card.cy() - 13.0, 60.0, 26.0);
                        draw_pill_button(
                            c,
                            clr_btn,
                            "清空",
                            false,
                            hover_pos.is_some_and(|(x, y)| clr_btn.contains(x, y)),
                            theme,
                        );
                        fb.hits.push((clr_btn, SettingHit::Action(AppAction::ClearPinnedTrayItems)));
                    }
                    fb.row_y = pin_card.bottom() + 12.0;
                    let hook_note = if !cfg.tray.hook_enabled {
                        "已关闭：托盘点击走系统托盘自动化".to_string()
                    } else if macdesk_win32::trayhook::dll_loaded() {
                        "已启用：使用 Explorer 回调捕获后台托盘".to_string()
                    } else {
                        "未找到 macdesk_trayhook.dll，开关暂不生效".to_string()
                    };
                    fb.add_toggle(
                        "后台托盘增强 (Hook)",
                        &hook_note,
                        cfg.tray.hook_enabled,
                        "tray.hookEnabled",
                    );
                }
                4 => {
                    c.draw_text("常用", RectF::new(content.x, fb.row_y, content.w, 32.0), 16.0, TextWeight::Bold, theme.text, TextAlign::Left);
                    fb.row_y += 36.0;
                    fb.add_toggle("启用灵动岛", "顶部弹簧形变胶囊：媒体、专注钟、暂存架、隐私与快捷面板", cfg.island.enabled, "island.enabled");
                    fb.add_choices("灵动岛形态", &cfg.island.placement, "island.placement", &[("分翼悬浮", "split"), ("顶栏下方", "below"), ("顶部刘海", "notch")]);
                    fb.add_toggle("悬停展开", "停留后展开，单击后保持打开", cfg.island.hover_expand, "island.hoverExpand");
                    fb.add_toggle("接管音量 / 亮度 OSD", "调节音量或亮度时由灵动岛平滑弹出指示条", cfg.island.takeover_osd, "island.takeoverOsd");
                    fb.add_toggle("屏蔽 Win10 原生黑框 OSD", "接管媒体键并隐藏系统左上角黑色音量框", cfg.osd.replace_native, "osd.replaceNative");
                    fb.add_toggle("自动匹配歌词", "灵动岛或媒体小组件显示歌曲时，向 LRCLIB 和网易云音乐查找歌词", cfg.island.auto_lyrics, "island.autoLyrics");
                    // Lyric-source privacy controls and the local subtitle endpoint are only
                    // relevant when automatic album-art/lyrics matching is on; hide them until
                    // then (same conditional pattern as the Dock live-preview frame rate).
                    if Self::lyrics_advanced_rows_visible(cfg) {
                        fb.add_toggle("按来源应用白名单", "只允许白名单内的来源应用联网匹配歌词；关闭后所有应用都可直接匹配", cfg.island.lyrics_whitelist_enabled, "island.lyricsWhitelist");
                        if cfg.island.lyrics_whitelist_enabled {
                            fb.add_toggle("未知应用先询问", "不在白名单或拒绝列表的来源应用播放时，先在灵动岛询问是否发送歌名和歌手", cfg.island.lyrics_ask_unknown, "island.lyricsAskUnknown");
                            let current_source = snap.media.active
                                .then(|| snap.media.app_name.trim())
                                .filter(|app| !app.is_empty());
                            if let Some(app) = current_source {
                                let allowed = cfg.island.lyrics_whitelist.iter()
                                    .any(|entry| entry.trim().eq_ignore_ascii_case(app));
                                let blocked = cfg.island.lyrics_blocked.iter()
                                    .any(|entry| entry.trim().eq_ignore_ascii_case(app));
                                if !allowed && !blocked {
                                    let card = RectF::new(content.x, fb.row_y, content.w, 50.0);
                                    draw_settings_card(c, card, 12.0, theme, 1.0);
                                    let status = if cfg.island.lyrics_ask_unknown {
                                        "未决定 · 播放时会在灵动岛询问"
                                    } else {
                                        "未决定 · 当前不会联网匹配"
                                    };
                                    c.draw_text_ex(
                                        &format!("当前播放来源：{app}"),
                                        RectF::new(card.x + 14.0, card.y + 6.0, card.w - 170.0, 18.0),
                                        12.5,
                                        TextWeight::SemiBold,
                                        theme.text,
                                        TextAlign::Left,
                                        false,
                                        true,
                                    );
                                    c.draw_text_ex(
                                        status,
                                        RectF::new(card.x + 14.0, card.y + 25.0, card.w - 170.0, 16.0),
                                        10.8,
                                        TextWeight::Normal,
                                        theme.text_muted,
                                        TextAlign::Left,
                                        false,
                                        true,
                                    );
                                    let b_deny = RectF::new(card.right() - 88.0, card.cy() - 13.0, 54.0, 26.0);
                                    let b_allow = RectF::new(b_deny.x - 58.0, card.cy() - 13.0, 54.0, 26.0);
                                    draw_pill_button(c, b_allow, "允许", true, hover_pos.is_some_and(|(x, y)| b_allow.contains(x, y)), theme);
                                    draw_pill_button(c, b_deny, "拒绝", false, hover_pos.is_some_and(|(x, y)| b_deny.contains(x, y)), theme);
                                    fb.hits.push((b_allow, SettingHit::Action(AppAction::LyricsAllowApp(app.to_string()))));
                                    fb.hits.push((b_deny, SettingHit::Action(AppAction::LyricsDenyApp(app.to_string()))));
                                    fb.row_y += 58.0;
                                }
                            }
                            fb.add_lyrics_app_list(
                                "已允许联网匹配的应用",
                                "白名单为空：开启“未知应用先询问”时，每个新来源首次播放都会先询问",
                                &cfg.island.lyrics_whitelist,
                                |app| AppAction::LyricsForgetApp(app.to_string()),
                            );
                            fb.add_lyrics_app_list(
                                "已拒绝联网匹配的应用",
                                "暂无已拒绝的应用",
                                &cfg.island.lyrics_blocked,
                                |app| AppAction::LyricsForgetApp(app.to_string()),
                            );
                        }
                        fb.add_toggle("本机字幕接口", "在 127.0.0.1 开放带 Bearer 令牌的 HTTP 接口，供其他软件向灵动岛推送外部字幕；文档见 docs/subtitle-api.md", cfg.subtitle_api.enabled, "subtitleApi.enabled");
                        if cfg.subtitle_api.enabled {
                            fb.add_action(
                                "复制字幕接口连接信息",
                                "把实际 baseUrl 与 token 以 JSON 复制到剪贴板；实际端口同时写入配置目录 subtitle-api.json",
                                "复制",
                                AppAction::CopySubtitleApiInfo,
                            );
                        }
                    }
                    c.draw_text("高级外观预览", RectF::new(content.x, fb.row_y, content.w, 36.0), 16.0, TextWeight::Bold, theme.text, TextAlign::Left);
                    fb.row_y += 40.0;
                    fb.add_choices("媒体宽度", &appearance.width.to_string(), "preview.width", &[("紧凑","252"),("标准","284"),("宽","320")]);
                    fb.add_choices("展开圆角", &appearance.radius.to_string(), "preview.radius", &[("小","14"),("标准","24"),("大","34")]);
                    fb.add_choices("动画速度", &appearance.speed.to_string(), "preview.speed", &[("慢","75"),("标准","100"),("快","125")]);
                    fb.add_choices("减少动态效果", if appearance.reduced_motion {"yes"} else {"no"}, "preview.reduce", &[("开启","yes"),("关闭","no")]);
                    let width = (appearance.width as f32).min(content.w - 12.0);
                    let sample = RectF::new(content.cx() - width * 0.5, fb.row_y, width, 72.0);
                    c.fill_rounded_rect(sample, appearance.radius as f32, Color::rgba(0.04,0.05,0.08,1.0));
                    let summary = if appearance.reduced_motion { "减少动态效果".to_owned() }
                        else { format!("动画速度 {}%", appearance.speed) };
                    c.draw_text(&summary, sample, 14.0, TextWeight::Medium, Color::rgba(1.0,1.0,1.0,1.0), TextAlign::Center);
                    fb.row_y += 82.0;
                    let bw = ((content.w - 16.0) / 3.0).min(128.0);
                    for (idx, (label,key)) in [("恢复默认","preview.defaults"),("取消","preview.cancel"),("应用外观","preview.apply")].iter().enumerate() {
                        let r = RectF::new(content.right() - bw - (2-idx) as f32 * (bw+8.0),fb.row_y,bw,36.0);
                        draw_pill_button(c,r,label,idx==2,hover_pos.is_some_and(|(x,y)| r.contains(x,y)),theme);
                        fb.hits.push((r,SettingHit::Choice(key,String::new())));
                    }
                    fb.row_y += 44.0;
                    let content_bottom = fb.row_y + quick_scroll + 56.0;
                    quick_max_scroll = Self::quick_scroll_limit(content_bottom, workspace.bottom());
                    if quick_max_scroll > 0.5 {
                        let track = RectF::new(workspace.right() - 8.0, workspace.y + 8.0, 4.0, workspace.h - 16.0);
                        c.fill_rounded_rect(track, 2.0, theme.text_muted.with_alpha(0.18));
                        let thumb_h = (track.h * (workspace.h / content_bottom).clamp(0.15, 1.0)).max(24.0).min(track.h);
                        let ty = track.y + (track.h - thumb_h) * (quick_scroll / quick_max_scroll).clamp(0.0, 1.0);
                        let dragging = self.quick_scroll_drag.is_some();
                        c.fill_rounded_rect(
                            RectF::new(track.x, ty, track.w, thumb_h),
                            2.0,
                            theme.accent.with_alpha(if dragging { 0.95 } else { 0.75 }),
                        );
                        quick_scrollbar = Some((track.y, track.h, thumb_h));
                    }
                    quick_hit_end = fb.hits.len();
                }
                5 => {
                    fb.add_toggle("启用桌面独立小组件", "纯玻璃卡片无遮挡：右键任意小组件可改尺寸、换配色、编辑与锁定，拖动自动磁吸对齐", cfg.widgets.enabled, "widgets.enabled");
                    let btn_gal = RectF::new(content.x, fb.row_y + 2.0, 174.0, 34.0);
                    let btn_rst = RectF::new(btn_gal.right() + 10.0, fb.row_y + 2.0, 140.0, 34.0);
                    let btn_lck = RectF::new(btn_rst.right() + 10.0, fb.row_y + 2.0, 134.0, 34.0);
                    draw_pill_button(c, btn_gal, "+ 打开小组件库添加...", true, hover_pos.is_some_and(|(x, y)| btn_gal.contains(x, y)), theme);
                    draw_pill_button(c, btn_rst, "一键整齐重排位置", false, hover_pos.is_some_and(|(x, y)| btn_rst.contains(x, y)), theme);
                    draw_pill_button(
                        c,
                        btn_lck,
                        if cfg.widgets.locked { "✓ 已锁定位置" } else { "锁定全部位置" },
                        cfg.widgets.locked,
                        hover_pos.is_some_and(|(x, y)| btn_lck.contains(x, y)),
                        theme,
                    );
                    fb.hits.push((btn_gal, SettingHit::Action(AppAction::OpenWidgetGallery)));
                    fb.hits.push((btn_rst, SettingHit::Action(AppAction::WidgetResetPosition)));
                    fb.hits.push((btn_lck, SettingHit::Action(AppAction::WidgetToggleLock)));

                    let mut ly = fb.row_y + 48.0;
                    c.draw_text(
                        &format!("已添加的桌面组件（{} 个 | 右键桌面卡片管理，双击备忘录/待办/天气/倒数日即可编辑）", cfg.widgets.items.len()),
                        RectF::new(content.x, ly, content.w, 18.0),
                        11.2,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    ly += 24.0;
                    for item in cfg.widgets.items.iter().take(7) {
                        let r = RectF::new(content.x, ly, content.w, 38.0);
                        draw_settings_card(c, r, 11.0, theme, 1.0);
                        let sz_lbl = match item.size.as_str() {
                            "wide" => "2×1 宽幅",
                            "large" => "2×2 大号",
                            _ => "1×1 小号",
                        };
                        let title = if item.title.is_empty() { &item.kind } else { &item.title };
                        let editable = matches!(item.kind.as_str(), "note" | "todo" | "weather" | "countdown");
                        let right_pad = if editable { 280.0 } else { 226.0 };
                        c.draw_text_ex(
                            &format!("{title}  ({sz_lbl})"),
                            RectF::new(r.x + 14.0, r.y, r.w - right_pad, r.h),
                            12.2,
                            TextWeight::SemiBold,
                            theme.text,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        if editable {
                            let b_ed = RectF::new(r.right() - 266.0, r.cy() - 12.0, 48.0, 24.0);
                            draw_pill_button(c, b_ed, "编辑", true, hover_pos.is_some_and(|(x, y)| b_ed.contains(x, y)), theme);
                            fb.hits.push((b_ed, SettingHit::Action(AppAction::OpenWidgetEditor(item.id.clone()))));
                        }
                        let b_sz = RectF::new(r.right() - 212.0, r.cy() - 12.0, 62.0, 24.0);
                        let b_col = RectF::new(r.right() - 144.0, r.cy() - 12.0, 48.0, 24.0);
                        let b_up = RectF::new(r.right() - 90.0, r.cy() - 12.0, 26.0, 24.0);
                        let b_rm = RectF::new(r.right() - 56.0, r.cy() - 12.0, 46.0, 24.0);
                        draw_pill_button(c, b_sz, "切尺寸", false, hover_pos.is_some_and(|(x, y)| b_sz.contains(x, y)), theme);
                        draw_pill_button(c, b_col, "换色", !item.accent.is_empty(), hover_pos.is_some_and(|(x, y)| b_col.contains(x, y)), theme);
                        draw_pill_button(c, b_up, "↑", false, hover_pos.is_some_and(|(x, y)| b_up.contains(x, y)), theme);
                        c.fill_rounded_rect(b_rm, 12.0, theme.danger.with_alpha(0.20));
                        c.draw_text("删除", b_rm, 11.0, TextWeight::SemiBold, theme.danger, TextAlign::Center);
                        fb.hits.push((b_sz, SettingHit::Action(AppAction::WidgetToggleSize(item.id.clone()))));
                        fb.hits.push((b_col, SettingHit::Action(AppAction::WidgetCycleAccent(item.id.clone()))));
                        fb.hits.push((b_up, SettingHit::Action(AppAction::WidgetMove { id: item.id.clone(), delta: -1 })));
                        fb.hits.push((b_rm, SettingHit::Action(AppAction::WidgetRemove(item.id.clone()))));
                        ly += 44.0;
                    }
                }
                6 => {
                    let stage_screens = super::stage_wall::stage_display_slots();
                    let primary_monitor = stage_screens
                        .first()
                        .map(|slot| slot.rect)
                        .unwrap_or_else(|| super::stage_wall::stage_display_targets().0);
                    fb.add_toggle("启用 AI 额度监控套件", "自动识别本机已登录 AGY / Codex / Claude / Copilot 额度，无需重复登录", cfg.ai_quota.enabled, "aiQuota.enabled");
                    fb.add_toggle("在菜单栏显示 AI 状态条", "点击展开完整 AI 监控浮窗", cfg.ai_quota.show_in_menu_bar, "aiQuota.showInMenuBar");
                    let ai_mode = if cfg.ai_quota.show_used_pct { "used" } else { "remaining" };
                    fb.add_choices("额度百分比显示模式", ai_mode, "aiQuota.displayMode", &[("显示剩余%", "remaining"), ("显示已用%", "used")]);
                    fb.add_toggle("在菜单栏显示台前调度入口", "一键打开 Stage Wall 实时窗口驾驶舱", cfg.stage_wall.show_in_menu_bar, "stageWall.showInMenuBar");
                    fb.add_toggle(
                        "台前多窗口动态预览（实验性）",
                        "空间平铺与聚焦模式下，在驾驶舱覆盖范围内临时还原可见的最小化窗口并实时刷新卡片；不自动改窗口尺寸/不按卡片重排；退出或接管后恢复最小化；默认关闭",
                        cfg.stage_wall.experimental_live_previews,
                        "stageWall.experimentalLivePreviews",
                    );
                    for slot in &stage_screens {
                        let monitor = slot.rect;
                        fb.add_action(
                            &format!(
                                "台前模式 · {}（{}×{}）",
                                slot.label,
                                monitor.width(),
                                monitor.height()
                            ),
                            if slot.is_primary {
                                "只开关主屏；是否连锁启动其他屏由下方模式决定"
                            } else {
                                "只开关此屏；是否连锁启动其他屏由下方模式决定"
                            },
                            if slot.is_primary { "切换主屏" } else { "切换副屏" },
                            AppAction::ToggleStageWallOn {
                                monitor,
                            },
                        );
                    }
                    let chain_mode = cfg.stage_wall.effective_chain_mode();
                    fb.add_choices(
                        "连锁启动模式",
                        chain_mode,
                        "stageWall.chainMode",
                        &[
                            ("各屏独立", "independent"),
                            ("主屏带动全部", "primary_all"),
                            ("自定义规则", "custom"),
                        ],
                    );
                    fb.add_note(match chain_mode {
                        "primary_all" => {
                            "主屏启动时同时打开全部副屏；单独启动副屏不会启动主屏或其他副屏。"
                        }
                        "custom" => {
                            "按下方箭头规则启动：从被启动的屏出发逐级传递；环路只启动一次，中间屏已打开也不会截断后续联动。"
                        }
                        _ => "启动谁就只打开谁，不自动启动其他屏；每块屏仍可独立关闭。",
                    });
                    if chain_mode == "custom" {
                        fb.add_action(
                            "自定义连锁规则",
                            "启动左列某屏时，沿规则同时打开右列已勾选的屏；再次点击可取消",
                            "清空规则",
                            AppAction::ResetStageChainRules,
                        );
                        for source in &stage_screens {
                            let targets: Vec<(&str, bool, AppAction)> = stage_screens
                                .iter()
                                .filter(|target| target.id != source.id)
                                .map(|target| {
                                    (
                                        target.label.as_str(),
                                        cfg.stage_wall.has_chain_rule(&source.id, &target.id),
                                        AppAction::ToggleStageChainRule {
                                            from: source.id.clone(),
                                            to: target.id.clone(),
                                        },
                                    )
                                })
                                .collect();
                            fb.add_chain_targets(
                                &format!("启动「{}」时，同时启动：", source.label),
                                &targets,
                            );
                        }
                    }
                    let focus_cols = if cfg.stage_wall.focus_columns == "double" { "double" } else { "single" };
                    fb.add_choices(
                        "聚焦右栏排布",
                        focus_cols,
                        "stageWall.focusColumns",
                        &[("单排·满后滚动", "single"), ("双排·超单排展开", "double")],
                    );
                    let hero_side = if cfg.stage_wall.focus_hero_side == "right" { "right" } else { "left" };
                    fb.add_choices(
                        "横屏聚焦主窗位置",
                        hero_side,
                        "stageWall.focusHeroSide",
                        &[("主窗在左", "left"), ("主窗在右", "right")],
                    );
                    let hero_vertical = if cfg.stage_wall.focus_hero_vertical == "bottom" { "bottom" } else { "top" };
                    fb.add_choices(
                        "竖屏聚焦主窗位置",
                        hero_vertical,
                        "stageWall.focusHeroVertical",
                        &[("主窗在上", "top"), ("主窗在下", "bottom")],
                    );
                    let hud_vertical = if cfg.stage_wall.focus_hud_vertical == "bottom" {
                        "bottom"
                    } else {
                        "top"
                    };
                    fb.add_choices(
                        "主屏顶栏（时间）位置",
                        hud_vertical,
                        "stageWall.focusHudVertical",
                        &[("上方", "top"), ("下方", "bottom")],
                    );
                    let secondary_hud_vertical =
                        if cfg.stage_wall.focus_secondary_hud_vertical == "bottom" {
                            "bottom"
                        } else {
                            "top"
                        };
                    fb.add_choices(
                        "副屏顶栏（时间）位置",
                        secondary_hud_vertical,
                        "stageWall.focusSecondaryHudVertical",
                        &[("上方", "top"), ("下方", "bottom")],
                    );
                    let rail_vertical = if cfg.stage_wall.focus_rail_header_vertical == "bottom" {
                        "bottom"
                    } else {
                        "top"
                    };
                    fb.add_choices(
                        "主屏剩余窗口位置",
                        rail_vertical,
                        "stageWall.focusRailHeaderVertical",
                        &[("上方", "top"), ("下方", "bottom")],
                    );
                    let secondary_rail_vertical =
                        if cfg.stage_wall.focus_secondary_rail_header_vertical == "bottom" {
                            "bottom"
                        } else {
                            "top"
                        };
                    fb.add_choices(
                        "副屏剩余窗口位置",
                        secondary_rail_vertical,
                        "stageWall.focusSecondaryRailHeaderVertical",
                        &[("上方", "top"), ("下方", "bottom")],
                    );
                    fb.add_toggle(
                        "锁定横屏聚焦主窗大小",
                        "先拖分隔条或标题栏「调大小」再锁定；锁定后宽度不可拖动，切换窗口也保持",
                        cfg.stage_wall.focus_hero_width_locked,
                        "stageWall.focusHeroWidthLocked",
                    );
                    fb.add_toggle(
                        "锁定竖屏聚焦主窗大小",
                        "先拖分隔条或标题栏「调大小」再锁定；锁定后高度不可拖动，切换窗口也保持",
                        cfg.stage_wall.focus_hero_height_locked,
                        "stageWall.focusHeroHeightLocked",
                    );
                    fb.add_action(
                        "聚焦主窗大小",
                        "清除手动调整与锁定，回到按内容比例自动适配",
                        "恢复自动",
                        AppAction::ResetStageFocusHeroSize,
                    );
                    // API Relay / Official Billing Balance Manager
                    let hdr_y = fb.row_y + 4.0;
                    c.draw_text(
                        &format!("API 中转站 / 官方面板余额监控（{} 个 | 兼容 New-API / One-API / DeepSeek / 硅基流动 / OpenRouter / Kimi）", cfg.ai_quota.relays.len()),
                        RectF::new(content.x, hdr_y, content.w, 18.0),
                        11.0,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let btn_y = hdr_y + 22.0;
                    let b_add = RectF::new(content.x, btn_y, 152.0, 30.0);
                    let b_scan = RectF::new(b_add.right() + 8.0, btn_y, 148.0, 30.0);
                    let b_ref = RectF::new(b_scan.right() + 8.0, btn_y, 92.0, 30.0);
                    let b_stage = RectF::new(b_ref.right() + 8.0, btn_y, 134.0, 30.0);
                    draw_pill_button(c, b_add, "+ 添加中转站 / Key", true, hover_pos.is_some_and(|(x, y)| b_add.contains(x, y)), theme);
                    draw_pill_button(c, b_scan, "自动扫描环境变量", false, hover_pos.is_some_and(|(x, y)| b_scan.contains(x, y)), theme);
                    draw_pill_button(c, b_ref, "刷新余额", false, hover_pos.is_some_and(|(x, y)| b_ref.contains(x, y)), theme);
                    draw_pill_button(c, b_stage, "切换主屏台前", false, hover_pos.is_some_and(|(x, y)| b_stage.contains(x, y)), theme);
                    fb.hits.push((b_add, SettingHit::Action(AppAction::OpenRelayEditor(None))));
                    fb.hits.push((b_scan, SettingHit::Action(AppAction::AutoDiscoverRelays)));
                    fb.hits.push((b_ref, SettingHit::Action(AppAction::RefreshAll)));
                    fb.hits.push((b_stage, SettingHit::Action(AppAction::ToggleStageWallOn { monitor: primary_monitor })));

                    let mut ry = btn_y + 38.0;
                    if cfg.ai_quota.relays.is_empty() {
                        let empty_card = RectF::new(content.x, ry, content.w, 46.0);
                        draw_settings_card(c, empty_card, 12.0, theme, 0.9);
                        c.draw_text(
                            "暂未添加中转站。点击上方「+ 添加中转站 / Key」填入域名和 API Key 即可自动实时监控余额",
                            empty_card.inset(14.0, 0.0),
                            11.5,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                    } else {
                        for r in cfg.ai_quota.relays.iter().take(4) {
                            let row = RectF::new(content.x, ry, content.w, 38.0);
                            draw_settings_card(c, row, 11.0, theme, if r.enabled { 1.0 } else { 0.6 });
                            let host = macdesk_win32::ai_relay::relay_host_label(&r.base_url);
                            let title = if r.name.trim().is_empty() { host.clone() } else { format!("{} | {host}", r.name) };
                            c.draw_text_ex(
                                &title,
                                RectF::new(row.x + 14.0, row.y, row.w - 194.0, row.h),
                                12.0,
                                TextWeight::SemiBold,
                                if r.enabled { theme.text } else { theme.text_muted },
                                TextAlign::Left,
                                false,
                                true,
                            );
                            let b_en = RectF::new(row.right() - 178.0, row.cy() - 12.0, 56.0, 24.0);
                            let b_ed = RectF::new(row.right() - 116.0, row.cy() - 12.0, 50.0, 24.0);
                            let b_rm = RectF::new(row.right() - 58.0, row.cy() - 12.0, 48.0, 24.0);
                            draw_pill_button(c, b_en, if r.enabled { "已启用" } else { "已停用" }, r.enabled, hover_pos.is_some_and(|(x, y)| b_en.contains(x, y)), theme);
                            draw_pill_button(c, b_ed, "编辑", false, hover_pos.is_some_and(|(x, y)| b_ed.contains(x, y)), theme);
                            c.fill_rounded_rect(b_rm, 12.0, theme.danger.with_alpha(0.20));
                            c.draw_text("删除", b_rm, 11.0, TextWeight::SemiBold, theme.danger, TextAlign::Center);
                            fb.hits.push((b_en, SettingHit::Action(AppAction::ToggleRelayEnabled(r.id.clone()))));
                            fb.hits.push((b_ed, SettingHit::Action(AppAction::OpenRelayEditor(Some(r.id.clone())))));
                            fb.hits.push((b_rm, SettingHit::Action(AppAction::DeleteRelayConfig(r.id.clone()))));
                            ry += 44.0;
                        }
                    }
                    let content_bottom = fb.row_y + quick_scroll + 56.0;
                    quick_max_scroll = Self::quick_scroll_limit(content_bottom, workspace.bottom());
                    if quick_max_scroll > 0.5 {
                        let track = RectF::new(workspace.right() - 8.0, workspace.y + 8.0, 4.0, workspace.h - 16.0);
                        c.fill_rounded_rect(track, 2.0, theme.text_muted.with_alpha(0.18));
                        let thumb_h = (track.h * (workspace.h / content_bottom).clamp(0.15, 1.0)).max(24.0).min(track.h);
                        let ty = track.y + (track.h - thumb_h) * (quick_scroll / quick_max_scroll).clamp(0.0, 1.0);
                        let dragging = self.quick_scroll_drag.is_some();
                        c.fill_rounded_rect(
                            RectF::new(track.x, ty, track.w, thumb_h),
                            2.0,
                            theme.accent.with_alpha(if dragging { 0.95 } else { 0.75 }),
                        );
                        quick_scrollbar = Some((track.y, track.h, thumb_h));
                    }
                    quick_hit_end = fb.hits.len();
                }
                7 => {
                    fb.add_choices("单按 Win 键行为", &cfg.keys.win_key_action, "keys.winKeyAction", &[("快捷电源菜单", "powermenu"), ("原生开始", "none"), ("启动台", "launchpad")]);
                    fb.add_toggle("Win + A 打开控制中心", "保持 Win+D / Win+E / Win+Shift+S 等原生组合键不受影响", cfg.keys.intercept_win_a, "keys.interceptWinA");
                    fb.add_toggle("启用屏幕触发角", "鼠标移至左下角打开启动台，右下角快速显示桌面", cfg.hot_corners.enabled, "hotCorners.enabled");

                    // Interactive Global Hotkeys Header + Master Switch + Reset Defaults
                    let hdr = RectF::new(content.x, fb.row_y + 2.0, content.w, 28.0);
                    c.draw_text(
                        if cfg.keys.global_enabled { "全局快捷键" } else { "全局快捷键已暂停，仍可编辑快捷键" },
                        RectF::new(hdr.x + 2.0, hdr.y, hdr.w - 150.0, hdr.h),
                        11.0,
                        TextWeight::SemiBold,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let reset_btn = RectF::new(hdr.right() - 134.0, hdr.y + 2.0, 74.0, 24.0);
                    draw_pill_button(
                        c,
                        reset_btn,
                        "恢复默认",
                        false,
                        hover_pos.is_some_and(|(x, y)| reset_btn.contains(x, y)),
                        theme,
                    );
                    fb.hits.push((reset_btn, SettingHit::ResetHotkeys));
                    let master_sw = RectF::new(hdr.right() - 46.0, hdr.y + 3.0, 42.0, 22.0);
                    draw_mac_switch(c, master_sw, cfg.keys.global_enabled, theme);
                    fb.hits.push((master_sw.inset(-4.0, -4.0), SettingHit::EditHotkey(HotkeyEdit::ToggleAll)));

                    let error_text = if theme.dark {
                        Color::rgb_u8(255, 164, 155, 1.0)
                    } else {
                        Color::rgb_u8(174, 36, 36, 1.0)
                    };
                    let hint = RectF::new(content.x + 2.0, hdr.bottom(), content.w - 4.0, 24.0);
                    c.draw_text(
                        hotkey_notice.unwrap_or("点击键位录制，支持 Win 组合键。Esc 取消，Backspace 或 Delete 关闭，已录制组合优先于 Windows 原生动作"),
                        hint,
                        11.5,
                        TextWeight::Medium,
                        if hotkey_notice.is_some() { error_text } else { theme.text_muted },
                        TextAlign::Left,
                    );

                    let mut sy = hint.bottom() + 6.0;
                    for (slot, desc) in HotkeySlot::ROWS {
                        let (_, binding) = slot.binding(&cfg.keys);
                        let combo = &binding.combo;
                        let conflict = slot.current_conflict(&cfg.keys);
                        let r = RectF::new(content.x, sy, content.w, 33.0);
                        let is_rec = recording_hotkey == Some(slot);
                        let active = cfg.keys.global_enabled && binding.enabled;
                        draw_settings_card(c, r, 10.0, theme, if active { 1.0 } else { 0.58 });

                        // Clickable Keycap Pill -> Live Hotkey Recorder!
                        let key_r = RectF::new(r.x + 8.0, r.y + 4.0, 184.0, 25.0);
                        let key_hov = hover_pos.is_some_and(|(x, y)| key_r.contains(x, y));
                        let key_bg = if is_rec {
                            theme.accent
                        } else if key_hov {
                            theme.accent.with_alpha(0.20)
                        } else {
                            theme.surface_card
                        };
                        c.fill_rounded_rect(key_r, 8.0, key_bg);
                        c.stroke_rounded_rect(
                            key_r,
                            8.0,
                            if is_rec || key_hov {
                                theme.accent.with_alpha(0.85)
                            } else {
                                theme.glass_divider.with_alpha(0.45)
                            },
                            1.0,
                        );
                        let key_label = if is_rec {
                            "请按下组合键...".to_string()
                        } else if combo.is_empty() {
                            "点击设置".to_string()
                        } else {
                            combo.replace('+', " + ")
                        };
                        let key_fg = if is_rec {
                            Color::rgba(1.0, 1.0, 1.0, 0.98)
                        } else if active {
                            theme.accent
                        } else {
                            theme.text_muted
                        };
                        c.draw_text(&key_label, key_r, 11.2, TextWeight::Bold, key_fg, TextAlign::Center);
                        fb.hits.push((key_r, SettingHit::RecordHotkey(slot)));

                        c.draw_text(
                            conflict.as_deref().unwrap_or(desc),
                            RectF::new(key_r.right() + 12.0, r.y, r.w - key_r.w - 76.0, r.h),
                            11.5,
                            TextWeight::Normal,
                            if conflict.is_some() { error_text } else if active { theme.text } else { theme.text_muted },
                            TextAlign::Left,
                        );

                        let sw_r = RectF::new(r.right() - 48.0, r.cy() - 10.0, 38.0, 20.0);
                        draw_mac_switch(c, sw_r, binding.enabled, theme);
                        fb.hits.push((sw_r.inset(-4.0, -4.0), SettingHit::EditHotkey(HotkeyEdit::Toggle(slot))));
                        sy += 37.0;
                    }

                    // Window Snapping Combo Toggle Row
                    let snap_r = RectF::new(content.x, sy, content.w, 33.0);
                    let snap_active = cfg.keys.global_enabled && cfg.keys.window_snap_enabled;
                    draw_settings_card(c, snap_r, 10.0, theme, if snap_active { 1.0 } else { 0.58 });
                    let snap_badge = RectF::new(snap_r.x + 8.0, snap_r.y + 4.0, 184.0, 25.0);
                    c.fill_rounded_rect(snap_badge, 8.0, theme.surface_card);
                    c.draw_text(
                        "Ctrl + Alt + 方向 / C / ↵ / T",
                        snap_badge,
                        10.2,
                        TextWeight::SemiBold,
                        if snap_active { theme.accent } else { theme.text_muted },
                        TextAlign::Center,
                    );
                    c.draw_text(
                        "窗口管理（贴合 / 居中 / 最大化 / 置顶）",
                        RectF::new(snap_badge.right() + 12.0, snap_r.y, snap_r.w - snap_badge.w - 76.0, snap_r.h),
                        11.3,
                        TextWeight::Normal,
                        if snap_active { theme.text } else { theme.text_muted },
                        TextAlign::Left,
                    );
                    let snap_sw = RectF::new(snap_r.right() - 48.0, snap_r.cy() - 10.0, 38.0, 20.0);
                    draw_mac_switch(c, snap_sw, cfg.keys.window_snap_enabled, theme);
                    fb.hits.push((snap_sw.inset(-4.0, -4.0), SettingHit::EditHotkey(HotkeyEdit::ToggleSnap)));
                }
                8 => {
                    // ---- Tab 8: GitHub 开源地址 + 自动更新中心 + 实时引擎遥测 ----
                    let gh_card = RectF::new(content.x, fb.row_y, content.w, 104.0);
                    draw_settings_card(c, gh_card, 16.0, theme, 1.02);
                    c.draw_text(
                        &format!("MacDesk Native  v{}", env!("CARGO_PKG_VERSION")),
                        RectF::new(gh_card.x + 16.0, gh_card.y + 12.0, 260.0, 22.0),
                        15.0,
                        TextWeight::Bold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "纯 Rust + DirectComposition 原生桌面壳（开源 MIT）",
                        RectF::new(gh_card.x + 16.0, gh_card.y + 35.0, gh_card.w - 32.0, 16.0),
                        11.2,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        GITHUB_URL,
                        RectF::new(gh_card.right() - 250.0, gh_card.y + 14.0, 234.0, 18.0),
                        11.5,
                        TextWeight::SemiBold,
                        theme.accent,
                        TextAlign::Right,
                    );
                    let b_repo = RectF::new(gh_card.x + 16.0, gh_card.y + 62.0, 128.0, 29.0);
                    let b_rel = RectF::new(b_repo.right() + 8.0, gh_card.y + 62.0, 114.0, 29.0);
                    let b_iss = RectF::new(b_rel.right() + 8.0, gh_card.y + 62.0, 110.0, 29.0);
                    let b_cpy = RectF::new(b_iss.right() + 8.0, gh_card.y + 62.0, 110.0, 29.0);
                    draw_pill_button(c, b_repo, "打开 GitHub 主页", true, hover_pos.is_some_and(|(x, y)| b_repo.contains(x, y)), theme);
                    draw_pill_button(c, b_rel, "Releases 发布页", false, hover_pos.is_some_and(|(x, y)| b_rel.contains(x, y)), theme);
                    draw_pill_button(c, b_iss, "提交 Issue", false, hover_pos.is_some_and(|(x, y)| b_iss.contains(x, y)), theme);
                    draw_pill_button(c, b_cpy, "复制仓库地址", false, hover_pos.is_some_and(|(x, y)| b_cpy.contains(x, y)), theme);
                    fb.hits.push((b_repo, SettingHit::Action(AppAction::OpenUrl(GITHUB_URL.into()))));
                    fb.hits.push((b_rel, SettingHit::Action(AppAction::OpenUrl(GITHUB_RELEASES_URL.into()))));
                    fb.hits.push((b_iss, SettingHit::Action(AppAction::OpenUrl(GITHUB_ISSUES_URL.into()))));
                    fb.hits.push((b_cpy, SettingHit::Action(AppAction::CopyText(GITHUB_URL.into()))));
                    fb.row_y += 114.0;

                    // Update Preferences
                    fb.add_toggle(
                        "自动检查更新",
                        "启动后和每 6 小时检查一次，失败后自动重试",
                        cfg.updates.auto_check,
                        "updates.autoCheck",
                    );
                    fb.add_choices(
                        "更新下载线路",
                        &cfg.updates.mirror,
                        "updates.mirror",
                        &[
                            ("GitHub 直连", ""),
                            ("gh-proxy 加速", "https://gh-proxy.com/"),
                            ("ghfast 加速", "https://ghfast.top/"),
                        ],
                    );

                    // Live Update Status Card
                    let up_card = RectF::new(content.x, fb.row_y, content.w, 122.0);
                    draw_settings_card(c, up_card, 16.0, theme, 1.02);
                    let up_title = if snap.update.installing {
                        "正在安装更新..."
                    } else if snap.update.checking {
                        "正在检查更新..."
                    } else if snap.update.downloading {
                        "正在下载更新包..."
                    } else if !snap.update.error.is_empty() {
                        "更新操作未完成"
                    } else if snap.update.has_update {
                        "发现新版本可供更新"
                    } else {
                        "软件更新状态"
                    };
                    let title_col = if !snap.update.error.is_empty() {
                        theme.danger
                    } else if snap.update.has_update {
                        theme.success
                    } else {
                        theme.text
                    };
                    c.draw_text(
                        up_title,
                        RectF::new(up_card.x + 16.0, up_card.y + 12.0, 260.0, 20.0),
                        13.8,
                        TextWeight::Bold,
                        title_col,
                        TextAlign::Left,
                    );
                    if !snap.update.checked_at.is_empty() {
                        c.draw_text(
                            &format!("上次检查：{}", snap.update.checked_at),
                            RectF::new(up_card.right() - 180.0, up_card.y + 14.0, 164.0, 16.0),
                            10.5,
                            TextWeight::Normal,
                            theme.text_tertiary,
                            TextAlign::Right,
                        );
                    }
                    let msg_line = if !snap.update.error.is_empty() {
                        snap.update.error.clone()
                    } else if !snap.update.status_text.is_empty() {
                        snap.update.status_text.clone()
                    } else {
                        format!("当前版本 v{}，点击下方按钮检查 GitHub Releases", env!("CARGO_PKG_VERSION"))
                    };
                    c.draw_text_ex(
                        &msg_line,
                        RectF::new(up_card.x + 16.0, up_card.y + 36.0, up_card.w - 32.0, 18.0),
                        11.8,
                        TextWeight::Medium,
                        theme.text_muted,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    let sub_line = if !snap.update.release_notes.is_empty() {
                        snap.update.release_notes.lines().collect::<Vec<_>>().join(" / ")
                    } else {
                        let fps_text = if fps < 0.5 {
                            "空闲".to_string()
                        } else {
                            format!("{fps:.0} FPS")
                        };
                        format!(
                            "引擎遥测：内存 {:.1} MB | 帧率 {fps_text} · 上限按屏设置 | 窗口 {} | 托盘 {} | 启动台 {}",
                            snap.stats.process_mem_mb,
                            snap.windows.len(),
                            snap.tray_items.len(),
                            snap.catalog.len()
                        )
                    };
                    c.draw_text_ex(
                        &sub_line,
                        RectF::new(up_card.x + 16.0, up_card.y + 56.0, up_card.w - 32.0, 16.0),
                        10.8,
                        TextWeight::Normal,
                        theme.text_tertiary,
                        TextAlign::Left,
                        false,
                        true,
                    );

                    let b_chk = RectF::new(up_card.x + 16.0, up_card.y + 82.0, 122.0, 29.0);
                    draw_pill_button(
                        c,
                        b_chk,
                        if snap.update.installing { "正在安装..." } else if snap.update.checking { "检查中..." } else { "立即检查更新" },
                        true,
                        hover_pos.is_some_and(|(x, y)| b_chk.contains(x, y)),
                        theme,
                    );
                    if !snap.update.checking && !snap.update.installing {
                        fb.hits.push((b_chk, SettingHit::Action(AppAction::CheckUpdate)));
                    }

                    let bx = b_chk.right() + 8.0;
                    if snap.update.has_update && snap.update.downloaded_path.is_empty() {
                        let b_dl = RectF::new(bx, up_card.y + 82.0, 134.0, 29.0);
                        let (label, action) = if !snap.update.can_download() {
                            ("打开官方发布页", Some(AppAction::OpenUrl(snap.update.release_url.clone())))
                        } else if snap.update.downloading {
                            ("下载中...", None)
                        } else {
                            ("下载最新安装包", Some(AppAction::DownloadUpdate))
                        };
                        draw_pill_button(c, b_dl, label, false,
                            action.is_some() && hover_pos.is_some_and(|(x, y)| b_dl.contains(x, y)), theme);
                        if let Some(action) = action {
                            fb.hits.push((b_dl, SettingHit::Action(action)));
                        }
                    } else if !snap.update.installing && !snap.update.checking && snap.update.can_download() && !snap.update.downloaded_path.is_empty() {
                        let b_loc = RectF::new(bx, up_card.y + 82.0, 118.0, 29.0);
                        draw_pill_button(c, b_loc, "打开安装包位置", false, hover_pos.is_some_and(|(x, y)| b_loc.contains(x, y)), theme);
                        fb.hits.push((b_loc, SettingHit::Action(AppAction::ShowInFolder(snap.update.downloaded_path.clone()))));
                        let b_up = RectF::new(b_loc.right() + 8.0, up_card.y + 82.0, 132.0, 29.0);
                        draw_pill_button(c, b_up, "立即升级并重启", true, hover_pos.is_some_and(|(x, y)| b_up.contains(x, y)), theme);
                        fb.hits.push((b_up, SettingHit::Action(AppAction::InstallUpdate)));
                    }

                    // Bottom Safe Restore & Quit Row
                    let foot_y = up_card.bottom() + 14.0;
                    let restore_btn = RectF::new(content.x, foot_y, 208.0, 34.0);
                    let quit_btn = RectF::new(content.x + 220.0, foot_y, 138.0, 34.0);
                    draw_pill_button(c, restore_btn, "一键恢复 Windows 原始状态", false, hover_pos.is_some_and(|(x, y)| restore_btn.contains(x, y)), theme);
                    c.fill_rounded_rect(quit_btn, 17.0, theme.danger);
                    c.draw_text("安全退出 MacDesk", quit_btn, 12.0, TextWeight::SemiBold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                    fb.hits.push((restore_btn, SettingHit::Action(AppAction::RestoreWindowsDefaults)));
                    fb.hits.push((quit_btn, SettingHit::Action(AppAction::Quit)));
                }
                11 => {
                    fb.add_choices("顶栏显示内容", &cfg.ai_quota.compact_mode, "aiQuota.compactMode",
                        &[("完整状态", "full"), ("名称与额度", "quota"), ("仅名称", "name")]);
                    let mode = if cfg.ai_quota.show_used_pct { "used" } else { "remaining" };
                    fb.add_choices("百分比口径", mode, "aiQuota.displayMode", &[("剩余额度", "remaining"), ("已用额度", "used")]);
                    let reset = RectF::new(content.right() - 94.0, fb.row_y + 2.0, 94.0, 26.0);
                    draw_pill_button(c, reset, "恢复默认显示", false, hover_pos.is_some_and(|(x,y)| reset.contains(x,y)), theme);
                    fb.hits.push((reset, SettingHit::Action(AppAction::AiProviderDisplay { id: String::new(), command: "reset" })));
                    c.draw_text(&format!("顶栏预览：{}", snap.ai_quota.compact_text), RectF::new(content.x + 4.0, fb.row_y, content.w - 108.0, 22.0), 12.0, TextWeight::Medium, theme.text, TextAlign::Left);
                    c.draw_text("显隐与顺序同步到额度面板和小组件", RectF::new(content.x + 4.0, fb.row_y + 23.0, content.w, 16.0), 11.0, TextWeight::Normal, theme.text_muted, TextAlign::Left);
                    let mut y = fb.row_y + 46.0;
                    if snap.ai_quota.all_providers.is_empty() {
                        c.draw_text("尚未发现额度来源，登录对应应用或添加中转站后即可在此设置。", RectF::new(content.x, y, content.w, 64.0), 12.0, TextWeight::Normal, theme.text_muted, TextAlign::Left);
                    }
                    for provider in snap.ai_quota.all_providers.iter().skip(ai_scroll).take(Self::AI_PROVIDER_ROWS) {
                        let row = RectF::new(content.x, y, content.w, 42.0);
                        let shown = !cfg.ai_quota.hidden_providers.contains(&provider.id);
                        draw_settings_card(c, row, 10.0, theme, if shown { 1.0 } else { 0.55 });
                        c.draw_text_ex(&provider.label, RectF::new(row.x + 12.0, y, row.w - 238.0, row.h), 12.5, TextWeight::Medium, theme.text, TextAlign::Left, false, true);
                        for (offset, width, label, command, selected) in [
                            (220.0, 54.0, if shown { "显示" } else { "隐藏" }, "visible", shown),
                            (158.0, 70.0, if cfg.ai_quota.primary_provider == provider.id { "主来源 ✓" } else { "设为主源" }, "primary", cfg.ai_quota.primary_provider == provider.id),
                            (80.0, 30.0, "↑", "up", false), (42.0, 30.0, "↓", "down", false),
                        ] {
                            let button = RectF::new(row.right() - offset, y + 9.0, width, 24.0);
                            draw_pill_button(c, button, label, selected, hover_pos.is_some_and(|(x,y)| button.contains(x,y)), theme);
                            fb.hits.push((button, SettingHit::Action(AppAction::AiProviderDisplay { id: provider.id.clone(), command })));
                        }
                        y += 48.0;
                    }
                    if snap.ai_quota.all_providers.len() > Self::AI_PROVIDER_ROWS {
                        c.draw_text("滚轮查看更多来源；隐藏后仍可在此恢复", RectF::new(content.x, y + 2.0, content.w, 20.0), 11.0, TextWeight::Normal, theme.text_muted, TextAlign::Left);
                    }
                }
                10 => {
                    fb.add_toggle(
                        "应用原生兼容模式",
                        "应用处于前台时让出快捷键、悬浮界面和工作区，切走后自动恢复",
                        cfg.compatibility.enabled,
                        "compatibility.enabled",
                    );
                    fb.add_toggle(
                        "自动兼容广联达",
                        "识别 Glodon / 广联达安装目录；不改动软件、工程文件或驱动",
                        cfg.compatibility.auto_glodon,
                        "compatibility.autoGlodon",
                    );
                    let hint = RectF::new(content.x + 8.0, fb.row_y + 2.0, content.w - 16.0, 42.0);
                    c.draw_text_ex("其他应用可在程序坞中右键 → 为此应用启用原生兼容模式。兼容应用使用原生窗口打开，不嵌入驾驶舱或显示实时缩略图。", hint, 11.4, TextWeight::Normal, theme.text_muted, TextAlign::Left, true, false);
                    let tray_visible = snap.native_tray_visible;
                    let tray_label = if tray_visible {
                        "关闭 Windows 原生托盘"
                    } else {
                        "打开 Windows 原生托盘"
                    };
                    let tray_button = RectF::new(content.x, hint.bottom() + 8.0, 178.0, 28.0);
                    draw_pill_button(c, tray_button, tray_label, tray_visible,
                        hover_pos.is_some_and(|(x,y)| tray_button.contains(x,y)), theme);
                    fb.hits.push((
                        tray_button,
                        SettingHit::Action(if tray_visible {
                            AppAction::CloseNativeTray
                        } else {
                            AppAction::OpenNativeTray
                        }),
                    ));
                    c.draw_text_ex(
                        if tray_visible {
                            "托盘已展开：按 Esc 或点此关闭，隐藏的任务栏会一并收回"
                        } else {
                            "会临时显示被替换的任务栏；关闭托盘后自动恢复"
                        },
                        RectF::new(tray_button.right() + 10.0, hint.bottom() + 12.0, content.w - 196.0, 20.0),
                        11.0,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    let mut row_y = tray_button.bottom() + 12.0;
                    for path in cfg.compatibility.native_apps.iter().take(5) {
                        let row = RectF::new(content.x, row_y, content.w, 44.0);
                        draw_settings_card(c, row, 12.0, theme, 1.0);
                        let label = path.rsplit(['\\', '/']).next().unwrap_or(path);
                        c.draw_text_ex(
                            label,
                            RectF::new(row.x + 14.0, row.y, row.w - 100.0, row.h),
                            12.0,
                            TextWeight::Medium,
                            theme.text,
                            TextAlign::Left,
                            false,
                            true,
                        );
                        let button = RectF::new(row.right() - 80.0, row.y + 10.0, 66.0, 24.0);
                        draw_pill_button(
                            c,
                            button,
                            "恢复常规",
                            false,
                            hover_pos.is_some_and(|(x, y)| button.contains(x, y)),
                            theme,
                        );
                        fb.hits.push((
                            button,
                            SettingHit::Action(AppAction::ToggleAppCompatibility(path.clone())),
                        ));
                        row_y += 50.0;
                    }
                    if cfg.compatibility.native_apps.is_empty() {
                        c.draw_text(
                            "尚未手动添加应用",
                            RectF::new(content.x + 12.0, row_y, content.w - 24.0, 28.0),
                            12.0,
                            TextWeight::Normal,
                            theme.text_muted,
                            TextAlign::Left,
                        );
                    }
                }

                _ => {
                    // ---- Tab 9: 运行状态与精简日志中心（默认只关注报错/警告与关键里程碑，无噪音！） ----
                    fb.add_toggle(
                        "记录详细 Debug 日志（默认关闭）",
                        "关闭时仅显示报错、警告与关键状态；仅在排查异常时开启",
                        cfg.logging.debug,
                        "logging.debug",
                    );

                    // Action Buttons Row
                    let b_dir = RectF::new(content.x, fb.row_y, 112.0, 30.0);
                    let b_cpy = RectF::new(b_dir.right() + 8.0, fb.row_y, 128.0, 30.0);
                    let b_ref = RectF::new(b_cpy.right() + 8.0, fb.row_y, 72.0, 30.0);
                    let b_clr = RectF::new(content.right() - 88.0, fb.row_y, 88.0, 30.0);
                    draw_pill_button(c, b_dir, "打开日志目录", false, hover_pos.is_some_and(|(x, y)| b_dir.contains(x, y)), theme);
                    draw_pill_button(c, b_cpy, "复制诊断报告", true, hover_pos.is_some_and(|(x, y)| b_cpy.contains(x, y)), theme);
                    draw_pill_button(c, b_ref, "刷新", false, hover_pos.is_some_and(|(x, y)| b_ref.contains(x, y)), theme);
                    c.fill_rounded_rect(
                        b_clr,
                        15.0,
                        if hover_pos.is_some_and(|(x, y)| b_clr.contains(x, y)) {
                            theme.danger
                        } else {
                            theme.danger.with_alpha(0.16)
                        },
                    );
                    c.draw_text(
                        "清空日志",
                        b_clr,
                        11.5,
                        TextWeight::SemiBold,
                        if hover_pos.is_some_and(|(x, y)| b_clr.contains(x, y)) {
                            Color::rgba(1.0, 1.0, 1.0, 0.98)
                        } else {
                            theme.danger
                        },
                        TextAlign::Center,
                    );
                    fb.hits.push((b_dir, SettingHit::Action(AppAction::OpenLogFolder)));
                    fb.hits.push((b_cpy, SettingHit::Action(AppAction::CopyDiagnosticReport)));
                    fb.hits.push((b_ref, SettingHit::Action(AppAction::RefreshAll)));
                    fb.hits.push((b_clr, SettingHit::Action(AppAction::ClearLogs)));

                    // Configuration safety rail. ConfigStore already writes
                    // atomically and keeps config.json.bak, so expose that
                    // recovery path beside diagnostics instead of hiding it in
                    // the filesystem.
                    let cfg_card = RectF::new(content.x, fb.row_y + 38.0, content.w, 54.0);
                    draw_settings_card(c, cfg_card, 12.0, theme, 1.0);
                    c.draw_text(
                        "配置安全",
                        RectF::new(cfg_card.x + 14.0, cfg_card.y + 7.0, 74.0, 16.0),
                        11.8,
                        TextWeight::SemiBold,
                        theme.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "自动保留上一版，复制时隐藏密钥",
                        RectF::new(cfg_card.x + 14.0, cfg_card.y + 27.0, 236.0, 16.0),
                        10.3,
                        TextWeight::Normal,
                        theme.text_muted,
                        TextAlign::Left,
                    );
                    let cfg_restore = RectF::new(cfg_card.right() - 304.0, cfg_card.y + 13.0, 98.0, 28.0);
                    let cfg_copy = RectF::new(cfg_card.right() - 198.0, cfg_card.y + 13.0, 92.0, 28.0);
                    let cfg_folder = RectF::new(cfg_card.right() - 98.0, cfg_card.y + 13.0, 84.0, 28.0);
                    draw_pill_button(c, cfg_restore, "恢复上一版", false,
                        hover_pos.is_some_and(|(x, y)| cfg_restore.contains(x, y)), theme);
                    draw_pill_button(c, cfg_copy, "安全配置", false,
                        hover_pos.is_some_and(|(x, y)| cfg_copy.contains(x, y)), theme);
                    draw_pill_button(c, cfg_folder, "配置目录", false,
                        hover_pos.is_some_and(|(x, y)| cfg_folder.contains(x, y)), theme);
                    fb.hits.push((cfg_restore, SettingHit::Action(AppAction::RestoreConfigBackup)));
                    fb.hits.push((cfg_copy, SettingHit::Action(AppAction::CopyConfigJson)));
                    fb.hits.push((cfg_folder, SettingHit::Action(AppAction::OpenConfigFolder)));

                    // Filter out noisy [DEBUG] lines unless user explicitly enabled Debug mode!
                    let display_logs: Vec<&String> = if cfg.logging.debug {
                        snap.recent_logs.iter().collect()
                    } else {
                        snap.recent_logs
                            .iter()
                            .filter(|l| !l.contains("[DEBUG]"))
                            .collect()
                    };
                    let err_count = display_logs
                        .iter()
                        .filter(|l| l.contains("[ERROR]") || l.contains("[FATAL]"))
                        .count();
                    let warn_count = display_logs
                        .iter()
                        .filter(|l| l.contains("[WARN]"))
                        .count();

                    // Health Summary Banner (instant green/amber/red glance!)
                    let banner_y = cfg_card.bottom() + 10.0;
                    let banner = RectF::new(content.x, banner_y, content.w, 34.0);
                    let (b_col, b_txt) = if err_count > 0 {
                        (
                            theme.danger,
                            format!(
                                "▲ 检测到 {err_count} 条错误 / {warn_count} 条警告  |  共 {} 条关键记录 ({} KB)",
                                display_logs.len(),
                                snap.log_file_size_kb
                            ),
                        )
                    } else if warn_count > 0 {
                        (
                            theme.warn,
                            format!(
                                "▲ 检测到 {warn_count} 条警告，0 错误  |  共 {} 条关键记录 ({} KB)",
                                display_logs.len(),
                                snap.log_file_size_kb
                            ),
                        )
                    } else {
                        (
                            theme.success,
                            format!(
                                "● 系统运行正常（0 错误 / 0 警告）  |  {}模式 · {} 条记录 ({} KB)",
                                if cfg.logging.debug { "详细调试" } else { "精简" },
                                display_logs.len(),
                                snap.log_file_size_kb
                            ),
                        )
                    };
                    c.fill_rounded_rect(banner, 10.0, b_col.with_alpha(0.14));
                    c.stroke_rounded_rect(banner, 10.0, b_col.with_alpha(0.45), 1.0);
                    c.draw_text(
                        &b_txt,
                        banner.inset(12.0, 0.0),
                        11.5,
                        TextWeight::SemiBold,
                        b_col,
                        TextAlign::Left,
                    );

                    // Clean Scrollable Dark Log Console
                    let box_top = banner.bottom() + 10.0;
                    let console = RectF::new(content.x, box_top, content.w, (content.bottom() - box_top).max(150.0));
                    c.fill_rounded_rect(console, 14.0, Color::rgb_u8(16, 18, 26, 0.94));
                    c.stroke_rounded_rect(console, 14.0, Color::rgba(1.0, 1.0, 1.0, 0.14), 1.0);

                    let pad = 10.0;
                    let line_h = 19.0;
                    let vp_h = (console.h - pad * 2.0).max(40.0);
                    let total_h = display_logs.len() as f32 * line_h;
                    log_max_scroll = (total_h - vp_h).max(0.0);
                    let scroll = log_scroll.clamp(0.0, log_max_scroll);

                    if display_logs.is_empty() {
                        c.draw_text(
                            "暂无错误或警告，系统运行平稳",
                            console,
                            12.5,
                            TextWeight::Medium,
                            Color::rgb_u8(52, 211, 153, 0.90),
                            TextAlign::Center,
                        );
                    } else {
                        for (idx, line) in display_logs.iter().rev().enumerate() {
                            let y = console.y + pad + idx as f32 * line_h - scroll;
                            if y + line_h < console.y + pad || y > console.bottom() - pad {
                                continue;
                            }
                            let col = if line.contains("[ERROR]") || line.contains("[FATAL]") {
                                Color::rgb_u8(255, 105, 97, 0.98)
                            } else if line.contains("[WARN]") {
                                Color::rgb_u8(255, 186, 73, 0.98)
                            } else if line.contains("[DEBUG]") {
                                Color::rgb_u8(152, 162, 182, 0.80)
                            } else {
                                Color::rgb_u8(216, 228, 248, 0.92)
                            };
                            c.draw_text_ex(
                                line,
                                RectF::new(console.x + 12.0, y, console.w - 26.0, line_h),
                                10.8,
                                TextWeight::Normal,
                                col,
                                TextAlign::Left,
                                false,
                                true,
                            );
                        }
                        if log_max_scroll > 1.0 {
                            let sb_h = (vp_h * (vp_h / total_h)).clamp(24.0, vp_h * 0.8);
                            let sb_y = console.y + pad + (scroll / log_max_scroll) * (vp_h - sb_h);
                            c.fill_rounded_rect(
                                RectF::new(console.right() - 6.0, sb_y, 3.0, sb_h),
                                1.5,
                                Color::rgba(1.0, 1.0, 1.0, 0.35),
                            );
                        }
                    }
                }
            }
            c.pop_clip();

            // Paint the search menu last so it floats above whichever page is active.
            // The first pass registers its hit targets early. This pass is the visual
            // layer that keeps the menu above cards and long-form page content.
            let search_text = format!("{}{}", search_query, search_preedit);
            if !search_text.is_empty() {
                let matches = Self::search_matches(&search_text);
                let result_h = if matches.is_empty() { 58.0 } else { 34.0 + matches.len().min(6) as f32 * 30.0 };
                let results = RectF::new(content.right() - 250.0, command_y + 32.0, 250.0, result_h);
                c.fill_rounded_rect(results, 14.0, if theme.dark { Color::rgb_u8(25, 31, 48, 0.99) } else { Color::rgb_u8(255, 255, 255, 0.99) });
                c.stroke_rounded_rect(results.inset(0.5, 0.5), 14.0, if theme.dark { Color::rgba(1.0, 1.0, 1.0, 0.16) } else { Color::rgb_u8(218, 225, 236, 1.0) }, 0.9);
                c.draw_text("跳转到设置页面", RectF::new(results.x + 12.0, results.y + 7.0, results.w - 24.0, 16.0), 10.0, TextWeight::SemiBold, theme.text_muted, TextAlign::Left);
                if matches.is_empty() {
                    c.draw_text("没有匹配的设置", RectF::new(results.x + 12.0, results.y + 25.0, results.w - 24.0, 22.0), 11.0, TextWeight::Normal, theme.text_muted, TextAlign::Left);
                } else {
                    for (row, idx) in matches.into_iter().take(6).enumerate() {
                        let item = RectF::new(results.x + 8.0, results.y + 27.0 + row as f32 * 30.0, results.w - 16.0, 26.0);
                        if row == search_selected.min(5) {
                            c.fill_rounded_rect(item, 8.0, theme.accent.with_alpha(if theme.dark { 0.24 } else { 0.12 }));
                        } else if hover_pos.is_some_and(|(x, y)| item.contains(x, y)) {
                            c.fill_rounded_rect(item, 8.0, theme.accent.with_alpha(0.08));
                        }
                        c.draw_text(tabs[idx], item, 11.0, TextWeight::Medium, theme.text, TextAlign::Left);
                        hits.push((item, SettingHit::Tab(idx)));
                    }
                }
            }
        }));

        if let Some((x, y, h)) = ime_anchor {
            self.win.set_ime_caret(x * content_scale, y * content_scale, h * content_scale);
        } else {
            self.win.clear_ime_caret();
        }
        self.hits = hits;
        self.sliders = sliders;
        self.quick_hit_range = quick_hit_start..quick_hit_end;
        self.quick_scroll_track = quick_scrollbar;
        self.wall_max_scroll = wall_max_scroll;
        self.log_max_scroll = log_max_scroll;
        let clamped_quick = quick_scroll.clamp(0.0, quick_max_scroll);
        if (clamped_quick - quick_scroll).abs() > 0.01 {
            self.quick_scroll = clamped_quick;
            self.dirty = true;
        } else {
            self.dirty = false;
        }
        self.quick_max_scroll = quick_max_scroll;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflow_is_opt_in_and_reads_pr_config() {
        let mut cfg = MacDeskConfig::default();
        let key = "stageWall.experimentalLiveResize";
        SettingsView::apply_toggle(&mut cfg, key, &mut Vec::new());
        assert!(!cfg.stage_wall.experimental_live_resize);
        cfg = serde_json::from_str(r#"{"stageWall":{"experimentalLiveMinimized":true}}"#).unwrap();
        assert!(cfg.stage_wall.experimental_live_previews);
        assert!(cfg.stage_wall.experimental_live_resize_blacklist.is_empty());
        SettingsView::apply_toggle(&mut cfg, key, &mut Vec::new());
        cfg = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(cfg.stage_wall.experimental_live_resize);
    }

    #[test]
    fn live_preview_opt_in_round_trips_without_changing_dock() {
        let mut cfg: MacDeskConfig = serde_json::from_str(r#"{"stageWall":{}}"#).unwrap();
        let dock = cfg.dock.minimized_preview;
        assert!(!cfg.stage_wall.experimental_live_previews);
        for enabled in [true, false] {
            SettingsView::apply_toggle(&mut cfg, "stageWall.experimentalLivePreviews", &mut Vec::new());
            cfg = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
            assert_eq!(cfg.stage_wall.experimental_live_previews, enabled);
            assert_eq!(cfg.dock.minimized_preview, dock);
        }
        for keyword in ["台前", "动态监控", "多窗口实时预览", "实时预览"] {
            assert!(SettingsView::search_matches(keyword).contains(&6), "{keyword}");
        }
    }

    #[test]
    fn dock_live_minimized_preview_is_opt_in_and_round_trips() {
        let mut cfg = MacDeskConfig::default();
        assert!(!cfg.dock.experimental_live_minimized);
        assert!(cfg.dock.minimized_preview, "static last-frame mode is the default");
        assert_eq!(cfg.dock.experimental_live_fps, 10);
        assert_eq!(cfg.dock.minimized_preview_width, 224.0);
        assert_eq!(cfg.dock.minimized_preview_height, 142.0);
        SettingsView::apply_toggle(
            &mut cfg,
            "dock.experimentalLiveMinimized",
            &mut Vec::new(),
        );
        assert!(cfg.dock.experimental_live_minimized);
        // Mutually exclusive: enabling the experimental live mode turns static capture off.
        assert!(!cfg.dock.minimized_preview);
        SettingsView::apply_choice(
            &mut cfg,
            "dock.experimentalLiveFps",
            "15".into(),
            &mut Vec::new(),
        );
        SettingsView::apply_slider(
            &mut cfg,
            "dock.minimizedPreviewWidth",
            260.0,
            &mut Vec::new(),
        );
        SettingsView::apply_slider(
            &mut cfg,
            "dock.minimizedPreviewHeight",
            200.0,
            &mut Vec::new(),
        );
        assert_eq!(cfg.dock.experimental_live_fps, 15);
        assert_eq!(cfg.dock.minimized_preview_width, 260.0);
        assert_eq!(cfg.dock.minimized_preview_height, 200.0);
        let persisted: MacDeskConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(!persisted.dock.minimized_preview);
        assert!(persisted.dock.experimental_live_minimized);
        assert_eq!(persisted.dock.experimental_live_fps, 15);
        assert_eq!(persisted.dock.minimized_preview_width, 260.0);
        assert_eq!(persisted.dock.minimized_preview_height, 200.0);
        let legacy: MacDeskConfig = serde_json::from_str(r#"{"dock":{}}"#).unwrap();
        assert!(!legacy.dock.experimental_live_minimized);
        assert_eq!(legacy.dock.experimental_live_fps, 10);
        assert_eq!(legacy.dock.minimized_preview_width, 224.0);
        assert_eq!(legacy.dock.minimized_preview_height, 142.0);
        // Turning live off automatically returns to the static last-frame mode.
        SettingsView::apply_toggle(
            &mut cfg,
            "dock.experimentalLiveMinimized",
            &mut Vec::new(),
        );
        assert!(!cfg.dock.experimental_live_minimized);
        assert!(cfg.dock.minimized_preview);
        // Toggling static off selects live instead; toggling it back returns to static.
        SettingsView::apply_toggle(&mut cfg, "dock.minimizedPreview", &mut Vec::new());
        assert!(!cfg.dock.minimized_preview);
        assert!(cfg.dock.experimental_live_minimized);
        SettingsView::apply_toggle(&mut cfg, "dock.minimizedPreview", &mut Vec::new());
        assert!(cfg.dock.minimized_preview);
        assert!(!cfg.dock.experimental_live_minimized);
        // Legacy configs with both switches off normalize to the static mode on load.
        let mut legacy = MacDeskConfig::default();
        legacy.dock.minimized_preview = false;
        legacy.dock.experimental_live_minimized = false;
        legacy.dock.normalize_preview_modes();
        assert!(legacy.dock.minimized_preview && !legacy.dock.experimental_live_minimized);
        for keyword in [
            "动态预览",
            "临时还原",
            "实时预览",
            "动态预览帧率",
            "预览窗口大小",
            "卡片宽度",
            "卡片高度",
            "窗口高度",
        ] {
            assert!(SettingsView::search_matches(keyword).contains(&2), "{keyword}");
        }
    }

    #[test]
    fn frame_rate_limits_round_trip_per_display_and_are_searchable() {
        let mut cfg = MacDeskConfig::default();
        let primary = r"\\.\DISPLAY1";
        let secondary = r"\\.\DISPLAY2";
        assert_eq!(cfg.frame_rate_limit_for_display(primary), "display");
        assert_eq!(cfg.frame_rate_cap_for_display(primary), None);

        cfg.set_frame_rate_limit_for_display(primary, "60");
        cfg.set_frame_rate_limit_for_display(secondary, "120");
        let persisted: MacDeskConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(persisted.frame_rate_cap_for_display(primary), Some(60));
        assert_eq!(persisted.frame_rate_cap_for_display(secondary), Some(120));
        assert_eq!(persisted.frame_rate_limit_for_display(r"\\.\DISPLAY3"), "display");

        for (value, expected) in [("30", Some(30)), ("90", Some(90)), ("display", None)] {
            cfg.set_frame_rate_limit_for_display(primary, value);
            let persisted: MacDeskConfig =
                serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
            assert_eq!(persisted.frame_rate_limit_for_display(primary), value);
            assert_eq!(persisted.frame_rate_cap_for_display(primary), expected);
            assert_eq!(persisted.frame_rate_cap_for_display(secondary), Some(120));
        }

        // Unknown/legacy values must not leave the UI on a non-selectable state.
        cfg.set_frame_rate_limit_for_display(primary, "999");
        assert_eq!(cfg.frame_rate_limit_for_display(primary), "display");
        for keyword in ["帧率", "FPS", "刷新率", "跟随屏幕", "多屏", "每屏"] {
            assert!(SettingsView::search_matches(keyword).contains(&0), "{keyword}");
        }
    }

    #[test]
    fn lyrics_privacy_toggles_roundtrip_and_are_searchable() {
        let mut cfg = MacDeskConfig::default();
        assert!(cfg.island.lyrics_whitelist_enabled);
        assert!(cfg.island.lyrics_ask_unknown);
        SettingsView::apply_toggle(&mut cfg, "island.lyricsWhitelist", &mut Vec::new());
        SettingsView::apply_toggle(&mut cfg, "island.lyricsAskUnknown", &mut Vec::new());
        assert!(!cfg.island.lyrics_whitelist_enabled);
        assert!(!cfg.island.lyrics_ask_unknown);
        let persisted: MacDeskConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(!persisted.island.lyrics_whitelist_enabled);
        assert!(!persisted.island.lyrics_ask_unknown);
        for keyword in ["白名单", "未知应用", "隐私"] {
            assert!(SettingsView::search_matches(keyword).contains(&4), "{keyword}");
        }
        assert!(!cfg.subtitle_api.enabled);
        SettingsView::apply_toggle(&mut cfg, "subtitleApi.enabled", &mut Vec::new());
        assert!(cfg.subtitle_api.enabled);
        let persisted: MacDeskConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(persisted.subtitle_api.enabled);
        for keyword in ["字幕接口", "外部字幕", "API"] {
            assert!(SettingsView::search_matches(keyword).contains(&4), "{keyword}");
        }
    }

    #[test]
    fn dock_live_fps_row_is_gated_by_experimental_live_preview() {
        let mut cfg = MacDeskConfig::default();
        assert!(!cfg.dock.experimental_live_minimized);
        // Off by default: the frame-rate row must not be rendered.
        assert!(!SettingsView::dock_live_fps_row_visible(&cfg));
        SettingsView::apply_toggle(
            &mut cfg,
            "dock.experimentalLiveMinimized",
            &mut Vec::new(),
        );
        assert!(SettingsView::dock_live_fps_row_visible(&cfg));
        assert!(!cfg.dock.minimized_preview, "live mode turns static capture off");
        SettingsView::apply_choice(
            &mut cfg,
            "dock.experimentalLiveFps",
            "15".into(),
            &mut Vec::new(),
        );
        // Turning the experimental switch back off hides the row again, but keeps the saved value.
        SettingsView::apply_toggle(
            &mut cfg,
            "dock.experimentalLiveMinimized",
            &mut Vec::new(),
        );
        assert!(!SettingsView::dock_live_fps_row_visible(&cfg));
        assert_eq!(cfg.dock.experimental_live_fps, 15);
        // Turning live off auto-selects the static mode; its frame-rate row stays hidden.
        assert!(cfg.dock.minimized_preview);
        assert!(!SettingsView::dock_live_fps_row_visible(&cfg));
    }

    #[test]
    fn lyrics_whitelist_ask_and_subtitle_api_rows_are_gated_by_auto_lyrics() {
        let mut cfg = MacDeskConfig::default();
        assert!(cfg.island.auto_lyrics);
        assert!(SettingsView::lyrics_advanced_rows_visible(&cfg));
        // Turning automatic lyrics matching off hides the whitelist / ask / subtitle API rows.
        SettingsView::apply_toggle(&mut cfg, "island.autoLyrics", &mut Vec::new());
        assert!(!cfg.island.auto_lyrics);
        assert!(!SettingsView::lyrics_advanced_rows_visible(&cfg));
        // Sub-values keep their own state while hidden and reappear unchanged.
        cfg.subtitle_api.enabled = true;
        cfg.island.lyrics_whitelist_enabled = false;
        cfg.island.lyrics_ask_unknown = false;
        SettingsView::apply_toggle(&mut cfg, "island.autoLyrics", &mut Vec::new());
        assert!(cfg.island.auto_lyrics);
        assert!(SettingsView::lyrics_advanced_rows_visible(&cfg));
        assert!(cfg.subtitle_api.enabled);
        assert!(!cfg.island.lyrics_whitelist_enabled);
        assert!(!cfg.island.lyrics_ask_unknown);
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn settings_rows_follow_parent_toggles_in_rendered_ui() -> anyhow::Result<()> {
        fn has_hit(view: &SettingsView, pred: impl Fn(&SettingHit) -> bool) -> bool {
            view.hits.iter().any(|(_, hit)| pred(hit))
        }
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let snap = AppSnapshot::default();
        let mut view = SettingsView::new()?;
        view.win.set_bounds(0, 0, 900, 1400);

        // Dock tab (2): the frame-rate row exists only while experimental live preview is on.
        view.open_tab(2);
        let mut cfg = MacDeskConfig::default();
        assert!(!cfg.dock.experimental_live_minimized);
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Toggle("dock.experimentalLiveMinimized"))));
        assert!(!has_hit(&view, |h| matches!(h, SettingHit::Choice("dock.experimentalLiveFps", _))));
        SettingsView::apply_toggle(&mut cfg, "dock.experimentalLiveMinimized", &mut Vec::new());
        assert!(cfg.dock.experimental_live_minimized && !cfg.dock.minimized_preview);
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Choice("dock.experimentalLiveFps", _))));
        // Selecting static again turns live off and hides the frame-rate row.
        SettingsView::apply_toggle(&mut cfg, "dock.minimizedPreview", &mut Vec::new());
        assert!(cfg.dock.minimized_preview && !cfg.dock.experimental_live_minimized);
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        assert!(!has_hit(&view, |h| matches!(h, SettingHit::Choice("dock.experimentalLiveFps", _))));

        // Island tab (4): whitelist / ask / lists / subtitle API + copy row exist only while
        // auto lyrics matching is on.
        view.open_tab(4);
        let mut cfg = MacDeskConfig::default();
        cfg.island.lyrics_whitelist = vec!["chrome.exe".into()];
        cfg.island.lyrics_blocked = vec!["notepad.exe".into()];
        cfg.subtitle_api.enabled = true;
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        for name in ["island.lyricsWhitelist", "island.lyricsAskUnknown", "subtitleApi.enabled"] {
            assert!(has_hit(&view, |h| matches!(h, SettingHit::Toggle(k) if *k == name)), "{name} should be visible when autoLyrics is on");
        }
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Action(AppAction::CopySubtitleApiInfo))));
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Action(AppAction::LyricsForgetApp(app)) if app == "chrome.exe")));
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Action(AppAction::LyricsForgetApp(app)) if app == "notepad.exe")));

        cfg.island.auto_lyrics = false;
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        for name in ["island.lyricsWhitelist", "island.lyricsAskUnknown", "subtitleApi.enabled"] {
            assert!(!has_hit(&view, |h| matches!(h, SettingHit::Toggle(k) if *k == name)), "{name} should be hidden when autoLyrics is off");
        }
        assert!(!has_hit(&view, |h| matches!(h, SettingHit::Action(AppAction::CopySubtitleApiInfo))));
        assert!(!has_hit(&view, |h| matches!(h, SettingHit::Action(AppAction::LyricsForgetApp(_)))));
        // The parent toggle itself and unrelated island rows remain visible.
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Toggle("island.autoLyrics"))));
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Toggle("island.enabled"))));
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Toggle("island.takeoverOsd"))));

        cfg.island.auto_lyrics = true;
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        for name in ["island.lyricsWhitelist", "island.lyricsAskUnknown", "subtitleApi.enabled"] {
            assert!(has_hit(&view, |h| matches!(h, SettingHit::Toggle(k) if *k == name)), "{name} should reappear when autoLyrics is on");
        }
        assert!(has_hit(&view, |h| matches!(h, SettingHit::Action(AppAction::CopySubtitleApiInfo))));

        // Hide the test window.
        view.open = false;
        view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn reflow_controls() -> anyhow::Result<()> {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP};
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        let mut snap = AppSnapshot::default();
        let mut view = SettingsView::new()?;
        let mut actions = Vec::new();
        view.open_tab(6);
        view.win.set_bounds(0, 0, 860, 640);
        for n in 0..12 {
            let mut win = macdesk_core::state::WindowInfo::default();
            win.exe_path = format!(r"C:\Apps\app{n:02}.exe");
            snap.windows.push(win);
        }
        for key in ["stageWall.experimentalLivePreviews", "stageWall.experimentalLiveResize",
            "exclude", "clear", "stageWall.experimentalLiveResize", "stageWall.experimentalLivePreviews"] {
            view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
            let find = |view: &SettingsView| view.hits.iter().find_map(|(r,h)| match h {
                SettingHit::Toggle(k) if *k == key => Some(*r),
                SettingHit::ToggleResizeBlacklist(path) if key == "exclude" && path.ends_with("app11.exe") => Some(*r),
                SettingHit::ClearResizeBlacklist if key == "clear" => Some(*r),
                _ => None,
            }).expect("reflow control");
            let rect = find(&view);
            view.quick_scroll = (view.quick_scroll + rect.cy() - view.quick_viewport().cy()).clamp(0.0, view.quick_max_scroll);
            view.dirty = true;
            view.render(&gpu, &cfg, &snap, &Theme::LIGHT, 60.0);
            let rect = find(&view);
            assert!(view.quick_viewport().contains(rect.cx(), rect.cy()));
            let px = |x: f32| (x * view.win.dpi_scale).round() as isize;
            let point = LPARAM(px(rect.cx()) | (px(rect.cy()) << 16));
            unsafe {
                let hwnd = HWND(view.win.hwnd_isize() as *mut _);
                SendMessageW(hwnd,WM_LBUTTONDOWN,Some(WPARAM(1)),Some(point));
                SendMessageW(hwnd,WM_LBUTTONUP,None,Some(point));
            }
            view.handle_events(&mut cfg,&mut actions);
            if key == "exclude" {
                assert_eq!(cfg.stage_wall.experimental_live_resize_blacklist, ["app11.exe"]);
            } else if key == "clear" {
                assert!(cfg.stage_wall.experimental_live_resize_blacklist.is_empty());
            }
        }
        assert!(!cfg.stage_wall.experimental_live_resize && !cfg.stage_wall.experimental_live_previews);
        Ok(())
    }

    #[test]
    #[ignore = "opens settings on a private desktop"]
    fn isolated_appearance_editor() -> anyhow::Result<()> {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP};
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        let snap = AppSnapshot::default();
        let mut view = SettingsView::new()?;
        let original = cfg.island.appearance;
        let mut actions = Vec::new();
        view.open_tab(0);
        view.search_focused = true;
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{WM_CHAR, WM_KEYDOWN};
            let hwnd = view.win.hwnd();
            for ch in "自动匹配歌词".chars() {
                SendMessageW(hwnd,WM_CHAR,Some(WPARAM(ch as usize)),None);
            }
            SendMessageW(hwnd,WM_KEYDOWN,Some(WPARAM(13)),None);
        }
        view.handle_events(&mut cfg,&mut actions);
        assert_eq!(view.active_tab,4);
        assert!(!view.search_focused && view.search_query.is_empty());
        view.win.set_bounds(0,0,860,640);
        for (key, val) in [
            ("preview.width","320"),("preview.cancel",""),("preview.width","252"),
            ("preview.speed","125"),("preview.radius","34"),("preview.reduce","yes"),
            ("preview.apply",""),("preview.defaults",""),("preview.cancel","")
        ] {
            view.render(&gpu,&cfg,&snap,&Theme::LIGHT,60.0);
            view.quick_scroll = view.quick_max_scroll;
            view.dirty = true;
            view.render(&gpu,&cfg,&snap,&Theme::LIGHT,60.0);
            let rect = view.hits.iter().find_map(|(r,h)| match h {
                SettingHit::Choice(k,v) if *k == key && v == val => Some(*r),
                _ => None,
            }).expect("preview control");
            assert!(view.quick_viewport().contains(rect.cx(),rect.cy()));
            let px = |x: f32| (x * view.win.dpi_scale).round() as isize;
            let point = LPARAM(px(rect.cx()) | (px(rect.cy()) << 16));
            unsafe {
                let hwnd = HWND(view.win.hwnd_isize() as *mut _);
                SendMessageW(hwnd,WM_LBUTTONDOWN,Some(WPARAM(1)),Some(point));
                SendMessageW(hwnd,WM_LBUTTONUP,None,Some(point));
            }
            view.handle_events(&mut cfg,&mut actions);
            if key == "preview.cancel" { assert!(view.island_preview.is_none()); }
            if key == "preview.defaults" { assert_eq!(view.island_preview,Some(original)); }
            if key == "preview.width" {
                assert_eq!(view.island_preview.unwrap().width.to_string(),val);
                assert_eq!(cfg.island.appearance, original);
            }
        }
        assert_eq!(actions.iter().filter(|a| matches!(a,AppAction::SaveConfig)).count(),1);
        let persisted: MacDeskConfig = serde_json::from_str(&serde_json::to_string(&cfg)?)?;
        let style = persisted.island.appearance;
        assert_eq!((style.width,style.radius,style.speed,style.reduced_motion),(252,34,125,true));
        for _ in 0..50 {
            view.close();
            assert!(!view.win.visible);
            view.open_tab(4);
            view.render(&gpu,&cfg,&snap,&Theme::DARK,60.0);
            assert!(view.win.visible && !view.hits.is_empty());
        }
        view.close();
        Ok(())
    }

    #[test]
    fn settings_search_matches_names_and_subtitles_case_insensitively() {
        for keyword in ["灵动岛", "动态效果", "自动匹配歌词", "白名单", "Dynamic Island", "OSD"] {
            assert!(SettingsView::search_matches(keyword).contains(&4));
        }
        assert_eq!(SettingsView::search_matches("AI"), vec![6, 11]);
        assert_eq!(SettingsView::search_matches("诊断"), vec![9]);
        assert_eq!(SettingsView::search_matches("连锁启动"), vec![6]);
        assert_eq!(SettingsView::search_matches("自定义规则"), vec![6]);
        assert_eq!(SettingsView::search_matches("联动"), vec![6]);
        assert!(SettingsView::search_matches("没有这个页面").is_empty());
    }

    #[test]
    fn quick_scroll_limit_is_measured_from_unscrolled_content() {
        let top = 8.0 + 18.0 + 92.0;
        let workspace_bottom = 8.0 + 688.0 - 18.0;
        let unscrolled_bottom = 1342.0;
        let limit = SettingsView::quick_scroll_limit(unscrolled_bottom, workspace_bottom);
        assert!(limit > 600.0);
        // Even after applying the offset to row_y, adding it back yields the same range.
        for scroll in [0.0, 56.0, 240.0, limit] {
            let row_y_at_scroll = top - scroll + (unscrolled_bottom - top - 56.0);
            let painted_bottom = row_y_at_scroll + scroll + 56.0;
            assert!((painted_bottom - unscrolled_bottom).abs() < 0.01);
            assert!((SettingsView::quick_scroll_limit(painted_bottom, workspace_bottom) - limit).abs() < 0.01);
        }
        assert_eq!(SettingsView::quick_scroll_limit(500.0, workspace_bottom), 0.0);
    }

    #[test]
    fn quick_scrollbar_drag_reaches_top_and_bottom() {
        let track = (126.0_f32, 536.0_f32, 120.0_f32);
        let max_scroll = 640.0_f32;
        let grab = 42.0_f32;
        let travel = track.1 - track.2;
        let top_thumb = track.0 + grab;
        let bottom_thumb = track.0 + travel + grab;
        assert_eq!(SettingsView::quick_scroll_from_drag(track, grab, top_thumb, max_scroll), 0.0);
        assert!((SettingsView::quick_scroll_from_drag(track, grab, bottom_thumb, max_scroll) - max_scroll).abs() < 0.01);
        // Dragging past either end clamps instead of overshooting or springing back.
        assert_eq!(SettingsView::quick_scroll_from_drag(track, grab, 0.0, max_scroll), 0.0);
        assert_eq!(SettingsView::quick_scroll_from_drag(track, grab, 2000.0, max_scroll), max_scroll);
    }

}
