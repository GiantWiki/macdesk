use crate::actions::AppAction;
use chrono::Local;
use macdesk_core::config::MacDeskConfig;
use macdesk_core::dock_metrics::ScreenRect;
use macdesk_core::stage_model::{classify_stage_window, extract_unread_badge, StageCategory};
use macdesk_core::state::{AppSnapshot, WindowInfo};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_win32::dwm_thumb::{DwmThumbManager, ThumbSlot};
use macdesk_win32::windows::{
    RealWindowSnapshot, clear_stage_confined_slots, focus_window, is_live_app_window,
    mount_real_window_in_stage, remove_stage_confined_slot, restore_real_window_snapshot,
    scan_tray_hidden_stage_windows, set_stage_confined_slots, snapshot_real_window,
    sync_stage_below_real_windows, tray_chat_group_for_exe_path,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CockpitLayoutMode {
    Spatial, // 空间：多窗全景卡片墙（单击卡片立刻挂载真窗互动）
    Focus,   // 聚焦：左 68% 主真窗实时操作 + 右 32% 实时预览队列
    Strip,   // 连排：2~3 栏等宽全高真实窗口并排同时实时互动
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageThemeMode {
    Dusk, // 经典深空星空暗夜（默认）
    Dawn, // 温润晨光浅色
}

#[derive(Clone)]
enum CockpitHit {
    CloseCockpit,
    UnmountAllRealWindows,
    ToggleAllRealMode,
    SetLayout(CockpitLayoutMode),
    ToggleAgentFilter,
    ToggleTheme,
    AutoArrangeInCockpit, // Pure in-cockpit sort — NEVER alters desktop layout!
    SearchFocus,
    SearchClear,
    PrevPage,
    NextPage,
    FocusRailUp,
    FocusRailDown,
    OpenLatestDownload(String),
    OpenAiDetail,
    RefreshAll,
    CardClose(isize),
    CardMinimize(isize),
    CardFocusHero(isize),
    CardTogglePin(isize),
    CardToggleCrop(isize),
    CardToggleReal(isize),
    CardSelectViewport(isize),
}

struct StagePalette {
    bg_top: Color,
    bg_bot: Color,
    star_col: Color,
    card_bg: Color,
    card_hdr: Color,
    vp_bg: Color,
    pill_bg: Color,
    pill_rim: Color,
    text: Color,
    muted: Color,
    gold: Color,
    gold_soft: Color,
    ice: Color,
    ice_soft: Color,
    green: Color,
    red: Color,
    yellow: Color,
    mint: Color,
    on_gold: Color,
    divider: Color,
    shadow: Color,
    is_dark: bool,
}

impl StagePalette {
    fn for_mode(mode: StageThemeMode) -> Self {
        match mode {
            StageThemeMode::Dusk => Self {
                bg_top: Color::rgb_u8(9, 12, 24, 0.98),
                bg_bot: Color::rgb_u8(15, 19, 36, 0.99),
                star_col: Color::rgba(0.92, 0.95, 1.0, 0.55),
                card_bg: Color::rgb_u8(18, 21, 32, 0.96),
                card_hdr: Color::rgb_u8(25, 29, 43, 0.98),
                vp_bg: Color::rgb_u8(11, 13, 21, 0.98),
                pill_bg: Color::rgb_u8(24, 28, 42, 0.88),
                pill_rim: Color::rgba(1.0, 1.0, 1.0, 0.12),
                text: Color::rgba(0.96, 0.97, 1.0, 0.96),
                muted: Color::rgba(0.68, 0.74, 0.85, 0.84),
                gold: Color::rgb_u8(236, 178, 72, 1.0),
                gold_soft: Color::rgb_u8(236, 178, 72, 0.20),
                ice: Color::rgb_u8(66, 178, 255, 1.0),
                ice_soft: Color::rgb_u8(66, 178, 255, 0.18),
                green: Color::rgb_u8(52, 211, 153, 1.0),
                red: Color::rgb_u8(255, 95, 87, 1.0),
                yellow: Color::rgb_u8(255, 189, 46, 1.0),
                mint: Color::rgb_u8(40, 200, 64, 1.0),
                on_gold: Color::rgb_u8(22, 16, 8, 1.0),
                divider: Color::rgba(1.0, 1.0, 1.0, 0.09),
                shadow: Color::rgba(0.0, 0.0, 0.0, 0.46),
                is_dark: true,
            },
            StageThemeMode::Dawn => Self {
                bg_top: Color::rgb_u8(243, 240, 234, 0.98),
                bg_bot: Color::rgb_u8(234, 229, 220, 0.99),
                star_col: Color::rgba(0.84, 0.70, 0.44, 0.22),
                card_bg: Color::rgb_u8(255, 255, 255, 0.97),
                card_hdr: Color::rgb_u8(249, 247, 243, 0.99),
                vp_bg: Color::rgb_u8(243, 241, 237, 0.98),
                pill_bg: Color::rgb_u8(255, 255, 255, 0.90),
                pill_rim: Color::rgba(0.12, 0.14, 0.20, 0.12),
                text: Color::rgb_u8(24, 26, 36, 0.96),
                muted: Color::rgb_u8(94, 100, 116, 0.86),
                gold: Color::rgb_u8(216, 148, 34, 1.0),
                gold_soft: Color::rgb_u8(232, 168, 56, 0.18),
                ice: Color::rgb_u8(18, 128, 232, 1.0),
                ice_soft: Color::rgb_u8(28, 138, 242, 0.14),
                green: Color::rgb_u8(20, 158, 104, 1.0),
                red: Color::rgb_u8(238, 76, 68, 1.0),
                yellow: Color::rgb_u8(236, 168, 26, 1.0),
                mint: Color::rgb_u8(34, 178, 56, 1.0),
                on_gold: Color::rgb_u8(255, 255, 255, 1.0),
                divider: Color::rgba(0.12, 0.14, 0.20, 0.09),
                shadow: Color::rgba(0.08, 0.10, 0.16, 0.12),
                is_dark: false,
            },
        }
    }
}

fn category_sort_rank(cat: StageCategory) -> u8 {
    match cat {
        StageCategory::Ai => 0,
        StageCategory::Dev => 1,
        StageCategory::Chat => 2,
        StageCategory::Browser => 3,
        StageCategory::Proxy => 4,
        StageCategory::App => 5,
    }
}

/// Focus-mode geometry: left 70% pinned big Hero real window + right 30% scrollable column of ALL remaining windows.
#[derive(Debug, Clone)]
pub struct FocusLayout {
    pub hero_rect: RectF,
    pub rail_header_rect: Option<RectF>,
    pub side_rects: Vec<RectF>,
    pub rail_offset: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    pub max_visible_side: usize,
    pub rail_total: usize,
}

/// Computes Focus mode geometry: left 70% big Hero + right 30% vertical column of remaining windows.
pub fn compute_focus_layout(area: RectF, remaining_count: usize, rail_offset: usize) -> FocusLayout {
    if remaining_count == 0 {
        return FocusLayout {
            hero_rect: area,
            rail_header_rect: None,
            side_rects: Vec::new(),
            rail_offset: 0,
            max_visible_side: 0,
            rail_total: 0,
        };
    }
    let gap = 14.0f32;
    let hero_w = ((area.w - gap) * 0.70).floor();
    let side_w = (area.w - gap - hero_w).max(240.0);
    let hero_rect = RectF::new(area.x, area.y, hero_w, area.h);
    let side_x = area.x + hero_w + gap;
    let header_h = 24.0f32;
    let rail_header_rect = Some(RectF::new(side_x, area.y, side_w, header_h));

    let rail_y = area.y + header_h + 6.0;
    let rail_h = (area.h - header_h - 6.0).max(112.0);
    let rail_gap = 10.0f32;
    let min_card_h = 112.0f32;
    let max_visible_side = (((rail_h + rail_gap) / (min_card_h + rail_gap)).floor() as usize).clamp(3, 7);
    let shown = remaining_count.min(max_visible_side);
    let clamped_offset = rail_offset.min(remaining_count.saturating_sub(shown));

    let raw_h = ((rail_h - rail_gap * (shown.saturating_sub(1) as f32)) / shown.max(1) as f32).floor();
    let card_h = if remaining_count <= 2 {
        raw_h.min(260.0)
    } else {
        raw_h
    }
    .max(88.0);

    let side_rects = (0..shown)
        .map(|i| RectF::new(side_x, rail_y + i as f32 * (card_h + rail_gap), side_w, card_h))
        .collect();

    FocusLayout {
        hero_rect,
        rail_header_rect,
        side_rects,
        rail_offset: clamped_offset,
        max_visible_side,
        rail_total: remaining_count,
    }
}

/// Computes card rectangles purely inside the cockpit workspace `area` for Spatial, Focus, or Strip.
pub fn compute_cockpit_card_rects(
    mode: CockpitLayoutMode,
    area: RectF,
    count: usize,
) -> Vec<RectF> {
    if count == 0 {
        return Vec::new();
    }
    let gap = 14.0f32;
    match mode {
        CockpitLayoutMode::Spatial => {
            let cols = if count <= 2 {
                count
            } else if count <= 4 {
                2
            } else if count >= 7 && area.w >= 1660.0 {
                4
            } else {
                3
            };
            let rows = count.div_ceil(cols);
            let cw = ((area.w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
            let ch = ((area.h - gap * (rows as f32 - 1.0)) / rows as f32).floor();
            (0..count)
                .map(|i| {
                    let r = i / cols;
                    let col = i % cols;
                    RectF::new(
                        area.x + col as f32 * (cw + gap),
                        area.y + r as f32 * (ch + gap),
                        cw,
                        ch,
                    )
                })
                .collect()
        }
        CockpitLayoutMode::Focus => {
            let fl = compute_focus_layout(area, count.saturating_sub(1), 0);
            let mut rects = Vec::with_capacity(1 + fl.side_rects.len());
            rects.push(fl.hero_rect);
            rects.extend(fl.side_rects);
            rects
        }
        CockpitLayoutMode::Strip => {
            let n = count.min(3);
            let col_w = ((area.w - gap * (n as f32 - 1.0)) / n as f32).floor();
            (0..n)
                .map(|i| RectF::new(area.x + i as f32 * (col_w + gap), area.y, col_w, area.h))
                .collect()
        }
    }
}

/// Computes the comfortable visible rect when mounting a SINGLE real window over a small Spatial
/// card (`单击放大操作`), gently expanding cramped tiles while keeping the window strictly inside `area`.
pub fn compute_expanded_real_viewport(vp: RectF, area: RectF, allow_expand: bool) -> RectF {
    if !allow_expand || (vp.w >= 540.0 && vp.h >= 360.0) {
        return vp;
    }
    let tw = vp.w.max(580.0).min(area.w);
    let th = vp.h.max(400.0).min(area.h);
    let x = (vp.cx() - tw * 0.5).clamp(area.x, (area.right() - tw).max(area.x));
    let y = vp.y.min((area.bottom() - th).max(area.y)).max(area.y);
    RectF::new(x, y, tw, th)
}

/// Freezes visible window order for the active cockpit session so clicking between live real
/// windows (which reorders Win32 `EnumWindows` Z-order!) NEVER swaps columns or triggers flicker!
/// Existing windows keep their exact slot; closed windows are pruned; newly opened windows append.
pub fn sync_frozen_window_order(session_order: &mut Vec<isize>, live_hwnds: &[isize]) {
    let live_set: HashSet<isize> = live_hwnds.iter().copied().collect();
    session_order.retain(|h| live_set.contains(h));
    let mut existing: HashSet<isize> = session_order.iter().copied().collect();
    for &h in live_hwnds {
        if existing.insert(h) {
            session_order.push(h);
        }
    }
}

/// Full-Screen Cosmic Starry Multi-Window Live-Interactive Cockpit ("台前驾驶舱"):
/// - **Zero Clutter, Full Real-Window Viewport**: Pure starry cosmic HUD + `空间 / 聚焦 / 连排`
///   with live interactive real windows (`真窗` & `全真窗`) filling each card edge-to-edge.
/// - **Zero Multi-Window Z-Order Flicker**: Chains all mounted real windows above `stage_hwnd`
///   deterministically and only syncs Z-order on mount/layout/HUD interaction (never on 1Hz ticks!).
/// - **100% Non-Destructive Desktop Guarantee**: Snapshots every mounted window's exact
///   `WINDOWPLACEMENT` and restores every window atomically on unmount, mode switch, close, or `Drop`.
pub struct StageWallView {
    // Declare `dwm_thumbs` BEFORE `win` so Rust drops thumbnails BEFORE destroying the destination HWND!
    dwm_thumbs: DwmThumbManager,
    pub win: ComposedWindow,
    pub open: bool,
    needs_front: bool,
    needs_z_sync: bool,
    screen_w: i32,
    screen_h: i32,
    pub layout_mode: CockpitLayoutMode,
    pub theme_mode: StageThemeMode,
    agent_only: bool,
    all_real_spatial: bool,
    manual_real_hwnds: Vec<isize>,
    native_paths: HashMap<isize, String>,
    /// Pre-cockpit desktop `WINDOWPLACEMENT` snapshots — NEVER overwritten during a session!
    original_snapshots: HashMap<isize, RealWindowSnapshot>,
    /// Currently mounted real windows & their exact physical target rects
    mounted_rects: HashMap<isize, ScreenRect>,
    /// Deterministic visible card order of currently mounted real windows (eliminates Z-order churn!)
    mounted_order: Vec<isize>,
    /// Elevated/UIPI windows that refused `SetWindowPos` -> automatically fall back to live DWM preview
    uipi_fallback_hwnds: HashSet<isize>,
    /// Strip-mode cards the user explicitly toggled off (`真窗中 ×` / minimize)
    strip_suppressed_hwnds: HashSet<isize>,
    /// Running background tray-hidden IM / chat windows (WeChat / Weixin / QQ / TIM / DingTalk / Feishu)
    tray_hidden_windows: Vec<WindowInfo>,
    /// Both hidden HWNDs and tray-only placeholders need client-owned activation.
    tray_wake_paths: HashMap<isize, String>,
    pending_wake_group: Option<&'static str>,
    last_tray_scan_sig: u64,
    last_tray_scan_at: Option<Instant>,
    requested_icons: HashSet<String>,
    pending_activate_hwnd: Option<isize>,
    search_query: String,
    search_focused: bool,
    ime_preedit: String,
    selected_hwnd: isize,
    focused_hero_hwnd: isize,
    focus_rail_offset: usize,
    pinned_order: Vec<isize>,
    /// Session-frozen window order so clicking real windows never re-sorts or swaps columns!
    session_order: Vec<isize>,
    cropped_hwnds: HashSet<isize>,
    hits: Vec<(RectF, CockpitHit)>,
    card_viewports: Vec<(RectF, isize)>,
    card_headers: Vec<(RectF, isize)>,
    hover_pos: Option<(f32, f32)>,
    last_hover_sig: Option<(u8, usize)>,
    last_hover_paint_at: Instant,
    hover_repaint_due: Option<Instant>,
    scroll_offset: usize,
    pub dirty: bool,
}

impl Drop for StageWallView {
    fn drop(&mut self) {
        self.restore_all_real_windows();
    }
}

impl StageWallView {
    pub fn new(screen_w: i32, screen_h: i32) -> anyhow::Result<Self> {
        let mut win = ComposedWindow::new(
            "MacDesk Stage Wall Cockpit",
            WindowSpec {
                x: 0,
                y: 0,
                width: screen_w,
                height: screen_h,
                topmost: true,
                no_activate: false,
                accept_drops: false,
                desktop_layer: false,
            },
        )?;
        // Single-buffered DCompSurface cuts Stage Wall RAM/VRAM in half (no double 4K/1080p backbuffers!)
        win.set_single_buffered(true);
        Ok(Self {
            dwm_thumbs: DwmThumbManager::default(),
            win,
            open: false,
            needs_front: false,
            needs_z_sync: false,
            screen_w,
            screen_h,
            layout_mode: CockpitLayoutMode::Spatial,
            theme_mode: StageThemeMode::Dusk,
            agent_only: false,
            all_real_spatial: false,
            manual_real_hwnds: Vec::new(),
            native_paths: HashMap::new(),
            original_snapshots: HashMap::new(),
            mounted_rects: HashMap::new(),
            mounted_order: Vec::new(),
            uipi_fallback_hwnds: HashSet::new(),
            strip_suppressed_hwnds: HashSet::new(),
            tray_hidden_windows: Vec::new(),
            tray_wake_paths: HashMap::new(),
            pending_wake_group: None,
            last_tray_scan_sig: 0,
            last_tray_scan_at: None,
            requested_icons: HashSet::new(),
            pending_activate_hwnd: None,
            search_query: String::new(),
            search_focused: false,
            ime_preedit: String::new(),
            selected_hwnd: 0,
            focused_hero_hwnd: 0,
            focus_rail_offset: 0,
            pinned_order: Vec::new(),
            session_order: Vec::new(),
            cropped_hwnds: HashSet::new(),
            hits: Vec::new(),
            card_viewports: Vec::new(),
            card_headers: Vec::new(),
            hover_pos: None,
            last_hover_sig: None,
            last_hover_paint_at: Instant::now() - Duration::from_secs(1),
            hover_repaint_due: None,
            scroll_offset: 0,
            dirty: false,
        })
    }

    pub fn drop_gpu_resources(&mut self) {
        self.win.drop_gpu_resources();
        if self.open {
            self.dirty = true;
        }
    }

    pub fn toggle(&mut self, cfg: &MacDeskConfig) {
        if self.open {
            self.close();
        } else {
            self.layout_mode = match cfg.stage_wall.default_mode.as_str() {
                "focus" => CockpitLayoutMode::Focus,
                "strip" => CockpitLayoutMode::Strip,
                _ => CockpitLayoutMode::Spatial,
            };
            self.open = true;
            self.needs_front = true;
            self.needs_z_sync = true;
            self.scroll_offset = 0;
            self.focus_rail_offset = 0;
            self.search_focused = false;
            self.ime_preedit.clear();
            self.search_query.clear();
            self.manual_real_hwnds.clear();
            self.uipi_fallback_hwnds.clear();
            self.strip_suppressed_hwnds.clear();
            self.tray_hidden_windows.clear();
            self.tray_wake_paths.clear();
            self.pending_wake_group = None;
            self.last_tray_scan_sig = 0;
            self.last_tray_scan_at = None;
            self.session_order.clear();
            self.pending_activate_hwnd = None;
            self.hover_pos = None;
            self.last_hover_sig = None;
            self.hover_repaint_due = None;
            self.win.set_no_raise_on_click(false);
            self.dirty = true;
        }
    }

    pub fn tick(&mut self) {
        if self.open {
            if let Some(due) = self.hover_repaint_due {
                if Instant::now() >= due {
                    self.hover_repaint_due = None;
                    self.dirty = true;
                }
            }
        }
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        if !self.open {
            return None;
        }
        let due = self.hover_repaint_due?;
        let rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
        Some(rem.clamp(12, 80))
    }

    pub fn wants_icon(&self, path: &str) -> bool {
        self.requested_icons
            .iter()
            .any(|p| p.eq_ignore_ascii_case(path))
            || self
                .tray_hidden_windows
                .iter()
                .any(|w| w.exe_path.eq_ignore_ascii_case(path))
            || self
                .tray_wake_paths
                .values()
                .any(|p| p.eq_ignore_ascii_case(path))
    }

    fn compute_tray_scan_sig(snap: &AppSnapshot) -> u64 {
        let mut sig = (snap.windows.len() as u64).wrapping_mul(1_000_003)
            ^ (snap.tray_items.len() as u64).wrapping_mul(97);
        for w in &snap.windows {
            sig ^= (w.hwnd as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        sig.max(1)
    }

    /// Refreshes background tray-hidden IM / chat windows (WeChat / Weixin / QQ / TIM / DingTalk / Feishu)
    /// and fulfills any pending tray-wake handoff when the newly woken real window appears!
    fn refresh_tray_chat_windows(&mut self, snap: &AppSnapshot, force: bool) {
        if let Some(wake_grp) = self.pending_wake_group {
            if let Some(woken) = snap.windows.iter().find(|w| {
                tray_chat_group_for_exe_path(&w.exe_path) == Some(wake_grp)
                    && is_live_app_window(w.hwnd, w.pid)
            }) {
                let h = woken.hwnd;
                self.pending_wake_group = None;
                self.selected_hwnd = h;
                if self.layout_mode == CockpitLayoutMode::Focus {
                    self.focused_hero_hwnd = h;
                } else if self.layout_mode == CockpitLayoutMode::Spatial && !self.all_real_spatial {
                    self.manual_real_hwnds.clear();
                    self.manual_real_hwnds.push(h);
                }
                self.pending_activate_hwnd = Some(h);
                self.needs_z_sync = true;
            }
        }

        let sig = Self::compute_tray_scan_sig(snap);
        if !force
            && (self.last_tray_scan_sig == sig
                || self
                    .last_tray_scan_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(4)))
        {
            return;
        }
        self.last_tray_scan_sig = sig;
        self.last_tray_scan_at = Some(Instant::now());

        // Keep any currently mounted tray-hidden window visible (it's already in snap.windows once shown)
        self.tray_hidden_windows = scan_tray_hidden_stage_windows(&snap.windows);
    }

    /// Merges visible desktop windows + tray-hidden chat windows + tray-wake fallback entries
    /// (zero duplicates per app group) so WeChat / QQ / DingTalk / Feishu ALWAYS appear in Stage Wall!
    fn combined_windows(&mut self, snap: &AppSnapshot) -> Vec<WindowInfo> {
        let mut out: Vec<WindowInfo> = Vec::with_capacity(snap.windows.len() + 4);
        let mut seen_hwnds: HashSet<isize> = HashSet::with_capacity(snap.windows.len() + 4);
        let mut present_groups: HashSet<&'static str> = HashSet::new();
        self.tray_wake_paths.clear();

        for w in &snap.windows {
            if seen_hwnds.insert(w.hwnd) {
                if let Some(g) = tray_chat_group_for_exe_path(&w.exe_path) {
                    present_groups.insert(g);
                    if !is_live_app_window(w.hwnd, w.pid) {
                        self.tray_wake_paths.insert(w.hwnd, w.exe_path.clone());
                    }
                }
                out.push(w.clone());
            }
        }

        for w in &self.tray_hidden_windows {
            let grp = tray_chat_group_for_exe_path(&w.exe_path);
            if grp.is_some_and(|g| present_groups.contains(g)) {
                continue;
            }
            if seen_hwnds.insert(w.hwnd) {
                if let Some(g) = grp {
                    present_groups.insert(g);
                    self.tray_wake_paths.insert(w.hwnd, w.exe_path.clone());
                }
                out.push(w.clone());
            }
        }

        // Fallback via live system tray items if an IM app (e.g. QQ NT / Weixin 4.0) destroyed its HWND on close-to-tray
        let mut synth_idx = 1isize;
        for item in &snap.tray_items {
            if item.is_system || item.exe_path.is_empty() {
                continue;
            }
            let Some(grp) = tray_chat_group_for_exe_path(&item.exe_path) else {
                continue;
            };
            if !present_groups.insert(grp) {
                continue;
            }
            let sh = -synth_idx;
            synth_idx += 1;
            self.tray_wake_paths.insert(sh, item.exe_path.clone());
            let app_name = match grp {
                "wechat" => "微信".into(),
                "qq" => "QQ".into(),
                "tim" => "TIM".into(),
                "dingtalk" => "钉钉".into(),
                "feishu" => "飞书".into(),
                "wxwork" => "企业微信".into(),
                "telegram" => "Telegram".into(),
                "discord" => "Discord".into(),
                "slack" => "Slack".into(),
                _ => item.title.clone(),
            };
            out.push(WindowInfo {
                hwnd: sh,
                pid: item.pid,
                title: "后台托盘运行中".into(),
                exe_path: item.exe_path.clone(),
                app_name,
                minimized: true,
                maximized: false,
                rect: None,
                is_active: false,
            });
        }

        out
    }

    fn trigger_tray_wake(&mut self, hwnd: isize, actions: &mut Vec<AppAction>) -> bool {
        if let Some(exe_path) = self.tray_wake_paths.get(&hwnd).cloned() {
            self.pending_wake_group = tray_chat_group_for_exe_path(&exe_path);
            actions.push(AppAction::LaunchPath(exe_path));
            self.dirty = true;
            return true;
        }
        false
    }

    fn sync_session_order(&mut self, windows: &[WindowInfo]) {
        let live_hwnds: Vec<isize> = windows.iter().map(|w| w.hwnd).collect();
        sync_frozen_window_order(&mut self.session_order, &live_hwnds);
    }

    fn sync_click_raise_guard(&self) {
        self.win
            .set_no_raise_on_click(!self.mounted_order.is_empty() && !self.search_focused);
    }

    fn restore_all_real_windows(&mut self) {
        // Clear confinement FIRST so restoring originally-maximized desktop windows is never clamped!
        clear_stage_confined_slots();
        self.mounted_rects.clear();
        self.mounted_order.clear();
        self.manual_real_hwnds.clear();
        self.pending_activate_hwnd = None;
        self.win.set_no_raise_on_click(false);
        for (_, snap) in self.original_snapshots.drain() {
            restore_real_window_snapshot(snap);
        }
    }

    fn restore_single_real_window(&mut self, hwnd: isize) {
        remove_stage_confined_slot(hwnd);
        self.mounted_rects.remove(&hwnd);
        self.mounted_order.retain(|&h| h != hwnd);
        self.manual_real_hwnds.retain(|&h| h != hwnd);
        if let Some(snap) = self.original_snapshots.remove(&hwnd) {
            restore_real_window_snapshot(snap);
        }
        self.sync_click_raise_guard();
    }

    pub fn close(&mut self) {
        self.restore_all_real_windows();
        self.dwm_thumbs.clear();
        self.session_order.clear();
        self.strip_suppressed_hwnds.clear();
        self.tray_hidden_windows.clear();
        self.tray_wake_paths.clear();
        self.pending_wake_group = None;
        self.last_tray_scan_sig = 0;
        self.last_tray_scan_at = None;
        self.focus_rail_offset = 0;
        self.open = false;
        self.search_focused = false;
        self.ime_preedit.clear();
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.hover_repaint_due = None;
        self.win.set_no_raise_on_click(false);
        self.win.hide_and_release();
        self.dirty = false;
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32, screen_h: i32) {
        self.win.refresh_dpi_scale();
        self.screen_w = screen_w;
        self.screen_h = screen_h;
        if self.open {
            clear_stage_confined_slots();
            self.mounted_rects.clear();
            self.needs_z_sync = true;
            self.dirty = true;
        }
    }

    fn toggle_pin_hwnd(&mut self, hwnd: isize) {
        if let Some(pos) = self.pinned_order.iter().position(|&h| h == hwnd) {
            self.pinned_order.remove(pos);
        } else {
            self.pinned_order.insert(0, hwnd);
        }
        self.selected_hwnd = hwnd;
        self.scroll_offset = 0;
        self.needs_z_sync = true;
        self.dirty = true;
    }

    /// Pure in-cockpit category auto-arrange (AI -> Dev -> Chat -> Browser -> Proxy -> App).
    /// NEVER moves or resizes the user's real desktop windows!
    fn auto_arrange_in_cockpit(&mut self, all_windows: &[WindowInfo]) {
        let pinned_set: HashSet<isize> = self.pinned_order.iter().copied().collect();
        let mut unpinned: Vec<&WindowInfo> = all_windows
            .iter()
            .filter(|w| !pinned_set.contains(&w.hwnd))
            .collect();
        unpinned.sort_by(|a, b| {
            let ca = category_sort_rank(classify_stage_window(&a.exe_path, &a.title));
            let cb = category_sort_rank(classify_stage_window(&b.exe_path, &b.title));
            ca.cmp(&cb)
                .then_with(|| a.app_name.to_lowercase().cmp(&b.app_name.to_lowercase()))
        });
        self.session_order = unpinned.into_iter().map(|w| w.hwnd).collect();
        self.scroll_offset = 0;
        self.focus_rail_offset = 0;
        self.needs_z_sync = true;
        self.dirty = true;
    }

    fn ordered_windows<'a>(&self, all_windows: &'a [WindowInfo]) -> Vec<&'a WindowInfo> {
        let q = self.search_query.trim().to_ascii_lowercase();
        let live: Vec<&WindowInfo> = all_windows
            .iter()
            .filter(|w| {
                if self.agent_only {
                    let cat = classify_stage_window(&w.exe_path, &w.title);
                    if !matches!(cat, StageCategory::Ai | StageCategory::Dev | StageCategory::Proxy) {
                        return false;
                    }
                }
                if !q.is_empty() {
                    let hit_name = w.app_name.to_ascii_lowercase().contains(&q);
                    let hit_title = w.title.to_ascii_lowercase().contains(&q);
                    if !hit_name && !hit_title {
                        return false;
                    }
                }
                true
            })
            .collect();

        let mut out = Vec::with_capacity(live.len());
        let mut used = HashSet::with_capacity(live.len());

        if self.layout_mode == CockpitLayoutMode::Focus && self.focused_hero_hwnd != 0 {
            if let Some(hero) = live.iter().find(|w| w.hwnd == self.focused_hero_hwnd) {
                out.push(*hero);
                used.insert(hero.hwnd);
            }
        }
        for &ph in &self.pinned_order {
            if !used.contains(&ph) {
                if let Some(w) = live.iter().find(|w| w.hwnd == ph) {
                    out.push(*w);
                    used.insert(ph);
                }
            }
        }
        for &sh in &self.session_order {
            if !used.contains(&sh) {
                if let Some(w) = live.iter().find(|w| w.hwnd == sh) {
                    out.push(*w);
                    used.insert(sh);
                }
            }
        }
        for w in live {
            if used.insert(w.hwnd) {
                out.push(w);
            }
        }
        out
    }

    fn page_size(&self, log_w: f32) -> usize {
        match self.layout_mode {
            CockpitLayoutMode::Spatial => {
                if log_w >= 1660.0 {
                    8
                } else {
                    6
                }
            }
            CockpitLayoutMode::Focus => 4,
            CockpitLayoutMode::Strip => 3,
        }
    }

    /// Synchronizes live mounted real windows cleanly with ZERO multi-window flicker:
    /// - Restores any window no longer in `desired` back to its exact desktop `WINDOWPLACEMENT`
    /// - Mounts/repositions ONLY windows whose target rect changed (never spams `SetWindowPos`!)
    /// - Chains ALL mounted windows strictly ABOVE `stage_hwnd` ONLY when mount state or Z-order changed
    /// - Returns `true` if any UIPI-protected window fell back to DWM preview (triggers clean repaint)
    fn reconcile_real_windows(&mut self, desired: &[(isize, ScreenRect)]) -> bool {
        let desired_ids: HashSet<isize> = desired.iter().map(|(h, _)| *h).collect();
        let mut any_changed = false;
        let mut any_uipi_fallback = false;

        let to_release: Vec<isize> = self
            .original_snapshots
            .keys()
            .copied()
            .filter(|h| !desired_ids.contains(h))
            .collect();
        for h in to_release {
            self.restore_single_real_window(h);
            any_changed = true;
        }

        let activate_target = self.pending_activate_hwnd.take();
        let mut next_order: Vec<isize> = Vec::with_capacity(desired.len());
        for &(hwnd, target) in desired {
            if hwnd <= 0 || self.uipi_fallback_hwnds.contains(&hwnd) {
                continue;
            }
            if !self.original_snapshots.contains_key(&hwnd) {
                let Some(snap) = snapshot_real_window(hwnd) else {
                    continue;
                };
                if snap.was_hidden {
                    continue;
                }
                self.original_snapshots.insert(hwnd, snap);
                any_changed = true;
            }
            if !is_live_app_window(hwnd, self.original_snapshots[&hwnd].pid) {
                self.restore_single_real_window(hwnd);
                any_changed = true;
                continue;
            }
            let rect_changed = self.mounted_rects.get(&hwnd) != Some(&target);
            let want_activate = activate_target == Some(hwnd);
            if rect_changed {
                // Temporarily release any previous slot confinement before moving to the new slot
                remove_stage_confined_slot(hwnd);
                if mount_real_window_in_stage(hwnd, target, want_activate) {
                    self.mounted_rects.insert(hwnd, target);
                    next_order.push(hwnd);
                    any_changed = true;
                } else {
                    // Elevated/UIPI window: cleanly restore & fall back to live DWM thumbnail!
                    self.restore_single_real_window(hwnd);
                    self.uipi_fallback_hwnds.insert(hwnd);
                    any_uipi_fallback = true;
                }
            } else {
                if want_activate {
                    let _ = focus_window(hwnd);
                }
                next_order.push(hwnd);
            }
        }

        let order_changed = next_order != self.mounted_order;
        self.mounted_order = next_order;

        if !self.mounted_order.is_empty() && (any_changed || order_changed || self.needs_z_sync) {
            self.needs_z_sync = false;
            sync_stage_below_real_windows(self.win.hwnd_isize(), &self.mounted_order);
        } else {
            self.needs_z_sync = false;
        }
        if any_changed || order_changed {
            set_stage_confined_slots(&self.mounted_rects);
        }
        self.sync_click_raise_guard();
        any_uipi_fallback
    }

    pub fn handle_events(&mut self, snap: &AppSnapshot, actions: &mut Vec<AppAction>) {
        if !self.open {
            let _ = self.win.drain_events();
            return;
        }
        let events = self.win.drain_events();
        if events.is_empty() {
            return;
        }
        let has_non_move = events
            .iter()
            .any(|e| !matches!(e, WindowEvent::PointerMove { .. } | WindowEvent::PointerLeave));
        let all_windows = if has_non_move {
            self.refresh_tray_chat_windows(snap, false);
            let aw = self.combined_windows(snap);
            self.sync_session_order(&aw);
            aw
        } else {
            Vec::new()
        };
        let dpi = self.win.dpi_scale.max(0.5);
        let log_w = (self.screen_w as f32 / dpi).round();
        let log_h = (self.screen_h as f32 / dpi).round();
        let focus_area = RectF::new(16.0, 103.0, log_w - 32.0, (log_h - 117.0).max(220.0));

        for ev in events {
            match ev {
                WindowEvent::KeyDown { vk: 0x1B } => {
                    if self.search_focused && !self.search_query.is_empty() {
                        self.search_query.clear();
                        self.scroll_offset = 0;
                        self.focus_rail_offset = 0;
                        self.dirty = true;
                    } else if self.search_focused {
                        self.search_focused = false;
                        self.sync_click_raise_guard();
                        self.dirty = true;
                    } else if self.layout_mode == CockpitLayoutMode::Spatial
                        && (!self.manual_real_hwnds.is_empty() || self.all_real_spatial)
                    {
                        self.all_real_spatial = false;
                        self.restore_all_real_windows();
                        self.dirty = true;
                    } else {
                        self.close();
                    }
                }
                WindowEvent::KeyDown { vk: 0x09 } if !self.search_focused => {
                    self.layout_mode = match self.layout_mode {
                        CockpitLayoutMode::Spatial => CockpitLayoutMode::Focus,
                        CockpitLayoutMode::Focus => CockpitLayoutMode::Strip,
                        CockpitLayoutMode::Strip => CockpitLayoutMode::Spatial,
                    };
                    self.strip_suppressed_hwnds.clear();
                    self.scroll_offset = 0;
                    self.focus_rail_offset = 0;
                    self.needs_z_sync = true;
                    self.dirty = true;
                }
                WindowEvent::KeyDown { vk: 0x08 } => {
                    if self.search_focused {
                        self.search_query.pop();
                        self.scroll_offset = 0;
                        self.focus_rail_offset = 0;
                        self.dirty = true;
                    }
                }
                WindowEvent::KeyDown { vk: 0x0D } => {
                    if self.search_focused {
                        let ordered = self.ordered_windows(&all_windows);
                        if let Some(first) = ordered.first() {
                            let h = first.hwnd;
                            self.search_focused = false;
                            self.layout_mode = CockpitLayoutMode::Focus;
                            self.focus_rail_offset = 0;
                            if !self.trigger_tray_wake(h, actions) {
                                self.focused_hero_hwnd = h;
                                self.selected_hwnd = h;
                                self.pending_activate_hwnd = Some(h);
                                self.needs_z_sync = true;
                                self.dirty = true;
                            }
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x25 } if !self.search_focused => {
                    if self.layout_mode == CockpitLayoutMode::Focus {
                        if self.focus_rail_offset > 0 {
                            self.focus_rail_offset -= 1;
                            self.dirty = true;
                        }
                    } else if self.scroll_offset > 0 {
                        self.scroll_offset -= 1;
                        self.needs_z_sync = true;
                        self.dirty = true;
                    }
                }
                WindowEvent::KeyDown { vk: 0x27 } if !self.search_focused => {
                    let count = self.ordered_windows(&all_windows).len();
                    if self.layout_mode == CockpitLayoutMode::Focus {
                        let rem = count.saturating_sub(1);
                        let fl = compute_focus_layout(focus_area, rem, self.focus_rail_offset);
                        if self.focus_rail_offset + fl.side_rects.len() < rem {
                            self.focus_rail_offset += 1;
                            self.dirty = true;
                        }
                    } else {
                        let ps = self.page_size(log_w);
                        if self.scroll_offset + ps < count {
                            self.scroll_offset += 1;
                            self.needs_z_sync = true;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x26 }
                    if !self.search_focused && self.layout_mode == CockpitLayoutMode::Focus =>
                {
                    if self.focus_rail_offset > 0 {
                        self.focus_rail_offset -= 1;
                        self.dirty = true;
                    }
                }
                WindowEvent::KeyDown { vk: 0x28 }
                    if !self.search_focused && self.layout_mode == CockpitLayoutMode::Focus =>
                {
                    let rem = self.ordered_windows(&all_windows).len().saturating_sub(1);
                    let fl = compute_focus_layout(focus_area, rem, self.focus_rail_offset);
                    if self.focus_rail_offset + fl.side_rects.len() < rem {
                        self.focus_rail_offset += 1;
                        self.dirty = true;
                    }
                }
                WindowEvent::Char { ch } => {
                    if !ch.is_control() {
                        if self.search_focused {
                            if self.search_query.chars().count() < 32 {
                                self.search_query.push(ch);
                                self.scroll_offset = 0;
                                self.focus_rail_offset = 0;
                                self.dirty = true;
                            }
                        } else if ch == '/' {
                            self.search_focused = true;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::ImePreedit(pre) => {
                    if self.ime_preedit != pre {
                        self.ime_preedit = pre;
                        self.dirty = true;
                    }
                }
                WindowEvent::ImeCommit(committed) => {
                    self.ime_preedit.clear();
                    if self.search_focused {
                        for ch in committed.chars().filter(|c| !c.is_control()) {
                            if self.search_query.chars().count() < 32 {
                                self.search_query.push(ch);
                                self.scroll_offset = 0;
                                self.focus_rail_offset = 0;
                                self.dirty = true;
                            }
                        }
                    }
                }
                WindowEvent::Wheel { delta, .. } => {
                    let count = self.ordered_windows(&all_windows).len();
                    if self.layout_mode == CockpitLayoutMode::Focus {
                        // Scroll ONLY the right column of remaining windows; keep left Hero locked!
                        let rem = count.saturating_sub(1);
                        let fl = compute_focus_layout(focus_area, rem, self.focus_rail_offset);
                        if delta < 0 && self.focus_rail_offset + fl.side_rects.len() < rem {
                            self.focus_rail_offset += 1;
                            self.dirty = true;
                        } else if delta > 0 && self.focus_rail_offset > 0 {
                            self.focus_rail_offset -= 1;
                            self.dirty = true;
                        }
                    } else {
                        let ps = self.page_size(log_w);
                        if delta < 0 && self.scroll_offset + ps < count {
                            self.scroll_offset += 1;
                            self.needs_z_sync = true;
                            self.dirty = true;
                        } else if delta > 0 && self.scroll_offset > 0 {
                            self.scroll_offset -= 1;
                            self.needs_z_sync = true;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerMove { x, y } => {
                    self.hover_pos = Some((x, y));
                    let sig = if let Some(idx) = self.hits.iter().rposition(|(r, h)| {
                        r.contains(x, y)
                            && !matches!(h, CockpitHit::CardSelectViewport(hwnd) if self.mounted_rects.contains_key(hwnd))
                    }) {
                        (1u8, idx)
                    } else {
                        (0u8, 0)
                    };
                    if self.last_hover_sig != Some(sig) {
                        self.last_hover_sig = Some(sig);
                        // Coalesce hover-only repaints to <=22Hz so sweeping across a full-screen
                        // WARP canvas NEVER triggers 15+ consecutive all-core CPU spikes!
                        if self.last_hover_paint_at.elapsed() >= Duration::from_millis(45) {
                            self.hover_repaint_due = None;
                            self.dirty = true;
                        } else if self.hover_repaint_due.is_none() {
                            self.hover_repaint_due =
                                Some(self.last_hover_paint_at + Duration::from_millis(45));
                        }
                    }
                }
                WindowEvent::PointerLeave => {
                    self.hover_pos = None;
                    if self.last_hover_sig.take().is_some_and(|(k, _)| k != 0) {
                        if self.last_hover_paint_at.elapsed() >= Duration::from_millis(45) {
                            self.hover_repaint_due = None;
                            self.dirty = true;
                        } else if self.hover_repaint_due.is_none() {
                            self.hover_repaint_due =
                                Some(self.last_hover_paint_at + Duration::from_millis(45));
                        }
                    }
                }
                WindowEvent::DoubleClick { x, y } => {
                    let target = self
                        .card_headers
                        .iter()
                        .chain(self.card_viewports.iter())
                        .find(|(r, _)| r.contains(x, y))
                        .map(|(_, h)| *h);
                    if let Some(hwnd) = target {
                        self.layout_mode = CockpitLayoutMode::Focus;
                        self.focus_rail_offset = 0;
                        if !self.trigger_tray_wake(hwnd, actions) {
                            self.focused_hero_hwnd = hwnd;
                            self.selected_hwnd = hwnd;
                            self.pending_activate_hwnd = Some(hwnd);
                            self.scroll_offset = 0;
                            self.needs_z_sync = true;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                } => {
                    if let Some((_, hit)) =
                        self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).cloned()
                    {
                        match hit {
                            CockpitHit::CloseCockpit => {
                                self.close();
                                return;
                            }
                            CockpitHit::UnmountAllRealWindows => {
                                self.all_real_spatial = false;
                                self.strip_suppressed_hwnds.clear();
                                self.restore_all_real_windows();
                                self.dirty = true;
                            }
                            CockpitHit::ToggleAllRealMode => {
                                self.strip_suppressed_hwnds.clear();
                                if self.layout_mode == CockpitLayoutMode::Spatial {
                                    self.all_real_spatial = !self.all_real_spatial;
                                    if !self.all_real_spatial {
                                        self.restore_all_real_windows();
                                    }
                                } else if !self.mounted_rects.is_empty() {
                                    self.restore_all_real_windows();
                                    self.layout_mode = CockpitLayoutMode::Spatial;
                                    self.all_real_spatial = false;
                                } else {
                                    self.all_real_spatial = true;
                                }
                                self.needs_z_sync = true;
                                self.dirty = true;
                            }
                            CockpitHit::SetLayout(m) => {
                                self.layout_mode = m;
                                self.strip_suppressed_hwnds.clear();
                                self.scroll_offset = 0;
                                self.focus_rail_offset = 0;
                                if m == CockpitLayoutMode::Focus {
                                    if self.selected_hwnd > 0 {
                                        self.focused_hero_hwnd = self.selected_hwnd;
                                    }
                                    if self.focused_hero_hwnd > 0 {
                                        self.pending_activate_hwnd = Some(self.focused_hero_hwnd);
                                    }
                                }
                                self.needs_z_sync = true;
                                self.dirty = true;
                            }
                            CockpitHit::ToggleAgentFilter => {
                                self.agent_only = !self.agent_only;
                                self.scroll_offset = 0;
                                self.focus_rail_offset = 0;
                                self.dirty = true;
                            }
                            CockpitHit::ToggleTheme => {
                                self.theme_mode = match self.theme_mode {
                                    StageThemeMode::Dusk => StageThemeMode::Dawn,
                                    StageThemeMode::Dawn => StageThemeMode::Dusk,
                                };
                                self.dirty = true;
                            }
                            CockpitHit::AutoArrangeInCockpit => {
                                self.auto_arrange_in_cockpit(&all_windows);
                            }
                            CockpitHit::SearchFocus => {
                                if !self.search_focused {
                                    self.win.finish_ime_composition();
                                    self.ime_preedit.clear();
                                    self.search_focused = true;
                                }
                                self.win.set_no_raise_on_click(false);
                                self.win.focus_for_typing();
                                if !self.mounted_order.is_empty() {
                                    sync_stage_below_real_windows(
                                        self.win.hwnd_isize(),
                                        &self.mounted_order,
                                    );
                                }
                                self.dirty = true;
                            }
                            CockpitHit::SearchClear => {
                                self.search_query.clear();
                                self.scroll_offset = 0;
                                self.focus_rail_offset = 0;
                                self.dirty = true;
                            }
                            CockpitHit::PrevPage => {
                                if self.scroll_offset > 0 {
                                    self.scroll_offset -= 1;
                                    self.needs_z_sync = true;
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::NextPage => {
                                let count = self.ordered_windows(&all_windows).len();
                                let ps = self.page_size(log_w);
                                if self.scroll_offset + ps < count {
                                    self.scroll_offset += 1;
                                    self.needs_z_sync = true;
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::FocusRailUp => {
                                if self.focus_rail_offset > 0 {
                                    self.focus_rail_offset -= 1;
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::FocusRailDown => {
                                let rem = self.ordered_windows(&all_windows).len().saturating_sub(1);
                                let fl = compute_focus_layout(focus_area, rem, self.focus_rail_offset);
                                if self.focus_rail_offset + fl.side_rects.len() < rem {
                                    self.focus_rail_offset += 1;
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::OpenLatestDownload(p) => {
                                self.close();
                                actions.push(AppAction::LaunchPath(p));
                                return;
                            }
                            CockpitHit::OpenAiDetail => {
                                self.close();
                                actions.push(AppAction::ToggleAiQuotaPopover(0.0));
                                return;
                            }
                            CockpitHit::RefreshAll => {
                                self.refresh_tray_chat_windows(snap, true);
                                actions.push(AppAction::RefreshAll);
                                self.dirty = true;
                            }
                            CockpitHit::CardClose(h) => {
                                if h > 0 {
                                    self.strip_suppressed_hwnds.remove(&h);
                                    self.restore_single_real_window(h);
                                    actions.push(AppAction::CloseWindow(h));
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::CardMinimize(h) => {
                                if h > 0 {
                                    if self.layout_mode == CockpitLayoutMode::Strip {
                                        self.strip_suppressed_hwnds.insert(h);
                                    }
                                    self.restore_single_real_window(h);
                                    actions.push(AppAction::MinimizeWindow(h));
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::CardFocusHero(h) => {
                                self.layout_mode = CockpitLayoutMode::Focus;
                                self.strip_suppressed_hwnds.clear();
                                self.focus_rail_offset = 0;
                                if !self.trigger_tray_wake(h, actions) {
                                    self.focused_hero_hwnd = h;
                                    self.selected_hwnd = h;
                                    self.pending_activate_hwnd = Some(h);
                                    self.scroll_offset = 0;
                                    self.needs_z_sync = true;
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::CardTogglePin(h) => {
                                self.toggle_pin_hwnd(h);
                            }
                            CockpitHit::CardToggleCrop(h) => {
                                if !self.cropped_hwnds.remove(&h) {
                                    self.cropped_hwnds.insert(h);
                                }
                                self.dirty = true;
                            }
                            CockpitHit::CardToggleReal(h) => {
                                if self.native_paths.contains_key(&h) { continue; }
                                if self.trigger_tray_wake(h, actions) {
                                    continue;
                                }
                                self.selected_hwnd = h;
                                self.uipi_fallback_hwnds.remove(&h);
                                match self.layout_mode {
                                    CockpitLayoutMode::Spatial => {
                                        if self.all_real_spatial {
                                            self.all_real_spatial = false;
                                            self.restore_all_real_windows();
                                        } else if self.manual_real_hwnds.contains(&h) {
                                            self.restore_single_real_window(h);
                                        } else {
                                            self.manual_real_hwnds.clear();
                                            self.manual_real_hwnds.push(h);
                                            self.pending_activate_hwnd = Some(h);
                                        }
                                    }
                                    CockpitLayoutMode::Focus => {
                                        if self.focused_hero_hwnd == h
                                            && self.mounted_rects.contains_key(&h)
                                        {
                                            self.restore_single_real_window(h);
                                            self.layout_mode = CockpitLayoutMode::Spatial;
                                        } else {
                                            self.focused_hero_hwnd = h;
                                            self.pending_activate_hwnd = Some(h);
                                        }
                                    }
                                    CockpitLayoutMode::Strip => {
                                        if self.mounted_rects.contains_key(&h) {
                                            self.strip_suppressed_hwnds.insert(h);
                                            self.restore_single_real_window(h);
                                        } else {
                                            self.strip_suppressed_hwnds.remove(&h);
                                            if !self.manual_real_hwnds.contains(&h) {
                                                self.manual_real_hwnds.push(h);
                                            }
                                            self.pending_activate_hwnd = Some(h);
                                        }
                                    }
                                }
                                self.needs_z_sync = true;
                                self.dirty = true;
                            }
                            CockpitHit::CardSelectViewport(h) => {
                                if let Some(path) = self.native_paths.get(&h).cloned() {
                                    self.close();
                                    actions.push(if snap.windows.iter().any(|window| window.hwnd == h) {
                                        AppAction::FocusWindow(h)
                                    } else { AppAction::LaunchPath(path) });
                                    continue;
                                }
                                if self.trigger_tray_wake(h, actions) {
                                    continue;
                                }
                                self.selected_hwnd = h;
                                self.search_focused = false;
                                self.uipi_fallback_hwnds.remove(&h);
                                self.strip_suppressed_hwnds.remove(&h);
                                match self.layout_mode {
                                    CockpitLayoutMode::Spatial => {
                                        if !self.all_real_spatial {
                                            self.manual_real_hwnds.clear();
                                            self.manual_real_hwnds.push(h);
                                        } else if !self.manual_real_hwnds.contains(&h) {
                                            self.manual_real_hwnds.push(h);
                                        }
                                        self.pending_activate_hwnd = Some(h);
                                    }
                                    CockpitLayoutMode::Focus => {
                                        self.focused_hero_hwnd = h;
                                        self.pending_activate_hwnd = Some(h);
                                    }
                                    CockpitLayoutMode::Strip => {
                                        if !self.manual_real_hwnds.contains(&h) {
                                            self.manual_real_hwnds.push(h);
                                        }
                                        self.pending_activate_hwnd = Some(h);
                                    }
                                }
                                self.needs_z_sync = true;
                                self.dirty = true;
                            }
                        }
                    } else {
                        if self.search_focused {
                            self.search_focused = false;
                            self.sync_click_raise_guard();
                        }
                        if self.layout_mode == CockpitLayoutMode::Spatial
                            && !self.all_real_spatial
                            && !self.manual_real_hwnds.is_empty()
                        {
                            self.restore_all_real_windows();
                        }
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerDown {
                    button: MouseButton::Right,
                    ..
                } => {
                    if self.layout_mode == CockpitLayoutMode::Spatial
                        && !self.manual_real_hwnds.is_empty()
                    {
                        self.restore_all_real_windows();
                        self.dirty = true;
                    } else {
                        self.close();
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        _theme: &Theme,
        actions: &mut Vec<AppAction>,
    ) {
        if !self.open {
            self.restore_all_real_windows();
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }

        let dpi = self.win.dpi_scale.max(0.5);
        let lw = (self.screen_w as f32 / dpi).round() as i32;
        let lh = (self.screen_h as f32 / dpi).round() as i32;
        self.win.set_bounds(0, 0, lw, lh);
        if self.needs_front {
            self.needs_front = false;
            self.needs_z_sync = true;
            self.win.bring_to_front();
        } else {
            self.win.show();
        }

        let w = lw as f32;
        let h = lh as f32;
        let pal = StagePalette::for_mode(self.theme_mode);
        let now = Local::now();
        let clock_txt = now.format("%H:%M").to_string();

        self.refresh_tray_chat_windows(snap, false);
        let all_windows = self.combined_windows(snap);
        self.sync_session_order(&all_windows);

        // Ensure icons for tray-hidden WeChat / QQ / IM apps are cached in GPU!
        let mut missing_icons: Vec<String> = Vec::new();
        for win in &all_windows {
            if !win.exe_path.is_empty()
                && gpu.get_cached_bitmap(&win.exe_path).is_none()
                && self.requested_icons.insert(win.exe_path.clone())
            {
                missing_icons.push(win.exe_path.clone());
            }
        }
        if !missing_icons.is_empty() {
            actions.push(AppAction::RequestCatalogIcons(missing_icons));
        }

        let ordered = self.ordered_windows(&all_windows);
        let total_wins = ordered.len();
        let ps = self.page_size(w);
        if self.scroll_offset > total_wins.saturating_sub(ps) {
            self.scroll_offset = total_wins.saturating_sub(ps);
        }
        if self.layout_mode == CockpitLayoutMode::Focus
            && (self.focused_hero_hwnd == 0
                || !ordered.iter().any(|win| win.hwnd == self.focused_hero_hwnd))
        {
            self.focused_hero_hwnd = ordered
                .iter()
                .find(|win| win.hwnd > 0 && !self.tray_wake_paths.contains_key(&win.hwnd))
                .or_else(|| ordered.first())
                .map(|win| win.hwnd)
                .unwrap_or(0);
        }
        // Re-evaluate `ordered` if hero just changed so Hero is guaranteed index 0 in Focus mode!
        let ordered = self.ordered_windows(&all_windows);
        if self.selected_hwnd == 0 || !ordered.iter().any(|win| win.hwnd == self.selected_hwnd) {
            self.selected_hwnd = ordered
                .get(self.scroll_offset)
                .or_else(|| ordered.first())
                .map(|win| win.hwnd)
                .unwrap_or(0);
        }

        let online_count = all_windows.len();
        let agent_count = all_windows
            .iter()
            .filter(|win| {
                matches!(
                    classify_stage_window(&win.exe_path, &win.title),
                    StageCategory::Ai | StageCategory::Dev | StageCategory::Proxy
                )
            })
            .count();

        let latest_dl_path = snap.downloads.first().cloned().unwrap_or_default();
        let latest_dl_name = if latest_dl_path.is_empty() {
            "暂无下载".to_string()
        } else {
            Path::new(&latest_dl_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("最近下载")
                .to_string()
        };

        let hud_top = 12.0f32;
        let hud_h = 46.0f32;
        let sub_y = hud_top + hud_h + 7.0;
        let sub_h = 28.0f32;
        let area = RectF::new(
            16.0,
            sub_y + sub_h + 10.0,
            w - 32.0,
            (h - (sub_y + sub_h + 24.0)).max(220.0),
        );

        let (visible, card_rects, focus_layout_opt): (
            Vec<&WindowInfo>,
            Vec<RectF>,
            Option<FocusLayout>,
        ) = if self.layout_mode == CockpitLayoutMode::Focus {
            if ordered.is_empty() {
                (Vec::new(), Vec::new(), None)
            } else {
                let hero = ordered[0];
                let remaining = &ordered[1..];
                let fl = compute_focus_layout(area, remaining.len(), self.focus_rail_offset);
                self.focus_rail_offset = fl.rail_offset;
                let mut vis = Vec::with_capacity(1 + fl.side_rects.len());
                let mut rects = Vec::with_capacity(1 + fl.side_rects.len());
                vis.push(hero);
                rects.push(fl.hero_rect);
                for (w_item, r) in remaining
                    .iter()
                    .skip(fl.rail_offset)
                    .take(fl.side_rects.len())
                    .copied()
                    .zip(fl.side_rects.iter().copied())
                {
                    vis.push(w_item);
                    rects.push(r);
                }
                (vis, rects, Some(fl))
            }
        } else {
            let vis: Vec<&WindowInfo> = ordered
                .iter()
                .skip(self.scroll_offset)
                .take(ps)
                .copied()
                .collect();
            let rects = compute_cockpit_card_rects(self.layout_mode, area, vis.len());
            (vis, rects, None)
        };

        // Determine desired real-window set for this frame (skipping UIPI-elevated fallbacks & synthetic tray sentinels)
        let mut desired_real_ids: HashSet<isize> = HashSet::new();
        match self.layout_mode {
            CockpitLayoutMode::Spatial => {
                if self.all_real_spatial {
                    for win in &visible {
                        if win.hwnd > 0 && !self.uipi_fallback_hwnds.contains(&win.hwnd) {
                            desired_real_ids.insert(win.hwnd);
                        }
                    }
                } else {
                    for &mh in &self.manual_real_hwnds {
                        if mh > 0
                            && !self.uipi_fallback_hwnds.contains(&mh)
                            && visible.iter().any(|win| win.hwnd == mh)
                        {
                            desired_real_ids.insert(mh);
                        }
                    }
                }
            }
            CockpitLayoutMode::Focus => {
                if let Some(hero) = visible.first() {
                    if hero.hwnd > 0 && !self.uipi_fallback_hwnds.contains(&hero.hwnd) {
                        desired_real_ids.insert(hero.hwnd);
                    }
                }
            }
            CockpitLayoutMode::Strip => {
                for win in &visible {
                    if win.hwnd > 0
                        && !self.uipi_fallback_hwnds.contains(&win.hwnd)
                        && !self.strip_suppressed_hwnds.contains(&win.hwnd)
                    {
                        desired_real_ids.insert(win.hwnd);
                    }
                }
            }
        }
        self.native_paths = visible.iter().filter(|window| {
            macdesk_core::compatibility::native_compatibility_app(&cfg.compatibility, &window.exe_path)
        }).map(|window| (window.hwnd, window.exe_path.clone())).collect();
        // Even in Focus mode, wait for the client to show its own input-ready window.
        desired_real_ids.retain(|hwnd| {
            !self.native_paths.contains_key(hwnd) && !self.tray_wake_paths.contains_key(hwnd)
        });
        let all_real_active = !desired_real_ids.is_empty()
            && (self.all_real_spatial
                || self.layout_mode == CockpitLayoutMode::Strip
                || (self.layout_mode == CockpitLayoutMode::Focus && !visible.is_empty()));

        let layout_mode = self.layout_mode;
        let theme_mode = self.theme_mode;
        let agent_only = self.agent_only;
        let search_query = self.search_query.clone();
        let search_focused = self.search_focused;
        let ime_preedit = self.ime_preedit.clone();
        let mut ime_caret: Option<(f32, f32, f32)> = None;
        let selected_hwnd = self.selected_hwnd;
        let pinned_set: HashSet<isize> = self.pinned_order.iter().copied().collect();
        let tray_hidden_set: HashSet<_> = self.tray_wake_paths.keys().copied().collect();
        let hover_pos = self.hover_pos;
        let cropped = self.cropped_hwnds.clone();
        let scroll_off = self.scroll_offset;
        let total_pages = if layout_mode == CockpitLayoutMode::Focus {
            1
        } else {
            total_wins.div_ceil(ps.max(1)).max(1)
        };
        let cur_page = (scroll_off / ps.max(1)) + 1;

        let mut hits: Vec<(RectF, CockpitHit)> = Vec::with_capacity(64);
        let mut card_viewports: Vec<(RectF, isize)> = Vec::with_capacity(8);
        let mut card_headers: Vec<(RectF, isize)> = Vec::with_capacity(8);
        let mut thumb_slots: Vec<ThumbSlot> = Vec::with_capacity(8);
        let mut desired_mounts: Vec<(isize, ScreenRect)> = Vec::with_capacity(8);

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            // 1. Direct zero-extra-bitmap Cosmic Sky Canvas (saves 8-16 MB RAM vs full-screen offscreen bake!)
            c.fill_gradient_rounded_rect(RectF::new(0.0, 0.0, w, h), 0.0, pal.bg_top, pal.bg_bot);
            if pal.is_dark {
                for i in 0..24u32 {
                    let sx = ((i.wrapping_mul(2654435761) % 997) as f32 / 997.0) * w;
                    let sy = ((i.wrapping_mul(1597334677) % 991) as f32 / 991.0) * h;
                    let r = if i % 6 == 0 { 1.4 } else { 0.85 };
                    let a = if i % 6 == 0 { 0.44 } else { 0.20 };
                    c.fill_circle(sx, sy, r, pal.star_col.with_alpha(a));
                }
            }

            // 2. Top Row 1: Cosmic Telemetry & Mode HUD (100% unobstructed from y = 12!)
            let close_r = RectF::new(18.0, hud_top + 16.0, 12.0, 12.0);
            let yel_r = RectF::new(36.0, hud_top + 16.0, 12.0, 12.0);
            let grn_r = RectF::new(54.0, hud_top + 16.0, 12.0, 12.0);
            c.fill_circle(close_r.cx(), close_r.cy(), 5.5, pal.red);
            c.fill_circle(yel_r.cx(), yel_r.cy(), 5.5, pal.yellow);
            c.fill_circle(grn_r.cx(), grn_r.cy(), 5.5, pal.mint);
            hits.push((close_r.inset(-4.0, -5.0), CockpitHit::CloseCockpit));
            hits.push((yel_r.inset(-4.0, -5.0), CockpitHit::UnmountAllRealWindows));
            hits.push((grn_r.inset(-4.0, -5.0), CockpitHit::ToggleAllRealMode));

            let clk_x = 80.0;
            c.draw_text(
                &clock_txt,
                RectF::new(clk_x, hud_top, 78.0, 28.0),
                23.0,
                TextWeight::Bold,
                pal.text,
                TextAlign::Left,
            );
            c.fill_circle(clk_x + 80.0, hud_top + 14.0, 3.4, pal.green);
            c.draw_text(
                &format!("{online_count} 在线"),
                RectF::new(clk_x + 88.0, hud_top + 4.0, 68.0, 20.0),
                11.8,
                TextWeight::Medium,
                pal.muted,
                TextAlign::Left,
            );
            let dl_r = RectF::new(clk_x, hud_top + 28.0, 200.0, 16.0);
            c.draw_text_ex(
                &format!("最近下载: {latest_dl_name}"),
                dl_r,
                10.5,
                TextWeight::Normal,
                pal.muted.with_alpha(0.70),
                TextAlign::Left,
                false,
                true,
            );
            if !latest_dl_path.is_empty() {
                hits.push((dl_r, CockpitHit::OpenLatestDownload(latest_dl_path.clone())));
            }

            // Center-Left 3 Signature Telemetry Pills (AI Quota | Proxy Latency | CPU & RAM Rings)
            let mut px = 290.0f32;
            if w >= 1060.0 {
                let ai_w = if w >= 1360.0 { 196.0 } else { 156.0 };
                let ai_pill = RectF::new(px, hud_top + 4.0, ai_w, 38.0);
                c.fill_rounded_rect(ai_pill, 12.0, pal.pill_bg);
                c.stroke_rounded_rect(ai_pill, 12.0, pal.pill_rim, 1.0);
                let pct_txt = snap
                    .ai_quota
                    .primary_pct
                    .map(|p| format!("{p}%"))
                    .unwrap_or_else(|| {
                        if snap.ai_quota.has_data {
                            "在线".into()
                        } else {
                            "--".into()
                        }
                    });
                c.draw_text(
                    &pct_txt,
                    RectF::new(ai_pill.x + 11.0, ai_pill.y + 4.0, 44.0, 17.0),
                    13.5,
                    TextWeight::Bold,
                    pal.text,
                    TextAlign::Left,
                );
                let badge_r = RectF::new(ai_pill.x + 56.0, ai_pill.y + 5.0, (ai_w - 68.0).clamp(44.0, 74.0), 15.0);
                c.fill_rounded_rect(
                    badge_r,
                    6.0,
                    if snap.ai_quota.primary_is_low {
                        pal.red.with_alpha(0.28)
                    } else {
                        pal.gold_soft
                    },
                );
                c.draw_text_ex(
                    &snap.ai_quota.primary_badge,
                    badge_r.inset(3.0, 0.0),
                    9.2,
                    TextWeight::Bold,
                    if snap.ai_quota.primary_is_low { pal.red } else { pal.gold },
                    TextAlign::Center,
                    false,
                    true,
                );
                c.draw_text_ex(
                    &snap.ai_quota.primary_subtitle,
                    RectF::new(ai_pill.x + 11.0, ai_pill.y + 21.0, ai_pill.w - 20.0, 14.0),
                    9.8,
                    TextWeight::Normal,
                    pal.muted,
                    TextAlign::Left,
                    false,
                    true,
                );
                hits.push((ai_pill, CockpitHit::OpenAiDetail));
                px += ai_pill.w + 10.0;

                let prx_pill = RectF::new(px, hud_top + 4.0, 112.0, 38.0);
                c.fill_rounded_rect(prx_pill, 12.0, pal.pill_bg);
                c.stroke_rounded_rect(prx_pill, 12.0, pal.pill_rim, 1.0);
                c.fill_circle(
                    prx_pill.x + 15.0,
                    prx_pill.cy(),
                    5.0,
                    if snap.proxy.active { pal.green } else { pal.muted },
                );
                let delay_txt = match snap.proxy.delay_ms {
                    Some(ms) => format!("{ms}ms"),
                    None => {
                        if snap.proxy.active {
                            "在线".into()
                        } else {
                            "直连".into()
                        }
                    }
                };
                c.draw_text(
                    &delay_txt,
                    RectF::new(prx_pill.x + 26.0, prx_pill.y + 4.0, 78.0, 17.0),
                    12.8,
                    TextWeight::Bold,
                    if snap.proxy.active { pal.green } else { pal.text },
                    TextAlign::Left,
                );
                c.draw_text_ex(
                    &format!("代理 / {}", snap.proxy.mode_label),
                    RectF::new(prx_pill.x + 26.0, prx_pill.y + 21.0, 78.0, 14.0),
                    9.8,
                    TextWeight::Normal,
                    pal.muted,
                    TextAlign::Left,
                    false,
                    true,
                );
                hits.push((prx_pill, CockpitHit::RefreshAll));
                px += prx_pill.w + 10.0;

                if w >= 1220.0 {
                    let stat_pill = RectF::new(px, hud_top + 4.0, 158.0, 38.0);
                    c.fill_rounded_rect(stat_pill, 12.0, pal.pill_bg);
                    c.stroke_rounded_rect(stat_pill, 12.0, pal.pill_rim, 1.0);
                    c.draw_arc_ring(
                        stat_pill.x + 20.0,
                        stat_pill.cy(),
                        10.5,
                        2.6,
                        snap.stats.cpu_pct as f32 / 100.0,
                        pal.divider,
                        pal.gold,
                    );
                    c.draw_text(
                        &format!("{}%", snap.stats.cpu_pct),
                        RectF::new(stat_pill.x + 35.0, stat_pill.y + 4.0, 42.0, 16.0),
                        12.0,
                        TextWeight::Bold,
                        pal.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "CPU",
                        RectF::new(stat_pill.x + 35.0, stat_pill.y + 20.0, 42.0, 14.0),
                        9.4,
                        TextWeight::Normal,
                        pal.muted,
                        TextAlign::Left,
                    );

                    c.draw_arc_ring(
                        stat_pill.x + 94.0,
                        stat_pill.cy(),
                        10.5,
                        2.6,
                        snap.stats.ram_pct as f32 / 100.0,
                        pal.divider,
                        pal.green,
                    );
                    c.draw_text(
                        &format!("{:.0}G", snap.stats.ram_used_gb),
                        RectF::new(stat_pill.x + 110.0, stat_pill.y + 4.0, 44.0, 16.0),
                        12.0,
                        TextWeight::Bold,
                        pal.text,
                        TextAlign::Left,
                    );
                    c.draw_text(
                        "内存",
                        RectF::new(stat_pill.x + 110.0, stat_pill.y + 20.0, 44.0, 14.0),
                        9.4,
                        TextWeight::Normal,
                        pal.muted,
                        TextAlign::Left,
                    );
                }
            }

            // Right HUD Controls: [ 空间 | 聚焦 | 连排 ]  [ Agent N ]  [ ☾ ]  [ × ]
            let cls_btn = RectF::new(w - 46.0, hud_top + 8.0, 30.0, 30.0);
            let hov_cls = hover_pos.is_some_and(|(hx, hy)| cls_btn.contains(hx, hy));
            c.fill_circle(
                cls_btn.cx(),
                cls_btn.cy(),
                15.0,
                if hov_cls { pal.red } else { pal.pill_bg },
            );
            c.stroke_circle(cls_btn.cx(), cls_btn.cy(), 15.0, pal.pill_rim, 1.0);
            c.draw_text(
                "×",
                cls_btn,
                15.0,
                TextWeight::SemiBold,
                if hov_cls { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { pal.text },
                TextAlign::Center,
            );
            hits.push((cls_btn, CockpitHit::CloseCockpit));

            let theme_btn = RectF::new(cls_btn.x - 38.0, hud_top + 8.0, 30.0, 30.0);
            let hov_th = hover_pos.is_some_and(|(hx, hy)| theme_btn.contains(hx, hy));
            c.fill_circle(
                theme_btn.cx(),
                theme_btn.cy(),
                15.0,
                if hov_th { pal.gold_soft } else { pal.pill_bg },
            );
            c.stroke_circle(theme_btn.cx(), theme_btn.cy(), 15.0, pal.pill_rim, 1.0);
            c.draw_text(
                match theme_mode {
                    StageThemeMode::Dusk => "☾",
                    StageThemeMode::Dawn => "☀",
                },
                theme_btn,
                13.0,
                TextWeight::SemiBold,
                pal.text,
                TextAlign::Center,
            );
            hits.push((theme_btn, CockpitHit::ToggleTheme));

            let agent_btn = RectF::new(theme_btn.x - 94.0, hud_top + 8.0, 86.0, 30.0);
            c.fill_rounded_rect(
                agent_btn,
                15.0,
                if agent_only { pal.gold_soft } else { pal.pill_bg },
            );
            c.stroke_rounded_rect(
                agent_btn,
                15.0,
                if agent_only { pal.gold } else { pal.pill_rim },
                1.0,
            );
            c.draw_text(
                &format!("Agent {agent_count}"),
                agent_btn,
                11.2,
                TextWeight::SemiBold,
                if agent_only { pal.gold } else { pal.text },
                TextAlign::Center,
            );
            hits.push((agent_btn, CockpitHit::ToggleAgentFilter));

            let seg_w = 186.0f32;
            let seg_r = RectF::new(agent_btn.x - seg_w - 10.0, hud_top + 8.0, seg_w, 30.0);
            c.fill_rounded_rect(seg_r, 15.0, pal.pill_bg);
            c.stroke_rounded_rect(seg_r, 15.0, pal.pill_rim, 1.0);
            let seg_item_w = (seg_w - 6.0) / 3.0;
            for (idx, (lbl, mode)) in [
                ("空间", CockpitLayoutMode::Spatial),
                ("聚焦", CockpitLayoutMode::Focus),
                ("连排", CockpitLayoutMode::Strip),
            ]
            .into_iter()
            .enumerate()
            {
                let r = RectF::new(
                    seg_r.x + 3.0 + idx as f32 * seg_item_w,
                    seg_r.y + 3.0,
                    seg_item_w,
                    24.0,
                );
                let active = layout_mode == mode;
                let hov = hover_pos.is_some_and(|(hx, hy)| r.contains(hx, hy));
                if active {
                    c.fill_rounded_rect(r, 12.0, pal.gold);
                } else if hov {
                    c.fill_rounded_rect(r, 12.0, pal.divider);
                }
                c.draw_text(
                    lbl,
                    r,
                    11.5,
                    if active { TextWeight::Bold } else { TextWeight::Medium },
                    if active { pal.on_gold } else { pal.muted },
                    TextAlign::Center,
                );
                hits.push((r, CockpitHit::SetLayout(mode)));
            }

            // 3. Top Row 2: Ultra-Clean Sub-Bar (`全真窗互动` + Search | Pager + `自动排布`)
            let real_cnt = desired_real_ids.len();
            let all_real_r = RectF::new(16.0, sub_y, 138.0, sub_h);
            let hov_ar = hover_pos.is_some_and(|(hx, hy)| all_real_r.contains(hx, hy));
            c.fill_rounded_rect(
                all_real_r,
                14.0,
                if all_real_active {
                    pal.gold_soft
                } else if hov_ar {
                    pal.ice_soft
                } else {
                    pal.pill_bg
                },
            );
            c.stroke_rounded_rect(
                all_real_r,
                14.0,
                if all_real_active { pal.gold } else { pal.pill_rim },
                1.0,
            );
            let real_lbl = if real_cnt > 0 {
                format!("● 真窗互动中 ({real_cnt})")
            } else {
                "开启全真窗互动".into()
            };
            c.draw_text(
                &real_lbl,
                all_real_r,
                10.6,
                TextWeight::SemiBold,
                if real_cnt > 0 { pal.gold } else { pal.text },
                TextAlign::Center,
            );
            hits.push((all_real_r, CockpitHit::ToggleAllRealMode));

            let search_r = RectF::new(all_real_r.right() + 10.0, sub_y, 200.0, sub_h);
            c.fill_rounded_rect(search_r, 14.0, pal.pill_bg);
            c.stroke_rounded_rect(
                search_r,
                14.0,
                if search_focused || !search_query.is_empty() {
                    pal.ice
                } else {
                    pal.pill_rim
                },
                if search_focused { 1.2 } else { 0.9 },
            );
            if let Some(pos) = c.draw_editable_text(
                &search_query,
                if search_focused { &ime_preedit } else { "" },
                "按 / 筛选窗口...",
                RectF::new(search_r.x + 12.0, search_r.y, search_r.w - 34.0, search_r.h),
                10.6,
                if search_query.is_empty() && !search_focused {
                    TextWeight::Normal
                } else {
                    TextWeight::Medium
                },
                pal.text,
                pal.muted,
                pal.ice,
                search_focused,
                false,
                true,
                false,
            ) {
                ime_caret = Some(pos);
            }
            hits.push((search_r, CockpitHit::SearchFocus));
            if !search_query.is_empty() {
                let clr = RectF::new(search_r.right() - 22.0, search_r.cy() - 8.0, 16.0, 16.0);
                c.fill_circle(clr.cx(), clr.cy(), 7.5, pal.divider);
                c.draw_text("×", clr, 10.0, TextWeight::Bold, pal.text, TextAlign::Center);
                hits.push((clr.inset(-2.0, -2.0), CockpitHit::SearchClear));
            }

            let arr_r = RectF::new(w - 112.0, sub_y, 96.0, sub_h);
            let hov_arr = hover_pos.is_some_and(|(hx, hy)| arr_r.contains(hx, hy));
            c.fill_rounded_rect(arr_r, 14.0, if hov_arr { pal.gold } else { pal.gold.with_alpha(0.90) });
            c.draw_text(
                "⊞ 自动排布",
                arr_r,
                11.0,
                TextWeight::Bold,
                pal.on_gold,
                TextAlign::Center,
            );
            hits.push((arr_r, CockpitHit::AutoArrangeInCockpit));

            let right_anchor = if total_pages > 1 {
                let pg_r = RectF::new(arr_r.x - 102.0, sub_y, 92.0, sub_h);
                c.fill_rounded_rect(pg_r, 14.0, pal.pill_bg);
                c.stroke_rounded_rect(pg_r, 14.0, pal.pill_rim, 0.9);
                let prev_r = RectF::new(pg_r.x + 2.0, pg_r.y, 24.0, pg_r.h);
                let next_r = RectF::new(pg_r.right() - 26.0, pg_r.y, 24.0, pg_r.h);
                c.draw_text(
                    "‹",
                    prev_r,
                    14.0,
                    TextWeight::Bold,
                    if scroll_off > 0 { pal.text } else { pal.muted.with_alpha(0.35) },
                    TextAlign::Center,
                );
                c.draw_text(
                    &format!("{cur_page} / {total_pages}"),
                    RectF::new(pg_r.x + 24.0, pg_r.y, pg_r.w - 48.0, pg_r.h),
                    10.4,
                    TextWeight::Medium,
                    pal.muted,
                    TextAlign::Center,
                );
                c.draw_text(
                    "›",
                    next_r,
                    14.0,
                    TextWeight::Bold,
                    if scroll_off + ps < total_wins {
                        pal.text
                    } else {
                        pal.muted.with_alpha(0.35)
                    },
                    TextAlign::Center,
                );
                hits.push((prev_r, CockpitHit::PrevPage));
                hits.push((next_r, CockpitHit::NextPage));
                pg_r.x - 12.0
            } else {
                arr_r.x - 12.0
            };

            let note_w = (right_anchor - search_r.right() - 12.0).max(0.0);
            if note_w > 220.0 {
                c.draw_text_ex(
                    "退出自动无损还原桌面 | 单击卡片即可真窗实时互动 | Tab 切换模式",
                    RectF::new(search_r.right() + 12.0, sub_y, note_w, sub_h),
                    10.2,
                    TextWeight::Normal,
                    pal.muted.with_alpha(0.68),
                    TextAlign::Right,
                    false,
                    true,
                );
            }

            // 4. Main Cosmic Card Canvas (100% full-height viewport — ZERO wasted bottom reply bar!)
            if visible.is_empty() {
                c.draw_text(
                    if !search_query.is_empty() || agent_only {
                        "当前筛选条件下无匹配窗口（按 Esc 清除或关闭 Agent 过滤）"
                    } else {
                        "当前暂无可展示的运行窗口，打开应用后将实时汇聚到此驾驶舱"
                    },
                    area,
                    14.5,
                    TextWeight::Medium,
                    pal.muted,
                    TextAlign::Center,
                );
            } else {
                // Focus Mode Right-Column Header Strip: "剩余窗口 (N)" + compact ▲ / ▼ scroller
                if let Some(ref fl) = focus_layout_opt {
                    if let Some(rh) = fl.rail_header_rect {
                        c.fill_rounded_rect(rh, 12.0, pal.pill_bg);
                        c.stroke_rounded_rect(rh, 12.0, pal.pill_rim, 0.9);
                        let shown_n = fl.side_rects.len();
                        let lbl = format!("剩余窗口 ({})", fl.rail_total);
                        c.draw_text(
                            &lbl,
                            RectF::new(rh.x + 10.0, rh.y, 118.0, rh.h),
                            10.6,
                            TextWeight::SemiBold,
                            pal.text,
                            TextAlign::Left,
                        );
                        if fl.rail_total > shown_n {
                            let down_r = RectF::new(rh.right() - 26.0, rh.y + 2.0, 22.0, rh.h - 4.0);
                            let up_r = RectF::new(down_r.x - 24.0, rh.y + 2.0, 22.0, rh.h - 4.0);
                            let can_up = fl.rail_offset > 0;
                            let can_down = fl.rail_offset + shown_n < fl.rail_total;
                            let hov_up = can_up && hover_pos.is_some_and(|(hx, hy)| up_r.contains(hx, hy));
                            let hov_dn = can_down && hover_pos.is_some_and(|(hx, hy)| down_r.contains(hx, hy));
                            c.fill_rounded_rect(up_r, 8.0, if hov_up { pal.gold_soft } else { pal.divider });
                            c.fill_rounded_rect(down_r, 8.0, if hov_dn { pal.gold_soft } else { pal.divider });
                            c.draw_text(
                                "▲",
                                up_r,
                                8.5,
                                TextWeight::Bold,
                                if can_up { pal.text } else { pal.muted.with_alpha(0.32) },
                                TextAlign::Center,
                            );
                            c.draw_text(
                                "▼",
                                down_r,
                                8.5,
                                TextWeight::Bold,
                                if can_down { pal.text } else { pal.muted.with_alpha(0.32) },
                                TextAlign::Center,
                            );
                            hits.push((up_r, CockpitHit::FocusRailUp));
                            hits.push((down_r, CockpitHit::FocusRailDown));
                            let range_txt = format!(
                                "{}-{} / {}",
                                fl.rail_offset + 1,
                                fl.rail_offset + shown_n,
                                fl.rail_total
                            );
                            c.draw_text(
                                &range_txt,
                                RectF::new(rh.x + 124.0, rh.y, (up_r.x - rh.x - 130.0).max(40.0), rh.h),
                                9.8,
                                TextWeight::Medium,
                                pal.muted,
                                TextAlign::Right,
                            );
                        } else {
                            c.draw_text(
                                "点击切换主窗",
                                RectF::new(rh.x + 120.0, rh.y, (rh.w - 130.0).max(60.0), rh.h),
                                9.8,
                                TextWeight::Normal,
                                pal.muted.with_alpha(0.75),
                                TextAlign::Right,
                            );
                        }
                    }
                }

                for (idx, (win, card)) in visible.iter().zip(card_rects.iter().copied()).enumerate() {
                    let is_real = desired_real_ids.contains(&win.hwnd);
                    let native_only = macdesk_core::compatibility::native_compatibility_app(&cfg.compatibility, &win.exe_path);
                    let is_pinned = pinned_set.contains(&win.hwnd);
                    let is_sel = win.hwnd == selected_hwnd;
                    let is_hov = hover_pos.is_some_and(|(hx, hy)| card.contains(hx, hy));
                    let is_cropped = cropped.contains(&win.hwnd);
                    let is_focus_side = layout_mode == CockpitLayoutMode::Focus && idx > 0;
                    let is_tray_parked = !is_real
                        && (win.hwnd < 0 || tray_hidden_set.contains(&win.hwnd));

                    let (border_col, border_w) = if is_real {
                        (pal.gold, 1.8)
                    } else if is_focus_side && is_hov {
                        (pal.gold.with_alpha(0.88), 1.6)
                    } else if is_pinned {
                        (pal.gold.with_alpha(0.75), 1.4)
                    } else if is_sel {
                        (pal.ice, 1.5)
                    } else if is_hov {
                        (pal.ice.with_alpha(0.55), 1.2)
                    } else {
                        (pal.pill_rim, 1.0)
                    };

                    if !pal.is_dark {
                        c.fill_rounded_rect(
                            RectF::new(card.x - 1.0, card.y + 3.0, card.w + 2.0, card.h + 1.0),
                            16.0,
                            pal.shadow,
                        );
                    }
                    c.fill_rounded_rect(card, 15.0, pal.card_bg);
                    c.stroke_rounded_rect(card, 15.0, border_col, border_w);

                    let hdr_h = if is_focus_side { 28.0f32 } else { 34.0f32 };
                    let hdr = RectF::new(card.x + 1.0, card.y + 1.0, card.w - 2.0, hdr_h);
                    card_headers.push((hdr, win.hwnd));
                    c.fill_rounded_rect(hdr, 13.0, pal.card_hdr);
                    c.draw_line(card.x, hdr.bottom(), card.right(), hdr.bottom(), pal.divider, 0.8);

                    let mut ix = hdr.x + 10.0;
                    let mut ctrl_left = hdr.right() - 8.0;

                    if is_focus_side {
                        // Compact Right-Column Card Header: clicking header OR viewport swaps into Left Hero!
                        hits.push((hdr, CockpitHit::CardSelectViewport(win.hwnd)));
                        let act_w = 42.0f32;
                        let act_r = RectF::new(ctrl_left - act_w, hdr.cy() - 9.0, act_w, 18.0);
                        c.fill_rounded_rect(
                            act_r,
                            9.0,
                            if is_hov { pal.gold } else { pal.gold_soft },
                        );
                        c.draw_text(
                            if is_tray_parked { "唤出" } else { "主窗" },
                            act_r,
                            9.4,
                            TextWeight::Bold,
                            if is_hov { pal.on_gold } else { pal.gold },
                            TextAlign::Center,
                        );
                        hits.push((act_r, CockpitHit::CardSelectViewport(win.hwnd)));
                        ctrl_left = act_r.x - 5.0;

                        let pin_btn = RectF::new(ctrl_left - 20.0, hdr.cy() - 9.0, 20.0, 18.0);
                        c.fill_rounded_rect(
                            pin_btn,
                            9.0,
                            if is_pinned { pal.gold_soft } else { pal.divider },
                        );
                        c.draw_text(
                            if is_pinned { "★" } else { "☆" },
                            pin_btn,
                            9.8,
                            TextWeight::Bold,
                            if is_pinned { pal.gold } else { pal.muted },
                            TextAlign::Center,
                        );
                        hits.push((pin_btn, CockpitHit::CardTogglePin(win.hwnd)));
                        ctrl_left = pin_btn.x - 6.0;
                    } else {
                        // Full Card Header: Traffic lights + [自定景框] [★] [真窗 / 真窗中 × / 唤出真窗]
                        let b_red = RectF::new(hdr.x + 11.0, hdr.cy() - 5.0, 10.0, 10.0);
                        let b_yel = RectF::new(hdr.x + 26.0, hdr.cy() - 5.0, 10.0, 10.0);
                        let b_grn = RectF::new(hdr.x + 41.0, hdr.cy() - 5.0, 10.0, 10.0);
                        c.fill_circle(b_red.cx(), b_red.cy(), 4.6, pal.red);
                        c.fill_circle(b_yel.cx(), b_yel.cy(), 4.6, pal.yellow);
                        c.fill_circle(b_grn.cx(), b_grn.cy(), 4.6, pal.mint);
                        hits.push((b_red.inset(-3.0, -4.0), CockpitHit::CardClose(win.hwnd)));
                        hits.push((b_yel.inset(-3.0, -4.0), CockpitHit::CardMinimize(win.hwnd)));
                        hits.push((b_grn.inset(-3.0, -4.0), CockpitHit::CardFocusHero(win.hwnd)));
                        ix = hdr.x + 58.0;

                        let real_btn_w = if is_real {
                            68.0
                        } else if is_tray_parked {
                            62.0
                        } else {
                            48.0
                        };
                        let real_btn = RectF::new(
                            hdr.right() - real_btn_w - 8.0,
                            hdr.cy() - 10.5,
                            real_btn_w,
                            21.0,
                        );
                        let hov_real = hover_pos.is_some_and(|(hx, hy)| real_btn.contains(hx, hy));
                        c.fill_rounded_rect(
                            real_btn,
                            10.5,
                            if is_real {
                                pal.gold
                            } else if hov_real {
                                pal.gold.with_alpha(0.32)
                            } else {
                                pal.gold_soft
                            },
                        );
                        c.stroke_rounded_rect(real_btn, 10.5, pal.gold.with_alpha(0.65), 0.85);
                        c.draw_text(
                            if native_only {
                                "原生打开"
                            } else if is_real {
                                "真窗中 ×"
                            } else if is_tray_parked {
                                "唤出真窗"
                            } else {
                                "真窗"
                            },
                            real_btn,
                            10.0,
                            TextWeight::Bold,
                            if is_real { pal.on_gold } else { pal.gold },
                            TextAlign::Center,
                        );
                        hits.push((real_btn, if native_only {
                            CockpitHit::CardSelectViewport(win.hwnd)
                        } else { CockpitHit::CardToggleReal(win.hwnd) }));

                        ctrl_left = real_btn.x - 6.0;
                        let pin_btn = RectF::new(ctrl_left - 24.0, hdr.cy() - 10.5, 24.0, 21.0);
                        c.fill_rounded_rect(
                            pin_btn,
                            10.5,
                            if is_pinned { pal.gold_soft } else { pal.divider },
                        );
                        c.draw_text(
                            if is_pinned { "★" } else { "☆" },
                            pin_btn,
                            10.5,
                            TextWeight::Bold,
                            if is_pinned { pal.gold } else { pal.muted },
                            TextAlign::Center,
                        );
                        hits.push((pin_btn, CockpitHit::CardTogglePin(win.hwnd)));
                        ctrl_left = pin_btn.x - 6.0;

                        if !is_real && !native_only && !is_tray_parked && card.w >= 320.0 {
                            let crop_btn = RectF::new(ctrl_left - 54.0, hdr.cy() - 10.5, 54.0, 21.0);
                            c.fill_rounded_rect(
                                crop_btn,
                                10.5,
                                if is_cropped { pal.ice_soft } else { pal.divider },
                            );
                            c.draw_text(
                                if is_cropped { "景框 ×" } else { "自定景框" },
                                crop_btn,
                                9.6,
                                TextWeight::Medium,
                                if is_cropped { pal.ice } else { pal.muted },
                                TextAlign::Center,
                            );
                            hits.push((crop_btn, CockpitHit::CardToggleCrop(win.hwnd)));
                            ctrl_left = crop_btn.x - 6.0;
                        }
                    }

                    // App Icon + Bold App Name + Status Dot + Unread Badge
                    let icon_sz = if is_focus_side { 15.0 } else { 18.0 };
                    if let Some(bmp) = gpu.get_cached_bitmap(&win.exe_path) {
                        c.draw_bitmap(
                            &bmp,
                            RectF::new(ix, hdr.cy() - icon_sz * 0.5, icon_sz, icon_sz),
                            1.0,
                        );
                        ix += icon_sz + 5.0;
                    }
                    let unread = extract_unread_badge(&win.title);
                    let badge_space = if unread > 0 { 24.0 } else { 0.0 };
                    let tray_tag_w = if is_tray_parked && !is_focus_side { 36.0 } else { 0.0 };
                    let title_w = (ctrl_left - ix - 14.0 - badge_space - tray_tag_w).max(28.0);
                    c.draw_text_ex(
                        &win.app_name,
                        RectF::new(ix, hdr.y, title_w, hdr.h),
                        if is_focus_side { 11.2 } else { 12.0 },
                        TextWeight::SemiBold,
                        pal.text,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    let dot_x = (ix + (win.app_name.chars().count() as f32 * 8.0 + 8.0).min(title_w))
                        .min(ctrl_left - 8.0 - badge_space - tray_tag_w);
                    let dot_col = if is_real {
                        pal.gold
                    } else if is_tray_parked {
                        pal.yellow
                    } else {
                        pal.green
                    };
                    c.fill_circle(dot_x, hdr.cy(), 2.8, dot_col);
                    if tray_tag_w > 0.0 {
                        let tr = RectF::new(ctrl_left - tray_tag_w - badge_space, hdr.cy() - 8.0, 32.0, 16.0);
                        c.fill_rounded_rect(tr, 8.0, pal.gold_soft);
                        c.draw_text("托盘", tr, 8.8, TextWeight::SemiBold, pal.gold, TextAlign::Center);
                    }
                    if unread > 0 {
                        let ur = RectF::new(ctrl_left - 22.0, hdr.cy() - 8.0, 20.0, 16.0);
                        c.fill_rounded_rect(ur, 8.0, pal.red);
                        c.draw_text(
                            &unread.to_string(),
                            ur,
                            9.4,
                            TextWeight::Bold,
                            Color::rgba(1.0, 1.0, 1.0, 0.98),
                            TextAlign::Center,
                        );
                    }

                    // Full-Height Real Window / DWM Live Preview / Tray Wake Viewport
                    let vp_pad = if is_focus_side { 5.0 } else { 6.0 };
                    let vp = RectF::new(
                        card.x + vp_pad,
                        hdr.bottom() + vp_pad,
                        card.w - vp_pad * 2.0,
                        (card.h - hdr_h - vp_pad * 2.0).max(48.0),
                    );
                    card_viewports.push((vp, win.hwnd));
                    hits.push((vp, CockpitHit::CardSelectViewport(win.hwnd)));
                    if !is_real {
                        c.fill_rounded_rect(vp, 9.0, pal.vp_bg);
                    }

                    if is_real {
                        let allow_expand = layout_mode == CockpitLayoutMode::Spatial
                            && !all_real_active
                            && desired_real_ids.len() == 1;
                        let mount_vp = compute_expanded_real_viewport(vp, area, allow_expand);
                        desired_mounts.push((
                            win.hwnd,
                            ScreenRect {
                                left: (mount_vp.x * dpi).round() as i32,
                                top: (mount_vp.y * dpi).round() as i32,
                                right: (mount_vp.right() * dpi).round() as i32,
                                bottom: (mount_vp.bottom() * dpi).round() as i32,
                            },
                        ));
                    } else if native_only {
                        c.draw_text("原生窗口 · 点击打开", vp.inset(8.0, 8.0), 12.0,
                            TextWeight::Medium, pal.muted, TextAlign::Center);
                    } else if is_tray_parked {
                        // Sleek in-card tray wake view (since Windows DWM cannot render SW_HIDE thumbnails)
                        let compact_vp = vp.h < 108.0;
                        let big_ic = if compact_vp { 26.0 } else { 42.0 };
                        if let Some(bmp) = gpu.get_cached_bitmap(&win.exe_path) {
                            let iy = if compact_vp {
                                vp.cy() - big_ic * 0.5 - 10.0
                            } else {
                                vp.cy() - big_ic * 0.5 - 18.0
                            };
                            c.draw_bitmap(&bmp, RectF::new(vp.cx() - big_ic * 0.5, iy, big_ic, big_ic), 1.0);
                        }
                        let hint_y = if compact_vp { vp.cy() + 6.0 } else { vp.cy() + 12.0 };
                        c.draw_text(
                            "后台托盘运行中",
                            RectF::new(vp.x + 8.0, hint_y, vp.w - 16.0, 16.0),
                            if compact_vp { 10.0 } else { 11.2 },
                            TextWeight::Medium,
                            pal.muted,
                            TextAlign::Center,
                        );
                        if !compact_vp {
                            let pill_w = 132.0f32.min(vp.w - 20.0);
                            let pr = RectF::new(vp.cx() - pill_w * 0.5, hint_y + 22.0, pill_w, 22.0);
                            c.fill_rounded_rect(pr, 11.0, if is_hov { pal.gold } else { pal.gold_soft });
                            c.draw_text(
                                "点击唤出真窗互动",
                                pr,
                                10.2,
                                TextWeight::SemiBold,
                                if is_hov { pal.on_gold } else { pal.gold },
                                TextAlign::Center,
                            );
                        }
                    } else {
                        let src_crop = if is_cropped {
                            Some((0.18, 0.08, 0.98, 0.94))
                        } else {
                            None
                        };
                        thumb_slots.push(ThumbSlot {
                            src_hwnd: win.hwnd,
                            dst_rect: ScreenRect {
                                left: (vp.x * dpi).round() as i32,
                                top: (vp.y * dpi).round() as i32,
                                right: (vp.right() * dpi).round() as i32,
                                bottom: (vp.bottom() * dpi).round() as i32,
                            },
                            src_crop,
                        });
                    }
                }
            }
        });

        if let Some((cx, cy, ch)) = ime_caret {
            self.win.set_ime_caret(cx, cy, ch);
        } else {
            self.win.clear_ime_caret();
        }
        if !thumb_slots.is_empty() {
            self.dwm_thumbs.sync_slots_ex(self.win.hwnd_isize(), &thumb_slots);
        } else {
            self.dwm_thumbs.clear();
        }

        // Sync live mounted real windows in deterministic zero-flicker Z-order!
        let needs_fallback_repaint = self.reconcile_real_windows(&desired_mounts);

        self.hits = hits;
        self.card_viewports = card_viewports;
        self.card_headers = card_headers;
        self.last_hover_paint_at = Instant::now();
        self.hover_repaint_due = None;
        self.dirty = needs_fallback_repaint;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_chat_card_waits_for_client_activation_even_with_a_real_hwnd() -> anyhow::Result<()> {
        let mut view = StageWallView::new(1280, 720)?;
        let hwnd = view.win.hwnd_isize();
        let chat = WindowInfo {
            hwnd,
            pid: std::process::id(),
            exe_path: "Weixin.exe".into(),
            ..Default::default()
        };
        let mut snap = AppSnapshot::default();
        view.tray_hidden_windows.push(chat.clone());
        let mut actions = Vec::new();
        assert_eq!(view.combined_windows(&snap).len(), 1);
        assert!(view.trigger_tray_wake(hwnd, &mut actions));
        assert!(matches!(&actions[..], [AppAction::LaunchPath(path)] if path == "Weixin.exe"));
        assert_eq!(view.pending_wake_group, Some("wechat"));

        // The foreground scan can still refer to the hidden HWND for a frame.
        snap.windows.push(chat);
        assert_eq!(view.combined_windows(&snap).len(), 1);
        assert!(view.tray_wake_paths.contains_key(&hwnd));
        view.win.show();
        assert_eq!(view.combined_windows(&snap).len(), 1);
        assert!(!view.trigger_tray_wake(hwnd, &mut actions));
        assert_eq!(actions.len(), 1);
        Ok(())
    }

    #[test]
    fn cockpit_layouts_stay_strictly_inside_workspace_with_zero_overlap() {
        let area = RectF::new(16.0, 100.0, 1888.0, 966.0);
        for (mode, n) in [
            (CockpitLayoutMode::Spatial, 4),
            (CockpitLayoutMode::Spatial, 6),
            (CockpitLayoutMode::Focus, 4),
            (CockpitLayoutMode::Strip, 3),
        ] {
            let rects = compute_cockpit_card_rects(mode, area, n);
            assert_eq!(rects.len(), n);
            for (i, a) in rects.iter().enumerate() {
                assert!(a.x >= area.x - 0.5 && a.right() <= area.right() + 0.5);
                assert!(a.y >= area.y - 0.5 && a.bottom() <= area.bottom() + 0.5);
                for b in rects.iter().skip(i + 1) {
                    let overlaps = a.x < b.right() - 1.0
                        && a.right() > b.x + 1.0
                        && a.y < b.bottom() - 1.0
                        && a.bottom() > b.y + 1.0;
                    assert!(!overlaps, "overlap in {mode:?}: {a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn expanded_real_viewport_stays_inside_workspace_bounds() {
        let area = RectF::new(16.0, 100.0, 1248.0, 600.0);
        let small_corner_vp = RectF::new(900.0, 440.0, 340.0, 220.0);
        let exp = compute_expanded_real_viewport(small_corner_vp, area, true);
        assert!(exp.w >= 580.0 && exp.h >= 400.0);
        assert!(exp.x >= area.x && exp.right() <= area.right() + 0.5);
        assert!(exp.y >= area.y && exp.bottom() <= area.bottom() + 0.5);

        let big_vp = RectF::new(30.0, 120.0, 620.0, 420.0);
        let same = compute_expanded_real_viewport(big_vp, area, true);
        assert!((same.x - big_vp.x).abs() < 0.01 && (same.w - big_vp.w).abs() < 0.01);
    }

    #[test]
    fn frozen_session_order_resists_enumwindows_zorder_churn() {
        let mut order = Vec::new();
        // Initial cockpit open snapshot: [Col1=101, Col2=202, Col3=303]
        sync_frozen_window_order(&mut order, &[101, 202, 303]);
        assert_eq!(order, vec![101, 202, 303]);

        // User clicks Col3 (303) -> EnumWindows jumps 303 to index 0!
        // Frozen order MUST NOT swap columns!
        sync_frozen_window_order(&mut order, &[303, 101, 202]);
        assert_eq!(order, vec![101, 202, 303]);

        // User clicks Col2 (202) and a new background window 404 opens -> 404 appends at end!
        sync_frozen_window_order(&mut order, &[404, 202, 303, 101]);
        assert_eq!(order, vec![101, 202, 303, 404]);

        // Window 202 closes -> pruned cleanly without disturbing remaining relative order!
        sync_frozen_window_order(&mut order, &[303, 101, 404]);
        assert_eq!(order, vec![101, 303, 404]);
    }

    #[test]
    fn focus_layout_pins_big_left_hero_and_stacks_remaining_windows_on_right() {
        let area = RectF::new(16.0, 100.0, 1888.0, 966.0);
        // 1 hero + 6 remaining -> all 6 fit in right column at once on 1080p!
        let fl6 = compute_focus_layout(area, 6, 0);
        assert!(fl6.hero_rect.w >= area.w * 0.68);
        assert!((fl6.hero_rect.h - area.h).abs() < 0.5);
        assert_eq!(fl6.side_rects.len(), 6);
        assert!(fl6.rail_header_rect.is_some());
        for r in &fl6.side_rects {
            assert!(r.x > fl6.hero_rect.right());
            assert!(r.right() <= area.right() + 0.5);
            assert!(r.bottom() <= area.bottom() + 0.5);
        }

        // 1 hero + 10 remaining -> right column shows max_visible_side & clamps scroll offset cleanly!
        let fl10 = compute_focus_layout(area, 10, 99);
        assert_eq!(fl10.rail_total, 10);
        assert_eq!(fl10.side_rects.len(), fl10.max_visible_side);
        assert_eq!(fl10.rail_offset + fl10.side_rects.len(), 10);
    }
}
