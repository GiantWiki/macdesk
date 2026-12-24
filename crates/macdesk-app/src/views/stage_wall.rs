use crate::actions::{AppAction, StageCapture};
use chrono::Local;
use macdesk_core::config::MacDeskConfig;
use macdesk_core::dock_metrics::ScreenRect;
use macdesk_core::stage_model::{classify_stage_window, extract_unread_badge, StageCategory};
use macdesk_core::state::{AppSnapshot, TrayAppItem, WindowInfo};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_win32::dwm_thumb::{DwmThumbManager, ThumbSlot};
use macdesk_win32::windows::{
    BackgroundChatApp, RealWindowSnapshot, StageMountOutcome, clear_stage_confined_slots,
    focus_window, get_primary_monitor_rects, get_window_screen_rect, is_live_app_window,
    is_window_minimized, monitor_device_names, mount_real_window_in_stage,
    raise_mounted_window_to_topmost, raise_stage_above_foreign_topmost,
    release_real_window_after_user_move,
    remove_stage_confined_slot, reposition_mounted_window_in_stage,
    restore_real_window_snapshot, scan_background_tray_chat_apps, secondary_monitor_rects,
    set_stage_confined_slots, snapshot_real_window, stage_tray_wake_chat,
    stage_tray_wake_keeps_icon_with_visible_window, stage_tray_wake_rank,
    stage_has_foreign_topmost_above, stage_is_topmost, stage_window_frame_insets,
    stage_window_in_user_movesize,
    stage_window_is_mounted_in_slot,
    sync_stage_below_real_windows, window_belongs_to_process, window_restore_rect,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageCardContentMode {
    NativeOpen,
    MinimizedFrame,
    DwmLive,
    /// An auto-live lease owns the source but its temporary restore is still in flight. Never
    /// fall back to the PR28 cold-capture frame here: that is what made a small frozen window
    /// appear layered underneath/alongside the live thumbnail during layout/restore changes.
    LivePending,
}

fn stage_card_content_mode(win: &WindowInfo, native_only: bool) -> StageCardContentMode {
    if native_only {
        StageCardContentMode::NativeOpen
    } else if win.minimized {
        StageCardContentMode::MinimizedFrame
    } else {
        StageCardContentMode::DwmLive
    }
}

/// True when a physical monitor rect fully contains the minimized window's restore rect, so a
/// topmost cockpit covering exactly that monitor can temporarily restore it invisibly.
fn stage_restore_rect_covered(monitor: ScreenRect, hwnd: isize) -> bool {
    let Some(rect) = window_restore_rect(hwnd) else {
        return false;
    };
    rect.left >= monitor.left
        && rect.top >= monitor.top
        && rect.right <= monitor.right
        && rect.bottom <= monitor.bottom
}

fn stage_card_content_mode_with_live(
    win: &WindowInfo,
    native_only: bool,
    live_owned: bool,
    live_expected: bool,
    source_iconic: bool,
) -> StageCardContentMode {
    if native_only {
        return StageCardContentMode::NativeOpen;
    }
    if live_owned {
        return if source_iconic {
            StageCardContentMode::LivePending
        } else {
            StageCardContentMode::DwmLive
        };
    }
    if live_expected && win.minimized {
        return StageCardContentMode::LivePending;
    }
    stage_card_content_mode(win, native_only)
}

struct PreviewCard {
    request: std::sync::Arc<StageCapture>,
    frame: Option<windows::Win32::Graphics::Direct2D::ID2D1Bitmap1>,
}

// Round up to avoid recapturing for small layout changes. Bound the visible
// cards on a wall to roughly 4 megapixels, even on a 4K monitor.
fn stage_bounds(w: f32, h: f32, count: usize) -> (u32, u32) {
    let bucket = |v: f32| (v / 64.0).ceil().clamp(1.0, 32.0) * 64.0;
    let (w, h) = (bucket(w), bucket(h));
    let budget = (4_194_304 / count.max(1)).min(1_572_864) as f32;
    let scale = (budget / (w * h)).sqrt().min(1.0);
    ((w * scale) as u32, (h * scale) as u32)
}

/// Fits a cached last-visible frame inside a card viewport without cropping or stretching it.
fn fit_stage_preview_rect(vp: RectF, source_w: f32, source_h: f32) -> Option<RectF> {
    if !source_w.is_finite()
        || !source_h.is_finite()
        || source_w <= 0.0
        || source_h <= 0.0
        || vp.w <= 0.0
        || vp.h <= 0.0
    {
        return None;
    }
    let scale = (vp.w / source_w).min(vp.h / source_h);
    let w = (source_w * scale).max(1.0).min(vp.w);
    let h = (source_h * scale).max(1.0).min(vp.h);
    Some(RectF::new(
        vp.x + (vp.w - w) * 0.5,
        vp.y + (vp.h - h) * 0.5,
        w,
        h,
    ))
}

/// Every Stage preview card shows the complete source window (aspect-fit inside the viewport).
/// Aspect-fill cropping cut off window chrome, borders and side panes in Spatial and Focus
/// (#97/#101); the cockpit card background fills the remaining letterbox area cleanly.
fn stage_live_thumb_cover(_layout_mode: CockpitLayoutMode) -> bool {
    false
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
    WakeTrayApp(String),
    CardClose(isize),
    CardMinimize(isize),
    CardFocusHero(isize),
    CardTogglePin(isize),
    CardToggleCrop(isize),
    CardToggleReal(isize),
    CardSelectViewport(isize),
    CardTransfer(isize),
    OpenLaunchpad,
    FocusResizeHandle,
    FocusResizeFromHeader,
    ToggleFocusSizeLock,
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

/// Focus mode keeps the action at the top-right unambiguous: a single close button replaces the
/// old status/toggle pills ("主窗" on rail cards, "真窗中" on the hero).
fn draw_focus_close_button(
    c: &mut GlassCanvas<'_>,
    hdr: RectF,
    hwnd: isize,
    hover_pos: Option<(f32, f32)>,
    pal: &StagePalette,
    hits: &mut Vec<(RectF, CockpitHit)>,
) -> RectF {
    let btn = RectF::new(hdr.right() - 32.0, hdr.cy() - 10.0, 24.0, 20.0);
    let hovered = hover_pos.is_some_and(|(hx, hy)| btn.contains(hx, hy));
    c.fill_rounded_rect(
        btn,
        9.0,
        if hovered {
            pal.red
        } else {
            pal.red.with_alpha(0.16)
        },
    );
    c.stroke_rounded_rect(btn, 9.0, pal.red.with_alpha(0.55), 0.8);
    c.draw_text(
        "×",
        btn,
        13.0,
        TextWeight::Bold,
        if hovered {
            Color::rgba(1.0, 1.0, 1.0, 0.98)
        } else {
            pal.red
        },
        TextAlign::Center,
    );
    hits.push((btn, CockpitHit::CardClose(hwnd)));
    btn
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

/// Focus-mode geometry: pinned big Hero on the left + a content-sized, scrollable rail of the remaining windows on the right.
#[derive(Debug, Clone)]
pub struct FocusLayout {
    pub hero_rect: RectF,
    pub rail_header_rect: Option<RectF>,
    pub side_rects: Vec<RectF>,
    pub rail_offset: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    pub max_visible_side: usize,
    pub rail_total: usize,
    /// 1 normally; 2 when the remaining windows no longer fit a single readable column.
    pub columns: usize,
}

/// Optional Focus-mode layout choices that come from the user configuration. The default
/// keeps the historical content-derived geometry exactly as before.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct FocusLayoutOptions {
    hero_side_right: bool,
    hero_bottom: bool,
    /// Dock the "remaining windows" header (and the cards next to it) to the bottom of the rail.
    rail_header_bottom: bool,
    /// User-adjusted hero extent in logical pixels: width on landscape, height on portrait.
    /// `None` restores the automatic content-derived size.
    hero_extent: Option<f32>,
}

#[derive(Debug, Clone, Copy)]
struct FocusResizeDrag {
    portrait: bool,
    /// Drag started from the hero-header "调大小" button (relative delta) instead of the
    /// boundary grip (absolute pointer position).
    from_header: bool,
    start_pointer: (f32, f32),
    start_extent: f32,
}

const FOCUS_DEFAULT_ASPECT: f32 = 16.0 / 9.0;
const FOCUS_HERO_GAP: f32 = 14.0;
const FOCUS_RAIL_HEADER_H: f32 = 24.0;
const FOCUS_RAIL_HEADER_GAP: f32 = 6.0;
const FOCUS_RAIL_GAP: f32 = 10.0;
const FOCUS_COLUMN_GAP: f32 = 10.0;
const FOCUS_MIN_CARD_H: f32 = 112.0;
const FOCUS_MIN_CARD_W: f32 = 200.0;
const FOCUS_MAX_CARD_H: f32 = 260.0;
const FOCUS_RAIL_MAX_FRACTION: f32 = 0.42;
const FOCUS_SINGLE_MAX_VISIBLE: usize = 7;
const FOCUS_GRID_MAX_ROWS: usize = 7;
const FOCUS_SIDE_HEADER_H: f32 = 28.0;
const FOCUS_SIDE_VP_PAD: f32 = 5.0;
const FOCUS_HUD_TOP_PAD: f32 = 12.0;
const FOCUS_HUD_H: f32 = 46.0;
const FOCUS_HUD_SUB_GAP: f32 = 7.0;
const FOCUS_SUB_H: f32 = 28.0;
const FOCUS_HUD_AREA_GAP: f32 = 10.0;
const FOCUS_AREA_SIDE_PAD: f32 = 16.0;
const FOCUS_AREA_BOTTOM_MARGIN: f32 = 14.0;

/// Shared Focus-mode chrome geometry. `hud_bottom` moves the whole time/status HUD plus its
/// sub-bar (search, launch, auto-arrange) to the bottom edge and mirrors the workspace margins,
/// so the main window and the remaining-window rail can use the freed top area.
fn stage_chrome_geometry(
    log_w: f32,
    log_h: f32,
    focus_mode: bool,
    hud_bottom: bool,
) -> (f32, f32, RectF) {
    let chrome_h = FOCUS_HUD_H + FOCUS_HUD_SUB_GAP + FOCUS_SUB_H;
    if focus_mode && hud_bottom {
        let hud_top = log_h - FOCUS_HUD_TOP_PAD - chrome_h;
        let sub_y = hud_top + FOCUS_HUD_H + FOCUS_HUD_SUB_GAP;
        let area = RectF::new(
            FOCUS_AREA_SIDE_PAD,
            FOCUS_AREA_BOTTOM_MARGIN,
            (log_w - FOCUS_AREA_SIDE_PAD * 2.0).max(0.0),
            (hud_top - FOCUS_HUD_AREA_GAP - FOCUS_AREA_BOTTOM_MARGIN).max(220.0),
        );
        (hud_top, sub_y, area)
    } else {
        let hud_top = FOCUS_HUD_TOP_PAD;
        let sub_y = hud_top + FOCUS_HUD_H + FOCUS_HUD_SUB_GAP;
        let area = RectF::new(
            FOCUS_AREA_SIDE_PAD,
            sub_y + FOCUS_SUB_H + FOCUS_HUD_AREA_GAP,
            (log_w - FOCUS_AREA_SIDE_PAD * 2.0).max(0.0),
            (log_h
                - (sub_y + FOCUS_SUB_H + FOCUS_HUD_AREA_GAP + FOCUS_AREA_BOTTOM_MARGIN))
                .max(220.0),
        );
        (hud_top, sub_y, area)
    }
}

/// Safe bounds for a user-adjusted Focus hero size. They keep the remaining-window rail usable
/// while allowing a much wider range than the automatic aspect-derived layout.
fn manual_focus_hero_bounds(area: RectF, portrait: bool) -> (f32, f32) {
    if portrait {
        let min_h = (area.h * 0.18).max(160.0).min((area.h - 1.0).max(1.0));
        let max_h = (area.h - FOCUS_HERO_GAP - FOCUS_RAIL_HEADER_H - FOCUS_RAIL_HEADER_GAP - 112.0)
            .max(min_h)
            .min(area.h);
        (min_h, max_h)
    } else {
        let usable_w = (area.w - FOCUS_HERO_GAP).max(1.0);
        let min_rail = FOCUS_MIN_CARD_W.min(usable_w * 0.45);
        let min_w = (usable_w * 0.30)
            .max(360.0)
            .min((usable_w - min_rail).max(1.0));
        let max_w = (usable_w - min_rail).max(min_w);
        (min_w, max_w)
    }
}

fn clamp_manual_focus_hero_extent(area: RectF, portrait: bool, extent: f32) -> f32 {
    let (lo, hi) = manual_focus_hero_bounds(area, portrait);
    if extent.is_finite() {
        extent.clamp(lo, hi)
    } else {
        (lo + hi) * 0.5
    }
}

fn sanitize_focus_hero_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() && ratio > 0.0 {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    }
}
fn focus_rect_aspect(rect: Option<ScreenRect>) -> Option<f32> {
    let rect = rect?;
    let w = rect.width() as f32;
    let h = rect.height() as f32;
    if w.is_finite() && h.is_finite() && w >= 160.0 && h >= 120.0 && w <= 16384.0 && h <= 16384.0 {
        Some((w / h).clamp(0.35, 5.0))
    } else {
        None
    }
}

/// Content aspect ratio (`w / h`) of a real window, used to size Focus-mode rail cards so
/// previews are not letterboxed inside a much wider slot. Minimized windows are parked at
/// -32000 with a tiny placeholder rect, so use their saved restore placement before falling
/// back to 16:9.
pub fn focus_window_aspect(win: &WindowInfo) -> f32 {
    if win.minimized {
        if let Some(aspect) = focus_rect_aspect(window_restore_rect(win.hwnd)) {
            return aspect;
        }
    }
    focus_rect_aspect(win.rect).unwrap_or(FOCUS_DEFAULT_ASPECT)
}

/// Median aspect ratio minimizes total letterboxed area across mixed-size windows and keeps
/// the rail width stable while scrolling (it is computed from all remaining windows).
fn median_aspect(aspects: &[f32]) -> f32 {
    let mut valid: Vec<f32> = aspects
        .iter()
        .copied()
        .filter(|a| a.is_finite() && *a > 0.0)
        .collect();
    if valid.is_empty() {
        return FOCUS_DEFAULT_ASPECT;
    }
    valid.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = valid.len() / 2;
    if valid.len() % 2 == 0 {
        (valid[mid - 1] + valid[mid]) * 0.5
    } else {
        valid[mid]
    }
}

/// Computes Focus mode geometry from the remaining windows' content aspect ratios.
///
/// The rail width is derived from what the previews actually need instead of a fixed 30%
/// slice: the hero absorbs the rest. When the remaining windows overflow one readable
/// column, the rail switches to two columns (still scrollable through `rail_offset`).
pub fn compute_focus_layout(area: RectF, side_aspects: &[f32], rail_offset: usize) -> FocusLayout {
    compute_focus_layout_columns(area, side_aspects, rail_offset, 0)
}

/// `requested_columns`: 0 = automatic (legacy/initial behavior), 1 = force single column,
/// 2 = force two columns when the workspace is wide enough.
fn compute_focus_layout_columns(
    area: RectF,
    side_aspects: &[f32],
    rail_offset: usize,
    requested_columns: usize,
) -> FocusLayout {
    compute_focus_layout_full(
        area,
        side_aspects,
        rail_offset,
        requested_columns,
        false,
        false,
        FOCUS_DEFAULT_ASPECT,
    )
}

/// Full Focus geometry wrapper kept for existing callers/tests (automatic size, top header).
fn compute_focus_layout_full(
    area: RectF,
    side_aspects: &[f32],
    rail_offset: usize,
    requested_columns: usize,
    hero_side_right: bool,
    hero_bottom: bool,
    hero_aspect: f32,
) -> FocusLayout {
    compute_focus_layout_ext(
        area,
        side_aspects,
        rail_offset,
        requested_columns,
        hero_aspect,
        FocusLayoutOptions {
            hero_side_right,
            hero_bottom,
            ..Default::default()
        },
    )
}

/// Full Focus geometry: landscape workspaces use a left/right hero+rail split (`hero_side_right`
/// mirrors it), portrait workspaces (e.g. vertical secondary monitors) switch to a vertical
/// hero + two-column grid. `hero_bottom` chooses whether that portrait hero sits below the grid.
/// `opts` additionally carries the user-adjustable hero extent and the rail docking side.
fn compute_focus_layout_ext(
    area: RectF,
    side_aspects: &[f32],
    rail_offset: usize,
    requested_columns: usize,
    hero_aspect: f32,
    opts: FocusLayoutOptions,
) -> FocusLayout {
    let remaining_count = side_aspects.len();
    if remaining_count == 0 && opts.hero_extent.is_none() {
        return FocusLayout {
            hero_rect: area,
            rail_header_rect: None,
            side_rects: Vec::new(),
            rail_offset: 0,
            max_visible_side: 0,
            rail_total: 0,
            columns: 1,
        };
    }
    if area.h > area.w {
        return compute_focus_layout_portrait(
            area,
            side_aspects,
            rail_offset,
            hero_aspect,
            opts,
        );
    }
    let gap = FOCUS_HERO_GAP;
    let usable_w = (area.w - gap).max(0.0);
    let aspect = median_aspect(side_aspects);
    let min_h_for_width = FOCUS_SIDE_HEADER_H
        + 2.0 * FOCUS_SIDE_VP_PAD
        + ((FOCUS_MIN_CARD_W - 2.0 * FOCUS_SIDE_VP_PAD) / aspect).max(0.0);
    let height_cap = FOCUS_MAX_CARD_H.max(min_h_for_width);
    let rail_h = (area.h - FOCUS_RAIL_HEADER_H - FOCUS_RAIL_HEADER_GAP).max(112.0);
    let manual_hero_w = opts
        .hero_extent
        .map(|e| clamp_manual_focus_hero_extent(area, false, e));
    let manual_rail_w = manual_hero_w.map(|hw| (usable_w - hw).max(0.0));

    // Tall content needs fewer rows so each card can stay at least FOCUS_MIN_CARD_W wide;
    // scrolling covers the rest. Landscape 16:9 still fits 7 rows on a 1440p workspace.
    let single_capacity = (((rail_h + FOCUS_RAIL_GAP)
        / (min_h_for_width.max(FOCUS_MIN_CARD_H) + FOCUS_RAIL_GAP))
        .floor() as usize)
        .clamp(2, FOCUS_SINGLE_MAX_VISIBLE);
    let two_col_min_rail = 2.0 * FOCUS_MIN_CARD_W + FOCUS_COLUMN_GAP;
    let two_col_available = manual_rail_w.map_or(
        usable_w * FOCUS_RAIL_MAX_FRACTION >= two_col_min_rail,
        |rw| rw >= two_col_min_rail,
    );
    let columns = if two_col_available
        && (requested_columns == 2
            || (requested_columns == 0 && remaining_count > single_capacity))
    {
        2
    } else {
        1
    };

    // First decide how many cards are visible at once; then derive the rail width from the
    // aspect-correct card width. Both columns share one uniform card size.
    let (capacity, shown, card_h, ideal_rail_w, min_rail, max_rail) = if columns == 2 {
        let rows_cap = (((rail_h + FOCUS_RAIL_GAP)
            / (min_h_for_width.max(FOCUS_MIN_CARD_H) + FOCUS_RAIL_GAP))
            .floor() as usize)
            .clamp(1, FOCUS_GRID_MAX_ROWS);
        let capacity = rows_cap * 2;
        let shown = remaining_count.min(capacity);
        let rows = shown.div_ceil(2).max(1);
        let raw_h = ((rail_h - FOCUS_RAIL_GAP * (rows.saturating_sub(1) as f32))
            / rows as f32)
            .floor();
        let card_h = raw_h.min(height_cap).max(88.0);
        let vp_h = (card_h - FOCUS_SIDE_HEADER_H - 2.0 * FOCUS_SIDE_VP_PAD).max(48.0);
        let ideal_card_w = (aspect * vp_h + 2.0 * FOCUS_SIDE_VP_PAD).round();
        let min_rail = two_col_min_rail.min(usable_w * FOCUS_RAIL_MAX_FRACTION);
        let max_rail = (usable_w * FOCUS_RAIL_MAX_FRACTION).max(min_rail);
        (
            capacity,
            shown,
            card_h,
            2.0 * ideal_card_w + FOCUS_COLUMN_GAP,
            min_rail,
            max_rail,
        )
    } else {
        let capacity = single_capacity;
        let shown = remaining_count.min(capacity);
        let raw_h = ((rail_h - FOCUS_RAIL_GAP * (shown.saturating_sub(1) as f32))
            / shown.max(1) as f32)
            .floor();
        let card_h = raw_h.min(height_cap).max(88.0);
        let vp_h = (card_h - FOCUS_SIDE_HEADER_H - 2.0 * FOCUS_SIDE_VP_PAD).max(48.0);
        let ideal_w = (aspect * vp_h + 2.0 * FOCUS_SIDE_VP_PAD).round();
        let min_rail = FOCUS_MIN_CARD_W.min(usable_w * 0.45);
        let max_rail = (usable_w * FOCUS_RAIL_MAX_FRACTION).max(min_rail);
        (capacity, shown, card_h, ideal_w, min_rail, max_rail)
    };

    let rail_w = manual_rail_w.unwrap_or_else(|| ideal_rail_w.clamp(min_rail, max_rail));
    let card_w = if columns == 2 {
        ((rail_w - FOCUS_COLUMN_GAP) * 0.5).floor()
    } else {
        rail_w
    };
    let rail_w = if columns == 2 {
        card_w * 2.0 + FOCUS_COLUMN_GAP
    } else {
        rail_w
    };
    let clamped_offset = rail_offset.min(remaining_count.saturating_sub(shown));
    let hero_w = (usable_w - rail_w).max(0.0);
    let (hero_x, side_x) = if opts.hero_side_right {
        (area.x + area.w - hero_w, area.x)
    } else {
        (area.x, area.x + hero_w + gap)
    };
    let hero_rect = RectF::new(hero_x, area.y, hero_w, area.h);
    if remaining_count == 0 {
        return FocusLayout {
            hero_rect,
            rail_header_rect: None,
            side_rects: Vec::new(),
            rail_offset: 0,
            max_visible_side: 0,
            rail_total: 0,
            columns: 1,
        };
    }
    let header_y = if opts.rail_header_bottom {
        area.y + area.h - FOCUS_RAIL_HEADER_H
    } else {
        area.y
    };
    let rail_header_rect = Some(RectF::new(side_x, header_y, rail_w, FOCUS_RAIL_HEADER_H));
    // Dock the card rows to the same side as their header. With the header at the bottom the
    // first row sits just above it and later rows grow upward, so existing cards never move
    // when a new window fills a free slot (same frozen-template invariant as the top case).
    let first_row_y = if opts.rail_header_bottom {
        header_y - FOCUS_RAIL_HEADER_GAP - card_h
    } else {
        area.y + FOCUS_RAIL_HEADER_H + FOCUS_RAIL_HEADER_GAP
    };

    let mut side_rects = Vec::with_capacity(shown);
    for i in 0..shown {
        let row = i / columns;
        let col = i % columns;
        let y = if opts.rail_header_bottom {
            first_row_y - row as f32 * (card_h + FOCUS_RAIL_GAP)
        } else {
            first_row_y + row as f32 * (card_h + FOCUS_RAIL_GAP)
        };
        side_rects.push(RectF::new(
            side_x + col as f32 * (card_w + FOCUS_COLUMN_GAP),
            y,
            card_w,
            card_h,
        ));
    }

    FocusLayout {
        hero_rect,
        rail_header_rect,
        side_rects,
        rail_offset: clamped_offset,
        max_visible_side: capacity,
        rail_total: remaining_count,
        columns,
    }
}

/// Portrait Focus: hero spans the width (height follows its content aspect within sane bounds,
/// or the user-adjusted extent); remaining windows fill a two-column grid above or below it and
/// scroll by rows once full. The rail header and its card grid dock to the top or bottom of the
/// rail region independently of where the hero sits.
fn compute_focus_layout_portrait(
    area: RectF,
    side_aspects: &[f32],
    rail_offset: usize,
    hero_aspect: f32,
    opts: FocusLayoutOptions,
) -> FocusLayout {
    let remaining_count = side_aspects.len();
    let gap = FOCUS_HERO_GAP;
    let aspect = median_aspect(side_aspects);
    let hero_aspect = if hero_aspect.is_finite() && hero_aspect > 0.0 {
        hero_aspect.clamp(0.35, 5.0)
    } else {
        FOCUS_DEFAULT_ASPECT
    };
    let hero_h = match opts.hero_extent {
        Some(extent) => clamp_manual_focus_hero_extent(area, true, extent),
        None => {
            let max_hero_h = (area.h - gap - FOCUS_RAIL_HEADER_H - FOCUS_RAIL_HEADER_GAP - 112.0)
                .max(120.0)
                .min(area.h);
            let lo = (area.h * 0.25).min(max_hero_h);
            let hi = (area.h * 0.62).min(max_hero_h).max(lo);
            (area.w / hero_aspect).clamp(lo, hi)
        }
    };
    let hero_rect = if opts.hero_bottom {
        RectF::new(area.x, area.bottom() - hero_h, area.w, hero_h)
    } else {
        RectF::new(area.x, area.y, area.w, hero_h)
    };
    if remaining_count == 0 {
        return FocusLayout {
            hero_rect,
            rail_header_rect: None,
            side_rects: Vec::new(),
            rail_offset: 0,
            max_visible_side: 0,
            rail_total: 0,
            columns: 2,
        };
    }
    let rail_h = (area.h - hero_h - gap - FOCUS_RAIL_HEADER_H - FOCUS_RAIL_HEADER_GAP).max(88.0);
    let (rail_top, rail_bottom) = if opts.hero_bottom {
        (area.y, hero_rect.y - gap)
    } else {
        (hero_rect.bottom() + gap, area.bottom())
    };
    let header_y = if opts.rail_header_bottom {
        rail_bottom - FOCUS_RAIL_HEADER_H
    } else {
        rail_top
    };
    let rail_header_rect = RectF::new(area.x, header_y, area.w, FOCUS_RAIL_HEADER_H);
    let columns = 2usize;
    let card_w = ((area.w - FOCUS_COLUMN_GAP) / 2.0).floor().max(1.0);
    let vp_w = (card_w - 2.0 * FOCUS_SIDE_VP_PAD).max(48.0);
    let ideal_h = (vp_w / aspect + FOCUS_SIDE_HEADER_H + 2.0 * FOCUS_SIDE_VP_PAD).round();
    let card_h = ideal_h.clamp(88.0, (rail_h - FOCUS_RAIL_GAP).max(88.0));
    let rows_fit = (((rail_h + FOCUS_RAIL_GAP) / (card_h + FOCUS_RAIL_GAP)).floor() as usize)
        .max(1);
    let capacity = rows_fit * columns;
    let shown = remaining_count.min(capacity);
    let clamped_offset = rail_offset.min(remaining_count.saturating_sub(shown));
    let first_row_y = if opts.rail_header_bottom {
        header_y - FOCUS_RAIL_HEADER_GAP - card_h
    } else {
        header_y + FOCUS_RAIL_HEADER_H + FOCUS_RAIL_HEADER_GAP
    };
    let mut side_rects = Vec::with_capacity(shown);
    for i in 0..shown {
        let row = i / columns;
        let col = i % columns;
        let y = if opts.rail_header_bottom {
            first_row_y - row as f32 * (card_h + FOCUS_RAIL_GAP)
        } else {
            first_row_y + row as f32 * (card_h + FOCUS_RAIL_GAP)
        };
        side_rects.push(RectF::new(
            area.x + col as f32 * (card_w + FOCUS_COLUMN_GAP),
            y,
            card_w,
            card_h,
        ));
    }
    FocusLayout {
        hero_rect,
        rail_header_rect: Some(rail_header_rect),
        side_rects,
        rail_offset: clamped_offset,
        max_visible_side: capacity,
        rail_total: remaining_count,
        columns,
    }
}

/// Frozen Focus geometry for the active session. New windows fill free slots (or remain
/// reachable through scrolling once full) without resizing/moving the hero or existing cards.
/// The template is rebuilt only for explicit actions: entering Focus, filtering/searching,
/// switching hero/mode, or a workspace/DPI size change.
#[derive(Debug, Clone)]
struct FocusLayoutTemplate {
    area_x: f32,
    area_y: f32,
    area_w: f32,
    area_h: f32,
    hero_rect: RectF,
    rail_header_rect: RectF,
    rail_x: f32,
    rail_y: f32,
    /// When true, rows grow upward from `rail_y` (rail header docked at the bottom).
    rows_up: bool,
    card_w: f32,
    card_h: f32,
    columns: usize,
    capacity: usize,
    hero_extent: Option<f32>,
    rail_header_bottom: bool,
}

impl FocusLayoutTemplate {
    #[cfg_attr(not(test), allow(dead_code))]
    fn build(
        area: RectF,
        side_aspects: &[f32],
        requested_columns: usize,
        hero_aspect: f32,
        hero_side_right: bool,
        hero_bottom: bool,
    ) -> Option<Self> {
        Self::build_with_options(
            area,
            side_aspects,
            requested_columns,
            hero_aspect,
            FocusLayoutOptions {
                hero_side_right,
                hero_bottom,
                ..Default::default()
            },
        )
    }

    fn build_with_options(
        area: RectF,
        side_aspects: &[f32],
        requested_columns: usize,
        hero_aspect: f32,
        opts: FocusLayoutOptions,
    ) -> Option<Self> {
        let fl = compute_focus_layout_ext(
            area,
            side_aspects,
            0,
            requested_columns,
            hero_aspect,
            opts,
        );
        let first = *fl.side_rects.first()?;
        let header = fl.rail_header_rect?;
        let rail_h = (area.h - FOCUS_RAIL_HEADER_H - FOCUS_RAIL_HEADER_GAP).max(112.0);
        let rows_fit = (((rail_h + FOCUS_RAIL_GAP) / (first.h + FOCUS_RAIL_GAP)).floor()
            as usize)
            .max(1);
        let portrait = area.h > area.w;
        let columns = fl.columns.max(1);
        let capacity = if portrait {
            fl.max_visible_side
        } else {
            rows_fit * columns
        };
        Some(Self {
            area_x: area.x,
            area_y: area.y,
            area_w: area.w,
            area_h: area.h,
            hero_rect: fl.hero_rect,
            rail_header_rect: header,
            rail_x: header.x,
            rail_y: first.y,
            rows_up: opts.rail_header_bottom,
            card_w: first.w,
            card_h: first.h,
            columns,
            capacity,
            hero_extent: opts.hero_extent,
            rail_header_bottom: opts.rail_header_bottom,
        })
    }

    fn matches_area(&self, area: RectF) -> bool {
        (self.area_x - area.x).abs() < 0.01
            && (self.area_y - area.y).abs() < 0.01
            && (self.area_w - area.w).abs() < 0.01
            && (self.area_h - area.h).abs() < 0.01
    }

    fn matches_options(&self, opts: FocusLayoutOptions) -> bool {
        self.rail_header_bottom == opts.rail_header_bottom
            && match (self.hero_extent, opts.hero_extent) {
                (None, None) => true,
                (Some(a), Some(b)) => (a - b).abs() < 0.01,
                _ => false,
            }
    }

    fn layout(&self, remaining_count: usize, rail_offset: usize) -> FocusLayout {
        let shown = remaining_count.min(self.capacity);
        let clamped_offset = rail_offset.min(remaining_count.saturating_sub(shown));
        let mut side_rects = Vec::with_capacity(shown);
        for i in 0..shown {
            let row = i / self.columns;
            let col = i % self.columns;
            let y = if self.rows_up {
                self.rail_y - row as f32 * (self.card_h + FOCUS_RAIL_GAP)
            } else {
                self.rail_y + row as f32 * (self.card_h + FOCUS_RAIL_GAP)
            };
            side_rects.push(RectF::new(
                self.rail_x + col as f32 * (self.card_w + FOCUS_COLUMN_GAP),
                y,
                self.card_w,
                self.card_h,
            ));
        }
        FocusLayout {
            hero_rect: self.hero_rect,
            rail_header_rect: Some(self.rail_header_rect),
            side_rects,
            rail_offset: clamped_offset,
            max_visible_side: self.capacity,
            rail_total: remaining_count,
            columns: self.columns,
        }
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
    let portrait = area.h > area.w;
    match mode {
        CockpitLayoutMode::Spatial => {
            let cols = if portrait {
                // On a vertical monitor, stack up to four cards full-width (each stays a
                // comfortable landscape tile); denser sets use two columns.
                if count <= 4 { 1 } else { 2 }
            } else if count <= 2 {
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
            let aspects = vec![FOCUS_DEFAULT_ASPECT; count.saturating_sub(1)];
            let fl = compute_focus_layout(area, &aspects, 0);
            let mut rects = Vec::with_capacity(1 + fl.side_rects.len());
            rects.push(fl.hero_rect);
            rects.extend(fl.side_rects);
            rects
        }
        CockpitLayoutMode::Strip => {
            let n = count.min(3);
            if portrait {
                let row_h = ((area.h - gap * (n as f32 - 1.0)) / n as f32).floor();
                (0..n)
                    .map(|i| RectF::new(area.x, area.y + i as f32 * (row_h + gap), area.w, row_h))
                    .collect()
            } else {
                let col_w = ((area.w - gap * (n as f32 - 1.0)) / n as f32).floor();
                (0..n)
                    .map(|i| RectF::new(area.x + i as f32 * (col_w + gap), area.y, col_w, area.h))
                    .collect()
            }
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

/// Stable confinement-map owner id for a secondary monitor (primary Stage Wall uses 0).
fn stage_owner_for_monitor(monitor: ScreenRect) -> usize {
    let x = (monitor.left as i64 as u64) & 0xffff_ffff;
    let y = (monitor.top as i64 as u64) & 0xffff_ffff;
    (((x << 32) | y).wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize) | 1
}

fn rect_overlap_area(a: ScreenRect, b: ScreenRect) -> i64 {
    let w = a.right.min(b.right) - a.left.max(b.left);
    let h = a.bottom.min(b.bottom) - a.top.max(b.top);
    if w <= 0 || h <= 0 {
        0
    } else {
        i64::from(w) * i64::from(h)
    }
}

/// Assigns a window by the part of it that is actually visible on a monitor. A window dragged
/// towards the right/top edge can keep its centre outside every monitor while a substantial
/// portion of it is still on-screen; centre-only ownership used to make such windows disappear
/// from every Stage Wall when multi-display mode was enabled.
///
/// Equal overlaps break the tie by the centre distance to each monitor, then by stable monitor
/// order, so every cockpit agrees on exactly one owner for a straddling window.
fn best_visible_monitor(rect: ScreenRect, monitors: &[ScreenRect]) -> Option<usize> {
    let cx = i64::from(rect.left) + i64::from(rect.width()) / 2;
    let cy = i64::from(rect.top) + i64::from(rect.height()) / 2;
    monitors
        .iter()
        .enumerate()
        .filter_map(|(idx, monitor)| {
            let area = rect_overlap_area(rect, *monitor);
            if area == 0 {
                return None;
            }
            let mx = i64::from(monitor.left) + i64::from(monitor.width()) / 2;
            let my = i64::from(monitor.top) + i64::from(monitor.height()) / 2;
            let dx = cx - mx;
            let dy = cy - my;
            Some((idx, area, dx * dx + dy * dy))
        })
        .max_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.0.cmp(&a.0))
        })
        .map(|(idx, _, _)| idx)
}

/// True when the window's largest visible overlap belongs to a different monitor than the
/// cockpit's own monitor. Used after a user drag to distinguish a cross-display release from
/// a same-display move that should still be clamped into the golden slot.
#[cfg(test)]
fn window_drop_on_other_monitor(
    window_rect: ScreenRect,
    owner_monitor: ScreenRect,
    monitors: &[ScreenRect],
) -> bool {
    best_visible_monitor(window_rect, monitors)
        .and_then(|owner| monitors.get(owner))
        .is_some_and(|monitor| *monitor != owner_monitor)
}

fn window_rect_on_monitor(
    window_rect: ScreenRect,
    owner_monitor: ScreenRect,
    monitors: &[ScreenRect],
) -> bool {
    best_visible_monitor(window_rect, monitors)
        .and_then(|owner| monitors.get(owner))
        .is_some_and(|monitor| *monitor == owner_monitor)
}

/// Snapshot-based ownership check. Minimized windows are parked off-screen by Windows,
/// so their restore rectangle is the only trustworthy monitor owner. A rectangle with no
/// visible overlap belongs to no monitor (same as the geometry filter).
fn window_info_on_monitor(
    win: &WindowInfo,
    owner_monitor: ScreenRect,
    monitors: &[ScreenRect],
) -> bool {
    let rect = if win.minimized {
        window_restore_rect(win.hwnd)
    } else {
        win.rect
    };
    rect.is_some_and(|rect| window_rect_on_monitor(rect, owner_monitor, monitors))
}

/// Smallest row-aligned rail offset that reveals `last_new`, or `current` when it is already in
/// the viewport. Used only when a newly discovered window would otherwise sit below the fold.
fn focus_offset_to_reveal(
    current: usize,
    last_new: usize,
    shown: usize,
    columns: usize,
    total: usize,
) -> usize {
    if shown == 0 || last_new < current.saturating_add(shown) {
        return current;
    }
    let step = columns.max(1);
    let want = last_new + 1 - shown;
    let max_offset = total.saturating_sub(shown);
    ((want + step - 1) / step * step).min(max_offset)
}

/// One physical display as Stage Wall sees it. `id` is stable across resolution moves on the
/// same display output and is the key persisted in custom chain rules; `label` is the live
/// per-arrangement name shown in Settings (主屏 / 副屏 N).
#[derive(Debug, Clone, PartialEq)]
pub struct StageDisplaySlot {
    pub rect: ScreenRect,
    pub id: String,
    pub label: String,
    pub is_primary: bool,
}

/// Enumerates display slots (primary first, then sorted secondaries) and assigns each a stable
/// Windows display-source id, with deterministic slot fallbacks if Windows ever omits a name.
pub fn stage_display_slots() -> Vec<StageDisplaySlot> {
    let (primary, secondaries) = stage_display_targets();
    let devices = monitor_device_names();
    let mut used = HashSet::<String>::new();
    let mut slots = Vec::with_capacity(secondaries.len() + 1);
    for (index, (rect, is_primary, label)) in std::iter::once((primary, true, "主屏".to_string()))
        .chain(
            secondaries
                .into_iter()
                .enumerate()
                .map(|(i, rect)| (rect, false, format!("副屏 {}", i + 1))),
        )
        .enumerate()
    {
        let device = devices
            .iter()
            .find(|(candidate, _)| *candidate == rect)
            .map(|(_, name)| name.trim().trim_end_matches('\0').to_string())
            .filter(|name| !name.is_empty());
        let preferred = device.map_or_else(
            || {
                if is_primary {
                    "slot:primary".to_string()
                } else {
                    format!("slot:secondary:{}", index)
                }
            },
            |name| format!("display:{name}"),
        );
        let id = if used.insert(preferred.clone()) {
            preferred
        } else {
            format!("slot:{index}")
        };
        used.insert(id.clone());
        slots.push(StageDisplaySlot {
            rect,
            id,
            label,
            is_primary,
        });
    }
    slots
}

/// Physical display targets for independent Stage Wall launch controls.
pub fn stage_display_targets() -> (ScreenRect, Vec<ScreenRect>) {
    let (primary, _) = get_primary_monitor_rects();
    let mut secondaries: Vec<ScreenRect> = secondary_monitor_rects(false, false)
        .into_iter()
        .map(|(rect, _)| rect)
        .filter(|rect| *rect != primary)
        .collect();
    secondaries.sort_by_key(|m| (m.left, m.top, m.right, m.bottom));
    secondaries.dedup();
    (primary, secondaries)
}

/// Physical monitor rectangles as Stage Wall sees them (primary first, then secondaries).
/// Queried once per window-list reduction instead of once per card.
fn stage_monitor_rects() -> Vec<ScreenRect> {
    let (primary, secondaries) = stage_display_targets();
    let mut monitors = Vec::with_capacity(secondaries.len() + 1);
    monitors.push(primary);
    monitors.extend(secondaries);
    monitors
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
    screen_left: i32,
    screen_top: i32,
    screen_w: i32,
    screen_h: i32,
    secondary: bool,
    filter_to_monitor: bool,
    stage_owner: usize,
    transfer_target: Option<ScreenRect>,
    /// Window just handed to this cockpit: surface it immediately instead of leaving it
    /// below the frozen rail/page viewport where the user might think nothing arrived.
    pending_reveal_hwnd: Option<isize>,
    /// A move is asynchronous (`WPF_ASYNCWINDOWPLACEMENT`); an initial post-move snapshot
    /// can briefly omit the window. Keep the reveal request across that gap for a bounded
    /// interval instead of immediately demoting it back into an existing full rail.
    pending_reveal_until: Option<Instant>,
    /// Windows explicitly sent to another cockpit; hidden here until the OS snapshot shows
    /// them centred on the target monitor (prevents the source wall grabbing them back).
    handoff_out: HashSet<isize>,
    /// Real windows the user pulled out of a Stage slot onto another display. They stay out of
    /// this cockpit's automatic mounting while they are away (even for the primary-only wall,
    /// which otherwise owns every desktop window) and are re-eligible when they come back.
    user_released: HashSet<isize>,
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
    /// Background-resident chat entries rendered as top-bar wake icons only.
    background_chat_apps: Vec<BackgroundChatApp>,
    /// Logical screen rects of the top-bar background wake icons from the last render.
    bg_icon_hits: Vec<(RectF, String)>,
    last_bg_chat_scan_sig: u64,
    last_bg_chat_scan_at: Option<Instant>,
    /// Tray item whose native hover popup is currently forwarded from a Stage Wall top icon.
    hover_tray_item: Option<TrayAppItem>,
    hover_tray_pulse_at: Option<Instant>,
    requested_icons: HashSet<String>,
    pending_activate_hwnd: Option<isize>,
    search_query: String,
    search_focused: bool,
    ime_preedit: String,
    selected_hwnd: isize,
    focused_hero_hwnd: isize,
    focus_rail_offset: usize,
    focus_template: Option<FocusLayoutTemplate>,
    focus_double_columns: bool,
    focus_hero_right: bool,
    focus_hero_bottom: bool,
    focus_hud_bottom: bool,
    focus_rail_header_bottom: bool,
    focus_hero_width_ratio: f32,
    focus_hero_height_ratio: f32,
    focus_hero_width_locked: bool,
    focus_hero_height_locked: bool,
    focus_resize_drag: Option<FocusResizeDrag>,
    /// Hit rect of the boundary resize grip from the last render (double-click resets auto size).
    focus_grip_hit: Option<RectF>,
    pinned_order: Vec<isize>,
    /// Session-frozen window order so clicking real windows never re-sorts or swaps columns!
    session_order: Vec<isize>,
    cropped_hwnds: HashSet<isize>,
    /// Minimized-card preview requests already sent in this open session. Cleared when the
    /// window is restored so a later minimize can fetch a fresh frame if the cache is empty.
    preview_cards: HashMap<isize, PreviewCard>,
    live_preview: Option<macdesk_win32::window_preview::StageLivePreview>,
    auto_live: HashMap<isize, macdesk_win32::window_preview::StageLivePreview>,
    // Remember failures and explicit user actions until the card leaves the viewport.
    auto_suppressed: HashMap<isize, u32>,
    auto_attempted: HashSet<(isize, u32)>,
    /// Consecutive failed temporary-restore attempts per (hwnd, pid) plus the earliest time a
    /// retry may start again. Bounded: a transient failure (window not yet shown, DWM busy,
    /// layout change) must never permanently disable a live preview for the rest of the session.
    auto_failures: HashMap<(isize, u32), (u8, Instant)>,
    /// Minimized Chromium/Electron cards whose restore rect this cockpit cannot cover (or whose
    /// DWM lease kept failing). The worker restores those sources hidden-in-place (alpha-0
    /// layered) and streams WGC frames shown directly inside the card while listed here.
    hidden_live_wanted: HashMap<isize, u32>,
    hidden_live_frames: HashMap<isize, windows::Win32::Graphics::Direct2D::ID2D1Bitmap1>,
    reflow_policy: Option<(CockpitLayoutMode, Vec<String>)>,
    auto_retry: Option<(Instant, u8)>,
    hits: Vec<(RectF, CockpitHit)>,
    card_viewports: Vec<(RectF, isize)>,
    card_headers: Vec<(RectF, isize)>,
    hover_pos: Option<(f32, f32)>,
    last_hover_sig: Option<(u8, usize)>,
    last_hover_paint_at: Instant,
    hover_repaint_due: Option<Instant>,
    /// A live window could not be placed this frame (restore animation/DWM cloak). Retry
    /// with bounded backoff without misclassifying it as a permanent UIPI fallback.
    mount_retry_at: Option<Instant>,
    mount_retry_attempts: u32,
    /// While real windows are mounted, wake periodically to verify their live state even
    /// if no window scan was published (e.g. another app cleared WS_EX_TOPMOST or a native
    /// minimize animation completed without a fresh signature). 4Hz only while mounted.
    mount_health_at: Option<Instant>,
    /// When every mounted window last passed the live slot check (fed by `tick` and by
    /// `reconcile_real_windows`). `None` forces the next reconcile to re-verify.
    mount_verified_at: Option<Instant>,
    /// Invisible DWM border insets measured when each real window was mounted. Reused by the
    /// async geometry-only fast path so dragging a card does not re-query DWM every frame.
    mounted_insets: HashMap<isize, (i32, i32, i32, i32)>,
    /// Bounded DWM geometry settle schedule (see `schedule_dwm_refresh`).
    dwm_refresh_at: Option<Instant>,
    dwm_refresh_passes_left: u8,
    /// Thumbnail slots of the last rendered Stage frame. Deferred outgoing-hero restores
    /// reuse these to refresh DWM geometry immediately without repainting the whole stage.
    /// Short DWM-only retries after a deferred release changes a source's real size.
    /// Source windows currently shown via DWM thumbnails, and a signature of their rects so
    /// an external resize can invalidate cached source geometry without polling every frame.
    rendered_live_hwnds: HashSet<isize>,
    dwm_source_sig: u64,
    /// Snapshots of no-longer-desired real windows released from the cockpit logically in this
    /// frame. They are physically restored only after the next Stage frame commits, so the
    /// outgoing hero stays underneath the incoming one until the new header/layout is on screen.
    pending_real_releases: Vec<RealWindowSnapshot>,
    /// Strip-mode real windows placed at their final slot below the cockpit, waiting for the
    /// new Stage frame to commit before being promoted into the topmost band:
    /// `(hwnd, no_activate, allow_foreground)`.
    pending_real_promotions: Vec<(isize, bool, bool)>,
    /// Window whose promotion should foreground it after commit (clicking a Strip card).
    pending_real_activation: Option<isize>,
    /// Strip wheel scrolling accumulates notches for a brief settle window before one
    /// whole-page swap, so a burst of wheel events never triggers repeated real-window remounts.
    strip_wheel_pending: i32,
    strip_wheel_due: Option<Instant>,
    /// When each auto-live source was first observed restored; the card stays `LivePending`
    /// until the short restore-animation settle hold elapses.
    live_ready_at: HashMap<isize, Instant>,
    /// Low-volume diagnostics drained by `main` into the stage log scope.
    pending_diag: Vec<String>,
    last_diag_sig: u64,
    last_diag_at: Instant,
    scroll_offset: usize,
    pub dirty: bool,
    /// Per-frame timing split of the last `render` (microseconds). The host adds the
    /// DComp commit time after calling `render`, so slow frames can be attributed
    /// without guessing whether drawing, DWM sync, reconcile or commit blocked.
    last_render_timing: StageRenderTiming,
}

/// Wall-clock cost of one Stage Wall render, split into the phases that can block the UI thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct StageRenderTiming {
    pub total_us: u64,
    pub prep_us: u64,
    /// Entire `ComposedWindow::render` (D2D draw, EndDraw and swap-chain Present).
    pub canvas_us: u64,
    /// Just the `GlassCanvas` draw closure (commands issued, before EndDraw/Present).
    pub canvas_draw_us: u64,
    pub dwm_sync_us: u64,
    pub reconcile_us: u64,
    /// Filled in by the caller after `GpuDevice::commit_composition`.
    pub commit_us: u64,
}

/// Builds the ordered top-bar wake list in v1.7.2's chat-app order.
/// Single-window clients (Discord, WeChat, ...) drop their icon once a visible window exists.
/// Multi-window clients (QQ) keep it while running, because every click is an entry point for
/// another conversation window. Ordinary tray utilities are never eligible.
fn merge_background_chat_apps(
    visible_windows: &[WindowInfo],
    hidden_apps: Vec<BackgroundChatApp>,
    tray_items: &[TrayAppItem],
) -> Vec<BackgroundChatApp> {
    let visible_groups: HashSet<&'static str> = visible_windows
        .iter()
        .filter_map(|w| stage_tray_wake_chat(&w.exe_path).map(|(group, _)| group))
        .collect();
    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut out: Vec<BackgroundChatApp> = Vec::new();

    for app in hidden_apps {
        let Some((group, app_name)) = stage_tray_wake_chat(&app.exe_path) else {
            continue;
        };
        let hidden_by_visible_window = visible_groups.contains(group)
            && !stage_tray_wake_keeps_icon_with_visible_window(group);
        if hidden_by_visible_window || !seen.insert(group) {
            continue;
        }
        out.push(BackgroundChatApp {
            group,
            app_name,
            exe_path: app.exe_path,
        });
    }
    // Fallback via live tray items for clients that destroy their HWND on close-to-tray
    // (e.g. QQ NT / Weixin 4.0).
    for item in tray_items {
        if item.is_system || item.exe_path.is_empty() {
            continue;
        }
        let Some((group, app_name)) = stage_tray_wake_chat(&item.exe_path) else {
            continue;
        };
        let hidden_by_visible_window = visible_groups.contains(group)
            && !stage_tray_wake_keeps_icon_with_visible_window(group);
        if hidden_by_visible_window || !seen.insert(group) {
            continue;
        }
        out.push(BackgroundChatApp {
            group,
            app_name,
            exe_path: item.exe_path.clone(),
        });
    }
    // QQ can have only visible chat windows (its hidden main window is not always listed
    // and the tray entry may be absent). It is still running and still needs an icon to open
    // the next window, so visible data itself is a valid source for persistent groups.
    for win in visible_windows {
        let Some((group, app_name)) = stage_tray_wake_chat(&win.exe_path) else {
            continue;
        };
        if !stage_tray_wake_keeps_icon_with_visible_window(group)
            || win.exe_path.is_empty()
            || !seen.insert(group)
        {
            continue;
        }
        out.push(BackgroundChatApp {
            group,
            app_name,
            exe_path: win.exe_path.clone(),
        });
    }
    out.sort_by_key(|app| stage_tray_wake_rank(app.group));
    out
}

impl Drop for StageWallView {
    fn drop(&mut self) {
        self.restore_all_real_windows();
    }
}

/// Case-insensitive single-entry match against an executable path. Entries may be bare
/// process names (`discord.exe`) or full/relative paths with separators; blanks never match.
pub(crate) fn resize_blacklist_entry_matches_exe(exe_path: &str, entry: &str) -> bool {
    let raw = exe_path.trim();
    let rule = entry.trim().replace('/', "\\").to_ascii_lowercase();
    if raw.is_empty() || rule.is_empty() {
        return false;
    }
    let full = raw.replace('/', "\\").to_ascii_lowercase();
    let exe = full.rsplit('\\').next().unwrap_or("");
    if rule.contains('\\') {
        full == rule || full.ends_with(&format!("\\{rule}"))
    } else {
        exe == rule
    }
}

/// Case-insensitive process-name or executable-path match against the experimental reflow
/// blacklist.
fn resize_blacklist_matches(win: &WindowInfo, blacklist: &[String]) -> bool {
    !win.exe_path.trim().is_empty()
        && blacklist
            .iter()
            .any(|entry| resize_blacklist_entry_matches_exe(&win.exe_path, entry))
}

/// Hover-only stage repaints can run at up to ~22 Hz. Reuse the last successful live
/// mounted-window verification for this long instead of re-issuing the cross-process
/// IsWindow/IsIconic/GetWindowRect/GetWindowLongPtr/DwmGetWindowAttribute bundle per window.
/// The 250 ms `mount_health_at` tick keeps this stamp fresh while windows stay healthy.
const MOUNT_VERIFY_TRUST: Duration = Duration::from_millis(450);
/// How many minimized cards may launch their temporary restore in one render. Each launch
/// wakes a real app (and with reflow also resizes it to the card aspect), so a large page
/// would otherwise restore every window at once. Further launches happen on the existing
/// 50 ms→800 ms retry ticks until the page is covered.
const AUTO_LIVE_STARTS_PER_RENDER: usize = 2;
/// Retry ticks granted to a live-preview lease to become DWM-live after the last launch
/// wave. Without a hard stop, a stuck app would keep the whole cockpit rendering forever.
const AUTO_LIVE_MAX_WAIT_ATTEMPTS: u8 = 6;
/// Total temporary-restore attempts per window before the DWM lease path gives up for this
/// view state. Each failed lease is retried with backoff (400ms, 800ms); Chromium/Electron
/// cards that still cannot become DWM-live fall back to the hidden WGC frame path.
const AUTO_LIVE_MAX_ATTEMPTS: u8 = 3;

/// What to do after a temporary-restore lease ended before becoming DWM-live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoLeaseFailure {
    RetryAfter(Duration),
    GiveUp,
}

/// `previous_failures` is the count already recorded before this failure (0 for the first).
fn auto_lease_failure_policy(previous_failures: u8) -> AutoLeaseFailure {
    let count = previous_failures.saturating_add(1);
    if count >= AUTO_LIVE_MAX_ATTEMPTS {
        AutoLeaseFailure::GiveUp
    } else {
        // 400ms then 800ms: both fit inside the 50→1600ms DWM-settle retry cadence.
        AutoLeaseFailure::RetryAfter(Duration::from_millis(400u64 << (count - 1).min(1)))
    }
}
/// A mount that stays `Deferred` (restore animation / DWM cloak) must not retry forever
/// at 640 ms and force a full cockpit render every time. After this many backoff rounds,
/// the card falls back to the DWM/thumbnail path until the user clicks it again.
const MOUNT_RETRY_MAX_ATTEMPTS: u32 = 5;
/// A newly live source may still be finishing its temporary restore / DWM animation when the
/// first thumbnail properties are applied. Keep a bounded refresh schedule alive so the
/// transient geometry is re-measured even if the cockpit would otherwise stop rendering.
const DWM_SETTLE_FIRST_REFRESH_MS: u64 = 140;
const DWM_SETTLE_RETRY_MS: u64 = 240;
const DWM_SETTLE_REFRESH_PASSES: u8 = 3;
/// Strip is a 3-column page surface: wait this long after the last wheel notch, then advance
/// a whole page once instead of remounting a new real window for every individual notch.
const STRIP_WHEEL_SETTLE_MS: u64 = 70;

/// After an auto-live lease restores a source, wait briefly before binding a DWM thumbnail.
/// Binding during the restore animation can capture a taskbar-sized mid-animation surface
/// (the small "window with shadow" frame in the card).
const LIVE_RESTORE_SETTLE_HOLD: Duration = Duration::from_millis(220);
impl StageWallView {
    pub fn new(screen_w: i32, screen_h: i32) -> anyhow::Result<Self> {
        Self::new_at(screen_w, screen_h, None)
    }

    /// Creates a Stage Wall cockpit bound to a secondary monitor's physical rectangle.
    pub fn new_for_monitor(monitor: ScreenRect) -> anyhow::Result<Self> {
        Self::new_at(
            monitor.width().max(640),
            monitor.height().max(480),
            Some(monitor),
        )
    }

    fn new_at(screen_w: i32, screen_h: i32, monitor: Option<ScreenRect>) -> anyhow::Result<Self> {
        let secondary = monitor.is_some();
        let (x, y) = monitor.map_or((0, 0), |m| {
            (m.left + m.width() / 2, m.top + m.height() / 2)
        });
        let mut win = ComposedWindow::new(
            if secondary {
                "MacDesk Stage Wall Cockpit (Secondary)"
            } else {
                "MacDesk Stage Wall Cockpit"
            },
            WindowSpec {
                x,
                y,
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
        let (screen_left, screen_top) = monitor.map_or((0, 0), |m| (m.left, m.top));
        if let Some(m) = monitor {
            win.refresh_dpi_scale();
            let dpi = win.dpi_scale.max(0.5);
            let lw = (screen_w as f32 / dpi).round() as i32;
            let lh = (screen_h as f32 / dpi).round() as i32;
            win.set_bounds(m.left, m.top, lw, lh);
        }
        Ok(Self {
            dwm_thumbs: DwmThumbManager::default(),
            win,
            open: false,
            needs_front: false,
            needs_z_sync: false,
            screen_left,
            screen_top,
            screen_w,
            screen_h,
            secondary,
            filter_to_monitor: secondary,
            stage_owner: monitor.map_or(0, stage_owner_for_monitor),
            transfer_target: None,
            pending_reveal_hwnd: None,
            pending_reveal_until: None,
            handoff_out: HashSet::new(),
            user_released: HashSet::new(),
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
            background_chat_apps: Vec::new(),
            bg_icon_hits: Vec::new(),
            last_bg_chat_scan_sig: 0,
            last_bg_chat_scan_at: None,
            hover_tray_item: None,
            hover_tray_pulse_at: None,
            requested_icons: HashSet::new(),
            pending_activate_hwnd: None,
            search_query: String::new(),
            search_focused: false,
            ime_preedit: String::new(),
            selected_hwnd: 0,
            focused_hero_hwnd: 0,
            focus_rail_offset: 0,
            focus_template: None,
            focus_double_columns: false,
            focus_hero_right: false,
            focus_hero_bottom: false,
            focus_hud_bottom: false,
            focus_rail_header_bottom: false,
            focus_hero_width_ratio: 0.0,
            focus_hero_height_ratio: 0.0,
            focus_hero_width_locked: false,
            focus_hero_height_locked: false,
            focus_resize_drag: None,
            focus_grip_hit: None,
            pinned_order: Vec::new(),
            session_order: Vec::new(),
            cropped_hwnds: HashSet::new(),
            preview_cards: HashMap::new(),
            live_preview: None,
            auto_live: HashMap::new(),
            auto_suppressed: HashMap::new(),
            auto_attempted: HashSet::new(),
            auto_failures: HashMap::new(),
            hidden_live_wanted: HashMap::new(),
            hidden_live_frames: HashMap::new(),
            reflow_policy: None,
            auto_retry: None,
            hits: Vec::new(),
            card_viewports: Vec::new(),
            card_headers: Vec::new(),
            hover_pos: None,
            last_hover_sig: None,
            last_hover_paint_at: Instant::now() - Duration::from_secs(1),
            hover_repaint_due: None,
            mount_retry_at: None,
            mount_retry_attempts: 0,
            mount_health_at: None,
            mount_verified_at: None,
            mounted_insets: HashMap::new(),
            dwm_refresh_at: None,
            dwm_refresh_passes_left: 0,
            rendered_live_hwnds: HashSet::new(),
            dwm_source_sig: 0,
            pending_real_releases: Vec::new(),
            pending_real_promotions: Vec::new(),
            pending_real_activation: None,
            strip_wheel_pending: 0,
            strip_wheel_due: None,
            live_ready_at: HashMap::new(),
            pending_diag: Vec::new(),
            last_diag_sig: 0,
            last_diag_at: Instant::now() - Duration::from_secs(1),
            scroll_offset: 0,
            dirty: false,
            last_render_timing: StageRenderTiming::default(),
        })
    }

    pub fn last_render_timing(&self) -> StageRenderTiming {
        self.last_render_timing
    }

    /// Host-side DComp commit is outside this view; record it on the frame it belongs to.
    pub fn note_render_commit(&mut self, commit_us: u64) {
        self.last_render_timing.commit_us = commit_us;
    }

    pub fn clear_previews(&mut self) {
        self.preview_cards.clear();
        self.live_preview = None;
        self.auto_live.clear();
        self.auto_attempted.clear();
        self.auto_failures.clear();
        self.hidden_live_wanted.clear();
        self.hidden_live_frames.clear();
        self.auto_retry = None;
        self.mount_verified_at = None;
        self.rendered_live_hwnds.clear();
        self.dwm_source_sig = 0;
        self.live_ready_at.clear();
        self.dwm_refresh_at = None;
        self.dwm_refresh_passes_left = 0;
        self.dirty |= self.open;
    }

    /// Any externally-driven repaint (window scan, drag end, mode/config change) should
    /// re-verify mounted windows instead of trusting the hover-repaint cache.
    pub fn invalidate_mount_verify(&mut self) {
        self.mount_verified_at = None;
    }

    /// Drain diagnostics collected by the last render(s) so the host can write them through
    /// the normal logger (views do not own a logger handle).
    pub fn take_diagnostics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_diag)
    }

    /// Drain any still-pending deferred physical restores. Normal hero switches restore
    /// synchronously inside `reconcile_real_windows` before `sync_slots_ex` and commit; this
    /// remains as the safety drain for `close`/`restore_all_real_windows` and explicit deferrals.
    /// Also runs after `commit_composition()` to promote Strip windows that were prepared below
    /// the cockpit while the new frame was being built.
    pub fn flush_deferred_releases(&mut self) {
        for snap in self.pending_real_releases.drain(..) {
            restore_real_window_snapshot(snap);
        }
        let pending = std::mem::take(&mut self.pending_real_promotions);
        if pending.is_empty() {
            self.pending_real_activation = None;
            return;
        }
        let mut failed = Vec::new();
        let mut promoted_any = false;
        for (hwnd, no_activate, allow_foreground) in pending {
            if !self.mounted_rects.contains_key(&hwnd)
                || !self.original_snapshots.contains_key(&hwnd)
            {
                continue;
            }
            if macdesk_win32::windows::promote_prepared_real_window_in_stage(
                hwnd,
                no_activate,
                allow_foreground,
            ) {
                promoted_any = true;
            } else {
                failed.push(hwnd);
            }
        }
        if let Some(hwnd) = self.pending_real_activation.take() {
            if self.mounted_rects.contains_key(&hwnd) {
                let _ = focus_window(hwnd);
            }
        }
        let all_ok = failed.is_empty();
        for hwnd in failed {
            self.restore_single_real_window(hwnd);
            self.uipi_fallback_hwnds.insert(hwnd);
            self.dirty = true;
        }
        if !self.mounted_order.is_empty() {
            sync_stage_below_real_windows(self.win.hwnd_isize(), &self.mounted_order);
        }
        if promoted_any && all_ok {
            self.mount_verified_at = Some(Instant::now());
        }
    }

    /// Re-measure DWM source geometry a few times after a transition that can change a live
    /// source's size/frame (layout switch, card resize end, lease restore, external resize).
    /// Each scheduled pass invalidates the geometry cache and requests exactly one render;
    /// the stage then returns to idle, so this never becomes per-frame polling.
    fn schedule_dwm_refresh(&mut self) {
        self.dwm_refresh_at = Some(Instant::now() + Duration::from_millis(DWM_SETTLE_FIRST_REFRESH_MS));
        self.dwm_refresh_passes_left = self.dwm_refresh_passes_left.max(DWM_SETTLE_REFRESH_PASSES);
    }

    fn cancel_dwm_refresh(&mut self) {
        self.dwm_refresh_at = None;
        self.dwm_refresh_passes_left = 0;
    }

    fn minimize_card(&mut self, hwnd: isize, snap: &AppSnapshot, actions: &mut Vec<AppAction>) {
        if let Some(win) = snap.windows.iter().find(|w| w.hwnd == hwnd) {
            self.auto_suppressed.insert(hwnd, win.pid);
        }
        self.auto_failures.retain(|&(h, _), _| h != hwnd);
        self.auto_attempted.retain(|&(h, _)| h != hwnd);
        self.restore_single_real_window(hwnd);
        // A temporary source was already minimized before preview. Let its worker
        // restore the saved placement, including the pre-reflow normal rectangle.
        if self.auto_live.remove(&hwnd).is_none() {
            self.take_preview(hwnd);
            actions.push(AppAction::MinimizeWindow(hwnd));
        }
    }

    fn take_preview(&mut self, hwnd: isize) {
        if let Some(live) = self.auto_live.remove(&hwnd) {
            live.take_over();
        }
        if self.live_preview.as_ref().is_some_and(|live| live.hwnd == hwnd) {
            self.live_preview.take().unwrap().take_over();
        }
    }

    fn sync_auto_live(&mut self, enabled: bool, visible: &[&WindowInfo], real: &HashSet<isize>,
        card_rects: &[RectF], mut waiting: bool,
    ) {
        if !enabled {
            self.auto_live.clear();
            self.auto_attempted.clear();
            self.auto_failures.clear();
            self.auto_retry = None;
            return;
        }
        let eligible = |hwnd: isize, pid: u32| {
            !self.native_paths.contains_key(&hwnd)
                && visible.iter().any(|w| w.hwnd == hwnd && w.pid == pid)
        };
        self.auto_failures.retain(|&(hwnd, pid), _| eligible(hwnd, pid) && !real.contains(&hwnd));
        self.auto_attempted.retain(|&(hwnd, pid)| eligible(hwnd, pid) && !real.contains(&hwnd));
        let now = Instant::now();
        // A lease that finishes before its DWM thumbnail becomes live (source not yet
        // visible, a failed restore, DWM busy …) is retried a bounded number of times with
        // backoff. Previously the first launch inserted the window into `auto_attempted`
        // forever, so one transient failure left that card on its placeholder for the whole
        // cockpit session (observed for minimized Chrome and on the first open frame).
        let mut died: Vec<isize> = Vec::new();
        self.auto_live.retain(|&hwnd, live| {
            let keep = eligible(hwnd, live.pid) && !live.finished();
            if !keep {
                died.push(hwnd);
            }
            keep
        });
        for hwnd in died {
            if real.contains(&hwnd) {
                continue;
            }
            let Some(win) = visible.iter().find(|w| w.hwnd == hwnd) else {
                continue;
            };
            let (id, pid) = (win.hwnd, win.pid);
            if self.auto_suppressed.get(&id) == Some(&pid) {
                continue;
            }
            let previous = self.auto_failures.get(&(id, pid)).map_or(0, |(c, _)| *c);
            match auto_lease_failure_policy(previous) {
                AutoLeaseFailure::GiveUp => {
                    self.auto_failures.remove(&(id, pid));
                    self.auto_attempted.insert((id, pid));
                }
                AutoLeaseFailure::RetryAfter(delay) => {
                    self.auto_failures.insert((id, pid), (previous.saturating_add(1), now + delay));
                }
            }
        }
        let mut launched = 0usize;
        for (idx, win) in visible.iter().enumerate() {
            let (id, pid) = (win.hwnd, win.pid);
            if self.auto_suppressed.get(&id) == Some(&pid) || id <= 0 || pid == 0 || real.contains(&id) || self.uipi_fallback_hwnds.contains(&id)
                || self.original_snapshots.contains_key(&id)
                || self.native_paths.contains_key(&id) || self.auto_live.contains_key(&id)
                || self.live_preview.as_ref().is_some_and(|live| live.hwnd == id)
                || self.auto_attempted.contains(&(id, pid))
            {
                continue;
            }
            // This cockpit's topmost surface can only hide a temporary restore on its own
            // monitor. Sources restoring elsewhere (e.g. a minimized Chrome on the secondary
            // display while only the primary cockpit is open) are served by the hidden-in-
            // place WGC path instead of a lease that `covered_source` would reject.
            if !self.stage_covers_restore_rect(id) {
                continue;
            }
            if macdesk_win32::window_preview::offscreen_preview_active(id) {
                continue;
            }
            if let Some(&(_, at)) = self.auto_failures.get(&(id, pid)) {
                if at > now {
                    waiting = true;
                    continue;
                }
                self.auto_failures.remove(&(id, pid));
            }
            if macdesk_win32::window_preview::StageLivePreview::busy(id) {
                waiting = true;
                continue;
            }
            if !macdesk_win32::windows::is_window_minimized(id) { continue; }
            if launched >= AUTO_LIVE_STARTS_PER_RENDER {
                // More eligible cards remain: keep the retry loop alive so the next
                // 50ms→800ms tick launches the next small wave instead of waking every
                // minimized app in the same frame.
                waiting = true;
                continue;
            }
            let aspect = self.reflow_policy.as_ref()
                .filter(|(_, blocked)| !resize_blacklist_matches(win, blocked))
                .and_then(|_| card_rects.get(idx))
                .map(|card| {
                    let side = self.layout_mode == CockpitLayoutMode::Focus && idx > 0;
                    let header = if side { FOCUS_SIDE_HEADER_H } else { 34.0 };
                    let pad = if side { FOCUS_SIDE_VP_PAD } else { 6.0 };
                    ((card.w - pad * 2.0).max(1.0) / (card.h - header - pad * 2.0).max(48.0))
                        .clamp(0.35, 5.0)
                });
            if let Some(live) = macdesk_win32::window_preview::StageLivePreview::start_auto(
                self.win.hwnd_isize(), id, pid, aspect,
            ) {
                self.auto_live.insert(id, live);
                launched += 1;
            } else {
                waiting = true;
            }
        }
        // ShowWindow is asynchronous to this UI thread. Allow a short handoff
        // from the previous viewport even if the scan signature never changes.
        waiting |= self.auto_live.keys().any(|&id| !self.dwm_thumbs.is_live(id));
        waiting |= self.auto_failures.values().any(|(_, at)| *at > now);
        if !waiting {
            self.auto_retry = None;
        } else {
            let (mut due, mut attempts) = self.auto_retry.unwrap_or((now, 0));
            if launched > 0 {
                // A fresh wave is progress: restart the wait budget for DWM settle.
                due = now;
                attempts = 0;
            }
            if due <= now && attempts < AUTO_LIVE_MAX_WAIT_ATTEMPTS {
                let delay = 50u64 << attempts.min(4);
                self.auto_retry = Some((now + Duration::from_millis(delay), attempts + 1));
            }
        }
    }

    pub fn wants_preview(&self, hwnd: isize, pid: u32) -> bool {
        self.open && self.preview_cards.get(&hwnd).is_some_and(|card| card.request.pid == pid)
    }

    pub fn wants_capture(&self, hwnd: isize, request: &std::sync::Arc<StageCapture>) -> bool {
        self.open && self.preview_cards.get(&hwnd)
            .is_some_and(|card| std::sync::Arc::ptr_eq(&card.request, request))
    }

    pub fn receive_preview(&mut self, hwnd: isize, pid: u32, bitmap: &windows::Win32::Graphics::Direct2D::ID2D1Bitmap1) {
        if self.wants_preview(hwnd, pid) {
            let card = self.preview_cards.get_mut(&hwnd).unwrap();
            // A delayed Dock cache hit must not downgrade an already sharp card.
            if let Some(old) = &card.frame {
                let (a, b) = unsafe { (old.GetPixelSize(), bitmap.GetPixelSize()) };
                if a.width * a.height >= b.width * b.height { return; }
            }
            card.frame = Some(bitmap.clone());
            self.dirty = true;
        }
    }

    /// True when this cockpit's topmost window fully covers the minimized source's restore
    /// rect, so temporarily restoring it for a DWM thumbnail cannot expose it to the user.
    /// Windows restore on another monitor (e.g. a secondary-screen Chrome while only the
    /// primary cockpit is open) must use the hidden-in-place WGC path instead.
    fn stage_covers_restore_rect(&self, hwnd: isize) -> bool {
        stage_restore_rect_covered(self.monitor_rect(), hwnd)
    }

    /// The hidden-live cards this cockpit currently wants, drained by the host so it can keep
    /// the worker's hidden-in-place capture threads in sync.
    pub fn hidden_live_wanted(&self) -> &HashMap<isize, u32> {
        &self.hidden_live_wanted
    }

    pub fn wants_hidden_live(&self, hwnd: isize, pid: u32) -> bool {
        self.open && self.hidden_live_wanted.get(&hwnd) == Some(&pid)
    }

    pub fn receive_hidden_live_frame(
        &mut self,
        hwnd: isize,
        pid: u32,
        bitmap: &windows::Win32::Graphics::Direct2D::ID2D1Bitmap1,
    ) {
        if self.wants_hidden_live(hwnd, pid) {
            self.hidden_live_frames.insert(hwnd, bitmap.clone());
            self.dirty = true;
        }
    }

    pub fn clear_hidden_live_frame(&mut self, hwnd: isize) {
        if self.hidden_live_frames.remove(&hwnd).is_some() {
            self.dirty |= self.open;
        }
    }

    /// Window the host must finish detaching (restoring any hidden-live preview first) before
    /// this cockpit mounts it as a real window on the next render.
    pub fn pending_real_mount_hwnd(&self) -> Option<isize> {
        self.pending_activate_hwnd
    }

    pub fn drop_gpu_resources(&mut self) {
        self.preview_cards.clear();
        self.hidden_live_frames.clear();
        self.win.drop_gpu_resources();
        if self.open {
            self.dirty = true;
        }
    }

    pub fn open_with_config(&mut self, cfg: &MacDeskConfig) {
        self.focus_double_columns = cfg.stage_wall.focus_columns == "double";
        self.focus_hero_right = cfg.stage_wall.focus_hero_side == "right";
        self.focus_hero_bottom = cfg.stage_wall.focus_hero_vertical == "bottom";
        self.focus_hud_bottom = if self.secondary {
            cfg.stage_wall.focus_secondary_hud_vertical == "bottom"
        } else {
            cfg.stage_wall.focus_hud_vertical == "bottom"
        };
        self.focus_rail_header_bottom = if self.secondary {
            cfg.stage_wall.focus_secondary_rail_header_vertical == "bottom"
        } else {
            cfg.stage_wall.focus_rail_header_vertical == "bottom"
        };
        self.focus_hero_width_ratio = sanitize_focus_hero_ratio(cfg.stage_wall.focus_hero_width_ratio);
        self.focus_hero_height_ratio = sanitize_focus_hero_ratio(cfg.stage_wall.focus_hero_height_ratio);
        self.focus_hero_width_locked = cfg.stage_wall.focus_hero_width_locked;
        self.focus_hero_height_locked = cfg.stage_wall.focus_hero_height_locked;
        self.focus_resize_drag = None;
        self.focus_grip_hit = None;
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
        self.focus_template = None;
        self.search_focused = false;
        self.ime_preedit.clear();
        self.search_query.clear();
        self.manual_real_hwnds.clear();
        self.uipi_fallback_hwnds.clear();
        self.strip_suppressed_hwnds.clear();
        self.background_chat_apps.clear();
        self.bg_icon_hits.clear();
        self.last_bg_chat_scan_sig = 0;
        self.last_bg_chat_scan_at = None;
        self.session_order.clear();
        self.auto_suppressed.clear();
        self.clear_previews();
        self.handoff_out.clear();
        self.user_released.clear();
        self.pending_reveal_hwnd = None;
        self.pending_reveal_until = None;
        self.pending_activate_hwnd = None;
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.hover_repaint_due = None;
        self.mount_retry_at = None;
        self.mount_retry_attempts = 0;
        self.mount_health_at = None;
        self.schedule_dwm_refresh();
        self.win.set_no_raise_on_click(false);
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

    /// Primary Stage Wall shows every desktop window unless secondary Stage Walls are enabled;
    /// each secondary wall only manages windows whose center lies on its own monitor.
    pub fn set_filter_to_monitor(&mut self, enabled: bool) {
        if self.secondary || self.filter_to_monitor == enabled {
            return;
        }
        self.filter_to_monitor = enabled;
        self.session_order.clear();
        self.focus_template = None;
        self.focus_rail_offset = 0;
        self.dirty = true;
    }

    /// Sets the peer monitor for the card-header transfer button. Only the main and the first
    /// secondary cockpit participate today, so there is never an ambiguous destination.
    pub fn set_transfer_target(&mut self, target: Option<ScreenRect>) {
        let target = target.filter(|monitor| *monitor != self.monitor_rect());
        if self.transfer_target != target {
            self.transfer_target = target;
            self.dirty = true;
        }
    }

    #[cfg(test)]
    pub fn transfer_target(&self) -> Option<ScreenRect> {
        self.transfer_target
    }

    pub fn reveal_incoming_window(&mut self, hwnd: isize) {
        self.pending_reveal_hwnd = Some(hwnd);
        self.pending_reveal_until = Some(Instant::now() + Duration::from_secs(3));
        self.dirty = true;
    }

    /// Clears the tentative source-side suppression when the OS-level monitor move failed.
    pub fn cancel_transfer_handoff(&mut self, hwnd: isize) {
        if self.handoff_out.remove(&hwnd) {
            self.dirty = true;
        }
    }

    /// Releases one window from this cockpit so it can be moved to another monitor by the
    /// controller. Restores the pre-cockpit placement first (so Windows has a real normal rect),
    /// forgets its source-side snapshot, and suppresses re-adoption until the snapshot places
    /// the window inside the destination monitor.
    pub fn release_window_for_transfer(&mut self, hwnd: isize) -> bool {
        let owned = self.original_snapshots.contains_key(&hwnd)
            || self.mounted_rects.contains_key(&hwnd)
            || self.session_order.contains(&hwnd);
        if !owned {
            return false;
        }
        self.take_preview(hwnd);
        remove_stage_confined_slot(self.stage_owner, hwnd);
        if let Some(snapshot) = self.original_snapshots.remove(&hwnd) {
            restore_real_window_snapshot(snapshot);
        }
        self.mounted_rects.remove(&hwnd);
        self.mounted_insets.remove(&hwnd);
        self.mounted_order.retain(|&h| h != hwnd);
        self.manual_real_hwnds.retain(|&h| h != hwnd);
        self.pinned_order.retain(|&h| h != hwnd);
        self.strip_suppressed_hwnds.remove(&hwnd);
        self.uipi_fallback_hwnds.remove(&hwnd);
        self.cropped_hwnds.remove(&hwnd);
        self.session_order.retain(|&h| h != hwnd);
        if self.selected_hwnd == hwnd {
            self.selected_hwnd = 0;
        }
        if self.focused_hero_hwnd == hwnd {
            self.focused_hero_hwnd = 0;
        }
        if self.pending_activate_hwnd == Some(hwnd) {
            self.pending_activate_hwnd = None;
        }
        if self.pending_reveal_hwnd == Some(hwnd) {
            self.pending_reveal_hwnd = None;
            self.pending_reveal_until = None;
        }
        self.mount_retry_at = None;
        self.mount_retry_attempts = 0;
        self.mount_health_at = None;
        self.handoff_out.insert(hwnd);
        self.focus_template = None;
        self.focus_rail_offset = 0;
        self.scroll_offset = 0;
        self.needs_z_sync = true;
        self.sync_click_raise_guard();
        self.dirty = true;
        true
    }

    fn refresh_handoffs(&mut self, snap: &AppSnapshot) {
        if self.handoff_out.is_empty() {
            return;
        }
        let monitors = stage_monitor_rects();
        let owner = self.monitor_rect();
        let still_on_source: HashSet<isize> = self
            .handoff_out
            .iter()
            .copied()
            .filter(|hwnd| {
                // A post-move snapshot can briefly omit a DWM-cloaked/minimized window because
                // SetWindowPlacement is asynchronous. That is not proof it belongs to the source:
                // keep suppressing it until a snapshot actually places it on the destination
                // monitor. Otherwise a lagging scan still showing the old rect lets the source
                // cockpit re-adopt the window and snap it back mid-transfer.
                let Some(win) = snap.windows.iter().find(|w| w.hwnd == *hwnd) else {
                    return true;
                };
                window_info_on_monitor(win, owner, &monitors)
            })
            .collect();
        self.handoff_out.retain(|hwnd| still_on_source.contains(hwnd));
    }

    /// Drops user-release suppression once the window is gone or has been brought back onto
    /// this cockpit's display, so normal Stage ownership can resume from a fresh scan.
    fn refresh_user_released(&mut self, snap: &AppSnapshot) {
        if self.user_released.is_empty() {
            return;
        }
        let monitors = stage_monitor_rects();
        let owner = self.monitor_rect();
        self.user_released.retain(|hwnd| {
            let Some(win) = snap.windows.iter().find(|w| w.hwnd == *hwnd) else {
                return false;
            };
            !window_info_on_monitor(win, owner, &monitors)
        });
    }

    /// True when a live visible mounted window has actually left this cockpit's display.
    /// Minimized windows are parked off-screen by Windows and must not count as moved away.
    fn window_left_this_monitor(&self, hwnd: isize, pid: u32) -> bool {
        if is_window_minimized(hwnd) || !is_live_app_window(hwnd, pid) {
            return false;
        }
        let Some(rect) = get_window_screen_rect(hwnd) else {
            return false;
        };
        let monitors = stage_monitor_rects();
        let owner = self.monitor_rect();
        // Synthetic/test cockpits can be sized differently from the physical monitor. Use
        // the real monitor that owns most of the cockpit instead of treating every window
        // as having left the display just because the rectangles are not exactly equal.
        let owner_monitor = if monitors.contains(&owner) {
            Some(owner)
        } else {
            best_visible_monitor(owner, &monitors).and_then(|idx| monitors.get(idx).copied())
        };
        owner_monitor.is_some_and(|monitor| !window_rect_on_monitor(rect, monitor, &monitors))
    }

    /// A user dragged a mounted real window to another display. Hand it back to the desktop
    /// (or to an open destination cockpit) without restoring the old pre-Stage rectangle:
    /// only the pre-Stage topmost flag is restored, and the window's final drop position stays.
    fn release_window_taken_over_by_user(&mut self, hwnd: isize) -> bool {
        if !self.original_snapshots.contains_key(&hwnd) && !self.mounted_rects.contains_key(&hwnd)
        {
            return false;
        }
        self.take_preview(hwnd);
        remove_stage_confined_slot(self.stage_owner, hwnd);
        // If another cockpit already mounted this window on the destination display,
        // leave its new topmost state alone; only release our stale source ownership.
        let claimed_by_peer = macdesk_win32::windows::stage_window_has_confined_slot(hwnd);
        if let Some(snapshot) = self.original_snapshots.remove(&hwnd) {
            if !claimed_by_peer {
                release_real_window_after_user_move(hwnd, snapshot.pid, snapshot.was_topmost);
            }
        }
        self.mounted_rects.remove(&hwnd);
        self.mounted_insets.remove(&hwnd);
        self.mounted_order.retain(|&h| h != hwnd);
        self.manual_real_hwnds.retain(|&h| h != hwnd);
        self.pinned_order.retain(|&h| h != hwnd);
        self.strip_suppressed_hwnds.remove(&hwnd);
        self.uipi_fallback_hwnds.remove(&hwnd);
        self.cropped_hwnds.remove(&hwnd);
        self.session_order.retain(|&h| h != hwnd);
        if self.selected_hwnd == hwnd {
            self.selected_hwnd = 0;
        }
        if self.focused_hero_hwnd == hwnd {
            self.focused_hero_hwnd = 0;
        }
        if self.pending_activate_hwnd == Some(hwnd) {
            self.pending_activate_hwnd = None;
        }
        if self.pending_reveal_hwnd == Some(hwnd) {
            self.pending_reveal_hwnd = None;
            self.pending_reveal_until = None;
        }
        self.mount_retry_at = None;
        self.mount_retry_attempts = 0;
        self.user_released.insert(hwnd);
        self.handoff_out.insert(hwnd);
        self.focus_template = None;
        self.needs_z_sync = true;
        self.sync_click_raise_guard();
        self.dirty = true;
        true
    }

    pub fn tick(&mut self) {
        if self.open {
            let now = Instant::now();
            if self.auto_retry.is_some_and(|(due, _)| now >= due) {
                self.dirty = true;
            }
            if self
                .mount_retry_at
                .is_some_and(|due| now >= due)
            {
                self.mount_retry_at = None;
                self.dirty = true;
            }
            if self.mount_health_at.is_some_and(|due| now >= due) {
                if self.mounted_rects.is_empty() {
                    self.mount_health_at = None;
                } else {
                    // Do not trust cached mounted_rects alone: another app can clear
                    // WS_EX_TOPMOST, or the user can minimize the real hero, without a
                    // new window-list signature to trigger a repaint.
                    let mut all_healthy = true;
                    let mut skipped_dragging = false;
                    for (hwnd, slot) in &self.mounted_rects {
                        // A native move/resize is user intent in progress: never fight it
                        // by re-mounting or restoring the previous slot before MOUSEUP.
                        if stage_window_in_user_movesize(*hwnd) {
                            skipped_dragging = true;
                            continue;
                        }
                        if !stage_window_is_mounted_in_slot(*hwnd, *slot) {
                            all_healthy = false;
                            break;
                        }
                    }
                    if all_healthy {
                        if !skipped_dragging {
                            // Hover-only repaints may reuse this pass for the next 450 ms.
                            self.mount_verified_at = Some(now);
                        }
                    } else {
                        self.mount_verified_at = None;
                        self.dirty = true;
                    }
                    self.mount_health_at = Some(now + Duration::from_millis(250));
                }
            }
            if let Some(due) = self.hover_repaint_due {
                if Instant::now() >= due {
                    self.hover_repaint_due = None;
                    self.dirty = true;
                }
            }
            if self.dwm_refresh_at.is_some_and(|due| now >= due) {
                // Source restore/resize can leave the first measured DWM geometry stale.
                // Force a re-query + re-apply, then schedule the next bounded settle pass.
                self.dwm_thumbs.invalidate_geometry();
                self.dirty = true;
                self.dwm_refresh_passes_left = self.dwm_refresh_passes_left.saturating_sub(1);
                if self.dwm_refresh_passes_left > 0 {
                    self.dwm_refresh_at =
                        Some(now + Duration::from_millis(DWM_SETTLE_RETRY_MS));
                } else {
                    self.dwm_refresh_at = None;
                }
            }
            if self.layout_mode != CockpitLayoutMode::Strip {
                self.strip_wheel_pending = 0;
                self.strip_wheel_due = None;
            } else if self.strip_wheel_due.is_some_and(|due| now >= due) {
                self.strip_wheel_due = None;
                let pages = std::mem::take(&mut self.strip_wheel_pending);
                if pages != 0 {
                    let log_w = (self.screen_w as f32 / self.win.dpi_scale.max(0.5)).round();
                    let ps = self.page_size(log_w) as isize;
                    self.scroll_offset = self
                        .scroll_offset
                        .saturating_add_signed(pages as isize * ps);
                    // `render` clamps the offset against the real window count before layout.
                    self.dirty = true;
                }
            }
       }
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        if !self.open {
            return None;
        }
        let mut rem: Option<u32> = self.hover_repaint_due.map(|due| {
            due.saturating_duration_since(Instant::now()).as_millis() as u32
        });
        if let Some((due, _)) = self.auto_retry {
            let delay = due.saturating_duration_since(Instant::now()).as_millis() as u32;
            rem = Some(rem.map_or(delay, |d| d.min(delay)));
        }
        if let Some(due) = self.mount_retry_at {
            let retry_rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
            rem = Some(rem.map_or(retry_rem, |current| current.min(retry_rem)));
        }
        if let Some(due) = self.mount_health_at {
            let health_rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
            rem = Some(rem.map_or(health_rem, |current| current.min(health_rem)));
        }
        if let Some(due) = self.dwm_refresh_at {
            let refresh_rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
            rem = Some(rem.map_or(refresh_rem, |current| current.min(refresh_rem)));
        }
        if let Some(due) = self.strip_wheel_due {
            let strip_rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
            rem = Some(rem.map_or(strip_rem, |current| current.min(strip_rem)));
        }
        // Legacy tray callbacks (e.g. QQ) need a continuous WM_MOUSEMOVE stream while
        // the top-bar background icon is hovered, just like the MenuBar's pinned tray icon.
        if let Some(item) = &self.hover_tray_item {
            if item.u_version != 4 {
                if let Some(last) = self.hover_tray_pulse_at {
                    let due = last + Duration::from_millis(33);
                    let pulse_rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
                    rem = Some(rem.map_or(pulse_rem, |current| current.min(pulse_rem)));
                }
            }
        }
        rem.map(|value| value.clamp(12, 1000))
    }

    pub fn wants_icon(&self, path: &str) -> bool {
        self.requested_icons
            .iter()
            .any(|p| p.eq_ignore_ascii_case(path))
            || self
                .background_chat_apps
                .iter()
                .any(|app| app.exe_path.eq_ignore_ascii_case(path))
    }

    fn compute_bg_chat_scan_sig(snap: &AppSnapshot) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for w in &snap.windows {
            (w.hwnd, w.pid, w.exe_path.to_ascii_lowercase()).hash(&mut hasher);
        }
        for item in &snap.tray_items {
            (item.is_system, item.pid, item.exe_path.to_ascii_lowercase()).hash(&mut hasher);
        }
        hasher.finish().max(1)
    }

    /// Refreshes the top-bar background wake icons. Only background-resident chat apps
    /// (hidden main window or live tray item with no visible window) qualify.
    fn refresh_background_chat_apps(&mut self, snap: &AppSnapshot, force: bool) {
        if self.secondary {
            if !self.background_chat_apps.is_empty() {
                self.background_chat_apps.clear();
                self.bg_icon_hits.clear();
            }
            return;
        }
        let sig = Self::compute_bg_chat_scan_sig(snap);
        if !force
            && self.last_bg_chat_scan_sig == sig
            && self
                .last_bg_chat_scan_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(4))
        {
            return;
        }
        self.last_bg_chat_scan_sig = sig;
        self.last_bg_chat_scan_at = Some(Instant::now());
        let hidden = scan_background_tray_chat_apps(&snap.windows);
        self.background_chat_apps =
            merge_background_chat_apps(&snap.windows, hidden, &snap.tray_items);
    }

    /// Forwards hover enter/pulse/leave from Stage Wall's top-bar background icons to the
    /// owning app's tray icon, so hovering e.g. QQ shows the same native hover panel as the
    /// Windows taskbar / MenuBar pinned tray icon. Call once per main-loop iteration.
    pub fn sync_tray_hover(&mut self, snap: &AppSnapshot, actions: &mut Vec<AppAction>) {
        let desired: Option<TrayAppItem> = if self.open {
            self.hover_pos
                .and_then(|(hx, hy)| {
                    self.bg_icon_hits
                        .iter()
                        .find(|(rect, _)| rect.contains(hx, hy))
                        .map(|(_, exe)| exe.clone())
                })
                .and_then(|exe| {
                    snap.tray_items
                        .iter()
                        .find(|item| {
                            !item.is_system
                                && item.hwnd != 0
                                && item.callback_msg != 0
                                && !item.exe_path.is_empty()
                                && item.exe_path.eq_ignore_ascii_case(&exe)
                        })
                        .cloned()
                })
        } else {
            None
        };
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
            let Some(active) = &self.hover_tray_item else {
                return;
            };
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
            actions.push(AppAction::TrayHover {
                item: old,
                entered: false,
            });
        }
        if let Some(new) = desired {
            actions.push(AppAction::TrayHover {
                item: new.clone(),
                entered: true,
            });
            self.hover_tray_item = Some(new);
            self.hover_tray_pulse_at = Some(Instant::now());
        }
    }

    /// Stage Wall lists real desktop windows only. Background tray-only apps (hidden
    /// HWNDs or tray icons without a window) stay in the system tray and never become cards.
    ///
    /// Ownership uses the monitor with the largest visible intersection instead of requiring the
    /// window centre to be inside one monitor. This keeps edge-dragged and partially off-screen
    /// windows in exactly one cockpit; zero-overlap ghost windows still stay out of every wall.
    fn window_on_this_monitor(&self, win: &WindowInfo, monitors: &[ScreenRect]) -> bool {
        if !self.filter_to_monitor {
            return true;
        }
        let target = if self.secondary {
            monitors
                .iter()
                .position(|monitor| *monitor == self.monitor_rect())
        } else {
            Some(0)
        };
        // Minimized windows are parked off-screen; their restore placement is the only
        // trustworthy monitor owner. Only fall back to the primary wall when Windows
        // cannot supply a usable rectangle at all.
        let rect = if win.minimized {
            window_restore_rect(win.hwnd)
        } else {
            win.rect
        };
        match rect {
            Some(rect) => {
                best_visible_monitor(rect, monitors).is_some_and(|owner| Some(owner) == target)
            }
            None => !self.secondary && (win.minimized || win.rect.is_none()),
        }
    }

    /// Borrow the snapshot's window entries instead of cloning every `WindowInfo`
    /// (and its Strings) on each render. The returned lifetime belongs to `snap`, not
    /// `self`, so callers may still mutate the view while holding the list.
    fn combined_windows<'a>(&self, snap: &'a AppSnapshot) -> Vec<&'a WindowInfo> {
        let monitors =
            (self.filter_to_monitor || !self.user_released.is_empty()).then(stage_monitor_rects);
        let mut seen_hwnds: HashSet<isize> = HashSet::with_capacity(snap.windows.len());
        snap.windows
            .iter()
            .filter(|w| {
                w.hwnd != self.win.hwnd_isize()
                    && !self.handoff_out.contains(&w.hwnd)
                    && !(self.user_released.contains(&w.hwnd)
                        && monitors.as_deref().is_some_and(|monitors| {
                            !window_info_on_monitor(w, self.monitor_rect(), monitors)
                        }))
                    && monitors.as_deref().is_none_or(|monitors| {
                        self.window_on_this_monitor(w, monitors)
                    })
                    && seen_hwnds.insert(w.hwnd)
            })
            .collect()
    }

    fn sync_session_order(&mut self, windows: &[&WindowInfo]) {
        let live_hwnds: Vec<isize> = windows.iter().map(|w| w.hwnd).collect();
        sync_frozen_window_order(&mut self.session_order, &live_hwnds);
    }

    fn sync_click_raise_guard(&self) {
        self.win
            .set_no_raise_on_click(!self.mounted_order.is_empty() && !self.search_focused);
    }

    fn restore_all_real_windows(&mut self) {
        // Clear confinement FIRST so restoring originally-maximized desktop windows is never clamped!
        clear_stage_confined_slots(self.stage_owner);
        self.pending_real_promotions.clear();
        self.pending_real_activation = None;
        self.flush_deferred_releases();
        self.mounted_rects.clear();
        self.mounted_insets.clear();
        self.mounted_order.clear();
        self.manual_real_hwnds.clear();
        self.pending_activate_hwnd = None;
        self.mount_retry_at = None;
        self.mount_retry_attempts = 0;
        self.mount_health_at = None;
        self.mount_verified_at = None;
        self.win.set_no_raise_on_click(false);
        for (_, snap) in self.original_snapshots.drain() {
            restore_real_window_snapshot(snap);
        }
    }

    fn restore_single_real_window(&mut self, hwnd: isize) {
        remove_stage_confined_slot(self.stage_owner, hwnd);
        self.pending_real_promotions.retain(|(h, _, _)| *h != hwnd);
        if self.pending_real_activation == Some(hwnd) {
            self.pending_real_activation = None;
        }
        self.mounted_rects.remove(&hwnd);
        self.mounted_insets.remove(&hwnd);
        self.mounted_order.retain(|&h| h != hwnd);
        self.manual_real_hwnds.retain(|&h| h != hwnd);
        if let Some(snap) = self.original_snapshots.remove(&hwnd) {
            restore_real_window_snapshot(snap);
        }
        self.mount_verified_at = None;
        self.sync_click_raise_guard();
    }

    pub fn close(&mut self) {
        self.auto_suppressed.clear();
        self.clear_previews();
        self.restore_all_real_windows();
        self.dwm_thumbs.clear();
        self.session_order.clear();
        self.handoff_out.clear();
        self.user_released.clear();
        self.pending_reveal_hwnd = None;
        self.pending_reveal_until = None;
        self.transfer_target = None;
        self.strip_suppressed_hwnds.clear();
        self.background_chat_apps.clear();
        self.bg_icon_hits.clear();
        self.last_bg_chat_scan_sig = 0;
        self.last_bg_chat_scan_at = None;
        self.focus_rail_offset = 0;
        self.focus_template = None;
        if self.focus_resize_drag.take().is_some() {
            self.win.release_capture();
        }
        self.open = false;
        self.search_focused = false;
        self.ime_preedit.clear();
        self.hover_pos = None;
        self.last_hover_sig = None;
        self.hover_repaint_due = None;
        self.mount_retry_at = None;
        self.mount_retry_attempts = 0;
        self.mount_health_at = None;
        self.mount_verified_at = None;
        self.pending_real_promotions.clear();
        self.pending_real_activation = None;
        self.strip_wheel_pending = 0;
        self.strip_wheel_due = None;
        self.cancel_dwm_refresh();
        self.win.set_no_raise_on_click(false);
        self.win.hide_and_release();
        self.dirty = false;
    }

    /// Ask the controller to close this cockpit only. Keeping the request idempotent avoids a
    /// double-clicked close button closing and immediately re-opening the cockpit.
    fn request_close(&self, actions: &mut Vec<AppAction>) {
        actions.push(AppAction::CloseStageWall {
            monitor: self.monitor_rect(),
            secondary: self.secondary,
        });
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32, screen_h: i32) {
        self.win.refresh_dpi_scale();
        self.screen_w = screen_w;
        self.screen_h = screen_h;
        if self.open {
            clear_stage_confined_slots(self.stage_owner);
            self.mounted_rects.clear();
            self.mounted_insets.clear();
            self.mount_retry_at = None;
            self.mount_retry_attempts = 0;
            self.mount_health_at = None;
            self.needs_z_sync = true;
            self.schedule_dwm_refresh();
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
    fn auto_arrange_in_cockpit(&mut self, all_windows: &[&WindowInfo]) {
        let pinned_set: HashSet<isize> = self.pinned_order.iter().copied().collect();
        let mut unpinned: Vec<&WindowInfo> = all_windows
            .iter()
            .copied()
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

    fn ordered_windows<'a>(&self, all_windows: &[&'a WindowInfo]) -> Vec<&'a WindowInfo> {
        let q = self.search_query.trim().to_ascii_lowercase();
        let live: Vec<&WindowInfo> = all_windows
            .iter()
            .copied()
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

    /// Returns the Focus layout for the current frozen window order. Existing template geometry
    /// stays frozen; new windows only occupy free slots or become scrollable overflow.
    fn focus_layout_options(&self, area: RectF) -> FocusLayoutOptions {
        let portrait = area.h > area.w;
        let ratio = if portrait {
            self.focus_hero_height_ratio
        } else {
            self.focus_hero_width_ratio
        };
        let hero_extent = if ratio > 0.0 {
            Some(ratio * if portrait { area.h } else { area.w })
        } else {
            None
        };
        FocusLayoutOptions {
            hero_side_right: self.focus_hero_right,
            hero_bottom: self.focus_hero_bottom,
            rail_header_bottom: self.focus_rail_header_bottom,
            hero_extent,
        }
    }

    fn ensure_focus_template(
        &mut self,
        side_windows: &[&WindowInfo],
        hero_aspect: f32,
        area: RectF,
    ) {
        if side_windows.is_empty() {
            self.focus_template = None;
            return;
        }
        let opts = self.focus_layout_options(area);
        let need_rebuild = self
            .focus_template
            .as_ref()
            .is_none_or(|template| {
                !template.matches_area(area) || !template.matches_options(opts)
            });
        if need_rebuild {
            let aspects: Vec<f32> = side_windows
                .iter()
                .map(|win| focus_window_aspect(win))
                .collect();
            let requested = if self.focus_double_columns { 0 } else { 1 };
            self.focus_template = FocusLayoutTemplate::build_with_options(
                area,
                &aspects,
                requested,
                hero_aspect,
                opts,
            );
            return;
        }
        // In "double" mode a single-column layout is promoted to two columns only after the
        // actual window count exceeds the single-column length; after that, overflow scrolls.
        if self.focus_double_columns {
            let should_promote = self
                .focus_template
                .as_ref()
                .is_some_and(|t| t.columns == 1 && side_windows.len() > t.capacity);
            if should_promote {
                let aspects: Vec<f32> = side_windows
                    .iter()
                    .map(|win| focus_window_aspect(win))
                    .collect();
                if let Some(double) = FocusLayoutTemplate::build_with_options(
                    area,
                    &aspects,
                    2,
                    hero_aspect,
                    opts,
                ) {
                    if double.columns == 2 {
                        self.focus_template = Some(double);
                    }
                }
            }
        }
    }

    fn focus_layout_for(&mut self, ordered: &[&WindowInfo], area: RectF) -> FocusLayout {
        let remaining_count = ordered.len().saturating_sub(1);
        if remaining_count == 0 {
            self.focus_template = None;
            let opts = self.focus_layout_options(area);
            return compute_focus_layout_ext(
                area,
                &[],
                self.focus_rail_offset,
                0,
                FOCUS_DEFAULT_ASPECT,
                opts,
            );
        }
        let hero_aspect = ordered.first().map_or(FOCUS_DEFAULT_ASPECT, |w| focus_window_aspect(w));
        self.ensure_focus_template(&ordered[1..], hero_aspect, area);
        match self.focus_template.as_ref() {
            Some(template) => template.layout(remaining_count, self.focus_rail_offset),
            None => {
                let opts = self.focus_layout_options(area);
                compute_focus_layout_ext(
                    area,
                    &[],
                    self.focus_rail_offset,
                    0,
                    FOCUS_DEFAULT_ASPECT,
                    opts,
                )
            }
        }
    }

    fn begin_focus_resize(
        &mut self,
        ordered: &[&WindowInfo],
        area: RectF,
        pointer: (f32, f32),
        from_header: bool,
    ) {
        let fl = self.focus_layout_for(ordered, area);
        let portrait = area.h > area.w;
        let extent = if portrait {
            fl.hero_rect.h
        } else {
            fl.hero_rect.w
        };
        self.focus_resize_drag = Some(FocusResizeDrag {
            portrait,
            from_header,
            start_pointer: pointer,
            start_extent: extent,
        });
        self.win.set_capture();
        self.focus_template = None;
        self.dirty = true;
    }

    fn commit_focus_resize_drag(&mut self, actions: &mut Vec<AppAction>) {
        let Some(drag) = self.focus_resize_drag.take() else {
            return;
        };
        self.win.release_capture();
        let ratio = if drag.portrait {
            self.focus_hero_height_ratio
        } else {
            self.focus_hero_width_ratio
        };
        let locked = if drag.portrait {
            self.focus_hero_height_locked
        } else {
            self.focus_hero_width_locked
        };
        actions.push(AppAction::SetStageFocusHeroGeometry {
            portrait: drag.portrait,
            ratio,
            locked,
        });
        self.focus_template = None;
        self.needs_z_sync = true;
        self.schedule_dwm_refresh();
        self.dirty = true;
    }

    /// Scrolls the Focus rail by one row (one card in a single column, two in the two-column
    /// overflow layout). Returns true when the offset changed.
    fn focus_scroll_by(&mut self, ordered: &[&WindowInfo], area: RectF, forward: bool) -> bool {
        let fl = self.focus_layout_for(ordered, area);
        let step = fl.columns.max(1);
        let shown = fl.side_rects.len();
        if shown == 0 || shown >= fl.rail_total {
            return false;
        }
        let current = fl.rail_offset;
        let next = if forward {
            if current + shown >= fl.rail_total {
                return false;
            }
            (current + step).min(fl.rail_total - shown)
        } else {
            if current == 0 {
                return false;
            }
            current.saturating_sub(step)
        };
        if next == self.focus_rail_offset {
            return false;
        }
        self.focus_rail_offset = next;
        true
    }

    /// Steps the non-Focus pager by whole pages. Strip's page indicator and column layout
    /// are page-based; moving by one window previously slid two already-mounted real windows
    /// across columns and remounted one per notch, which was both expensive and visibly unstable.
    fn paged_scroll(&mut self, count: usize, page_size: usize, pages: i32) -> bool {
        if page_size == 0 || count == 0 || pages == 0 {
            return false;
        }
        let max_offset = count.saturating_sub(page_size);
        let old = self.scroll_offset.min(max_offset);
        let step = pages.unsigned_abs() as usize * page_size;
        let next = if pages > 0 {
            old.saturating_add(step).min(max_offset)
        } else {
            old.saturating_sub(step)
        };
        if next == self.scroll_offset {
            return false;
        }
        self.scroll_offset = next;
        true
    }

    /// Applies a pending cross-monitor hand-off once the window is actually owned by this
    /// cockpit. A single post-move snapshot may omit the window while Windows applies the
    /// asynchronous placement, so absence must not cancel the intent immediately. Keep the
    /// request for a short bounded interval; when it arrives, make it the visible hero/page.
    fn apply_pending_reveal<T: std::borrow::Borrow<WindowInfo>>(
        &mut self,
        all_windows: &[T],
        ordered: &[&WindowInfo],
        page_size: usize,
    ) {
        let Some(reveal) = self.pending_reveal_hwnd else {
            return;
        };
        if all_windows.iter().any(|win| win.borrow().hwnd == reveal) {
            self.selected_hwnd = reveal;
            match self.layout_mode {
                CockpitLayoutMode::Focus => {
                    // Make the transferred window the main interactive window on the
                    // destination cockpit so a full frozen rail can never hide it.
                    self.focused_hero_hwnd = reveal;
                    self.focus_template = None;
                    self.focus_rail_offset = 0;
                }
                _ => {
                    if let Some(idx) = ordered.iter().position(|win| win.hwnd == reveal) {
                        self.scroll_offset = (idx / page_size.max(1)) * page_size.max(1);
                    }
                }
            }
            self.pending_reveal_hwnd = None;
            self.pending_reveal_until = None;
        } else if self
            .pending_reveal_until
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.pending_reveal_hwnd = None;
            self.pending_reveal_until = None;
        }
    }

    /// Synchronizes live mounted real windows cleanly with ZERO multi-window flicker:
    /// - Restores any window no longer in `desired` back to its exact desktop `WINDOWPLACEMENT`
    /// - Re-checks that a cached mount is still actually visible, non-minimized and in its slot;
    ///   the OS/user can minimize, hide, demote or move a real window at any time
    /// - Mounts/repositions only when needed (never spams `SetWindowPos`)
    /// - Retries transient restore/cloak states with bounded backoff instead of leaking a blank hero
    /// - Returns `true` if any UIPI-protected window fell back to DWM preview (triggers clean repaint)
    fn reconcile_real_windows(&mut self, desired: &[(isize, ScreenRect)]) -> bool {
        let reconcile_started = Instant::now();
        let mut diag_notes: Vec<String> = Vec::new();
        let mut full_mounts = 0usize;
        let mut fast_moves = 0usize;
        let desired_ids: HashSet<isize> = desired.iter().map(|(h, _)| *h).collect();
        let mut any_changed = false;
        let mut any_uipi_fallback = false;
        let mut deferred_any = false;
        let mut dragging_hold: Vec<isize> = Vec::new();
        let trust_recent = self
            .mount_verified_at
            .is_some_and(|t| t.elapsed() < MOUNT_VERIFY_TRUST);
        let focus_resizing = self.focus_resize_drag.is_some();
        let fast_mount_trust = trust_recent || focus_resizing;
        let strip_defer_promotion = self.layout_mode == CockpitLayoutMode::Strip;

        let to_release: Vec<isize> = self
            .original_snapshots
            .keys()
            .copied()
            .filter(|h| !desired_ids.contains(h))
            .collect();
        let activate_target = self.pending_activate_hwnd.take();
        let mut next_order: Vec<isize> = Vec::with_capacity(desired.len());
        for &(hwnd, target) in desired {
            if hwnd <= 0 || self.uipi_fallback_hwnds.contains(&hwnd) {
                continue;
            }
            let user_dragging = stage_window_in_user_movesize(hwnd);
            if user_dragging && !self.original_snapshots.contains_key(&hwnd) {
                // Do not adopt a window another cockpit/user is still dragging: wait for
                // MOUSEUP and the fresh snapshot before mounting it into a destination slot.
                continue;
            }
            if !self.original_snapshots.contains_key(&hwnd) {
                let Some(snap) = snapshot_real_window(hwnd) else {
                    deferred_any = true;
                    continue;
                };
                if snap.was_hidden {
                    continue;
                }
                self.original_snapshots.insert(hwnd, snap);
                any_changed = true;
            }
            let pid = self.original_snapshots[&hwnd].pid;
            let cached_match = self.mounted_rects.get(&hwnd) == Some(&target);
            let already_mounted = self.mounted_rects.contains_key(&hwnd);
            // Hover-only repaints reuse the 250 ms health tick's result for a short window
            // instead of repeating ~8 cross-process queries per mounted window at 22 Hz.
            let skip_live_checks = already_mounted && fast_mount_trust;
            if !skip_live_checks {
                if !window_belongs_to_process(hwnd, pid) {
                    self.restore_single_real_window(hwnd);
                    any_changed = true;
                    continue;
                }
                if !is_live_app_window(hwnd, pid) {
                    // Minimized windows remain visible; this branch is a hidden client or a
                    // DWM-cloaked transition. Keep the original snapshot, withdraw the mount
                    // claim without pretending ownership ended, and retry shortly.
                    if self.mounted_rects.remove(&hwnd).is_some() {
                        self.mounted_insets.remove(&hwnd);
                        any_changed = true;
                    }
                    deferred_any = true;
                    continue;
                }
            }
            // The cached target is not proof of attachment. After a native minimize (or an
            // external move/topmost change) the cached rect still matches while the real hero
            // is absent/off-screen — leaving that blank focus area forever. Verify live state.
            let rect_changed = !cached_match
                || (!skip_live_checks && !stage_window_is_mounted_in_slot(hwnd, target));
            let want_activate = activate_target == Some(hwnd);
            if rect_changed {
                if user_dragging {
                    // Our own mounted window is being moved by the user. Leave its geometry
                    // untouched until the gesture ends; MOVESIZEEND will clamp in-slot moves
                    // or release cross-display drops.
                    if self.mounted_rects.contains_key(&hwnd) {
                        next_order.push(hwnd);
                    }
                    continue;
                }
                // Focus resize drags change the target every pointer move. Once the window is
                // already mounted and tick verification stamped it healthy, only its geometry
                // changed: push it asynchronously (deferred to the target thread) instead of a
                // blocking cross-process SetWindowPos on the UI thread.
                if !strip_defer_promotion && already_mounted && !want_activate && fast_mount_trust {
                    let insets = self
                        .mounted_insets
                        .get(&hwnd)
                        .copied()
                        .unwrap_or_else(|| stage_window_frame_insets(hwnd));
                    self.mounted_insets.insert(hwnd, insets);
                    let op_started = Instant::now();
                    if reposition_mounted_window_in_stage(hwnd, target, insets) {
                        fast_moves += 1;
                        if op_started.elapsed() >= Duration::from_millis(5) {
                            diag_notes.push(format!(
                                "fast {:x} {:.1}ms",
                                hwnd,
                                op_started.elapsed().as_secs_f32() * 1000.0
                            ));
                        }
                        self.mounted_rects.insert(hwnd, target);
                        next_order.push(hwnd);
                        any_changed = true;
                        continue;
                    }
                }
                if self.window_left_this_monitor(hwnd, pid) {
                    if self.release_window_taken_over_by_user(hwnd) {
                        any_changed = true;
                    }
                    continue;
                }
                // Temporarily release any previous slot confinement before moving to the new slot
                remove_stage_confined_slot(self.stage_owner, hwnd);
                // First adoption/user-directed reveal may foreground the target so Windows
                // accepts TOPMOST reliably. Periodic revalidation of an already-mounted
                // window stays strictly non-activating and falls back to preview if blocked.
                let allow_foreground = want_activate
                    || self.pending_reveal_hwnd == Some(hwnd)
                    || (self.reflow_policy.is_none() && !self.mounted_rects.contains_key(&hwnd));
                let mount_started = Instant::now();
                full_mounts += 1;
                let outcome = if strip_defer_promotion {
                    macdesk_win32::windows::prepare_real_window_in_stage(
                        hwnd,
                        target,
                        false,
                        allow_foreground,
                    )
                } else {
                    mount_real_window_in_stage(hwnd, target, want_activate, allow_foreground)
                };
                let mount_ms = mount_started.elapsed().as_secs_f32() * 1000.0;
                diag_notes.push(format!(
                    "full {:x} {:?} {:.1}ms want_act={} allow_fg={} cached={} mounted={} trust={} resizing={} skip={} rect_chg={}",
                    hwnd,
                    outcome,
                    mount_ms,
                    want_activate,
                    allow_foreground,
                    cached_match,
                    already_mounted,
                    trust_recent,
                    focus_resizing,
                    skip_live_checks,
                    rect_changed
                ));
                match outcome {
                    StageMountOutcome::Mounted => {
                        self.mounted_rects.insert(hwnd, target);
                        self.mounted_insets
                            .insert(hwnd, stage_window_frame_insets(hwnd));
                        next_order.push(hwnd);
                        any_changed = true;
                    }
                    StageMountOutcome::Prepared => {
                        self.mounted_rects.insert(hwnd, target);
                        self.mounted_insets
                            .insert(hwnd, stage_window_frame_insets(hwnd));
                        self.pending_real_promotions.push((
                            hwnd,
                            !want_activate,
                            allow_foreground,
                        ));
                        if want_activate {
                            self.pending_real_activation = Some(hwnd);
                        }
                        self.mount_verified_at = None;
                        next_order.push(hwnd);
                        any_changed = true;
                    }
                    StageMountOutcome::Deferred => {
                        self.mounted_rects.remove(&hwnd);
                        self.mounted_insets.remove(&hwnd);
                        any_changed = true;
                        deferred_any = true;
                    }
                    StageMountOutcome::Refused => {
                        // Elevated/UIPI or unverifiable topmost: cleanly restore & fall back to
                        // the live DWM thumbnail instead of leaving a blank/covered hero.
                        self.restore_single_real_window(hwnd);
                        self.uipi_fallback_hwnds.insert(hwnd);
                        any_changed = true;
                        any_uipi_fallback = true;
                    }
                }
            } else {
                if want_activate {
                    let _ = focus_window(hwnd);
                }
                next_order.push(hwnd);
            }
        }
        // Restore windows that are no longer desired AFTER the incoming real window has been
        // mounted above them. Releasing first left the outgoing hero missing for the whole
        // synchronous remount; restoring after mount keeps the incoming window covering the
        // hero slot while the old one returns to its desktop placement.
        for h in to_release {
            if stage_window_in_user_movesize(h) {
                // Snapshot filters may hide a window mid-drag when it crosses a display
                // boundary. Keep ownership until MOUSEUP so we neither snap it back nor
                // restore its old placement underneath the active gesture.
                dragging_hold.push(h);
                continue;
            }
            let op_started = Instant::now();
            let pid = self.original_snapshots[&h].pid;
            if self.window_left_this_monitor(h, pid) {
                // The user dragged/dropped it on another display: relinquish ownership
                // without restoring the pre-Stage rectangle.
                if self.release_window_taken_over_by_user(h) {
                    any_changed = true;
                }
                if op_started.elapsed() >= Duration::from_millis(5) {
                    diag_notes.push(format!(
                        "release-takeover {:x} {:.1}ms",
                        h,
                        op_started.elapsed().as_secs_f32() * 1000.0
                    ));
                }
                continue;
            }
            // Physically restore outgoing real windows here (after new heroes have been mounted
            // above them, before `sync_slots_ex` and commit). Dropping them to HWND_NOTOPMOST first
            // hides the resize behind the topmost Stage window; measuring `sync_slots_ex` AFTER
            // this restore binds their returning sidebar thumbnail with the restored desktop
            // source size on the very first push (no hero-sized rcSource after commit).
            remove_stage_confined_slot(self.stage_owner, h);
            self.pending_real_promotions.retain(|(p, _, _)| *p != h);
            if self.pending_real_activation == Some(h) {
                self.pending_real_activation = None;
            }
            self.mounted_rects.remove(&h);
            self.mounted_insets.remove(&h);
            self.mounted_order.retain(|&x| x != h);
            self.manual_real_hwnds.retain(|&x| x != h);
            if let Some(snap) = self.original_snapshots.remove(&h) {
                restore_real_window_snapshot(snap);
            }
            self.mount_verified_at = None;
            any_changed = true;
            diag_notes.push(format!(
                "release-restore {:x} {:.1}ms",
                h,
                op_started.elapsed().as_secs_f32() * 1000.0
            ));
        }
        for hwnd in dragging_hold {
            if self.mounted_rects.contains_key(&hwnd) && !next_order.contains(&hwnd) {
                next_order.push(hwnd);
            }
        }

        let order_changed = next_order != self.mounted_order;
        self.mounted_order = next_order;

        // Keep this invariant on every render, not only when geometry changed: clicking or
        // activating the cockpit can put its own topmost surface back above the embedded real
        // hero, leaving the hero's rectangle looking completely blank until another click.
        let z_started = Instant::now();
        let z_requested = std::mem::take(&mut self.needs_z_sync);
        let pending_promotions: HashSet<isize> = self
            .pending_real_promotions
            .iter()
            .map(|(h, _, _)| *h)
            .collect();
        let active_mounted: Vec<isize> = self
            .mounted_order
            .iter()
            .copied()
            .filter(|h| !pending_promotions.contains(h))
            .collect();
        if z_requested {
            // Opening, layout switches and pointer activation must put the cockpit back at the
            // head of the topmost band above foreign topmost apps. Mounted real windows are
            // then re-positioned above it by the invariant sync immediately below.
            // Windows detached earlier this frame are still physically above the cockpit
            // until the deferred release is flushed after commit; do not mistake them for
            // foreign topmost thieves and reorder the whole band on every switch.
            let mut keep_above = active_mounted.clone();
            keep_above.extend(self.pending_real_releases.iter().map(|snap| snap.hwnd));
            let foreign_above =
                stage_has_foreign_topmost_above(self.win.hwnd_isize(), &keep_above);
            let should_raise =
                foreign_above || !stage_is_topmost(self.win.hwnd_isize());
            if should_raise {
                raise_stage_above_foreign_topmost(self.win.hwnd_isize());
                if foreign_above && !active_mounted.is_empty() {
                    // A foreign topmost window sat above both the cockpit and its mounted real
                    // windows: stack the mounted windows back on top (reverse iteration leaves
                    // the first mounted window highest).
                    for &hwnd in active_mounted.iter().rev() {
                        raise_mounted_window_to_topmost(hwnd);
                    }
                } else if !active_mounted.is_empty() {
                    sync_stage_below_real_windows(self.win.hwnd_isize(), &active_mounted);
                }
            } else if !active_mounted.is_empty() {
                sync_stage_below_real_windows(self.win.hwnd_isize(), &active_mounted);
            }
        } else if !active_mounted.is_empty() {
            sync_stage_below_real_windows(self.win.hwnd_isize(), &active_mounted);
        }
        if z_started.elapsed() >= Duration::from_millis(5) {
            diag_notes.push(format!(
                "z requested={} {:.1}ms mounted={}",
                z_requested,
                z_started.elapsed().as_secs_f32() * 1000.0,
                self.mounted_order.len()
            ));
        }
        if any_changed || order_changed {
            set_stage_confined_slots(self.stage_owner, &self.mounted_rects);
        }
        if deferred_any {
            if self.mount_retry_at.is_none() {
                if self.mount_retry_attempts >= MOUNT_RETRY_MAX_ATTEMPTS {
                    let stuck: Vec<isize> = desired
                        .iter()
                        .filter(|(h, _)| !self.mounted_rects.contains_key(h))
                        .map(|(h, _)| *h)
                        .collect();
                    for h in stuck {
                        if self.original_snapshots.contains_key(&h) {
                            self.restore_single_real_window(h);
                        }
                        // Same visual fallback as an unacceptable elevated window: show the
                        // live DWM thumbnail instead of leaving a permanently blank real card.
                        self.uipi_fallback_hwnds.insert(h);
                    }
                    self.mount_retry_at = None;
                    self.mount_retry_attempts = 0;
                    any_uipi_fallback = true;
                } else {
                    let delay_ms = [40_u64, 80, 160, 320, 640][self
                        .mount_retry_attempts
                        .min(4) as usize];
                    self.mount_retry_at = Some(Instant::now() + Duration::from_millis(delay_ms));
                    self.mount_retry_attempts = self.mount_retry_attempts.saturating_add(1);
                }
            }
        } else if !desired.is_empty() {
            self.mount_retry_at = None;
            self.mount_retry_attempts = 0;
        }
        let all_mounted = !desired.is_empty()
            && self.pending_real_promotions.is_empty()
            && desired
                .iter()
                .all(|(h, t)| self.mounted_rects.get(h) == Some(t));
        if !deferred_any && all_mounted {
            if !focus_resizing {
                // A completed reconcile may have refreshed the stamp after a release/mount;
                // do not clear it and force a second full reposition pass on the next frame.
                // The independent 250 ms health tick still re-verifies every mounted window.
                self.mount_verified_at = Some(Instant::now());
            }
        } else {
            self.mount_verified_at = None;
        }
        self.sync_click_raise_guard();
        let reconcile_elapsed = reconcile_started.elapsed();
        if reconcile_elapsed >= Duration::from_millis(20) || !diag_notes.is_empty() {
            let mut mounted: Vec<String> = self
                .mounted_rects
                .keys()
                .map(|id| format!("{:x}", id))
                .collect();
            mounted.sort();
            self.pending_diag.push(format!(
                "reconcile {:.1}ms layout={:?} desired={} focus_resizing={} trust={} full={} fast={} mounted=[{}] notes=[{}]",
                reconcile_elapsed.as_secs_f32() * 1000.0,
                self.layout_mode,
                desired.len(),
                focus_resizing,
                trust_recent,
                full_mounts,
                fast_moves,
                mounted.join(","),
                diag_notes.join(" | ")
            ));
        }
        any_uipi_fallback
    }

    pub fn handle_events(&mut self, snap: &AppSnapshot, actions: &mut Vec<AppAction>) {
        if !self.open {
            let _ = self.win.drain_events();
            return;
        }
        if let Some(live) = &self.live_preview {
            if live.finished() || !window_belongs_to_process(live.hwnd, live.pid) {
                self.live_preview = None;
                self.dirty = true;
            } else if snap.active_hwnd == live.hwnd {
                self.live_preview.take().unwrap().take_over();
            }
        }
        if self.auto_live.contains_key(&snap.active_hwnd)
            && macdesk_win32::windows::is_window_foreground(snap.active_hwnd)
        {
            self.take_preview(snap.active_hwnd);
        }
        let before = self.auto_live.len();
        self.auto_live.retain(|_, live| !live.finished());
        self.dirty |= before != self.auto_live.len();
        self.refresh_handoffs(snap);
        self.refresh_user_released(snap);
        let events = self.win.drain_events();
        if events.is_empty() {
            return;
        }
        if events.iter().any(|e| {
            matches!(
                e,
                WindowEvent::PointerDown { .. } | WindowEvent::PointerUp { .. }
            )
        }) {
            // A pointer activation may raise the cockpit surface above its mounted real
            // windows. A repaint is enough: reconcile's per-frame invariant already calls
            // sync_stage_below_real_windows. Avoid the expensive foreign-topmost probe and
            // band reordering on every click/scroll.
            self.dirty = true;
        }
        let has_non_move = events
            .iter()
            .any(|e| !matches!(e, WindowEvent::PointerMove { .. } | WindowEvent::PointerLeave));
        let all_windows = if has_non_move {
            let aw = self.combined_windows(snap);
            self.sync_session_order(&aw);
            aw
        } else {
            Vec::new()
        };
        let dpi = self.win.dpi_scale.max(0.5);
        let log_w = (self.screen_w as f32 / dpi).round();
        let log_h = (self.screen_h as f32 / dpi).round();
        let (_, _, focus_area) = stage_chrome_geometry(
            log_w,
            log_h,
            self.layout_mode == CockpitLayoutMode::Focus,
            self.focus_hud_bottom,
        );
        let focus_ctx_before = (
            self.layout_mode,
            self.search_query.clone(),
            self.agent_only,
        );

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
                        self.request_close(actions);
                        return;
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
                    self.strip_wheel_pending = 0;
                    self.strip_wheel_due = None;
                    self.needs_z_sync = true;
                    self.schedule_dwm_refresh();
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
                            self.focused_hero_hwnd = h;
                            self.selected_hwnd = h;
                            self.pending_activate_hwnd = Some(h);
                            self.needs_z_sync = true;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x25 } if !self.search_focused => {
                    if self.layout_mode == CockpitLayoutMode::Focus {
                        let ordered = self.ordered_windows(&all_windows);
                        if self.focus_scroll_by(&ordered, focus_area, false) {
                            self.dirty = true;
                        }
                    } else {
                        let count = self.ordered_windows(&all_windows).len();
                        let ps = self.page_size(log_w);
                        if self.paged_scroll(count, ps, -1) {
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x27 } if !self.search_focused => {
                    if self.layout_mode == CockpitLayoutMode::Focus {
                        let ordered = self.ordered_windows(&all_windows);
                        if self.focus_scroll_by(&ordered, focus_area, true) {
                            self.dirty = true;
                        }
                    } else {
                        let count = self.ordered_windows(&all_windows).len();
                        let ps = self.page_size(log_w);
                        if self.paged_scroll(count, ps, 1) {
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x26 }
                    if !self.search_focused && self.layout_mode == CockpitLayoutMode::Focus =>
                {
                    let ordered = self.ordered_windows(&all_windows);
                    if self.focus_scroll_by(&ordered, focus_area, false) {
                        self.dirty = true;
                    }
                }
                WindowEvent::KeyDown { vk: 0x28 }
                    if !self.search_focused && self.layout_mode == CockpitLayoutMode::Focus =>
                {
                    let ordered = self.ordered_windows(&all_windows);
                    if self.focus_scroll_by(&ordered, focus_area, true) {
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
                        let ordered = self.ordered_windows(&all_windows);
                        let forward = delta < 0;
                        if self.focus_scroll_by(&ordered, focus_area, forward) {
                            self.dirty = true;
                        }
                    } else if self.layout_mode == CockpitLayoutMode::Strip {
                        // Accumulate notches and apply one whole-page swap after the wheel
                        // settles. This coalesces bursts that would otherwise queue a blocking
                        // real-window remount for every notch.
                        if delta != 0 {
                            let down = if delta < 0 { 1 } else { -1 };
                            if self.strip_wheel_pending != 0
                                && self.strip_wheel_pending.signum() != down
                            {
                                self.strip_wheel_pending = 0;
                            }
                            self.strip_wheel_pending += down;
                            self.strip_wheel_due =
                                Some(Instant::now() + Duration::from_millis(STRIP_WHEEL_SETTLE_MS));
                        }
                    } else {
                        let ps = self.page_size(log_w);
                        if delta < 0 && self.scroll_offset + ps < count {
                            self.scroll_offset += 1;
                            self.dirty = true;
                        } else if delta > 0 && self.scroll_offset > 0 {
                            self.scroll_offset -= 1;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerMove { x, y } => {
                    if let Some(drag) = self.focus_resize_drag {
                        let portrait = drag.portrait;
                        let gap = FOCUS_HERO_GAP;
                        let extent = if drag.from_header {
                            if portrait {
                                let grow = if self.focus_hero_bottom {
                                    -(y - drag.start_pointer.1)
                                } else {
                                    y - drag.start_pointer.1
                                };
                                drag.start_extent + grow
                            } else {
                                let grow = if self.focus_hero_right {
                                    -(x - drag.start_pointer.0)
                                } else {
                                    x - drag.start_pointer.0
                                };
                                drag.start_extent + grow
                            }
                        } else if portrait {
                            if self.focus_hero_bottom {
                                focus_area.bottom() - y - gap * 0.5
                            } else {
                                y - focus_area.y - gap * 0.5
                            }
                        } else if self.focus_hero_right {
                            focus_area.right() - x - gap * 0.5
                        } else {
                            x - focus_area.x - gap * 0.5
                        };
                        let clamped = clamp_manual_focus_hero_extent(focus_area, portrait, extent);
                        let dim = if portrait { focus_area.h } else { focus_area.w };
                        let ratio = if dim > 0.0 {
                            (clamped / dim).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let changed = if portrait {
                            (self.focus_hero_height_ratio - ratio).abs() > 0.00005
                        } else {
                            (self.focus_hero_width_ratio - ratio).abs() > 0.00005
                        };
                        if changed {
                            if portrait {
                                self.focus_hero_height_ratio = ratio;
                            } else {
                                self.focus_hero_width_ratio = ratio;
                            }
                            self.focus_template = None;
                            self.focus_grip_hit = None;
                            self.dirty = true;
                        }
                        self.hover_pos = Some((x, y));
                        continue;
                    }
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
                WindowEvent::PointerUp { .. } => {
                    self.commit_focus_resize_drag(actions);
                }
                WindowEvent::CaptureLost => {
                    self.commit_focus_resize_drag(actions);
                }
                WindowEvent::DoubleClick { x, y } => {
                    if self.layout_mode == CockpitLayoutMode::Focus
                        && self.focus_grip_hit.is_some_and(|r| r.contains(x, y))
                    {
                        // Double-click on the resize grip: back to the automatic content-derived size.
                        self.focus_hero_width_ratio = 0.0;
                        self.focus_hero_height_ratio = 0.0;
                        self.focus_hero_width_locked = false;
                        self.focus_hero_height_locked = false;
                        self.focus_template = None;
                        self.focus_resize_drag = None;
                        actions.push(AppAction::ResetStageFocusHeroSize);
                        self.schedule_dwm_refresh();
                        self.dirty = true;
                    } else {
                        let on_size_control = self
                            .hits
                            .iter()
                            .rev()
                            .find(|(r, _)| r.contains(x, y))
                            .is_some_and(|(_, h)| {
                                matches!(
                                    h,
                                    CockpitHit::ToggleFocusSizeLock
                                        | CockpitHit::FocusResizeFromHeader
                                )
                            });
                        let target = if on_size_control {
                            None
                        } else {
                            self.card_headers
                                .iter()
                                .chain(self.card_viewports.iter())
                                .find(|(r, _)| r.contains(x, y))
                                .map(|(_, h)| *h)
                        };
                        if let Some(hwnd) = target {
                            self.layout_mode = CockpitLayoutMode::Focus;
                            self.focus_rail_offset = 0;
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
                    ..
                } => {
                    if let Some((_, hit)) =
                        self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).cloned()
                    {
                        if let CockpitHit::CardSelectViewport(h) | CockpitHit::CardToggleReal(h)
                            | CockpitHit::CardFocusHero(h) | CockpitHit::CardTransfer(h)
                            | CockpitHit::CardClose(h) = &hit
                        {
                            self.auto_suppressed.remove(h);
                            self.auto_failures.retain(|&(id, _), _| id != *h);
                            self.auto_attempted.retain(|&(id, _)| id != *h);
                            self.take_preview(*h);
                        }
                        match hit {
                            CockpitHit::CloseCockpit => {
                                self.request_close(actions);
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
                                self.schedule_dwm_refresh();
                                self.dirty = true;
                            }
                            CockpitHit::SetLayout(m) => {
                                self.layout_mode = m;
                                self.strip_suppressed_hwnds.clear();
                                self.scroll_offset = 0;
                                self.focus_rail_offset = 0;
                                self.strip_wheel_pending = 0;
                                self.strip_wheel_due = None;
                                if m == CockpitLayoutMode::Focus {
                                    if self.selected_hwnd > 0 {
                                        self.focused_hero_hwnd = self.selected_hwnd;
                                    }
                                    if self.focused_hero_hwnd > 0 && !self.auto_live.contains_key(&self.focused_hero_hwnd) && !snap.windows.iter().any(|w| w.hwnd == self.focused_hero_hwnd && w.minimized) {
                                        self.pending_activate_hwnd = Some(self.focused_hero_hwnd);
                                    }
                                }
                                self.needs_z_sync = true;
                                self.schedule_dwm_refresh();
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
                            CockpitHit::OpenLaunchpad => {
                                self.search_focused = false;
                                self.ime_preedit.clear();
                                self.sync_click_raise_guard();
                                actions.push(AppAction::ToggleLaunchpad);
                                self.dirty = true;
                            }
                            CockpitHit::PrevPage => {
                                let count = self.ordered_windows(&all_windows).len();
                                let ps = self.page_size(log_w);
                                if self.paged_scroll(count, ps, -1) {
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::NextPage => {
                                let count = self.ordered_windows(&all_windows).len();
                                let ps = self.page_size(log_w);
                                if self.paged_scroll(count, ps, 1) {
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::FocusRailUp => {
                                let ordered = self.ordered_windows(&all_windows);
                                if self.focus_scroll_by(&ordered, focus_area, false) {
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::FocusRailDown => {
                                let ordered = self.ordered_windows(&all_windows);
                                if self.focus_scroll_by(&ordered, focus_area, true) {
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::OpenLatestDownload(p) => {
                                self.request_close(actions);
                                actions.push(AppAction::LaunchPath(p));
                                return;
                            }
                            CockpitHit::OpenAiDetail => {
                                self.request_close(actions);
                                actions.push(AppAction::ToggleAiQuotaPopover(0.0));
                                return;
                            }
                            CockpitHit::RefreshAll => {
                                self.refresh_background_chat_apps(snap, true);
                                actions.push(AppAction::RefreshAll);
                                self.dirty = true;
                            }
                            CockpitHit::WakeTrayApp(path) => {
                                actions.push(AppAction::LaunchPath(path));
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
                                    self.minimize_card(h, snap, actions);
                                    self.dirty = true;
                                }
                            }
                            CockpitHit::CardFocusHero(h) => {
                                self.layout_mode = CockpitLayoutMode::Focus;
                                self.strip_suppressed_hwnds.clear();
                                self.focus_rail_offset = 0;
                                self.focused_hero_hwnd = h;
                                self.selected_hwnd = h;
                                self.pending_activate_hwnd = Some(h);
                                self.scroll_offset = 0;
                                self.needs_z_sync = true;
                                self.schedule_dwm_refresh();
                                self.dirty = true;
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
                                if self.reflow_policy.is_some() && self.layout_mode != CockpitLayoutMode::Focus
                                    && self.mounted_rects.contains_key(&h)
                                {
                                    if let Some(win) = snap.windows.iter().find(|w| w.hwnd == h) {
                                        self.auto_suppressed.insert(h, win.pid);
                                    }
                                    self.restore_single_real_window(h);
                                    self.dirty = true;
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
                                self.schedule_dwm_refresh();
                                self.dirty = true;
                            }
                            CockpitHit::CardSelectViewport(h) => {
                                if self.native_paths.contains_key(&h) {
                                    self.request_close(actions);
                                    actions.push(AppAction::FocusWindow(h));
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
                                self.schedule_dwm_refresh();
                                self.dirty = true;
                            }
                            CockpitHit::CardTransfer(h) => {
                                if h > 0 {
                                    if let Some(target) = self.transfer_target {
                                        actions.push(AppAction::TransferStageWindow {
                                            hwnd: h,
                                            target,
                                        });
                                    }
                                }
                            }
                            CockpitHit::FocusResizeHandle => {
                                let portrait = focus_area.h > focus_area.w;
                                let locked = if portrait {
                                    self.focus_hero_height_locked
                                } else {
                                    self.focus_hero_width_locked
                                };
                                if !locked {
                                    let ordered = self.ordered_windows(&all_windows);
                                    self.begin_focus_resize(&ordered, focus_area, (x, y), false);
                                }
                            }
                            CockpitHit::FocusResizeFromHeader => {
                                let portrait = focus_area.h > focus_area.w;
                                let locked = if portrait {
                                    self.focus_hero_height_locked
                                } else {
                                    self.focus_hero_width_locked
                                };
                                if !locked {
                                    let ordered = self.ordered_windows(&all_windows);
                                    self.begin_focus_resize(&ordered, focus_area, (x, y), true);
                                }
                            }
                            CockpitHit::ToggleFocusSizeLock => {
                                let ordered = self.ordered_windows(&all_windows);
                                let fl = self.focus_layout_for(&ordered, focus_area);
                                let portrait = focus_area.h > focus_area.w;
                                let currently_locked = if portrait {
                                    self.focus_hero_height_locked
                                } else {
                                    self.focus_hero_width_locked
                                };
                                let locked = !currently_locked;
                                let mut ratio = if portrait {
                                    self.focus_hero_height_ratio
                                } else {
                                    self.focus_hero_width_ratio
                                };
                                if locked && ratio <= 0.0 {
                                    let extent = if portrait {
                                        fl.hero_rect.h
                                    } else {
                                        fl.hero_rect.w
                                    };
                                    let dim = if portrait { focus_area.h } else { focus_area.w };
                                    ratio = if dim > 0.0 {
                                        (extent / dim).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    if portrait {
                                        self.focus_hero_height_ratio = ratio;
                                    } else {
                                        self.focus_hero_width_ratio = ratio;
                                    }
                                }
                                if portrait {
                                    self.focus_hero_height_locked = locked;
                                } else {
                                    self.focus_hero_width_locked = locked;
                                }
                                self.focus_template = None;
                                actions.push(AppAction::SetStageFocusHeroGeometry {
                                    portrait,
                                    ratio,
                                    locked,
                                });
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
                        self.request_close(actions);
                        return;
                    }
                }
                _ => {}
            }
        }
        let focus_ctx_after = (
            self.layout_mode,
            self.search_query.clone(),
            self.agent_only,
        );
        // Only filter/search/mode changes rebuild the template. Switching which window is the
        // hero keeps the rail card geometry frozen, so cards do not resize/reflow on every
        // switch. Ordinary new-window discovery must not rebuild it either.
        if focus_ctx_after != focus_ctx_before {
            self.focus_template = None;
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
        let render_started = Instant::now();
        if !self.open {
            self.restore_all_real_windows();
            self.win.hide_and_release();
            self.dirty = false;
            self.last_render_timing = StageRenderTiming::default();
            return;
        }

        if self.secondary {
            // Secondary monitors can change DPI/scale without rebuilding the cockpit.
            self.win.refresh_dpi_scale();
        }
        let dpi = self.win.dpi_scale.max(0.5);
        let lw = (self.screen_w as f32 / dpi).round() as i32;
        let lh = (self.screen_h as f32 / dpi).round() as i32;
        self.win.set_bounds(self.screen_left, self.screen_top, lw, lh);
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
        let focus_double = cfg.stage_wall.focus_columns == "double";
        let focus_hero_right = cfg.stage_wall.focus_hero_side == "right";
        let focus_hero_bottom = cfg.stage_wall.focus_hero_vertical == "bottom";
        let focus_hud_bottom = if self.secondary {
            cfg.stage_wall.focus_secondary_hud_vertical == "bottom"
        } else {
            cfg.stage_wall.focus_hud_vertical == "bottom"
        };
        let focus_rail_header_bottom = if self.secondary {
            cfg.stage_wall.focus_secondary_rail_header_vertical == "bottom"
        } else {
            cfg.stage_wall.focus_rail_header_vertical == "bottom"
        };
        let cfg_focus_w_ratio = sanitize_focus_hero_ratio(cfg.stage_wall.focus_hero_width_ratio);
        let cfg_focus_h_ratio = sanitize_focus_hero_ratio(cfg.stage_wall.focus_hero_height_ratio);
        let cfg_focus_w_locked = cfg.stage_wall.focus_hero_width_locked;
        let cfg_focus_h_locked = cfg.stage_wall.focus_hero_height_locked;
        let mut focus_cfg_changed = false;
        if focus_double != self.focus_double_columns {
            self.focus_double_columns = focus_double;
            focus_cfg_changed = true;
        }
        if focus_hero_right != self.focus_hero_right {
            self.focus_hero_right = focus_hero_right;
            focus_cfg_changed = true;
        }
        if focus_hero_bottom != self.focus_hero_bottom {
            self.focus_hero_bottom = focus_hero_bottom;
            focus_cfg_changed = true;
        }
        if focus_hud_bottom != self.focus_hud_bottom {
            self.focus_hud_bottom = focus_hud_bottom;
            focus_cfg_changed = true;
        }
        if focus_rail_header_bottom != self.focus_rail_header_bottom {
            self.focus_rail_header_bottom = focus_rail_header_bottom;
            focus_cfg_changed = true;
        }
        if self.focus_resize_drag.is_none() {
            // While a drag is active the local ratio is the source of truth until the
            // PointerUp action is persisted. A locked view may also have captured its
            // current automatic size locally for one frame before the config round-trip.
            let keep_local_w = cfg_focus_w_locked
                && self.focus_hero_width_locked
                && cfg_focus_w_ratio == 0.0
                && self.focus_hero_width_ratio > 0.0;
            if !keep_local_w && (self.focus_hero_width_ratio - cfg_focus_w_ratio).abs() > 0.0005 {
                self.focus_hero_width_ratio = cfg_focus_w_ratio;
                focus_cfg_changed = true;
            }
            let keep_local_h = cfg_focus_h_locked
                && self.focus_hero_height_locked
                && cfg_focus_h_ratio == 0.0
                && self.focus_hero_height_ratio > 0.0;
            if !keep_local_h && (self.focus_hero_height_ratio - cfg_focus_h_ratio).abs() > 0.0005 {
                self.focus_hero_height_ratio = cfg_focus_h_ratio;
                focus_cfg_changed = true;
            }
            if cfg_focus_w_locked != self.focus_hero_width_locked {
                self.focus_hero_width_locked = cfg_focus_w_locked;
                focus_cfg_changed = true;
            }
            if cfg_focus_h_locked != self.focus_hero_height_locked {
                self.focus_hero_height_locked = cfg_focus_h_locked;
                focus_cfg_changed = true;
            }
        }
        if focus_cfg_changed {
            self.focus_template = None;
        }
        let now = Local::now();
        let clock_txt = now.format("%H:%M").to_string();

        self.refresh_background_chat_apps(snap, false);
        self.refresh_handoffs(snap);
        let known_before: HashSet<isize> = self.session_order.iter().copied().collect();
        let had_known_windows = !known_before.is_empty();
        let all_windows = self.combined_windows(snap);
        let new_hwnds: HashSet<isize> = all_windows
            .iter()
            .filter(|win| !known_before.contains(&win.hwnd))
            .map(|win| win.hwnd)
            .collect();
        self.sync_session_order(&all_windows);

        // Ensure app icons for real windows and background chat wake icons are cached.
        let mut missing_icons: Vec<String> = Vec::new();
        for win in &all_windows {
            if !win.exe_path.is_empty()
                && gpu.get_cached_bitmap(&win.exe_path).is_none()
                && self.requested_icons.insert(win.exe_path.clone())
            {
                missing_icons.push(win.exe_path.clone());
            }
        }
        for app in &self.background_chat_apps {
            if !app.exe_path.is_empty()
                && gpu.get_cached_bitmap(&app.exe_path).is_none()
                && self.requested_icons.insert(app.exe_path.clone())
            {
                missing_icons.push(app.exe_path.clone());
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
        self.apply_pending_reveal(&all_windows, &ordered, ps);
        if self.layout_mode == CockpitLayoutMode::Focus
            && (self.focused_hero_hwnd == 0
                || !ordered.iter().any(|win| win.hwnd == self.focused_hero_hwnd))
        {
            self.focused_hero_hwnd = ordered
                .iter()
                .find(|win| win.hwnd > 0)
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

        let (hud_top, sub_y, area) = stage_chrome_geometry(
            w,
            h,
            self.layout_mode == CockpitLayoutMode::Focus,
            self.focus_hud_bottom,
        );
        let sub_h = FOCUS_SUB_H;
        if self.layout_mode != CockpitLayoutMode::Focus {
            self.focus_template = None;
        }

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
                let mut fl = if remaining.is_empty() {
                    self.focus_template = None;
                    let opts = self.focus_layout_options(area);
                    compute_focus_layout_ext(
                        area,
                        &[],
                        self.focus_rail_offset,
                        0,
                        FOCUS_DEFAULT_ASPECT,
                        opts,
                    )
                } else {
                    let hero_aspect = focus_window_aspect(hero);
                    self.ensure_focus_template(remaining, hero_aspect, area);
                    match self.focus_template.as_ref() {
                        Some(template) => {
                            template.layout(remaining.len(), self.focus_rail_offset)
                        }
                        None => {
                            let opts = self.focus_layout_options(area);
                            compute_focus_layout_ext(
                                area,
                                &[],
                                self.focus_rail_offset,
                                0,
                                FOCUS_DEFAULT_ASPECT,
                                opts,
                            )
                        }
                    }
                };
                // A newly opened window (including Chrome's drag-tab-out window) appends to the
                // frozen order. When the rail is already full, page to the newest arrival instead
                // of leaving it invisibly below the fold. Existing card geometry stays untouched.
                if had_known_windows
                    && !new_hwnds.is_empty()
                    && self.search_query.trim().is_empty()
                    && !self.agent_only
                {
                    if let Some(last_new) =
                        remaining.iter().rposition(|win| new_hwnds.contains(&win.hwnd))
                    {
                        let shown = fl.side_rects.len();
                        let next = focus_offset_to_reveal(
                            fl.rail_offset,
                            last_new,
                            shown,
                            fl.columns,
                            fl.rail_total,
                        );
                        if next != fl.rail_offset {
                            if let Some(template) = self.focus_template.as_ref() {
                                let updated = template.layout(remaining.len(), next);
                                if updated.rail_offset == next {
                                    fl = updated;
                                }
                            }
                        }
                    }
                }
                self.focus_rail_offset = fl.rail_offset;
                // A size lock requested from Settings (without a stored ratio yet) freezes
                // the currently displayed automatic size. Persist that ratio once.
                let portrait_now = area.h > area.w;
                let locked_now = if portrait_now {
                    self.focus_hero_height_locked
                } else {
                    self.focus_hero_width_locked
                };
                if locked_now && self.focus_resize_drag.is_none() {
                    let portrait = portrait_now;
                    let ratio_now = if portrait {
                        self.focus_hero_height_ratio
                    } else {
                        self.focus_hero_width_ratio
                    };
                    if ratio_now <= 0.0 {
                        let dim = if portrait { area.h } else { area.w };
                        let extent = if portrait {
                            fl.hero_rect.h
                        } else {
                            fl.hero_rect.w
                        };
                        if dim > 0.0 {
                            let ratio = (extent / dim).clamp(0.0, 1.0);
                            if portrait {
                                self.focus_hero_height_ratio = ratio;
                            } else {
                                self.focus_hero_width_ratio = ratio;
                            }
                            actions.push(AppAction::SetStageFocusHeroGeometry {
                                portrait,
                                ratio,
                                locked: true,
                            });
                        }
                    }
                }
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

        // Opt-in Stage Wall dynamic monitoring: cards of minimized windows in Spatial/Focus
        // may temporarily restore their source beneath the topmost cockpit for live DWM
        // thumbnails, then re-minimize on leave/close. Automatic card-aspect resizing,
        // reflow and all-real Strip/Spatial remain disabled so Stage Wall never moves or
        // resizes the user's windows just to draw cards.
        let live = cfg.stage_wall.experimental_live_previews;
        let reflow = false;
        let blocked = &cfg.stage_wall.experimental_live_resize_blacklist;
        let force_real = false;
        let policy: Option<(CockpitLayoutMode, &Vec<String>)> = None;
        if self.reflow_policy.as_ref().map(|(mode, list)| (*mode, list)) != policy {
            self.auto_live.clear();
            self.auto_attempted.clear();
            self.auto_failures.clear();
            self.auto_retry = None;
            if self.reflow_policy.is_some() {
                self.restore_all_real_windows();
            }
            self.reflow_policy = policy.map(|(mode, list)| (mode, list.clone()));
        }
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
        if force_real && self.layout_mode == CockpitLayoutMode::Spatial {
            desired_real_ids.extend(visible.iter().filter(|w| w.hwnd > 0 && w.pid != 0
                && !self.uipi_fallback_hwnds.contains(&w.hwnd)).map(|w| w.hwnd));
        }
        let mut restoring = HashSet::<isize>::new();
        desired_real_ids.retain(|hwnd| {
            if live && visible.iter().any(|w| w.hwnd == *hwnd && self.auto_suppressed.get(hwnd) == Some(&w.pid)) {
                return false;
            }
            if reflow && visible.iter().any(|w| w.hwnd == *hwnd && resize_blacklist_matches(w, blocked))
                && self.pending_activate_hwnd != Some(*hwnd) {
                return false;
            }
            if !self.auto_live.contains_key(hwnd)
                && !self.live_preview.as_ref().is_some_and(|l| l.hwnd == *hwnd)
                && macdesk_win32::window_preview::StageLivePreview::busy(*hwnd) {
                restoring.insert(*hwnd);
                return false;
            }
            !self.native_paths.contains_key(hwnd)
                && (force_real || self.pending_activate_hwnd == Some(*hwnd)
                    || self.original_snapshots.contains_key(hwnd)
                    || (!visible.iter().any(|w| w.hwnd == *hwnd && w.minimized)
                        && !macdesk_win32::windows::is_window_minimized(*hwnd)
                        && !self.auto_live.contains_key(hwnd)
                        && !self.live_preview.as_ref().is_some_and(|live| live.hwnd == *hwnd)))
        });
        let all_real_active = !desired_real_ids.is_empty()
            && (force_real || self.all_real_spatial
                || self.layout_mode == CockpitLayoutMode::Strip
                || (self.layout_mode == CockpitLayoutMode::Focus && !visible.is_empty()));
        // A window that becomes a real card (hero / all-real) starts a fresh live history so
        // when it later returns to a minimized side card it may auto-restore again.
        for id in &desired_real_ids {
            self.auto_failures.retain(|&(h, _), _| h != *id);
            self.auto_attempted.retain(|&(h, _)| h != *id);
        }

        let layout_mode = self.layout_mode;
        let theme_mode = self.theme_mode;
        let agent_only = self.agent_only;
        let search_query = self.search_query.clone();
        let search_focused = self.search_focused;
        let ime_preedit = self.ime_preedit.clone();
        let mut ime_caret: Option<(f32, f32, f32)> = None;
        let selected_hwnd = self.selected_hwnd;
        let pinned_set: HashSet<isize> = self.pinned_order.iter().copied().collect();
        let hover_pos = self.hover_pos;
        let cropped = self.cropped_hwnds.clone();
        let bg_chat_apps = self.background_chat_apps.clone();
        let transfer_enabled = self.transfer_target.is_some();
        let transfer_label = if self.secondary { "→主屏" } else { "→副屏" };
        let mut bg_chat_rects: Vec<(RectF, String)> = Vec::new();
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
        let automatic = live && (reflow || self.layout_mode != CockpitLayoutMode::Strip);
        for &id in &desired_real_ids {
            self.take_preview(id);
            // A hidden-in-place WGC source must be returned to its real minimized placement
            // (and lose the alpha-0 layered style) before it is mounted as a real hero window.
            // Covers layout switches that make such a card real without a pending click.
            if macdesk_win32::window_preview::offscreen_preview_active(id) {
                macdesk_win32::window_preview::restore_offscreen_preview(id);
            }
        }
        let waiting = !restoring.is_empty();
        restoring.extend(&desired_real_ids);
        self.sync_auto_live(automatic, &visible, &restoring, &card_rects, waiting);
        let live_now = Instant::now();
        let auto_live_ids: Vec<isize> = self.auto_live.keys().copied().collect();
        self.live_ready_at
            .retain(|id, _| auto_live_ids.contains(id));
        for &id in &auto_live_ids {
            if macdesk_win32::windows::is_window_minimized(id) {
                self.live_ready_at.remove(&id);
            } else {
                self.live_ready_at
                    .entry(id)
                    .or_insert(live_now + LIVE_RESTORE_SETTLE_HOLD);
            }
        }
        let allow_preview = cfg.dock.minimized_preview && !snap.shell_suspended();
        let mut requested_minimized_previews: Vec<(isize, u32, f32, f32)> = Vec::new();
        let mut hidden_live_wanted: HashMap<isize, u32> = HashMap::new();
        if let Some(live) = &self.live_preview {
            if desired_real_ids.contains(&live.hwnd) {
                self.live_preview.take().unwrap().take_over();
            } else if !allow_preview || !visible.iter().any(|w| w.hwnd == live.hwnd && w.pid == live.pid) {
                self.live_preview = None;
            }
        }
        let preview_cards = &self.preview_cards;
        let hidden_live_frames = &self.hidden_live_frames;
        let stage_monitor_rect = self.monitor_rect();
            let mut desired_mounts: Vec<(isize, ScreenRect)> = Vec::with_capacity(8);
        let focus_resize_dragging = self.focus_resize_drag.is_some();
        let focus_portrait = area.h > area.w;
        let focus_size_locked = if focus_portrait {
            self.focus_hero_height_locked
        } else {
            self.focus_hero_width_locked
        };
        let focus_has_manual = if focus_portrait {
            self.focus_hero_height_ratio > 0.0
        } else {
            self.focus_hero_width_ratio > 0.0
        };
        let focus_pct = focus_layout_opt
            .as_ref()
            .map(|fl| {
                let dim = if focus_portrait { area.h } else { area.w };
                let extent = if focus_portrait {
                    fl.hero_rect.h
                } else {
                    fl.hero_rect.w
                };
                if dim > 0.0 {
                    extent / dim * 100.0
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        // Visible resize grip in the gap between the hero and the remaining-window rail.
        // Hidden while locked; with zero remaining windows it only exists after a manual resize
        // has already created free space.
        let focus_grip: Option<(RectF, RectF)> = if layout_mode == CockpitLayoutMode::Focus
            && !focus_size_locked
        {
            focus_layout_opt
                .as_ref()
                .filter(|fl| fl.rail_total > 0 || focus_has_manual)
                .map(|fl| {
                    if focus_portrait {
                        let gy = if self.focus_hero_bottom {
                            fl.hero_rect.y - 7.0
                        } else {
                            fl.hero_rect.bottom() + 7.0
                        };
                        (
                            RectF::new(area.cx() - 30.0, gy - 4.0, 60.0, 8.0),
                            RectF::new(area.cx() - 46.0, gy - 12.0, 92.0, 24.0),
                        )
                    } else {
                        let gx = if self.focus_hero_right {
                            fl.hero_rect.x - 7.0
                        } else {
                            fl.hero_rect.right() + 7.0
                        };
                        (
                            RectF::new(gx - 4.0, area.cy() - 30.0, 8.0, 60.0),
                            RectF::new(gx - 12.0, area.cy() - 46.0, 24.0, 92.0),
                        )
                    }
                })
        } else {
            None
        };
        let mut focus_grip_hit_this: Option<RectF> = None;

        let canvas_started = Instant::now();
        let prep_us = canvas_started.duration_since(render_started).as_micros() as u64;
        let mut canvas_draw_us = 0u64;
        let mut card_diag: Vec<String> = Vec::with_capacity(12);
        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            let draw_started = Instant::now();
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
            if !force_real { hits.push((grn_r.inset(-4.0, -5.0), CockpitHit::ToggleAllRealMode)); }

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

            // 2b. Background Tray Wake Icons: chat apps in v1.7.2's tray-wake scope, only
            // while tray-resident. Kept out of the window-card list; clicking wakes the real
            // window and hovering forwards to the app's native tray hover popup.
            if !bg_chat_apps.is_empty() {
                let btn = 34.0f32;
                let gap = 6.0f32;
                let n = bg_chat_apps.len() as f32;
                let cluster_w = n * btn + (n - 1.0) * gap;
                let telemetry_right = if w >= 1220.0 {
                    px + 158.0
                } else if w >= 1060.0 {
                    px
                } else {
                    290.0
                };
                let start_x = seg_r.x - 14.0 - cluster_w;
                if start_x >= telemetry_right + 12.0 {
                    for (i, app) in bg_chat_apps.iter().enumerate() {
                        let r = RectF::new(
                            start_x + i as f32 * (btn + gap),
                            hud_top + 6.0,
                            btn,
                            btn,
                        );
                        let hov = hover_pos.is_some_and(|(hx, hy)| r.contains(hx, hy));
                        c.fill_circle(
                            r.cx(),
                            r.cy(),
                            btn * 0.5,
                            if hov { pal.gold_soft } else { pal.pill_bg },
                        );
                        c.stroke_circle(
                            r.cx(),
                            r.cy(),
                            btn * 0.5,
                            if hov { pal.gold } else { pal.pill_rim },
                            if hov { 1.2 } else { 1.0 },
                        );
                        let icon_sz = 22.0f32;
                        if let Some(bmp) = gpu.get_cached_bitmap(&app.exe_path) {
                            c.draw_bitmap(
                                &bmp,
                                RectF::new(
                                    r.cx() - icon_sz * 0.5,
                                    r.cy() - icon_sz * 0.5,
                                    icon_sz,
                                    icon_sz,
                                ),
                                1.0,
                            );
                        } else {
                            c.draw_text(
                                app.app_name,
                                r,
                                10.5,
                                TextWeight::Bold,
                                if hov { pal.gold } else { pal.text },
                                TextAlign::Center,
                            );
                        }
                        // Small gold tray-running status dot.
                        c.fill_circle(r.right() - 5.5, r.bottom() - 5.5, 2.4, pal.gold);
                        hits.push((r, CockpitHit::WakeTrayApp(app.exe_path.clone())));
                        bg_chat_rects.push((r, app.exe_path.clone()));
                    }
                }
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
            let real_lbl = if force_real {
                format!("自动真窗 ({real_cnt})")
            } else if real_cnt > 0 {
                format!("● 真窗互动中 ({real_cnt})")
            } else {
                "开启全真窗互动".into()
            };
            c.draw_text(
                &real_lbl,
                all_real_r,
                14.0,
                TextWeight::SemiBold,
                if real_cnt > 0 { pal.gold } else { pal.text },
                TextAlign::Center,
            );
            if !force_real { hits.push((all_real_r, CockpitHit::ToggleAllRealMode)); }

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

            // Launchpad entry stays visible while Stage Wall hides the Dock/menubar, so a new app
            // can be opened without leaving the cockpit (Alt+F1 still toggles the same overlay).
            let launch_r = RectF::new(search_r.right() + 10.0, sub_y, 106.0, sub_h);
            let hov_launch = hover_pos.is_some_and(|(hx, hy)| launch_r.contains(hx, hy));
            c.fill_rounded_rect(
                launch_r,
                14.0,
                if hov_launch {
                    pal.gold
                } else {
                    pal.pill_bg
                },
            );
            c.stroke_rounded_rect(
                launch_r,
                14.0,
                if hov_launch {
                    pal.gold
                } else {
                    pal.pill_rim
                },
                0.9,
            );
            c.draw_text(
                "＋ 启动应用",
                launch_r,
                10.6,
                TextWeight::SemiBold,
                if hov_launch {
                    pal.on_gold
                } else {
                    pal.text
                },
                TextAlign::Center,
            );
            hits.push((launch_r, CockpitHit::OpenLaunchpad));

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

            let note_w = (right_anchor - launch_r.right() - 12.0).max(0.0);
            if note_w > 220.0 {
                c.draw_text_ex(
                    "退出自动无损还原桌面 | 单击卡片即可真窗实时互动 | Tab 切换模式",
                    RectF::new(launch_r.right() + 12.0, sub_y, note_w, sub_h),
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
                        let scrolling = fl.rail_total > shown_n;
                        let lbl = format!("剩余窗口 ({})", fl.rail_total);
                        let lbl_w = if scrolling {
                            (rh.w - 10.0 - 8.0 - 50.0 - 6.0).max(48.0)
                        } else {
                            (rh.w - 20.0).min(118.0)
                        };
                        c.draw_text(
                            &lbl,
                            RectF::new(rh.x + 10.0, rh.y, lbl_w, rh.h),
                            10.6,
                            TextWeight::SemiBold,
                            pal.text,
                            TextAlign::Left,
                        );
                        if scrolling {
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
                            let range_x = rh.x + 10.0 + lbl_w + 6.0;
                            let range_w = up_r.x - range_x - 6.0;
                            if range_w >= 36.0 {
                                c.draw_text(
                                    &range_txt,
                                    RectF::new(range_x, rh.y, range_w, rh.h),
                                    9.8,
                                    TextWeight::Medium,
                                    pal.muted,
                                    TextAlign::Right,
                                );
                            }
                        } else if rh.w >= 190.0 {
                            let hint_x = rh.x + 10.0 + lbl_w + 6.0;
                            let hint_w = rh.right() - 10.0 - hint_x;
                            if hint_w >= 50.0 {
                                c.draw_text(
                                    "点击卡片切换",
                                    RectF::new(hint_x, rh.y, hint_w, rh.h),
                                    9.8,
                                    TextWeight::Normal,
                                    pal.muted.with_alpha(0.75),
                                    TextAlign::Right,
                                );
                            }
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
                    let is_focus_hero = layout_mode == CockpitLayoutMode::Focus && idx == 0;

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

                    let hdr_h = if is_focus_side {
                        FOCUS_SIDE_HEADER_H
                    } else {
                        34.0f32
                    };
                    let hdr = RectF::new(card.x + 1.0, card.y + 1.0, card.w - 2.0, hdr_h);
                    card_headers.push((hdr, win.hwnd));
                    c.fill_rounded_rect(hdr, 13.0, pal.card_hdr);
                    c.draw_line(card.x, hdr.bottom(), card.right(), hdr.bottom(), pal.divider, 0.8);

                    let mut ix = hdr.x + 10.0;
                    let mut ctrl_left: f32;

                    if is_focus_side {
                        // Compact Right-Column Card Header: clicking header OR viewport swaps into Left Hero!
                        hits.push((hdr, CockpitHit::CardSelectViewport(win.hwnd)));
                        let close_btn = draw_focus_close_button(
                            c,
                            hdr,
                            win.hwnd,
                            hover_pos,
                            &pal,
                            &mut hits,
                        );
                        ctrl_left = close_btn.x - 6.0;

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
                        if transfer_enabled {
                            let transfer_btn = RectF::new(
                                ctrl_left - 46.0,
                                hdr.cy() - 9.0,
                                46.0,
                                18.0,
                            );
                            c.fill_rounded_rect(
                                transfer_btn,
                                9.0,
                                if is_hov {
                                    pal.ice.with_alpha(0.34)
                                } else {
                                    pal.ice_soft
                                },
                            );
                            c.draw_text(
                                transfer_label,
                                transfer_btn,
                                8.8,
                                TextWeight::Bold,
                                pal.ice,
                                TextAlign::Center,
                            );
                            hits.push((transfer_btn, CockpitHit::CardTransfer(win.hwnd)));
                            ctrl_left = transfer_btn.x - 6.0;
                        }
                    } else {
                        // Full Card Header: Traffic lights + [自定景框] [★] [关闭 / 真窗中 × / 真窗]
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

                        if layout_mode == CockpitLayoutMode::Focus {
                            let close_btn = draw_focus_close_button(
                                c,
                                hdr,
                                win.hwnd,
                                hover_pos,
                                &pal,
                                &mut hits,
                            );
                            ctrl_left = close_btn.x - 6.0;
                            if is_focus_hero {
                                // Size lock toggle: freezes the user-adjusted hero extent so
                                // switching hero windows / rail changes never re-fit it.
                                let lock_btn =
                                    RectF::new(ctrl_left - 74.0, hdr.cy() - 10.5, 74.0, 21.0);
                                let lock_hov = hover_pos
                                    .is_some_and(|(hx, hy)| lock_btn.contains(hx, hy));
                                c.fill_rounded_rect(
                                    lock_btn,
                                    10.5,
                                    if focus_size_locked {
                                        pal.gold
                                    } else if lock_hov {
                                        pal.gold_soft
                                    } else {
                                        pal.divider
                                    },
                                );
                                c.stroke_rounded_rect(
                                    lock_btn,
                                    10.5,
                                    if focus_size_locked {
                                        pal.gold
                                    } else {
                                        pal.pill_rim
                                    },
                                    0.85,
                                );
                                c.draw_text(
                                    if focus_size_locked {
                                        "已锁大小"
                                    } else {
                                        "锁定大小"
                                    },
                                    lock_btn,
                                    9.6,
                                    TextWeight::SemiBold,
                                    if focus_size_locked {
                                        pal.on_gold
                                    } else if lock_hov {
                                        pal.gold
                                    } else {
                                        pal.muted
                                    },
                                    TextAlign::Center,
                                );
                                hits.push((lock_btn, CockpitHit::ToggleFocusSizeLock));
                                ctrl_left = lock_btn.x - 6.0;
                                if !focus_size_locked && card.w >= 500.0 {
                                    // Drag this button to grow/shrink the hero along its
                                    // adjustable axis (width on landscape, height on portrait).
                                    let drag_btn = RectF::new(
                                        ctrl_left - 70.0,
                                        hdr.cy() - 10.5,
                                        70.0,
                                        21.0,
                                    );
                                    let drag_hov = hover_pos
                                        .is_some_and(|(hx, hy)| drag_btn.contains(hx, hy));
                                    c.fill_rounded_rect(
                                        drag_btn,
                                        10.5,
                                        if focus_resize_dragging {
                                            pal.ice
                                        } else if drag_hov {
                                            pal.ice_soft
                                        } else {
                                            pal.divider
                                        },
                                    );
                                    c.stroke_rounded_rect(
                                        drag_btn,
                                        10.5,
                                        pal.ice.with_alpha(if drag_hov
                                            || focus_resize_dragging
                                        {
                                            0.8
                                        } else {
                                            0.3
                                        }),
                                        0.8,
                                    );
                                    c.draw_text(
                                        if focus_portrait {
                                            "↕ 调大小"
                                        } else {
                                            "↔ 调大小"
                                        },
                                        drag_btn,
                                        9.6,
                                        TextWeight::SemiBold,
                                        if focus_resize_dragging {
                                            Color::rgba(1.0, 1.0, 1.0, 0.98)
                                        } else if drag_hov {
                                            pal.ice
                                        } else {
                                            pal.muted
                                        },
                                        TextAlign::Center,
                                    );
                                    hits.push((drag_btn, CockpitHit::FocusResizeFromHeader));
                                    ctrl_left = drag_btn.x - 6.0;
                                }
                            }
                        } else {
                            let real_btn_w = if is_real {
                                68.0
                            } else {
                                48.0
                            };
                            let real_btn = RectF::new(
                                hdr.right() - real_btn_w - 8.0,
                                hdr.cy() - 10.5,
                                real_btn_w,
                                21.0,
                            );
                            let hov_real =
                                hover_pos.is_some_and(|(hx, hy)| real_btn.contains(hx, hy));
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
                            c.stroke_rounded_rect(
                                real_btn,
                                10.5,
                                pal.gold.with_alpha(0.65),
                                0.85,
                            );
                            c.draw_text(
                                if native_only {
                                    "原生打开"
                                } else if is_real {
                                    "真窗中 ×"
                                } else {
                                    "真窗"
                                },
                                real_btn,
                                10.0,
                                TextWeight::Bold,
                                if is_real { pal.on_gold } else { pal.gold },
                                TextAlign::Center,
                            );
                            hits.push((
                                real_btn,
                                if native_only {
                                    CockpitHit::CardSelectViewport(win.hwnd)
                                } else {
                                    CockpitHit::CardToggleReal(win.hwnd)
                                },
                            ));

                            ctrl_left = real_btn.x - 6.0;
                        }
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

                        if transfer_enabled && card.w >= 300.0 {
                            let transfer_btn = RectF::new(
                                ctrl_left - 46.0,
                                hdr.cy() - 10.5,
                                46.0,
                                21.0,
                            );
                            c.fill_rounded_rect(
                                transfer_btn,
                                10.5,
                                if is_hov {
                                    pal.ice.with_alpha(0.34)
                                } else {
                                    pal.ice_soft
                                },
                            );
                            c.draw_text(
                                transfer_label,
                                transfer_btn,
                                9.4,
                                TextWeight::Bold,
                                pal.ice,
                                TextAlign::Center,
                            );
                            hits.push((transfer_btn, CockpitHit::CardTransfer(win.hwnd)));
                            ctrl_left = transfer_btn.x - 6.0;
                        }

                        if !is_real && !native_only && card.w >= 320.0 {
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
                    let title_w = (ctrl_left - ix - 14.0 - badge_space).max(28.0);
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
                        .min(ctrl_left - 8.0 - badge_space);
                    let dot_col = if is_real {
                        pal.gold
                    } else {
                        pal.green
                    };
                    c.fill_circle(dot_x, hdr.cy(), 2.8, dot_col);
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
                    let vp_pad = if is_focus_side {
                        FOCUS_SIDE_VP_PAD
                    } else {
                        6.0
                    };
                    let vp = RectF::new(
                        card.x + vp_pad,
                        hdr.bottom() + vp_pad,
                        card.w - vp_pad * 2.0,
                        (card.h - hdr_h - vp_pad * 2.0).max(48.0),
                    );
                    card_viewports.push((vp, win.hwnd));
                    hits.push((vp, CockpitHit::CardSelectViewport(win.hwnd)));
                    if is_real {
                        card_diag.push(format!(
                            "{:x}:Real vp={:.0},{:.0},{:.0}x{:.0}",
                            win.hwnd, vp.x, vp.y, vp.w, vp.h
                        ));
                    }
                    // Underlay for every card: DWM aspect-fit previews draw their letterbox
                    // bars on this, and Strip's real-window DWM underlay keeps the card filled
                    // during page transitions before the prepared real window is promoted.
                    c.fill_rounded_rect(vp, 9.0, pal.vp_bg);

                    if is_real {
                        let allow_expand = layout_mode == CockpitLayoutMode::Spatial
                            && !all_real_active
                            && desired_real_ids.len() == 1;
                        let mount_vp = compute_expanded_real_viewport(vp, area, allow_expand);
                        desired_mounts.push((
                            win.hwnd,
                            ScreenRect {
                                left: self.screen_left + (mount_vp.x * dpi).round() as i32,
                                top: self.screen_top + (mount_vp.y * dpi).round() as i32,
                                right: self.screen_left + (mount_vp.right() * dpi).round() as i32,
                                bottom: self.screen_top + (mount_vp.bottom() * dpi).round() as i32,
                            },
                        ));
                        if layout_mode == CockpitLayoutMode::Strip {
                            // Strip keeps a synced DWM copy behind each real window. When a page
                            // switch restores outgoing real windows (dropping them below the
                            // topmost cockpit), the still-displayed old Stage frame keeps showing
                            // their last picture instead of empty card backgrounds; the new frame
                            // has matching previews until post-commit promotion lifts its windows.
                            thumb_slots.push(ThumbSlot {
                                src_hwnd: win.hwnd,
                                dst_rect: ScreenRect {
                                    left: (vp.x * dpi).round() as i32,
                                    top: (vp.y * dpi).round() as i32,
                                    right: (vp.right() * dpi).round() as i32,
                                    bottom: (vp.bottom() * dpi).round() as i32,
                                },
                                src_crop: None,
                                cover: false,
                            });
                        }
                    } else {
                        // The scanner can lag behind the asynchronous restore. Use the actual
                        // source state and never show/request the PR28 cold frame while an
                        // auto-live lease exists (or is about to be launched for this wave).
                        let live_owned = automatic && self.auto_live.contains_key(&win.hwnd);
                        let source_iconic = live_owned
                            && macdesk_win32::windows::is_window_minimized(win.hwnd);
                        let live_settled = live_owned
                            && self
                                .live_ready_at
                                .get(&win.hwnd)
                                .is_some_and(|ready| live_now >= *ready);
                        // Hidden-in-place WGC capture: used for minimized Chromium/Electron
                        // cards whose restore rect this cockpit cannot cover (e.g. a Chrome
                        // window on the secondary display while only the primary cockpit is
                        // open), or after the bounded DWM lease attempts were exhausted. The
                        // source stays on its own monitor, invisible (alpha-0 layered), while
                        // frames are drawn directly into the card.
                        let source_minimized = win.minimized
                            || macdesk_win32::window_preview::offscreen_preview_active(win.hwnd);
                        let hidden_live = automatic
                            && !native_only
                            && !live_owned
                            && win.hwnd > 0
                            && win.pid != 0
                            && source_minimized
                            && !self.auto_suppressed.contains_key(&win.hwnd)
                            && macdesk_win32::window_preview::supports_live_minimized_preview(
                                &win.exe_path,
                            )
                            && (!stage_restore_rect_covered(stage_monitor_rect, win.hwnd)
                                || self.auto_attempted.contains(&(win.hwnd, win.pid)));
                        if hidden_live {
                            hidden_live_wanted.insert(win.hwnd, win.pid);
                            card_diag.push(format!(
                                "{:x}:HiddenLive vp={:.0},{:.0},{:.0}x{:.0}",
                                win.hwnd, vp.x, vp.y, vp.w, vp.h
                            ));
                            if let Some(bmp) = hidden_live_frames.get(&win.hwnd) {
                                let sz = unsafe { bmp.GetSize() };
                                if let Some(dst) = fit_stage_preview_rect(vp, sz.width, sz.height) {
                                    c.draw_bitmap_rounded(bmp, dst, 8.0, 1.0);
                                    c.stroke_rounded_rect(dst, 8.0, pal.pill_rim, 0.8);
                                }
                            } else {
                                c.draw_text(
                                    "正在恢复实时预览…",
                                    vp.inset(8.0, 8.0),
                                    11.0,
                                    TextWeight::Medium,
                                    pal.muted,
                                    TextAlign::Center,
                                );
                            }
                            continue;
                        }
                        let live_expected = automatic
                            && win.minimized
                            && !self.auto_suppressed.contains_key(&win.hwnd)
                            && !self.auto_attempted.contains(&(win.hwnd, win.pid))
                            && stage_restore_rect_covered(stage_monitor_rect, win.hwnd);
                        let mode = stage_card_content_mode_with_live(
                            win,
                            native_only,
                            live_owned,
                            live_expected,
                            source_iconic || (live_owned && !live_settled),
                        );
                        card_diag.push(format!(
                            "{:x}:{:?} vp={:.0},{:.0},{:.0}x{:.0}",
                            win.hwnd, mode, vp.x, vp.y, vp.w, vp.h
                        ));
                        match mode {
                            StageCardContentMode::NativeOpen => {
                                c.draw_text(
                                    "原生窗口 · 点击打开",
                                    vp.inset(8.0, 8.0),
                                    12.0,
                                    TextWeight::Medium,
                                    pal.muted,
                                    TextAlign::Center,
                                );
                            }
                            StageCardContentMode::MinimizedFrame => {
                                let eligible = allow_preview && win.hwnd > 0 && win.pid != 0
                                    && requested_minimized_previews.len() < 16;
                                if eligible {
                                    requested_minimized_previews.push((win.hwnd, win.pid, vp.w * dpi, vp.h * dpi));
                                }
                                if !allow_preview {
                                    c.draw_text(
                                        "窗口已最小化 · 点击卡片恢复",
                                        vp.inset(8.0, 8.0),
                                        11.0,
                                        TextWeight::Medium,
                                        pal.muted,
                                        TextAlign::Center,
                                    );
                                } else {
                                    let frame = preview_cards.get(&win.hwnd)
                                        .filter(|card| eligible && card.request.pid == win.pid)
                                        .and_then(|card| card.frame.as_ref());
                                    if let Some(bmp) = frame {
                                        let sz = unsafe { bmp.GetSize() };
                                        if let Some(dst) = fit_stage_preview_rect(vp, sz.width, sz.height) {
                                            c.draw_bitmap_rounded(bmp, dst, 8.0, 1.0);
                                            c.stroke_rounded_rect(dst, 8.0, pal.pill_rim, 0.8);
                                        }
                                    } else {
                                        // Fork v1.8.3 / PR28: request one cold capture at the card aspect.
                                        // No manual or automatic persistent real-window preview.
                                        c.draw_text(
                                            "正在准备最小化前预览…",
                                            vp.inset(8.0, 8.0),
                                            11.0,
                                            TextWeight::Medium,
                                            pal.muted,
                                            TextAlign::Center,
                                        );
                                    }
                                }
                            }
                            StageCardContentMode::LivePending => {
                                c.draw_text(
                                    "正在恢复实时预览…",
                                    vp.inset(8.0, 8.0),
                                    11.0,
                                    TextWeight::Medium,
                                    pal.muted,
                                    TextAlign::Center,
                                );
                            }
                            StageCardContentMode::DwmLive => {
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
                                    cover: stage_live_thumb_cover(layout_mode),
                                });
                            }
                        }
                    }
                }
                if let Some((g, hit)) = focus_grip {
                    let hovered = hover_pos.is_some_and(|(hx, hy)| hit.contains(hx, hy));
                    let active = focus_resize_dragging || hovered;
                    c.fill_rounded_rect(g, 4.0, if active { pal.gold } else { pal.pill_bg });
                    c.stroke_rounded_rect(
                        g,
                        4.0,
                        if active { pal.gold } else { pal.pill_rim },
                        1.0,
                    );
                    let dot_col = if active { pal.on_gold } else { pal.muted };
                    for k in -1..=1 {
                        let off = k as f32 * 12.0;
                        if focus_portrait {
                            c.fill_circle(g.cx() + off, g.cy(), 1.8, dot_col);
                        } else {
                            c.fill_circle(g.cx(), g.cy() + off, 1.8, dot_col);
                        }
                    }
                    hits.push((hit, CockpitHit::FocusResizeHandle));
                    focus_grip_hit_this = Some(hit);
                    if hovered || focus_resize_dragging {
                        let hint_w = 196.0f32;
                        let hint_h = 22.0f32;
                        let (hx, hy) = if focus_portrait {
                            (
                                (area.cx() - hint_w * 0.5)
                                    .clamp(area.x, (area.right() - hint_w).max(area.x)),
                                (g.y - 28.0).max(area.y),
                            )
                        } else {
                            (
                                (g.cx() + 12.0)
                                    .min((area.right() - hint_w).max(area.x)),
                                (g.cy() - hint_h * 0.5)
                                    .clamp(area.y, (area.bottom() - hint_h).max(area.y)),
                            )
                        };
                        let hint = RectF::new(hx, hy, hint_w, hint_h);
                        c.fill_rounded_rect(hint, 8.0, pal.pill_bg);
                        c.stroke_rounded_rect(hint, 8.0, pal.gold.with_alpha(0.55), 0.8);
                        let dim_lbl = if focus_portrait { "高度" } else { "宽度" };
                        c.draw_text(
                            &format!("拖动调{dim_lbl} · {:.0}% · 双击恢复自动", focus_pct),
                            hint,
                            9.4,
                            TextWeight::Medium,
                            pal.text,
                            TextAlign::Center,
                        );
                    }
                }
            }
            canvas_draw_us = draw_started.elapsed().as_micros() as u64;
        });
        let canvas_us = canvas_started.elapsed().as_micros() as u64;

        // The wanted set is rebuilt by every render from the visible card layout: cards that
        // became real, scrolled away, switched layout, or lost the experimental switch are
        // dropped here and the host stops their hidden capture threads.
        self.hidden_live_wanted = hidden_live_wanted;
        self.hidden_live_frames
            .retain(|hwnd, _| self.hidden_live_wanted.contains_key(hwnd));

        self.preview_cards.retain(|hwnd, card| requested_minimized_previews.iter()
            .any(|&(h, pid, _, _)| h == *hwnd && card.request.pid == pid));
        let count = requested_minimized_previews.len();
        for (hwnd, pid, w, h) in requested_minimized_previews {
            let bounds = stage_bounds(w, h, count);
            if let Some(card) = self.preview_cards.get(&hwnd) {
                let (x, y) = card.request.bounds;
                if bounds.0 <= x && bounds.1 <= y && x * y <= bounds.0 * bounds.1 * 2 { continue; }
            }
            let request = std::sync::Arc::new(StageCapture { pid, bounds });
            let frame = self.preview_cards.remove(&hwnd).and_then(|card| card.frame).filter(|bmp| {
                let sz = unsafe { bmp.GetPixelSize() };
                sz.width * sz.height <= bounds.0 * bounds.1 * 2
            });
            self.preview_cards.insert(hwnd, PreviewCard { request: request.clone(), frame });
            actions.push(AppAction::RequestStagePreview { hwnd, request });
        }

        if let Some((cx, cy, ch)) = ime_caret {
            self.win.set_ime_caret(cx, cy, ch);
        } else {
            self.win.clear_ime_caret();
        }
        // Mount incoming real windows and restore outgoing ones to desktop geometry BEFORE
        // syncing DWM thumbnails and committing the Stage frame. Restoring the outgoing hero
        // after commit left its newly bound sidebar thumbnail using hero-sized rcSource until
        // the next sync, producing transient black bands and a sudden full-card jump.
        let reconcile_started = Instant::now();
        let needs_fallback_repaint = self.reconcile_real_windows(&desired_mounts);
        let reconcile_us = reconcile_started.elapsed().as_micros() as u64;

        let dwm_sync_started = Instant::now();
        if !thumb_slots.is_empty() {
            self.dwm_thumbs.sync_slots_ex(self.win.hwnd_isize(), &thumb_slots);
        } else {
            self.dwm_thumbs.clear();
        }
        let dwm_sync_us = dwm_sync_started.elapsed().as_micros() as u64;

        if self.last_diag_at.elapsed() >= Duration::from_millis(250) {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            (self.layout_mode as u8).hash(&mut hasher);
            focus_resize_dragging.hash(&mut hasher);
            for card in &card_diag {
                card.hash(&mut hasher);
            }
            let debug_strings: Vec<String> = thumb_slots
                .iter()
                .map(|slot| self.dwm_thumbs.debug_entry(slot.src_hwnd))
                .collect();
            for (slot, dbg) in thumb_slots.iter().zip(debug_strings.iter()) {
                slot.src_hwnd.hash(&mut hasher);
                (
                    slot.dst_rect.left,
                    slot.dst_rect.top,
                    slot.dst_rect.right,
                    slot.dst_rect.bottom,
                )
                    .hash(&mut hasher);
                slot.src_crop
                    .map(|c| (c.0.to_bits(), c.1.to_bits(), c.2.to_bits(), c.3.to_bits()))
                    .hash(&mut hasher);
                dbg.hash(&mut hasher);
            }
            let sig = hasher.finish();
            if sig != self.last_diag_sig {
                self.last_diag_sig = sig;
                self.last_diag_at = Instant::now();
                let mut slots_diag = Vec::with_capacity(thumb_slots.len());
                for (slot, dbg) in thumb_slots.iter().zip(debug_strings.iter()) {
                    slots_diag.push(format!(
                        "{:x}->dst({},{},{},{}) crop={:?} {}",
                        slot.src_hwnd,
                        slot.dst_rect.left,
                        slot.dst_rect.top,
                        slot.dst_rect.right,
                        slot.dst_rect.bottom,
                        slot.src_crop,
                        dbg
                    ));
                }
                let mut live_ids: Vec<String> =
                    self.auto_live.keys().map(|id| format!("{:x}", id)).collect();
                live_ids.sort();
                let mut mounted: Vec<String> = self
                    .mounted_rects
                    .keys()
                    .map(|id| format!("{:x}", id))
                    .collect();
                mounted.sort();
                self.pending_diag.push(format!(
                    "render layout={:?} resizing={} dpi={:.2} auto_retry_attempt={:?} auto_live=[{}] mounted=[{}] cards=[{}] thumbs=[{}]",
                    self.layout_mode,
                    focus_resize_dragging,
                    self.win.dpi_scale,
                    self.auto_retry.map(|(_, attempts)| attempts),
                    live_ids.join(","),
                    mounted.join(","),
                    card_diag.join(" | "),
                    slots_diag.join(" | "),
                ));
            }
        }

        // A source may have just become live or changed size; keep a short bounded settle
        // schedule so cached source geometry is re-measured after the transient state ends,
        // even though the cockpit will otherwise go idle once DWM thumbnails are registered.
        let current_live: HashSet<isize> =
            thumb_slots.iter().map(|slot| slot.src_hwnd).collect();
        let live_set_changed = current_live != self.rendered_live_hwnds;
        self.rendered_live_hwnds = current_live;
        let source_sig = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for slot in &thumb_slots {
                slot.src_hwnd.hash(&mut hasher);
                if let Some(win) = visible.iter().find(|win| win.hwnd == slot.src_hwnd) {
                    if let Some(rect) = win.rect {
                        (rect.left, rect.top, rect.right, rect.bottom).hash(&mut hasher);
                    }
                    win.minimized.hash(&mut hasher);
                }
            }
            hasher.finish()
        };
        let source_changed = self.dwm_source_sig != 0 && self.dwm_source_sig != source_sig;
        self.dwm_source_sig = source_sig;
        if !thumb_slots.is_empty() && (live_set_changed || source_changed) {
            self.schedule_dwm_refresh();
        }

        if self
            .auto_retry
            .is_some_and(|(due, attempts)| attempts >= AUTO_LIVE_MAX_WAIT_ATTEMPTS && Instant::now() >= due)
        {
            self.auto_live.retain(|&id, _| self.dwm_thumbs.is_live(id));
            self.auto_retry = None;
            for win in &visible {
                if win.minimized { self.auto_attempted.insert((win.hwnd, win.pid)); }
            }
        }
        // A failed DWM registration must not keep a hidden source restored.
        for slot in &thumb_slots {
            if self.auto_live.contains_key(&slot.src_hwnd) && !self.dwm_thumbs.is_live(slot.src_hwnd) {
                self.auto_live.remove(&slot.src_hwnd);
            }
        }

        if self.mount_verified_at.is_some()
            && desired_mounts
                .iter()
                .any(|(h, _)| visible.iter().any(|w| w.hwnd == *h && w.minimized))
        {
            // The newest snapshot says a mounted window was minimized/hidden: never let a
            // stale trust stamp mask it until the next 250 ms health tick.
            self.mount_verified_at = None;
        }
        self.hits = hits;
        self.bg_icon_hits = bg_chat_rects;
        self.card_viewports = card_viewports;
        self.card_headers = card_headers;
        self.focus_grip_hit = focus_grip_hit_this;
        self.last_hover_paint_at = Instant::now();
        self.hover_repaint_due = None;
        self.mount_health_at = if self.mounted_rects.is_empty() {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(250))
        };
        self.dirty = needs_fallback_repaint;
        self.last_render_timing = StageRenderTiming {
            total_us: render_started.elapsed().as_micros() as u64,
            prep_us,
            canvas_us,
            canvas_draw_us,
            dwm_sync_us,
            reconcile_us,
            commit_us: 0,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_wall_lists_only_real_desktop_windows() -> anyhow::Result<()> {
        let view = StageWallView::new(1280, 720)?;
        let real = WindowInfo {
            hwnd: 0x1234,
            pid: 42,
            title: "文档".into(),
            exe_path: r"C:\Apps\Editor.exe".into(),
            app_name: "Editor".into(),
            ..Default::default()
        };
        let mut snap = AppSnapshot::default();
        snap.windows.push(real.clone());
        // The desktop scan should never yield duplicates, but the card list must stay unique.
        snap.windows.push(real.clone());
        // Hidden-to-tray chat apps (QQ / Discord / WeChat) only expose tray icons or SW_HIDE HWNDs;
        // they must not be turned into Stage Wall window cards.
        snap.tray_items.push(macdesk_core::state::TrayAppItem {
            exe_path: r"C:\Apps\Discord.exe".into(),
            title: "Discord".into(),
            ..Default::default()
        });
        snap.tray_items.push(macdesk_core::state::TrayAppItem {
            exe_path: r"C:\Apps\QQ.exe".into(),
            title: "QQ".into(),
            ..Default::default()
        });
        let listed = view.combined_windows(&snap);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].hwnd, real.hwnd);
        Ok(())
    }

    #[test]
    fn partially_offscreen_dragged_chrome_window_keeps_a_monitor_owner() {
        let primary = ScreenRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let secondary = ScreenRect {
            left: -2160,
            top: -1680,
            right: 0,
            bottom: 2160,
        };
        let monitors = [primary, secondary];
        // Reproduced from Chrome dragging a tab out near the right edge: the window's centre
        // (x≈4927) is beyond the primary monitor, but 514×1253 px of it is still visible there.
        let dragged = ScreenRect {
            left: 3326,
            top: 907,
            right: 6529,
            bottom: 2835,
        };
        assert_eq!(best_visible_monitor(dragged, &monitors), Some(0));
    }

    #[test]
    fn window_ownership_prefers_largest_visible_overlap_and_rejects_ghosts() {
        let primary = ScreenRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let secondary = ScreenRect {
            left: -2160,
            top: -1680,
            right: 0,
            bottom: 2160,
        };
        let monitors = [primary, secondary];
        // Straddles the bezel: 2/3 of its width is visible on the secondary monitor.
        let mostly_secondary = ScreenRect {
            left: -1000,
            top: 100,
            right: 500,
            bottom: 600,
        };
        assert_eq!(best_visible_monitor(mostly_secondary, &monitors), Some(1));
        let mostly_primary = ScreenRect {
            left: -500,
            top: 100,
            right: 1000,
            bottom: 600,
        };
        assert_eq!(best_visible_monitor(mostly_primary, &monitors), Some(0));
        // A fully off-screen parked window must not be pulled into either cockpit.
        let ghost = ScreenRect {
            left: 5000,
            top: 100,
            right: 6000,
            bottom: 800,
        };
        assert_eq!(best_visible_monitor(ghost, &monitors), None);
    }

    #[test]
    fn cross_display_drop_is_distinct_from_same_monitor_slot_overflow() {
        let primary = ScreenRect { left: 0, top: 0, right: 2560, bottom: 1440 };
        let secondary = ScreenRect { left: -1440, top: -1120, right: 0, bottom: 1440 };
        let monitors = [primary, secondary];
        // Still inside the primary display: the golden-slot clamp remains appropriate.
        assert!(!window_drop_on_other_monitor(
            ScreenRect { left: 100, top: 120, right: 900, bottom: 700 },
            primary,
            &monitors,
        ));
        // Dropped wholly on the secondary display: this is a user takeover/hand-off.
        assert!(window_drop_on_other_monitor(
            ScreenRect { left: -1200, top: 100, right: -400, bottom: 700 },
            primary,
            &monitors,
        ));
        // Mostly still on the owner display: keep ownership and clamp.
        assert!(!window_drop_on_other_monitor(
            ScreenRect { left: -300, top: 100, right: 700, bottom: 700 },
            primary,
            &monitors,
        ));
        // And a window returned to the secondary cockpit belongs to that cockpit again.
        assert!(!window_drop_on_other_monitor(
            ScreenRect { left: -1200, top: 100, right: -400, bottom: 700 },
            secondary,
            &monitors,
        ));
        let on_secondary = WindowInfo {
            rect: Some(ScreenRect { left: -1200, top: 100, right: -400, bottom: 700 }),
            ..Default::default()
        };
        assert!(!window_info_on_monitor(&on_secondary, primary, &monitors));
        assert!(window_info_on_monitor(&on_secondary, secondary, &monitors));
    }

    #[test]
    fn user_dragged_out_window_keeps_drop_position_and_is_forgotten() -> anyhow::Result<()> {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
            SWP_NOACTIVATE, SWP_NOZORDER, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
        };

        let mut view = StageWallView::new(1280, 720)?;
        view.open = true;
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )?
        };
        let id = hwnd.0 as isize;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        let original = snapshot_real_window(id).expect("snapshot fixture");
        let slot = ScreenRect { left: 140, top: 160, right: 640, bottom: 500 };
        assert_eq!(
            mount_real_window_in_stage(id, slot, false, false),
            StageMountOutcome::Mounted
        );
        view.original_snapshots.insert(id, original);
        view.mounted_rects.insert(id, slot);
        view.mounted_order.push(id);
        view.manual_real_hwnds.push(id);
        view.selected_hwnd = id;
        view.focused_hero_hwnd = id;
        assert!(stage_window_is_mounted_in_slot(id, slot));

        // Simulate the user dropping the mounted window on another display region.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                760,
                420,
                520,
                360,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        let dropped = get_window_screen_rect(id).expect("dropped rect");
        assert!(view.release_window_taken_over_by_user(id));
        assert!(view.original_snapshots.is_empty());
        assert!(view.mounted_rects.is_empty());
        assert!(view.mounted_order.is_empty());
        assert!(view.manual_real_hwnds.is_empty());
        assert_eq!(view.selected_hwnd, 0);
        assert_eq!(view.focused_hero_hwnd, 0);
        assert!(view.user_released.contains(&id));
        assert!(view.handoff_out.contains(&id));
        assert_eq!(
            get_window_screen_rect(id),
            Some(dropped),
            "user takeover must not restore the pre-Stage rectangle"
        );
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        assert_eq!(
            ex & WS_EX_TOPMOST.0,
            0,
            "topmost state returns to the pre-Stage value"
        );
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }

    #[test]
    fn new_window_below_fold_scrolls_into_view_without_moving_existing_cards() {
        // Single-column rail: 4 slots, the newly appended fifth card needs a one-row scroll.
        assert_eq!(focus_offset_to_reveal(0, 4, 4, 1, 5), 1);
        // Already visible: offset must not move.
        assert_eq!(focus_offset_to_reveal(0, 2, 4, 1, 5), 0);
        // Two-column overflow moves by whole rows (2 cards at a time).
        assert_eq!(focus_offset_to_reveal(0, 6, 4, 2, 8), 4);
        // Clamp to the final window when the total is not a multiple of the row width.
        assert_eq!(focus_offset_to_reveal(0, 4, 4, 2, 5), 1);
        assert_eq!(focus_offset_to_reveal(0, 4, 0, 2, 5), 0);
    }

    #[test]
    fn top_bar_wake_icons_cover_background_chat_apps_in_v172_scope() {
        let tray_item = |exe: &str, title: &str| TrayAppItem {
            exe_path: exe.into(),
            title: title.into(),
            ..Default::default()
        };
        let hidden = vec![BackgroundChatApp {
            group: "wechat",
            app_name: "微信",
            exe_path: r"C:\Apps\Weixin.exe".into(),
        }];
        let tray = vec![
            tray_item(r"C:\Apps\Weixin.exe", "微信"),
            tray_item(r"C:\Apps\QQ.exe", "QQ"),
            tray_item(r"C:\Apps\Discord.exe", "Discord"),
            tray_item(r"C:\Apps\Steam.exe", "Steam"),
        ];
        // Hidden WeChat + tray WeChat collapse to one icon; QQ and Discord come from tray
        // fallback in v1.7.2 chat order; Steam never qualifies.
        let apps = merge_background_chat_apps(&[], hidden.clone(), &tray);
        assert_eq!(apps.len(), 3);
        assert_eq!(apps[0].group, "wechat");
        assert_eq!(apps[0].app_name, "微信");
        assert_eq!(apps[1].group, "qq");
        assert_eq!(apps[1].app_name, "QQ");
        assert_eq!(apps[2].group, "discord");
        assert_eq!(apps[2].app_name, "Discord");
        assert!(apps.iter().all(|app| app.exe_path != r"C:\Apps\Steam.exe"));

        // A visible QQ window must NOT remove the top-bar QQ icon: QQ opens another
        // conversation window per click. WeChat and Discord still follow their old rule.
        let visible_qq = vec![WindowInfo {
            hwnd: 0x2001,
            exe_path: r"C:\Apps\QQ.exe".into(),
            title: "QQ".into(),
            ..Default::default()
        }];
        let apps = merge_background_chat_apps(&visible_qq, hidden.clone(), &tray);
        assert_eq!(apps.len(), 3);
        assert_eq!(apps[0].group, "wechat");
        assert_eq!(apps[1].group, "qq");
        assert_eq!(apps[2].group, "discord");

        // Visible WeChat window removes the WeChat icon even if a hidden/stale entry still exists.
        let visible_wechat = vec![WindowInfo {
            hwnd: 0x2002,
            exe_path: r"C:\Apps\Weixin.exe".into(),
            title: "微信".into(),
            ..Default::default()
        }];
        let apps = merge_background_chat_apps(&visible_wechat, hidden, &[]);
        assert!(apps.is_empty());

        // Visible Discord window removes the Discord icon; WeChat and QQ stay background.
        let visible_discord = vec![WindowInfo {
            hwnd: 0x2003,
            exe_path: r"C:\Apps\Discord.exe".into(),
            title: "Discord".into(),
            ..Default::default()
        }];
        let apps = merge_background_chat_apps(&visible_discord, Vec::new(), &tray);
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].group, "wechat");
        assert_eq!(apps[1].group, "qq");
        assert!(apps.iter().all(|app| app.group != "discord"));

        // QQ visible with neither a hidden HWND nor a tray item still keeps its wake icon.
        let apps = merge_background_chat_apps(&visible_qq, Vec::new(), &[]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].group, "qq");
        // Multiple visible QQ windows still collapse to one identity in the top bar.
        let mut visible_qq_many = visible_qq.clone();
        visible_qq_many.push(WindowInfo {
            hwnd: 0x2004,
            exe_path: r"C:\Apps\QQ.exe".into(),
            title: "QQ".into(),
            ..Default::default()
        });
        let apps = merge_background_chat_apps(&visible_qq_many, Vec::new(), &[]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].group, "qq");

        // Nothing running in the background, and QQ not running -> no top-bar icons.
        let other_visible = vec![WindowInfo {
            hwnd: 0x2005,
            exe_path: r"C:\Apps\Steam.exe".into(),
            title: "Steam".into(),
            ..Default::default()
        }];
        let apps = merge_background_chat_apps(&other_visible, Vec::new(), &[]);
        assert!(apps.is_empty());
    }

    #[test]
    fn discord_development_wake_icon_matches_stable_behavior() {
        let tray_item = |exe: &str, title: &str| TrayAppItem {
            exe_path: exe.into(),
            title: title.into(),
            ..Default::default()
        };
        let dev = r"C:\Apps\DiscordDevelopment.exe";
        let stable = r"C:\Apps\Discord.exe";
        let tray = vec![
            tray_item(stable, "Discord"),
            tray_item(dev, "Discord Development"),
        ];
        let apps = merge_background_chat_apps(&[], Vec::new(), &tray);
        assert_eq!(apps.len(), 2, "stable and development stay independent icons");
        assert_eq!(apps[0].group, "discord");
        assert_eq!(apps[1].group, "discorddevelopment");
        assert_eq!(apps[1].app_name, "Discord Development");

        // Like stable Discord, a visible development window owns its own icon and hides it.
        let visible_dev = vec![WindowInfo {
            hwnd: 0x3001,
            exe_path: dev.into(),
            title: "Discord".into(),
            ..Default::default()
        }];
        let apps = merge_background_chat_apps(&visible_dev, Vec::new(), &tray);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].group, "discord");
    }

    #[test]
    fn stage_top_icon_hover_forwards_to_native_tray_hover() -> anyhow::Result<()> {
        let mut view = StageWallView::new(1280, 720)?;
        view.open = true;
        view.hover_pos = Some((78.0, 30.0));
        view.bg_icon_hits = vec![(
            RectF::new(60.0, 12.0, 34.0, 34.0),
            r"C:\Apps\QQ.exe".into(),
        )];
        let mut snap = AppSnapshot::default();
        snap.tray_items.push(TrayAppItem {
            id: "tray-qq".into(),
            hwnd: 0x40080,
            uid: 1,
            callback_msg: 0x47d,
            u_version: 0,
            pid: 24200,
            title: "QQ".into(),
            exe_path: r"C:\Apps\QQ.exe".into(),
            ..Default::default()
        });
        let mut actions = Vec::new();
        view.sync_tray_hover(&snap, &mut actions);
        assert!(matches!(
            actions.as_slice(),
            [AppAction::TrayHover { item, entered: true }] if item.title == "QQ"
        ));
        assert_eq!(
            view.hover_tray_item.as_ref().map(|item| item.title.as_str()),
            Some("QQ")
        );

        // Legacy tray callbacks (QQ) are pulsed while the pointer stays over the icon.
        actions.clear();
        view.sync_tray_hover(&snap, &mut actions);
        assert!(actions.is_empty());
        assert!(view.next_deadline_ms().is_some());
        view.hover_tray_pulse_at = Some(Instant::now() - Duration::from_millis(50));
        view.sync_tray_hover(&snap, &mut actions);
        assert!(matches!(
            actions.as_slice(),
            [AppAction::TrayHoverPulse { item }] if item.title == "QQ"
        ));

        // Leaving the icon ends the forwarded hover.
        actions.clear();
        view.hover_pos = None;
        view.sync_tray_hover(&snap, &mut actions);
        assert!(matches!(
            actions.as_slice(),
            [AppAction::TrayHover { item, entered: false }] if item.title == "QQ"
        ));
        assert!(view.hover_tray_item.is_none());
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
        // 1 hero + 6 remaining -> all 6 fit in the right column at once on 1080p.
        let fl6 = compute_focus_layout(area, &[FOCUS_DEFAULT_ASPECT; 6], 0);
        assert!(fl6.hero_rect.w >= area.w * 0.68);
        assert!((fl6.hero_rect.h - area.h).abs() < 0.5);
        assert_eq!(fl6.side_rects.len(), 6);
        assert_eq!(fl6.columns, 1);
        assert!(fl6.rail_header_rect.is_some());
        for r in &fl6.side_rects {
            assert!(r.x > fl6.hero_rect.right());
            assert!(r.right() <= area.right() + 0.5);
            assert!(r.bottom() <= area.bottom() + 0.5);
        }

        // 1 hero + 20 remaining -> two-column grid shows max_visible_side & clamps scroll offset.
        let fl20 = compute_focus_layout(area, &[FOCUS_DEFAULT_ASPECT; 20], 99);
        assert_eq!(fl20.rail_total, 20);
        assert_eq!(fl20.columns, 2);
        assert_eq!(fl20.side_rects.len(), fl20.max_visible_side);
        assert_eq!(fl20.rail_offset + fl20.side_rects.len(), 20);
        assert!(fl20.max_visible_side <= FOCUS_GRID_MAX_ROWS * 2);
    }

    #[test]
    fn focus_rail_width_follows_content_aspect_and_hero_takes_the_rest() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let fl_land = compute_focus_layout(area, &[16.0 / 9.0, 16.0 / 9.0], 0);
        let fl_port = compute_focus_layout(area, &[0.6, 0.6], 0);
        let fl_wide = compute_focus_layout(area, &[2.6, 2.6], 0);

        assert_eq!(fl_land.columns, 1);
        let rail_land = fl_land.side_rects[0].w;
        // The old fixed 30% rail was ~755px wide on this 2560x1440 logical workspace.
        assert!(rail_land < 500.0, "landscape rail should shrink, got {rail_land}");
        let header = fl_land.rail_header_rect.unwrap();
        assert!((header.w - rail_land).abs() < 0.5);

        // Narrow content hits the readable minimum width, while ultrawide content gets
        // a wider rail instead of black side bars.
        assert!(fl_port.side_rects[0].w >= FOCUS_MIN_CARD_W - 0.5);
        assert!(fl_wide.side_rects[0].w > rail_land);

        for fl in [&fl_land, &fl_port, &fl_wide] {
            let side = fl.side_rects[0];
            assert!((side.x - (fl.hero_rect.right() + 14.0)).abs() < 0.5);
            assert!(side.right() <= area.right() + 0.5);
            assert!(fl.hero_rect.w + 14.0 + side.w <= area.w + 0.5);
            assert!(fl.hero_rect.w >= area.w * 0.55);
        }

        // In the common 16:9 case the live-preview viewport itself is 16:9, so DWM's
        // aspect-fit thumbnail fills the card instead of leaving wide side bars.
        let r = fl_land.side_rects[0];
        let vp_w = r.w - 2.0 * FOCUS_SIDE_VP_PAD;
        let vp_h = r.h - FOCUS_SIDE_HEADER_H - 2.0 * FOCUS_SIDE_VP_PAD;
        let ratio = vp_w / vp_h;
        assert!(
            (ratio - 16.0 / 9.0).abs() < 0.03,
            "viewport aspect {ratio} should match the 16:9 source"
        );
    }

    #[test]
    fn focus_layout_switches_to_two_columns_and_scrolls_by_rows() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let seven = vec![16.0 / 9.0; 7];
        let fl7 = compute_focus_layout(area, &seven, 0);
        assert_eq!(fl7.columns, 1);
        assert_eq!(fl7.side_rects.len(), 7);

        let eight = vec![16.0 / 9.0; 8];
        let fl8 = compute_focus_layout(area, &eight, 0);
        assert_eq!(fl8.columns, 2);
        assert_eq!(fl8.side_rects.len(), 8);

        let sixteen = vec![16.0 / 9.0; 16];
        let fl = compute_focus_layout(area, &sixteen, 0);
        assert_eq!(fl.columns, 2);
        assert_eq!(fl.max_visible_side, 14);
        assert_eq!(fl.side_rects.len(), 14);
        assert_eq!(fl.rail_total, 16);
        let mut xs: Vec<f32> = fl.side_rects.iter().map(|r| r.x).collect();
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        xs.dedup();
        assert_eq!(xs.len(), 2, "expected exactly two columns");
        for r in &fl.side_rects {
            let vp_w = r.w - 2.0 * FOCUS_SIDE_VP_PAD;
            let vp_h = r.h - FOCUS_SIDE_HEADER_H - 2.0 * FOCUS_SIDE_VP_PAD;
            let ratio = vp_w / vp_h;
            assert!(
                (ratio - 16.0 / 9.0).abs() < 0.05,
                "viewport aspect {ratio} should match the 16:9 source"
            );
            assert!(r.right() <= area.right() + 0.5);
            assert!(r.bottom() <= area.bottom() + 0.5);
        }

        // The offset clamps to the last full page, and scrolling advances by one row.
        let end = compute_focus_layout(area, &sixteen, 999);
        assert_eq!(end.rail_offset, 2);
        assert_eq!(end.rail_offset + end.side_rects.len(), 16);
    }

    #[test]
    fn focus_layout_stays_inside_workspace_for_small_screens_and_extreme_aspects() {
        let areas = [
            RectF::new(16.0, 103.0, 2528.0, 1323.0),
            RectF::new(16.0, 103.0, 1888.0, 966.0),
            RectF::new(16.0, 103.0, 1248.0, 603.0),
            RectF::new(16.0, 103.0, 1000.0, 500.0),
            RectF::new(16.0, 103.0, 760.0, 420.0),
        ];
        let aspect_values = [0.35f32, 0.6, 1.0, 1.333, 1.777, 2.4, 5.0];
        for area in areas {
            for aspect in aspect_values {
                for n in 0..=24usize {
                    let aspects = vec![aspect; n];
                    for offset in [0usize, 1, 3, 99] {
                        let fl = compute_focus_layout(area, &aspects, offset);
                        if n == 0 {
                            assert!(fl.side_rects.is_empty());
                            assert_eq!(fl.rail_offset, 0);
                            assert!((fl.hero_rect.w - area.w).abs() < 0.5);
                            continue;
                        }
                        assert!(fl.hero_rect.w > 0.0);
                        assert!((fl.hero_rect.h - area.h).abs() < 0.5);
                        assert!(fl.hero_rect.x >= area.x - 0.5);
                        let header = fl.rail_header_rect.expect("rail header present");
                        assert!(
                            header.right() <= area.right() + 0.6,
                            "header overflows: area={area:?} aspect={aspect} n={n}"
                        );
                        assert!(!fl.side_rects.is_empty());
                        assert!(fl.side_rects.len() <= fl.max_visible_side);
                        assert!(fl.side_rects.len() <= n);
                        assert!(
                            fl.rail_offset + fl.side_rects.len() <= n,
                            "offset {}+{} exceeds {n}",
                            fl.rail_offset,
                            fl.side_rects.len()
                        );
                        for (i, a) in fl.side_rects.iter().enumerate() {
                            assert!(
                                a.x >= area.x - 0.5
                                    && a.right() <= area.right() + 0.6
                                    && a.y >= area.y - 0.5
                                    && a.bottom() <= area.bottom() + 0.6,
                                "card out of bounds: area={area:?} aspect={aspect} n={n} rect={a:?}"
                            );
                            assert!(a.w >= 1.0 && a.h >= 1.0);
                            for b in fl.side_rects.iter().skip(i + 1) {
                                let overlaps = a.x < b.right() - 1.0
                                    && a.right() > b.x + 1.0
                                    && a.y < b.bottom() - 1.0
                                    && a.bottom() > b.y + 1.0;
                                assert!(!overlaps, "overlap: {a:?} vs {b:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    fn assert_same_rect(a: RectF, b: RectF) {
        assert!(
            (a.x - b.x).abs() < 0.01
                && (a.y - b.y).abs() < 0.01
                && (a.w - b.w).abs() < 0.01
                && (a.h - b.h).abs() < 0.01,
            "rect changed: {a:?} vs {b:?}"
        );
    }

    #[test]
    fn focus_template_keeps_hero_and_existing_cards_fixed_when_new_windows_arrive() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let template =
            FocusLayoutTemplate::build(area, &[16.0 / 9.0; 3], 1, FOCUS_DEFAULT_ASPECT, false, false)
                .expect("focus template");
        // With fewer than five total windows (<=3 side windows), the single-column template
        // keeps free slots so opening another window never resizes/moves existing cards.
        assert!(template.capacity >= 4);
        let before = template.layout(3, 0);
        let with_new = template.layout(4, 0);
        assert_eq!(with_new.side_rects.len(), 4);
        assert_same_rect(before.hero_rect, with_new.hero_rect);
        for i in 0..3 {
            assert_same_rect(before.side_rects[i], with_new.side_rects[i]);
        }
        assert_same_rect(with_new.rail_header_rect.unwrap(), before.rail_header_rect.unwrap());

        // Once the visible slots are full, further windows stay scrollable without moving
        // the hero or any of the visible cards.
        let overflow = template.layout(template.capacity + 1, 0);
        assert_eq!(overflow.rail_total, template.capacity + 1);
        assert_eq!(overflow.side_rects.len(), template.capacity);
        assert_same_rect(overflow.hero_rect, before.hero_rect);
        let full = template.layout(template.capacity, 0);
        for i in 0..template.capacity {
            assert_same_rect(full.side_rects[i], overflow.side_rects[i]);
        }
        let scrolled = template.layout(template.capacity + 1, 99);
        assert_eq!(scrolled.rail_offset, 1);
        assert_eq!(scrolled.rail_offset + scrolled.side_rects.len(), template.capacity + 1);
        assert_same_rect(scrolled.hero_rect, before.hero_rect);
    }

    #[test]
    fn focus_two_column_template_freezes_geometry_for_appended_windows() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let template =
            FocusLayoutTemplate::build(area, &[16.0 / 9.0; 8], 2, FOCUS_DEFAULT_ASPECT, false, false)
                .expect("focus template");
        assert_eq!(template.columns, 2);
        assert_eq!(template.capacity, 8);
        let eight = template.layout(8, 0);
        let ten = template.layout(10, 0);
        assert_eq!(ten.rail_total, 10);
        assert_eq!(ten.side_rects.len(), 8);
        assert_same_rect(eight.hero_rect, ten.hero_rect);
        for i in 0..8 {
            assert_same_rect(eight.side_rects[i], ten.side_rects[i]);
        }
        let scrolled = template.layout(10, 99);
        assert_eq!(scrolled.rail_offset, 2);
        assert_eq!(scrolled.rail_offset + scrolled.side_rects.len(), 10);
        assert_same_rect(scrolled.hero_rect, eight.hero_rect);
        assert!(template.matches_area(area));
        assert!(!template.matches_area(RectF::new(16.0, 103.0, 2400.0, 1323.0)));
    }

    #[test]
    fn focus_single_mode_stays_single_and_scrolls_after_capacity() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let template =
            FocusLayoutTemplate::build(area, &[16.0 / 9.0; 20], 1, FOCUS_DEFAULT_ASPECT, false, false)
                .expect("focus template");
        assert_eq!(template.columns, 1);
        let full = template.layout(20, 0);
        assert_eq!(full.side_rects.len(), template.capacity);
        assert_eq!(full.rail_total, 20);
        let scrolled = template.layout(20, 99);
        assert_eq!(scrolled.rail_offset, 20 - template.capacity);
        assert_eq!(scrolled.rail_offset + scrolled.side_rects.len(), 20);
        assert_same_rect(full.hero_rect, scrolled.hero_rect);
    }

    #[test]
    fn focus_double_mode_promotes_after_single_length_then_scrolls() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let windows: Vec<WindowInfo> = (0..9)
            .map(|i| WindowInfo {
                hwnd: 100 + i,
                rect: Some(ScreenRect {
                    left: 0,
                    top: 0,
                    right: 1600,
                    bottom: 900,
                }),
                ..Default::default()
            })
            .collect();
        let refs: Vec<&WindowInfo> = windows.iter().collect();
        let mut view = StageWallView::new(1280, 720).expect("stage wall test view");
        view.focus_double_columns = true;

        view.ensure_focus_template(&refs[1..4], FOCUS_DEFAULT_ASPECT, area);
        let single = view.focus_template.as_ref().expect("single template");
        assert_eq!(single.columns, 1);
        let single_cap = single.capacity;
        assert!(single_cap >= 4);

        // Still within single-column length: remain single, no geometry change.
        view.ensure_focus_template(&refs[1..=single_cap], FOCUS_DEFAULT_ASPECT, area);
        assert_eq!(view.focus_template.as_ref().unwrap().columns, 1);

        // Exceeding the single-column length promotes to two columns.
        let side_after_promote = single_cap + 1;
        view.ensure_focus_template(&refs[1..=side_after_promote], FOCUS_DEFAULT_ASPECT, area);
        let double = view.focus_template.as_ref().expect("double template");
        assert_eq!(double.columns, 2);
        let double_cap = double.capacity;
        assert!(double_cap > single_cap);
        let double_full = double.layout(double_cap, 0);
        let double_overflow = double.layout(double_cap + 1, 99);
        assert_eq!(double_overflow.side_rects.len(), double_cap);
        assert_eq!(double_overflow.rail_offset, 1);
        assert_same_rect(double_full.hero_rect, double_overflow.hero_rect);
    }

    #[test]
    fn focus_hero_can_be_pinned_to_the_right_with_mirrored_rail() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let aspects = [16.0 / 9.0; 3];
        let left = compute_focus_layout_full(
            area,
            &aspects,
            0,
            1,
            false,
            false,
            FOCUS_DEFAULT_ASPECT,
        );
        let right = compute_focus_layout_full(
            area,
            &aspects,
            0,
            1,
            true,
            false,
            FOCUS_DEFAULT_ASPECT,
        );
        assert!((left.hero_rect.x - area.x).abs() < 0.5);
        assert!(left.side_rects[0].x > left.hero_rect.right());
        assert!((right.hero_rect.right() - area.right()).abs() < 0.5);
        assert!((right.side_rects[0].x - area.x).abs() < 0.5);
        for card in &right.side_rects {
            assert!(card.right() + 13.5 <= right.hero_rect.x);
        }
        let header = right.rail_header_rect.expect("rail header");
        assert!((header.x - area.x).abs() < 0.5);
        assert!((header.w - right.side_rects[0].w).abs() < 0.5);
        assert!((left.hero_rect.w - right.hero_rect.w).abs() < 0.5);
        assert_same_rect(left.hero_rect, RectF::new(area.x, area.y, right.hero_rect.w, area.h));
    }

    #[test]
    fn focus_layout_switches_to_top_hero_and_two_column_grid_on_portrait_workspace() {
        // Portrait secondary monitor: 2160x3840 physical @150% => 1408x2450 logical workspace.
        let area = RectF::new(16.0, 103.0, 1408.0, 2450.0);
        let template =
            FocusLayoutTemplate::build(area, &[16.0 / 9.0; 4], 0, 16.0 / 9.0, false, false)
                .expect("portrait template");
        let layout = template.layout(4, 0);
        assert_eq!(layout.columns, 2);
        assert_eq!(template.hero_rect.y, area.y);
        assert!((template.hero_rect.w - area.w).abs() < 0.5);
        assert!(template.hero_rect.h < area.h * 0.62);
        let header = layout.rail_header_rect.expect("rail header");
        assert!(header.y > template.hero_rect.bottom());
        assert!((header.w - area.w).abs() < 0.5);
        assert_eq!(layout.side_rects.len(), 4);
        // Two columns, rows below the hero, strictly inside the portrait workspace.
        assert!((layout.side_rects[0].x - area.x).abs() < 0.5);
        assert!(layout.side_rects[1].x > layout.side_rects[0].x);
        assert!(layout.side_rects[2].y > layout.side_rects[0].y);
        for card in &layout.side_rects {
            assert!(card.y >= header.bottom());
            assert!(card.right() <= area.right() + 0.5, "card overflows right: {card:?}");
            assert!(card.bottom() <= area.bottom() + 0.6, "card overflows bottom: {card:?}");
        }
        // Further windows beyond the grid capacity stay reachable through row scrolling.
        let many = template.layout(template.capacity + 1, 0);
        assert_eq!(many.side_rects.len(), template.capacity);
        assert_eq!(many.rail_total, template.capacity + 1);
        let scrolled = template.layout(template.capacity + 1, 99);
        assert_eq!(scrolled.rail_offset, 1);
        assert_same_rect(scrolled.hero_rect, layout.hero_rect);
    }

    #[test]
    fn portrait_focus_can_put_hero_below_the_card_grid() {
        let area = RectF::new(16.0, 103.0, 1408.0, 2450.0);
        let top =
            FocusLayoutTemplate::build(area, &[16.0 / 9.0; 4], 0, 16.0 / 9.0, false, false)
                .expect("top hero template");
        let bottom =
            FocusLayoutTemplate::build(area, &[16.0 / 9.0; 4], 0, 16.0 / 9.0, false, true)
                .expect("bottom hero template");
        assert_eq!(bottom.columns, 2);
        assert_eq!(bottom.capacity, top.capacity);
        assert!((bottom.hero_rect.w - top.hero_rect.w).abs() < 0.5);
        assert!((bottom.hero_rect.h - top.hero_rect.h).abs() < 0.5);
        assert!((bottom.hero_rect.bottom() - area.bottom()).abs() < 0.5);
        assert!((bottom.rail_header_rect.y - area.y).abs() < 0.5);
        assert!(bottom.rail_header_rect.bottom() < bottom.hero_rect.y);
        let layout = bottom.layout(4, 0);
        for card in &layout.side_rects {
            assert!(card.y >= bottom.rail_header_rect.bottom());
            assert!(card.bottom() + 13.5 <= bottom.hero_rect.y);
            assert!(card.right() <= area.right() + 0.5);
            assert!(card.bottom() <= area.bottom() + 0.5);
        }
        // Scrolling stays inside the upper grid and never pushes the bottom hero.
        let overflow = bottom.layout(bottom.capacity + 1, 0);
        let scrolled = bottom.layout(bottom.capacity + 1, 99);
        assert_eq!(overflow.side_rects.len(), bottom.capacity);
        assert_eq!(scrolled.rail_offset, 1);
        assert_same_rect(scrolled.hero_rect, bottom.hero_rect);
        assert!(scrolled
            .side_rects
            .iter()
            .all(|card| card.bottom() <= bottom.hero_rect.y - 13.5));
    }

    #[test]
    fn portrait_remaining_windows_can_dock_to_the_bottom_of_the_rail() {
        let area = RectF::new(16.0, 103.0, 1408.0, 2450.0);
        // Hero at the bottom, rail also docked at the bottom (just above the hero): cards grow
        // upward from their header and the large empty space is at the top.
        let opts = FocusLayoutOptions {
            hero_bottom: true,
            rail_header_bottom: true,
            ..Default::default()
        };
        let bottom = FocusLayoutTemplate::build_with_options(
            area,
            &[16.0 / 9.0; 4],
            0,
            16.0 / 9.0,
            opts,
        )
        .expect("bottom-docked portrait template");
        let layout = bottom.layout(4, 0);
        let header = layout.rail_header_rect.expect("rail header");
        assert!((header.bottom() + FOCUS_HERO_GAP - bottom.hero_rect.y).abs() < 0.6);
        assert!(header.y > area.y + area.h * 0.4, "header should sit near the bottom");
        assert_eq!(layout.side_rects.len(), 4);
        // Row 0 is the row adjacent to the header; later rows stack upward.
        assert!((layout.side_rects[0].bottom() + FOCUS_RAIL_HEADER_GAP - header.y).abs() < 0.6);
        assert!(layout.side_rects[2].y < layout.side_rects[0].y);
        for card in &layout.side_rects {
            assert!(card.y >= area.y - 0.5, "card above workspace: {card:?}");
            assert!(card.bottom() <= header.y - FOCUS_RAIL_HEADER_GAP + 0.6);
            assert!(card.right() <= area.right() + 0.5);
        }
        // The hero must not move when the user scrolls the bottom-docked grid.
        let scrolled = bottom.layout(bottom.capacity + 1, 99);
        assert_eq!(scrolled.rail_offset, 1);
        assert_same_rect(scrolled.hero_rect, bottom.hero_rect);
        assert!(scrolled
            .side_rects
            .iter()
            .all(|card| card.y >= area.y - 0.5 && card.bottom() <= header.y));

        // Hero at the top + rail docked bottom puts the header at the very bottom of the area.
        let top_opts = FocusLayoutOptions {
            rail_header_bottom: true,
            ..Default::default()
        };
        let top = FocusLayoutTemplate::build_with_options(
            area,
            &[16.0 / 9.0; 4],
            0,
            16.0 / 9.0,
            top_opts,
        )
        .expect("bottom-docked top-hero template");
        let top_layout = top.layout(4, 0);
        let top_header = top_layout.rail_header_rect.expect("rail header");
        assert!((top_header.bottom() - area.bottom()).abs() < 0.6);
        assert!(top_header.y > top.hero_rect.bottom());
        for card in &top_layout.side_rects {
            assert!(card.y > top.hero_rect.bottom());
            assert!(card.bottom() <= top_header.y - FOCUS_RAIL_HEADER_GAP + 0.6);
            assert!(card.bottom() <= area.bottom() + 0.5);
        }
    }

    #[test]
    fn landscape_remaining_windows_can_dock_to_the_bottom_of_the_rail() {
        let area = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        let opts = FocusLayoutOptions {
            rail_header_bottom: true,
            ..Default::default()
        };
        let template = FocusLayoutTemplate::build_with_options(
            area,
            &[16.0 / 9.0; 3],
            1,
            FOCUS_DEFAULT_ASPECT,
            opts,
        )
        .expect("landscape template");
        let layout = template.layout(3, 0);
        let header = layout.rail_header_rect.expect("rail header");
        assert!((header.bottom() - area.bottom()).abs() < 0.6);
        assert!(header.x > layout.hero_rect.right());
        for card in &layout.side_rects {
            assert!(card.x >= header.x - 0.5);
            assert!(card.bottom() <= header.y - FOCUS_RAIL_HEADER_GAP + 0.6);
            assert!(card.y >= area.y - 0.5);
        }
        assert!(layout.side_rects[1].y < layout.side_rects[0].y);
    }

    #[test]
    fn manual_focus_hero_extent_is_respected_and_clamped() {
        let portrait = RectF::new(16.0, 24.0, 1408.0, 2433.0);
        let half = FocusLayoutOptions {
            hero_bottom: true,
            hero_extent: Some(portrait.h * 0.5),
            ..Default::default()
        };
        let p = compute_focus_layout_ext(
            portrait,
            &[16.0 / 9.0; 4],
            0,
            0,
            16.0 / 9.0,
            half,
        );
        assert!((p.hero_rect.h - portrait.h * 0.5).abs() < 0.6);
        assert!((p.hero_rect.bottom() - portrait.bottom()).abs() < 0.6);
        for card in &p.side_rects {
            assert!(card.y >= portrait.y - 0.5);
            assert!(card.bottom() <= p.hero_rect.y - FOCUS_HERO_GAP + 0.6);
            assert!(card.right() <= portrait.right() + 0.5);
        }

        // Extreme requested extents are clamped to safe bounds: the rail always stays usable
        // and every rectangle remains inside the workspace.
        for extent in [-100.0f32, 10.0, portrait.h, portrait.h * 99.0] {
            let opts = FocusLayoutOptions {
                hero_bottom: true,
                hero_extent: Some(extent),
                ..Default::default()
            };
            let fl = compute_focus_layout_ext(
                portrait,
                &[16.0 / 9.0; 6],
                0,
                0,
                FOCUS_DEFAULT_ASPECT,
                opts,
            );
            let (lo, hi) = manual_focus_hero_bounds(portrait, true);
            assert!(fl.hero_rect.h >= lo - 0.5 && fl.hero_rect.h <= hi + 0.5);
            assert!(!fl.side_rects.is_empty());
            for card in &fl.side_rects {
                assert!(card.y >= portrait.y - 0.5, "card outside area: {card:?}");
                assert!(card.bottom() <= fl.hero_rect.y - FOCUS_HERO_GAP + 0.6);
                assert!(card.bottom() <= portrait.bottom() + 0.5);
            }
        }

        let landscape = RectF::new(16.0, 103.0, 2528.0, 1323.0);
        for extent in [200.0f32, landscape.w * 0.5, landscape.w * 0.8, 100000.0] {
            let opts = FocusLayoutOptions {
                hero_extent: Some(extent),
                ..Default::default()
            };
            let fl = compute_focus_layout_ext(
                landscape,
                &[16.0 / 9.0; 4],
                0,
                1,
                FOCUS_DEFAULT_ASPECT,
                opts,
            );
            let (lo, hi) = manual_focus_hero_bounds(landscape, false);
            assert!(fl.hero_rect.w >= lo - 0.5 && fl.hero_rect.w <= hi + 0.5);
            assert!((fl.hero_rect.x - landscape.x).abs() < 0.5);
            assert!(!fl.side_rects.is_empty());
            for card in &fl.side_rects {
                assert!(card.x >= fl.hero_rect.right() + FOCUS_HERO_GAP - 0.6);
                assert!(card.right() <= landscape.right() + 0.5);
                assert!(card.bottom() <= landscape.bottom() + 0.5);
            }
            // A frozen template keeps the same hero when extra windows arrive.
            if let Some(template) = FocusLayoutTemplate::build_with_options(
                landscape,
                &[16.0 / 9.0; 4],
                1,
                FOCUS_DEFAULT_ASPECT,
                opts,
            ) {
                let more = template.layout(template.capacity + 3, 0);
                assert_same_rect(more.hero_rect, template.hero_rect);
                assert_eq!(more.rail_total, template.capacity + 3);
            }
        }
    }

    #[test]
    fn focus_hud_can_move_to_the_bottom_and_only_in_focus_mode() {
        let (w, h) = (1408.0, 2450.0);
        let (top_hud, top_sub, top_area) = stage_chrome_geometry(w, h, true, false);
        assert!((top_hud - 12.0).abs() < 0.01);
        assert!((top_sub - 65.0).abs() < 0.01);
        assert!((top_area.y - 103.0).abs() < 0.01);
        assert!((top_area.bottom() - (h - 14.0)).abs() < 0.01);

        let (bot_hud, bot_sub, bot_area) = stage_chrome_geometry(w, h, true, true);
        assert!((bot_sub - (h - 40.0)).abs() < 0.01);
        assert!((bot_hud - (h - 93.0)).abs() < 0.01);
        assert!((bot_area.y - 14.0).abs() < 0.01);
        assert!((bot_area.bottom() - (bot_hud - 10.0)).abs() < 0.01);
        assert!((bot_area.bottom() - (h - 103.0)).abs() < 0.01);
        assert_eq!(bot_area.w, top_area.w);
        assert!((bot_area.h - top_area.h).abs() < 0.01);

        // Spatial/Strip never move their HUD even if the Focus preference is "bottom".
        let (_, _, spatial_area) = stage_chrome_geometry(w, h, false, true);
        assert!((spatial_area.y - 103.0).abs() < 0.01);
        assert!((spatial_area.bottom() - (h - 14.0)).abs() < 0.01);
    }

    #[test]
    fn primary_and_secondary_focus_chrome_positions_are_independent() {
        let mut view = StageWallView::new(1280, 720).expect("stage wall test view");
        let mut cfg = MacDeskConfig::default();
        cfg.stage_wall.focus_hud_vertical = "bottom".into();
        cfg.stage_wall.focus_secondary_hud_vertical = "top".into();
        cfg.stage_wall.focus_rail_header_vertical = "top".into();
        cfg.stage_wall.focus_secondary_rail_header_vertical = "bottom".into();

        view.open_with_config(&cfg);
        assert!(!view.secondary);
        assert!(view.focus_hud_bottom, "primary HUD should use the primary value");
        assert!(!view.focus_rail_header_bottom, "primary rail should use the primary value");

        view.secondary = true;
        view.open_with_config(&cfg);
        assert!(!view.focus_hud_bottom, "secondary HUD should use the secondary value");
        assert!(view.focus_rail_header_bottom, "secondary rail should use the secondary value");
        view.close();
    }

    #[test]
    fn cockpit_close_is_an_idempotent_controller_request_for_its_own_display() -> anyhow::Result<()> {
        let mut view = StageWallView::new(1280, 720)?;
        view.open_with_config(&MacDeskConfig::default());
        let mut actions = Vec::new();
        view.request_close(&mut actions);
        assert!(view.open, "the view waits for the controller instead of tearing down alone");
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            AppAction::CloseStageWall { monitor, secondary: false }
                if *monitor == view.monitor_rect()
        ));
        // The controller owns cleanup: a repeated close request is harmless and only this view
        // has to be closed by its own request.
        view.close();
        assert!(!view.open);
        Ok(())
    }

    #[test]
    fn portrait_cockpit_layouts_stay_inside_workspace_for_all_modes() {
        let area = RectF::new(16.0, 103.0, 1408.0, 2450.0);
        for (mode, n) in [
            (CockpitLayoutMode::Spatial, 4),
            (CockpitLayoutMode::Spatial, 6),
            (CockpitLayoutMode::Focus, 4),
            (CockpitLayoutMode::Strip, 3),
        ] {
            let rects = compute_cockpit_card_rects(mode, area, n);
            assert_eq!(rects.len(), n);
            for (i, a) in rects.iter().enumerate() {
                assert!(a.x >= area.x - 0.5 && a.right() <= area.right() + 0.5, "{mode:?} {a:?}");
                assert!(a.y >= area.y - 0.5 && a.bottom() <= area.bottom() + 0.5, "{mode:?} {a:?}");
                for b in rects.iter().skip(i + 1) {
                    let overlaps = a.x < b.right() - 1.0
                        && a.right() > b.x + 1.0
                        && a.y < b.bottom() - 1.0
                        && a.bottom() > b.y + 1.0;
                    assert!(!overlaps, "portrait overlap in {mode:?}: {a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn explicit_transfer_handoff_hides_source_until_snapshot_center_moves_to_peer() {
        let (primary, _) = get_primary_monitor_rects();
        let mut view =
            StageWallView::new(primary.width(), primary.height()).expect("stage wall test view");
        view.open = true;
        view.filter_to_monitor = true;
        let hwnd = 4242;
        view.session_order = vec![hwnd];
        view.selected_hwnd = hwnd;

        let peer = ScreenRect {
            left: primary.right,
            top: primary.top,
            right: primary.right + 1280,
            bottom: primary.bottom,
        };
        view.set_transfer_target(Some(peer));
        assert!(view.transfer_target.is_some());
        view.set_transfer_target(Some(view.monitor_rect()));
        assert!(view.transfer_target.is_none());
        view.set_transfer_target(Some(peer));

        assert!(view.release_window_for_transfer(hwnd));
        assert!(view.handoff_out.contains(&hwnd));
        assert!(view.session_order.is_empty());
        assert_eq!(view.selected_hwnd, 0);
        assert!(!view.release_window_for_transfer(hwnd));

        let mut snap = AppSnapshot::default();
        snap.windows.push(WindowInfo {
            hwnd,
            title: "transferred test window".into(),
            rect: Some(ScreenRect {
                left: 400,
                top: 200,
                right: 1200,
                bottom: 900,
            }),
            ..Default::default()
        });
        // The source snapshot may lag behind the OS move. The source wall must not grab the
        // window back while the published snapshot still places it here.
        view.refresh_handoffs(&snap);
        assert!(view.handoff_out.contains(&hwnd));
        assert!(view.combined_windows(&snap).is_empty());

        // A DWM-cloaked/moving window can vanish from one scan while SetWindowPlacement
        // is still in flight. That transient omission must keep the hand-off suppression.
        view.refresh_handoffs(&AppSnapshot::default());
        assert!(view.handoff_out.contains(&hwnd));
        view.refresh_handoffs(&snap);
        assert!(view.handoff_out.contains(&hwnd));

        // Once the snapshot centers it on the peer monitor, the source releases its handoff;
        // geometry-based ownership now leaves the window only on the peer wall.
        snap.windows[0].rect = Some(ScreenRect {
            left: peer.left + 100,
            top: peer.top + 200,
            right: peer.left + 900,
            bottom: peer.top + 900,
        });
        view.refresh_handoffs(&snap);
        assert!(!view.handoff_out.contains(&hwnd));
        assert!(view.combined_windows(&snap).is_empty());
    }

    #[test]
    fn pending_transfer_reveal_survives_an_incomplete_post_move_snapshot() {
        let mut view = StageWallView::new(1920, 1080).expect("stage wall test view");
        view.open = true;
        view.layout_mode = CockpitLayoutMode::Focus;
        view.focused_hero_hwnd = 111;
        let arriving = 4242;
        view.reveal_incoming_window(arriving);

        // The asynchronous SetWindowPlacement has not yet uncovered the moved window in
        // a scan. Do not throw away the reveal request, which would demote the arriving
        // window to a rail card behind the existing hero.
        let none: Vec<WindowInfo> = Vec::new();
        let no_refs: Vec<&WindowInfo> = Vec::new();
        view.apply_pending_reveal(&none, &no_refs, 4);
        view.apply_pending_reveal(&none, &no_refs, 4);
        assert_eq!(view.pending_reveal_hwnd, Some(arriving));
        assert_eq!(view.focused_hero_hwnd, 111);

        let arrived = vec![WindowInfo {
            hwnd: arriving,
            title: "arrived".into(),
            ..Default::default()
        }];
        let ordered: Vec<&WindowInfo> = arrived.iter().collect();
        view.apply_pending_reveal(&arrived, &ordered, 4);
        assert_eq!(view.pending_reveal_hwnd, None);
        assert_eq!(view.focused_hero_hwnd, arriving);
        assert_eq!(view.selected_hwnd, arriving);

        // A request whose window never arrives is dropped after its bounded grace interval.
        view.reveal_incoming_window(5555);
        view.pending_reveal_until = Some(Instant::now() - Duration::from_millis(1));
        view.apply_pending_reveal(&arrived, &ordered, 4);
        assert_eq!(view.pending_reveal_hwnd, None);
        assert_eq!(view.focused_hero_hwnd, arriving);
    }

    #[test]
    fn focus_hero_is_remounted_after_native_minimize() {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IsIconic, ShowWindow, SW_MINIMIZE,
            SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
        };

        let mut view = StageWallView::new(1280, 720).expect("stage wall test view");
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .expect("create stage hero fixture")
        };
        let id = hwnd.0 as isize;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        let original = snapshot_real_window(id).expect("snapshot fixture");
        let target = ScreenRect {
            left: 140,
            top: 160,
            right: 640,
            bottom: 500,
        };
        // Arrange a previously successful mount with the original desktop snapshot retained.
        assert_eq!(
            mount_real_window_in_stage(id, target, false, false),
            StageMountOutcome::Mounted
        );
        view.open = true;
        view.original_snapshots.insert(id, original);
        view.mounted_rects.insert(id, target);
        view.mounted_order.push(id);

        unsafe {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            assert!(IsIconic(hwnd).as_bool());
        }
        // Minimized windows keep IsWindowVisible, so a cached target rect must never be
        // trusted without a live minimized/cloak/geometry check.
        let fallback = view.reconcile_real_windows(&[(id, target)]);
        assert!(!fallback, "a minimized hero is not an elevation/UIPI fallback");
        assert!(view.mounted_rects.contains_key(&id));
        assert!(view.mounted_order.contains(&id));
        assert!(!unsafe { IsIconic(hwnd).as_bool() });
        assert!(stage_window_is_mounted_in_slot(id, target));

        view.restore_all_real_windows();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    fn pump_preview(ms: u64) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let mut msg = MSG::default();
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    /// The cockpit launches auto-live previews in small waves (2 per render) so a page of
    /// minimized apps does not wake all at once. Pump tick/render until every requested
    /// lease exists and its DWM thumbnail is live.
    fn settle_live_previews(
        wall: &mut StageWallView,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &mut AppSnapshot,
        actions: &mut Vec<AppAction>,
        want: usize,
    ) {
        use macdesk_win32::windows::is_window_minimized;
        let mut max = StageRenderTiming::default();
        let mut slow_frames = 0usize;
        let mut rendered_frames = 0usize;
        for _ in 0..60 {
            for win in &mut snap.windows {
                win.minimized = is_window_minimized(win.hwnd);
            }
            wall.tick();
            wall.handle_events(snap, actions);
            wall.render(gpu, cfg, snap, &Theme::LIGHT, actions);
            let timing = wall.last_render_timing();
            rendered_frames += 1;
            if timing.total_us >= 50_000 {
                slow_frames += 1;
            }
            max.total_us = max.total_us.max(timing.total_us);
            max.prep_us = max.prep_us.max(timing.prep_us);
            max.canvas_us = max.canvas_us.max(timing.canvas_us);
            max.canvas_draw_us = max.canvas_draw_us.max(timing.canvas_draw_us);
            max.dwm_sync_us = max.dwm_sync_us.max(timing.dwm_sync_us);
            max.reconcile_us = max.reconcile_us.max(timing.reconcile_us);
            pump_preview(60);
            if wall.auto_live.len() == want
                && wall
                    .auto_live
                    .keys()
                    .all(|&id| wall.dwm_thumbs.is_live(id) && !is_window_minimized(id))
            {
                break;
            }
        }
        eprintln!(
            "render timing max over {rendered_frames} frames ({slow_frames} >=50ms): total={:.1}ms prep={:.1} canvas={:.1} (draw={:.1}) dwm={:.1} reconcile={:.1}",
            max.total_us as f32 / 1000.0,
            max.prep_us as f32 / 1000.0,
            max.canvas_us as f32 / 1000.0,
            max.canvas_draw_us as f32 / 1000.0,
            max.dwm_sync_us as f32 / 1000.0,
            max.reconcile_us as f32 / 1000.0,
        );
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn multi_live_preview_lifecycle() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        use macdesk_win32::windows::is_window_minimized;
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.stage_wall.default_mode = "spatial".into();
        cfg.stage_wall.focus_columns = "double".into();
        let mut wall = StageWallView::new(1920, 1080)?;
        let mut actions = Vec::new();
        let mut snap = AppSnapshot::default();
        let mut windows = Vec::new();
        for n in 0..8 {
            let hwnd = unsafe {
                CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, windows::core::w!("STATIC"),
                    windows::core::w!("Live fixture"), WS_POPUP, 60 + 5 * n, 70, 540, 360,
                    None, None, None, None)?
            };
            let id = hwnd.0 as isize;
            unsafe { let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE); }
            windows.push((id, window_restore_rect(id)));
            snap.windows.push(WindowInfo {
                hwnd: id, pid: std::process::id(), minimized: true, app_name: format!("Live {n}"),
                exe_path: format!("fixture{n}.exe"), title: format!("Live {n}"), ..Default::default()
            });
        }
        wall.open_with_config(&cfg);
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert_eq!(wall.card_viewports.len(), 8);
        assert!(wall.auto_live.is_empty() && windows.iter().all(|&(h, _)| is_window_minimized(h)));
        cfg.stage_wall.experimental_live_previews = true;
        for mode in [CockpitLayoutMode::Spatial, CockpitLayoutMode::Focus] {
            wall.layout_mode = mode;
            settle_live_previews(&mut wall, &gpu, &cfg, &mut snap, &mut actions, 8);
            eprintln!("{mode:?} cards={} leases={}", wall.card_viewports.len(), wall.auto_live.len());
            assert_eq!(wall.card_viewports.len(), 8);
            assert_eq!(wall.auto_live.len(), 8);
            assert!(wall.mounted_rects.is_empty());
            for &(id, _) in &windows {
                assert!(!is_window_minimized(id) && wall.dwm_thumbs.is_live(id));
            }
        }
        cfg.stage_wall.experimental_live_previews = false;
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        pump_preview(360);
        for &(id, original) in &windows {
            assert!(is_window_minimized(id));
            assert_eq!(window_restore_rect(id), original);
        }
        cfg.stage_wall.experimental_live_previews = true;
        cfg.dock.minimized_preview = false;
        for win in &mut snap.windows { win.minimized = true; }
        settle_live_previews(&mut wall, &gpu, &cfg, &mut snap, &mut actions, 8);
        assert_eq!(wall.auto_live.len(), 8);
        assert!(windows.iter().all(|&(h, _)| wall.dwm_thumbs.is_live(h)));
        wall.take_preview(windows[0].0);
        let close_started = Instant::now();
        wall.close();
        let close_call_ms = close_started.elapsed().as_secs_f32() * 1000.0;
        let restore_started = Instant::now();
        while windows.iter().skip(1).any(|&(id, _)| !is_window_minimized(id))
            && restore_started.elapsed() < Duration::from_secs(3)
        {
            pump_preview(10);
        }
        eprintln!(
            "close call {:.1}ms; auto leases re-minimized in {:.1}ms",
            close_call_ms,
            restore_started.elapsed().as_secs_f32() * 1000.0
        );
        pump_preview(360);
        for (i, &(id, original)) in windows.iter().enumerate() {
            assert_eq!(is_window_minimized(id), i != 0);
            assert_eq!(window_restore_rect(id), original);
            assert!(!wall.dwm_thumbs.is_live(id));
        }
        // One already open hero plus seven minimized windows. Keep the old
        // scan snapshot until the first retry to exercise the handoff deadline.
        cfg.stage_wall.default_mode = "focus".into();
        snap.windows[0].minimized = false;
        wall.open_with_config(&cfg);
        wall.focused_hero_hwnd = windows[0].0;
        for _ in 0..60 {
            wall.tick();
            wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
            pump_preview(60);
            for win in &mut snap.windows {
                win.minimized = is_window_minimized(win.hwnd);
            }
            wall.handle_events(&snap, &mut actions);
            if wall.mounted_rects.contains_key(&windows[0].0)
                && wall.auto_live.len() == 7
                && wall
                    .auto_live
                    .keys()
                    .all(|&id| wall.dwm_thumbs.is_live(id) && !is_window_minimized(id))
            {
                break;
            }
        }
        assert!(wall.mounted_rects.contains_key(&windows[0].0));
        assert_eq!(wall.auto_live.len(), 7);
        for &(id, _) in &windows[1..] {
            assert!(!is_window_minimized(id) && wall.dwm_thumbs.is_live(id));
        }
        eprintln!("Focus mounted hero + 7 DWM previews");
        wall.close();
        pump_preview(320);
        for (i, &(id, original)) in windows.iter().enumerate() {
            assert_eq!(is_window_minimized(id), i != 0);
            assert_eq!(window_restore_rect(id), original);
            assert!(!wall.dwm_thumbs.is_live(id));
            unsafe { DestroyWindow(windows::Win32::Foundation::HWND(id as _))?; }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn minimized_chrome_outside_the_cockpit_monitor_uses_hidden_live_frames() -> anyhow::Result<()> {
        use macdesk_win32::windows::is_window_minimized;
        use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
        use windows::Win32::UI::WindowsAndMessaging::*;
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.stage_wall.default_mode = "spatial".into();
        cfg.stage_wall.experimental_live_previews = true;
        cfg.stage_wall.experimental_live_resize = false;
        let mut wall = StageWallView::new(1920, 1080)?;
        // A minimized fixture whose restore rect lies beyond this cockpit's 1920x1080 monitor
        // rect simulates Chrome minimized on the secondary display while only the primary
        // cockpit is open. Restoring it in place for DWM would expose it on that display.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                windows::core::w!("Chrome fixture"),
                WS_POPUP,
                2600,
                120,
                640,
                420,
                None,
                None,
                None,
                None,
            )?
        };
        let id = hwnd.0 as isize;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        }
        assert!(is_window_minimized(id));
        assert!(!stage_restore_rect_covered(wall.monitor_rect(), id));
        let mut win = WindowInfo::default();
        win.hwnd = id;
        win.pid = std::process::id();
        win.minimized = true;
        win.app_name = "Chrome".into();
        win.exe_path = r"C:\Apps\chrome.exe".into();
        win.title = "Chrome fixture".into();
        let snap = AppSnapshot { windows: vec![win], ..Default::default() };
        let mut actions = Vec::new();
        wall.open_with_config(&cfg);
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert!(wall.auto_live.is_empty(), "cannot restore onto another uncovered monitor");
        assert_eq!(wall.hidden_live_wanted.get(&id), Some(&std::process::id()));
        assert!(is_window_minimized(id), "rendering must not touch the source window");
        // The worker's hidden capture is what restores it; simulated frames land in the card.
        let bitmap: ID2D1Bitmap1 = gpu
            .create_preview_bitmap(64, 64, &vec![0x80u8; 64 * 64 * 4])
            .ok_or_else(|| anyhow::anyhow!("no preview bitmap"))?;
        wall.receive_hidden_live_frame(id, std::process::id(), &bitmap);
        assert!(wall.hidden_live_frames.contains_key(&id));
        wall.clear_hidden_live_frame(id);
        assert!(!wall.hidden_live_frames.contains_key(&id));
        // Switching the experimental live previews off drops the hidden-live request.
        cfg.stage_wall.experimental_live_previews = false;
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert!(wall.hidden_live_wanted.is_empty());
        wall.close();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }

    #[test]
    fn failed_auto_live_leases_retry_with_backoff_then_give_up() {
        assert_eq!(
            auto_lease_failure_policy(0),
            AutoLeaseFailure::RetryAfter(Duration::from_millis(400))
        );
        assert_eq!(
            auto_lease_failure_policy(1),
            AutoLeaseFailure::RetryAfter(Duration::from_millis(800))
        );
        assert_eq!(auto_lease_failure_policy(2), AutoLeaseFailure::GiveUp);
        assert_eq!(auto_lease_failure_policy(200), AutoLeaseFailure::GiveUp);
    }

    #[test]
    fn reflow_exclusions_match_only_whole_executables() {
        let path = r"C:\Apps\Chat.exe";
        assert!(resize_blacklist_entry_matches_exe(path, " chat.EXE "));
        assert!(resize_blacklist_entry_matches_exe(path, "apps/chat.exe"));
        assert!(!resize_blacklist_entry_matches_exe(path, "hat.exe"));
        assert!(!resize_blacklist_entry_matches_exe(path, "other/chat.exe"));
        assert!(!resize_blacklist_entry_matches_exe(path, ""));
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn reflow_lifecycle() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        use macdesk_win32::windows::is_window_minimized;
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.stage_wall.default_mode = "spatial".into();
        cfg.stage_wall.focus_columns = "double".into();
        let mut wall = StageWallView::new(1920, 1080)?;
        let mut actions = Vec::new();
        let mut snap = AppSnapshot::default();
        let mut windows = Vec::new();
        for n in 0..4 {
            let hwnd = unsafe {
                CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, windows::core::w!("STATIC"),
                    windows::core::w!("Live fixture"), WS_POPUP, 60 + 5 * n, 70, 540, 360,
                    None, None, None, None)?
            };
            let id = hwnd.0 as isize;
            unsafe { let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE); }
            windows.push((id, window_restore_rect(id)));
            snap.windows.push(WindowInfo {
                hwnd: id, pid: std::process::id(), minimized: true, app_name: format!("Live {n}"),
                exe_path: format!("fixture{n}.exe"), title: format!("Live {n}"), ..Default::default()
            });
        }
        cfg.stage_wall.experimental_live_previews = true;
        cfg.stage_wall.experimental_live_resize = true;
        cfg.stage_wall.experimental_live_resize_blacklist = vec!["FiXtUrE1.exe".into()];
        wall.open_with_config(&cfg);
        let mut initial = AppSnapshot::default();
        initial.windows.clone_from(&snap.windows);
        let mut settle = |wall: &mut StageWallView, cfg: &MacDeskConfig| {
            let mut max = StageRenderTiming::default();
            for _ in 0..4 {
                for win in &mut snap.windows { win.minimized = is_window_minimized(win.hwnd); }
                wall.handle_events(&snap, &mut actions);
                wall.render(&gpu, cfg, &snap, &Theme::LIGHT, &mut actions);
                let timing = wall.last_render_timing();
                max.total_us = max.total_us.max(timing.total_us);
                max.prep_us = max.prep_us.max(timing.prep_us);
                max.canvas_us = max.canvas_us.max(timing.canvas_us);
                max.canvas_draw_us = max.canvas_draw_us.max(timing.canvas_draw_us);
                max.dwm_sync_us = max.dwm_sync_us.max(timing.dwm_sync_us);
                max.reconcile_us = max.reconcile_us.max(timing.reconcile_us);
                pump_preview(160);
            }
            eprintln!("{:?} resize={} mounted={:?} leases={:?}", wall.layout_mode,
                cfg.stage_wall.experimental_live_resize, wall.mounted_rects.keys(), wall.auto_live.keys());
            eprintln!(
                "reflow render timing max: total={:.1}ms prep={:.1} canvas={:.1} (draw={:.1}) dwm={:.1} reconcile={:.1}",
                max.total_us as f32 / 1000.0,
                max.prep_us as f32 / 1000.0,
                max.canvas_us as f32 / 1000.0,
                max.canvas_draw_us as f32 / 1000.0,
                max.dwm_sync_us as f32 / 1000.0,
                max.reconcile_us as f32 / 1000.0,
            );
        };
        wall.layout_mode = CockpitLayoutMode::Focus;
        settle(&mut wall, &cfg);
        assert_eq!(wall.auto_live.len(), 4);
        assert_eq!(window_restore_rect(windows[1].0), windows[1].1);
        assert_ne!(window_restore_rect(windows[2].0), windows[2].1);
        let (hidden, normal) = windows[2];
        let mut clicks = Vec::new();
        wall.minimize_card(hidden, &initial, &mut clicks);
        assert!(clicks.is_empty());
        settle(&mut wall, &cfg);
        assert!(is_window_minimized(hidden));
        assert_eq!(window_restore_rect(hidden), normal);
        assert!(!wall.auto_live.contains_key(&hidden));
        wall.layout_mode = CockpitLayoutMode::Spatial;
        settle(&mut wall, &cfg);
        assert!(is_window_minimized(hidden) && !wall.mounted_rects.contains_key(&hidden));
        wall.auto_suppressed.remove(&hidden);
        wall.layout_mode = CockpitLayoutMode::Focus;
        cfg.stage_wall.experimental_live_resize = false;
        settle(&mut wall, &cfg);
        assert_eq!(wall.auto_live.len(), 4);
        for &(id, original) in &windows {
            assert!(wall.dwm_thumbs.is_live(id));
            assert_eq!(window_restore_rect(id), original);
        }
        cfg.stage_wall.experimental_live_resize = true;
        for mode in [CockpitLayoutMode::Spatial, CockpitLayoutMode::Strip] {
            wall.layout_mode = mode;
            settle(&mut wall, &cfg);
            assert_eq!(wall.card_viewports.len(), if mode == CockpitLayoutMode::Strip { 3 } else { 4 });
            for &(id, _) in &windows {
                let visible = wall.card_viewports.iter().any(|&(_, h)| h == id);
                assert_eq!(wall.mounted_rects.contains_key(&id), visible && id != windows[1].0);
                assert_eq!(is_window_minimized(id), !visible);
            }
            assert!(wall.dwm_thumbs.is_live(windows[1].0));
            assert_eq!(window_restore_rect(windows[1].0), windows[1].1);
        }
        let first = wall.card_viewports[0].1;
        wall.scroll_offset = 3;
        settle(&mut wall, &cfg);
        assert!(!wall.card_viewports.iter().any(|&(_, h)| h == first));
        assert!(is_window_minimized(first));
        assert_eq!(window_restore_rect(first), windows.iter().find(|w| w.0 == first).unwrap().1);
        wall.scroll_offset = 0;
        wall.layout_mode = CockpitLayoutMode::Spatial;
        cfg.stage_wall.experimental_live_resize = false;
        settle(&mut wall, &cfg);
        assert!(wall.mounted_rects.is_empty());
        assert_eq!(wall.auto_live.len(), 4);
        cfg.stage_wall.experimental_live_previews = false;
        settle(&mut wall, &cfg);
        wall.close();
        pump_preview(300);
        for &(id, original) in &windows {
            assert!(is_window_minimized(id));
            assert_eq!(window_restore_rect(id), original);
            unsafe { DestroyWindow(windows::Win32::Foundation::HWND(id as _))?; }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn stage_preview_lifecycle() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::*;
        use macdesk_win32::windows::is_window_minimized;

        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.stage_wall.default_mode = "spatial".into();
        cfg.dock.minimized_preview = true;
        let mut wall = StageWallView::new(1280, 720)?;
        let mut actions = Vec::new();
        let hwnd = unsafe {
            CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, windows::core::w!("STATIC"),
                windows::core::w!("Preview fixture"), WS_POPUP, 60, 70, 540, 360,
                None, None, None, None)?
        };
        let id = hwnd.0 as isize;
        let pid = std::process::id();
        let mut snap = AppSnapshot::default();
        snap.windows.push(WindowInfo {
            hwnd: id, pid, minimized: true, app_name: "Stage Fixture".into(),
            exe_path: "fixture.exe".into(), title: "Stage Fixture".into(), ..Default::default()
        });
        unsafe { let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE); }
        let original = window_restore_rect(id);
        wall.open_with_config(&cfg);
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert!(wall.wants_preview(id, pid));
        assert!(!wall.wants_preview(id, pid + 1));
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert_eq!(actions.iter().filter(|a| matches!(a, AppAction::RequestStagePreview { .. })).count(), 1);
        assert!(is_window_minimized(id));
        for mode in [CockpitLayoutMode::Focus, CockpitLayoutMode::Strip, CockpitLayoutMode::Spatial] {
            wall.layout_mode = mode;
            wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
            assert!(is_window_minimized(id));
            assert!(wall.mounted_rects.is_empty());
        }
        let pixels = [40, 50, 60, 255].repeat(48 * 32);
        let bmp = gpu.create_preview_bitmap(48, 32, &pixels).unwrap();
        wall.receive_preview(id, pid + 1, &bmp);
        assert!(wall.preview_cards[&id].frame.is_none());
        wall.receive_preview(id, pid, &bmp);
        gpu.clear_window_previews();
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert!(wall.preview_cards[&id].frame.is_some());
        let larger = gpu.create_preview_bitmap(960, 640, &[30, 60, 90, 255].repeat(960 * 640)).unwrap();
        let old_request = wall.preview_cards[&id].request.clone();
        wall.receive_preview(id, pid, &larger);
        wall.receive_preview(id, pid, &bmp);
        assert_eq!(unsafe { wall.preview_cards[&id].frame.as_ref().unwrap().GetPixelSize().width }, 960);
        assert!(is_window_minimized(id));
        wall.clear_previews();
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        assert!(!wall.wants_capture(id, &old_request));
        // Fork v1.8.3 / PR28: no manual persistent live-restore button exists.
        assert!(actions.iter().all(|a| !matches!(a, AppAction::RequestStagePreview { .. }) || is_window_minimized(id)));
        wall.close();
        pump_preview(320);
        assert!(is_window_minimized(id));
        assert_eq!(window_restore_rect(id), original);
        assert!(!wall.wants_preview(id, pid));
        wall.receive_preview(id, pid, &bmp);
        assert!(wall.preview_cards.is_empty());
        snap.windows[0].minimized = true;
        wall.open_with_config(&cfg);
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        let cover = wall.win.hwnd_isize();
        let lease = macdesk_win32::window_preview::StageLivePreview::start(cover, id, pid).unwrap();
        pump_preview(300);
        assert!(!is_window_minimized(id));
        lease.take_over();
        wall.close();
        pump_preview(300);
        assert!(!is_window_minimized(id), "do not undo user takeover");
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        }
        wall.open_with_config(&cfg);
        wall.render(&gpu, &cfg, &snap, &Theme::LIGHT, &mut actions);
        let lease = macdesk_win32::window_preview::StageLivePreview::start(cover, id, pid).unwrap();
        pump_preview(250);
        assert!(!is_window_minimized(id));
        unsafe { SetWindowPos(hwnd, None, 90, 90, 360, 210, SWP_NOACTIVATE | SWP_NOZORDER)?; }
        drop(lease);
        pump_preview(250);
        assert!(!is_window_minimized(id), "manual moves transfer ownership");
        unsafe {
            SetWindowPos(hwnd, None, 1400, 90, 360, 210, SWP_NOACTIVATE | SWP_NOZORDER)?;
            let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        }
        let outside = macdesk_win32::window_preview::StageLivePreview::start(cover, id, pid).unwrap();
        pump_preview(250);
        assert!(outside.finished());
        assert!(is_window_minimized(id), "never restore outside the cover");
        wall.close();
        unsafe { DestroyWindow(hwnd)?; }
        Ok(())
    }

    #[test]
    fn stage_capture_scales_with_viewport_and_bounds_eight_cards() {
        assert_eq!(stage_bounds(960.0, 540.0, 1), (960, 576));
        let (w, h) = stage_bounds(1920.0, 1080.0, 8);
        assert!(w > 480 && h > 320 && w * h * 8 <= 4_194_304);
        assert_eq!(stage_bounds(959.0, 539.0, 1), stage_bounds(960.0, 540.0, 1));
    }

    #[test]
    fn minimized_stage_cards_use_last_visible_frame_instead_of_dwm() {
        let mut discord = WindowInfo {
            hwnd: 0x1234,
            title: "好友 - Discord".into(),
            minimized: true,
            ..Default::default()
        };
        assert_eq!(
            stage_card_content_mode(&discord, false),
            StageCardContentMode::MinimizedFrame
        );
        discord.minimized = false;
        assert_eq!(
            stage_card_content_mode(&discord, false),
            StageCardContentMode::DwmLive
        );
        assert_eq!(
            stage_card_content_mode(&discord, true),
            StageCardContentMode::NativeOpen
        );
    }

    #[test]
    fn minimized_preview_fits_inside_card_without_cropping_or_stretching() {
        let vp = RectF::new(20.0, 30.0, 380.0, 220.0);
        let tall = fit_stage_preview_rect(vp, 238.0, 320.0).expect("fit tall preview");
        assert!((tall.h - 220.0).abs() < 0.01);
        assert!((tall.w - 163.625).abs() < 0.05);
        assert!((tall.cx() - vp.cx()).abs() < 0.01);
        assert!((tall.cy() - vp.cy()).abs() < 0.01);
        assert!((tall.w / tall.h - 238.0 / 320.0).abs() < 0.001);

        let wide = fit_stage_preview_rect(vp, 480.0, 200.0).expect("fit wide preview");
        assert!((wide.w - 380.0).abs() < 0.01);
        assert!((wide.h - 158.333).abs() < 0.05);
        assert!((wide.x - vp.x).abs() < 0.01);
        assert!((wide.cy() - vp.cy()).abs() < 0.01);

        assert!(fit_stage_preview_rect(vp, 0.0, 320.0).is_none());
        assert!(fit_stage_preview_rect(vp, f32::NAN, 320.0).is_none());
    }

    #[test]
    fn stage_live_previews_show_complete_windows_in_every_layout() {
        assert!(!stage_live_thumb_cover(CockpitLayoutMode::Spatial));
        assert!(!stage_live_thumb_cover(CockpitLayoutMode::Focus));
        assert!(!stage_live_thumb_cover(CockpitLayoutMode::Strip));

        // Regression geometry from the reported Spatial screenshot ([stage-diag] log):
        // non-minimized, non-real Explorer card -> DwmLive with sz=1782x990, dst 1232x912.
        // cover=true cropped src to (228, 0, 1553, 981), trimming ~228px off both the left
        // (tab text, back/up buttons, most of the nav tree) and right (search box, min/max/close).
        // With cover=false the whole window fits inside vp without cropping or stretching.
        let vp = RectF::new(22.0, 144.0, 821.0, 608.0);
        let fitted = fit_stage_preview_rect(vp, 1782.0, 990.0).expect("fit Spatial preview");
        assert!(fitted.x >= vp.x && fitted.right() <= vp.right());
        assert!(fitted.y >= vp.y && fitted.bottom() <= vp.bottom());
        assert!((fitted.w / fitted.h - 1782.0 / 990.0).abs() < 0.001);
        assert!((fitted.w - vp.w).abs() < 0.01);
        assert!((fitted.cx() - vp.cx()).abs() < 0.01);
        assert!((fitted.cy() - vp.cy()).abs() < 0.01);

        // Focus sidebar geometry from the live [stage-diag] log: a 2094x2007 (1.043)
        // source inside a 689x532 (1.295) card must show the whole window and its borders,
        // not crop the top/bottom off with aspect-fill cover.
        let focus_vp = RectF::new(21.0, 493.0, 689.0, 532.0);
        let focus_fit = fit_stage_preview_rect(focus_vp, 2094.0, 2007.0).expect("fit Focus preview");
        assert!(focus_fit.x >= focus_vp.x && focus_fit.right() <= focus_vp.right());
        assert!(focus_fit.y >= focus_vp.y && focus_fit.bottom() <= focus_vp.bottom());
        assert!((focus_fit.w / focus_fit.h - 2094.0 / 2007.0).abs() < 0.002);
        assert!((focus_fit.h - focus_vp.h).abs() < 0.01);
        assert!((focus_fit.cx() - focus_vp.cx()).abs() < 0.01);
    }

    #[test]
    fn strip_paging_steps_whole_pages_and_wheel_coalesces_into_one_tick() -> anyhow::Result<()> {
        let mut view = StageWallView::new(1280, 720)?;
        view.open = true;
        view.layout_mode = CockpitLayoutMode::Strip;
        view.scroll_offset = 0;
        assert!(view.paged_scroll(6, 3, 1));
        assert_eq!(view.scroll_offset, 3, "Strip must advance one whole column page");
        assert!(!view.paged_scroll(6, 3, 1), "last page must stop at max offset");
        assert!(view.paged_scroll(6, 3, -1));
        assert_eq!(view.scroll_offset, 0);

        // A wheel notch only schedules a debounced page step; the tick advances once.
        view.strip_wheel_pending = 1;
        view.strip_wheel_due = Some(Instant::now() - Duration::from_millis(1));
        view.dirty = false;
        view.tick();
        assert_eq!(view.scroll_offset, 3);
        assert!(view.dirty);
        assert_eq!(view.strip_wheel_pending, 0);
        assert!(view.next_deadline_ms().is_none());
        Ok(())
    }

    #[test]
    fn strip_real_windows_are_prepared_below_and_promoted_after_commit() -> anyhow::Result<()> {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, ShowWindow, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
        };

        let mut view = StageWallView::new(1280, 720)?;
        view.open = true;
        view.layout_mode = CockpitLayoutMode::Strip;
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                80,
                80,
                480,
                320,
                None,
                None,
                None,
                None,
            )?
        };
        let id = hwnd.0 as isize;
        unsafe { let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); }
        let original = snapshot_real_window(id).expect("snapshot fixture");
        let slot = ScreenRect { left: 140, top: 160, right: 640, bottom: 500 };
        assert!(!view.reconcile_real_windows(&[(id, slot)]));
        assert_eq!(view.pending_real_promotions.len(), 1, "Strip mount must await commit");
        assert!(view.mounted_rects.contains_key(&id));
        assert!(view.mount_verified_at.is_none(), "unpromoted window is not verified");
        view.flush_deferred_releases();
        assert!(view.pending_real_promotions.is_empty());
        assert!(view.mount_verified_at.is_some(), "post-commit promotion completes verification");
        assert!(macdesk_win32::windows::stage_window_is_mounted_in_slot(id, slot));

        view.restore_all_real_windows();
        assert_eq!(get_window_screen_rect(id), Some(original.normal_rect));
        unsafe { let _ = DestroyWindow(hwnd); }
        Ok(())
    }

    #[test]
    fn strip_page_switch_prepares_new_page_and_restores_old_page_atomically() -> anyhow::Result<()> {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, ShowWindow, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
        };

        let mut view = StageWallView::new(1920, 1080)?;
        view.open = true;
        view.layout_mode = CockpitLayoutMode::Strip;
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let mut fixtures = Vec::new();
        for n in 0..6 {
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    PCWSTR(class.as_ptr()),
                    PCWSTR::null(),
                    WS_OVERLAPPEDWINDOW,
                    50 + n * 20,
                    60 + n * 15,
                    420,
                    300,
                    None,
                    None,
                    None,
                    None,
                )?
            };
            let id = hwnd.0 as isize;
            unsafe { let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); }
            let original = snapshot_real_window(id).expect("snapshot fixture");
            fixtures.push((id, original));
        }
        let page0 = [(fixtures[0].0, ScreenRect { left: 20, top: 140, right: 620, bottom: 1000 }),
                     (fixtures[1].0, ScreenRect { left: 640, top: 140, right: 1240, bottom: 1000 }),
                     (fixtures[2].0, ScreenRect { left: 1260, top: 140, right: 1860, bottom: 1000 })];
        let page1 = [(fixtures[3].0, ScreenRect { left: 20, top: 140, right: 620, bottom: 1000 }),
                     (fixtures[4].0, ScreenRect { left: 640, top: 140, right: 1240, bottom: 1000 }),
                     (fixtures[5].0, ScreenRect { left: 1260, top: 140, right: 1860, bottom: 1000 })];

        assert!(!view.reconcile_real_windows(&page0));
        assert_eq!(view.pending_real_promotions.len(), 3);
        for &(id, slot) in &page0 {
            assert!(!macdesk_win32::windows::stage_window_is_mounted_in_slot(id, slot),
                "prepared page is below the cockpit until commit");
        }
        view.flush_deferred_releases();
        for &(id, slot) in &page0 {
            assert!(macdesk_win32::windows::stage_window_is_mounted_in_slot(id, slot));
        }

        // Whole-page switch: outgoing page restores under the old frame, incoming page is
        // prepared below and only promoted after the new frame commits.
        assert!(!view.reconcile_real_windows(&page1));
        assert_eq!(view.pending_real_promotions.len(), 3);
        assert!(view.mount_verified_at.is_none());
        for (id, original) in fixtures.iter().take(3) {
            assert_eq!(get_window_screen_rect(*id), Some(original.normal_rect));
            assert!(!macdesk_win32::windows::stage_window_is_mounted_in_slot(*id, page0.iter().find(|x| x.0 == *id).unwrap().1));
        }
        for &(id, slot) in &page1 {
            assert!(view.mounted_rects.contains_key(&id));
            assert!(!macdesk_win32::windows::stage_window_is_mounted_in_slot(id, slot),
                "incoming Strip page must stay hidden until after commit");
        }
        view.flush_deferred_releases();
        assert!(view.pending_real_promotions.is_empty());
        for &(id, slot) in &page1 {
            assert!(macdesk_win32::windows::stage_window_is_mounted_in_slot(id, slot));
        }

        view.restore_all_real_windows();
        for (id, original) in &fixtures {
            assert_eq!(get_window_screen_rect(*id), Some(original.normal_rect));
        }
        for (id, _) in &fixtures {
            unsafe { let _ = DestroyWindow(windows::Win32::Foundation::HWND(*id as _)); }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn minimized_focus_aspect_reads_restore_placement_not_parked_rect() {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, ShowWindow, SW_MINIMIZE, SW_SHOWNOACTIVATE,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
        };

        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                -2000,
                -2000,
                400,
                800,
                None,
                None,
                None,
                None,
            )
            .expect("create minimized aspect fixture")
        };
        let id = hwnd.0 as isize;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        let win = WindowInfo {
            hwnd: id,
            minimized: true,
            // Deliberately mirror the live minimized GetWindowRect: the parked placeholder
            // is not the real aspect and must not win over WINDOWPLACEMENT.rcNormalPosition.
            rect: Some(ScreenRect {
                left: -32000,
                top: -32000,
                right: -31763,
                bottom: -31961,
            }),
            ..Default::default()
        };
        let aspect = focus_window_aspect(&win);
        assert!(
            (aspect - 0.5).abs() < 0.05,
            "expected the 400x800 restore aspect, got {aspect}"
        );
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn live_transition_never_falls_back_to_a_cold_minimized_frame() {
        let mut win = WindowInfo {
            hwnd: 7,
            pid: 9,
            minimized: true,
            ..Default::default()
        };
        // Lease exists but the asynchronous restore has not completed yet.
        assert_eq!(
            stage_card_content_mode_with_live(&win, false, true, true, true),
            StageCardContentMode::LivePending
        );
        // Actual source is restored even though the scanner snapshot still says minimized.
        assert_eq!(
            stage_card_content_mode_with_live(&win, false, true, true, false),
            StageCardContentMode::DwmLive
        );
        // Lease launch is still queued for a later wave (limit 2 per render).
        assert_eq!(
            stage_card_content_mode_with_live(&win, false, false, true, false),
            StageCardContentMode::LivePending
        );
        // No lease, no pending expectation -> the existing PR28 cold frame path is allowed.
        assert_eq!(
            stage_card_content_mode_with_live(&win, false, false, false, false),
            StageCardContentMode::MinimizedFrame
        );
        win.minimized = false;
        assert_eq!(
            stage_card_content_mode_with_live(&win, false, false, false, false),
            StageCardContentMode::DwmLive
        );
        assert_eq!(
            stage_card_content_mode_with_live(&win, true, true, true, true),
            StageCardContentMode::NativeOpen
        );
    }

    #[test]
    fn dwm_settle_refresh_is_bounded_and_wakes_the_stage() -> anyhow::Result<()> {
        let mut view = StageWallView::new(1280, 720)?;
        view.open = true;
        view.dirty = false;
        view.schedule_dwm_refresh();
        assert_eq!(view.dwm_refresh_passes_left, DWM_SETTLE_REFRESH_PASSES);
        for expected_left in (0..DWM_SETTLE_REFRESH_PASSES).rev() {
            view.dirty = false;
            view.dwm_refresh_at = Some(Instant::now() - Duration::from_millis(1));
            view.tick();
            assert!(view.dirty, "each settle pass must request one render");
            assert_eq!(view.dwm_refresh_passes_left, expected_left);
        }
        assert!(view.dwm_refresh_at.is_none(), "settle schedule must end");
        view.tick();
        assert!(
            view.next_deadline_ms().is_none(),
            "after settle passes the stage must return to idle with no polling deadline"
        );
        Ok(())
    }

    #[test]
    fn outgoing_hero_is_physically_restored_in_reconcile_before_flush() -> anyhow::Result<()> {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER,
            SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
        };

        let mut view = StageWallView::new(1280, 720)?;
        view.open = true;
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                80,
                80,
                480,
                320,
                None,
                None,
                None,
                None,
            )?
        };
        let id = hwnd.0 as isize;
        unsafe { let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE); }
        let original = snapshot_real_window(id).expect("snapshot fixture");
        let slot = ScreenRect { left: 140, top: 160, right: 640, bottom: 500 };
        unsafe { SetWindowPos(hwnd, None, 140, 160, 500, 340, SWP_NOZORDER | SWP_NOACTIVATE)?; }
        view.original_snapshots.insert(id, original);
        view.mounted_rects.insert(id, slot);
        view.mounted_order.push(id);

        assert!(!view.reconcile_real_windows(&[]));
        let restored = get_window_screen_rect(id).expect("fixture still alive");
        assert_eq!(restored, original.normal_rect, "outgoing hero must be physically restored inside reconcile before sync_slots_ex/commit");
        assert!(view.pending_real_releases.is_empty(), "no deferred release may remain after reconcile");
        assert!(view.original_snapshots.is_empty());
        assert!(view.mounted_rects.is_empty());
        unsafe { let _ = DestroyWindow(hwnd); }
        Ok(())
    }

    fn test_focus_select_card(wall: &mut StageWallView, h: isize) {
        // Exact Focus branch of `CockpitHit::CardSelectViewport` in handle_events.
        wall.selected_hwnd = h;
        wall.search_focused = false;
        wall.uipi_fallback_hwnds.remove(&h);
        wall.strip_suppressed_hwnds.remove(&h);
        wall.focused_hero_hwnd = h;
        wall.pending_activate_hwnd = Some(h);
        wall.needs_z_sync = true;
        wall.schedule_dwm_refresh();
        wall.dirty = true;
    }

    /// Manual real-desktop harness (non-elevated, runs alongside an already running user instance).
    /// Drives a real `StageWallView` on the primary monitor with real windows and switches Focus hero
    /// using the exact same state mutations as `CockpitHit::CardSelectViewport` in Focus mode.
    /// Run with `--ignored --nocapture --test-threads=1` and `HARNESS_*` env vars; pair with an
    /// external ddagrab / DWM probe recorder.
    #[test]
    #[ignore = "manual real desktop harness; run explicitly with HARNESS_* env vars"]
    fn real_desktop_focus_explorer_switch_harness() -> anyhow::Result<()> {
        use std::io::Write;
        use std::time::{SystemTime, UNIX_EPOCH};
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::core::BOOL;
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        use windows::Win32::UI::WindowsAndMessaging::*;

        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        fn unix_ms() -> u64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        }
        let explorer_id: isize = std::env::var("HARNESS_EXPLORER_HWND")
            .expect("HARNESS_EXPLORER_HWND")
            .parse()?;
        let peer_id: isize = std::env::var("HARNESS_PEER_HWND")
            .expect("HARNESS_PEER_HWND")
            .parse()?;
        let out_dir = std::env::var("HARNESS_OUT_DIR").expect("HARNESS_OUT_DIR");
        std::fs::create_dir_all(&out_dir)?;
        let cycles: usize = std::env::var("HARNESS_CYCLES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(15);
        let interval_ms: u64 = std::env::var("HARNESS_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(850);

        let mut log_file = std::fs::File::create(format!("{out_dir}\\harness-events.log"))?;
        let log_line = |f: &mut std::fs::File, s: &str| {
            let _ = writeln!(f, "{} {}", unix_ms(), s);
        };

        let gpu = macdesk_gfx::device::GpuDevice::new()?;
        let mut cfg = MacDeskConfig::default();
        cfg.stage_wall.default_mode = "focus".into();
        cfg.stage_wall.experimental_live_previews = true;
        cfg.stage_wall.focus_columns = "single".into();
        cfg.stage_wall.focus_hero_side = "left".into();
        cfg.stage_wall.focus_hero_width_ratio = 0.8395306;
        cfg.stage_wall.focus_hero_height_ratio = 0.5665166;
        cfg.stage_wall.focus_hero_width_locked = true;
        cfg.stage_wall.focus_hero_height_locked = true;

        // Collect real visible non-minimized windows on primary monitor (size >= 300x200) so the
        // Focus right rail has realistic card density/aspect like the user's live layout.
        let mut snap = AppSnapshot::default();
        unsafe {
            #[allow(unsafe_op_in_unsafe_fn)]
            unsafe extern "system" fn enum_cb(h: HWND, l: LPARAM) -> BOOL {
                let list = &mut *(l.0 as *mut Vec<(isize, u32, String, String, ScreenRect)>);
                if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                    return BOOL(1);
                }
                let mut wr = windows::Win32::Foundation::RECT::default();
                if GetWindowRect(h, &mut wr).is_err() {
                    return BOOL(1);
                }
                let w = wr.right - wr.left;
                let hh = wr.bottom - wr.top;
                if w < 300 || hh < 200 {
                    return BOOL(1);
                }
                // Primary monitor only (rect center within 0..3840, 0..2160).
                let cx = (wr.left + wr.right) / 2;
                let cy = (wr.top + wr.bottom) / 2;
                if !(0..3840).contains(&cx) || !(0..2160).contains(&cy) {
                    return BOOL(1);
                }
                let mut cls = [0u16; 64];
                let cn = GetClassNameW(h, &mut cls);
                let class_name = String::from_utf16_lossy(&cls[..cn as usize]);
                if matches!(
                    class_name.as_str(),
                    "Progman" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "TextInputHost"
                ) || class_name.starts_with("CEF-OSC")
                {
                    return BOOL(1);
                }
                let mut title = [0u16; 256];
                let tn = GetWindowTextW(h, &mut title);
                let title_s = String::from_utf16_lossy(&title[..tn as usize]);
                if title_s.is_empty() || class_name == "MacDeskRS_ComposedSurface" {
                    return BOOL(1);
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                list.push((
                    h.0 as isize,
                    pid,
                    title_s,
                    class_name,
                    ScreenRect {
                        left: wr.left,
                        top: wr.top,
                        right: wr.right,
                        bottom: wr.bottom,
                    },
                ));
                BOOL(1)
            }
            let mut raw: Vec<(isize, u32, String, String, ScreenRect)> = Vec::new();
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut raw as *mut _ as isize));
            for (h, pid, title, cls, rect) in raw {
                let exe_path = if cls == "CabinetWClass" {
                    "C:\\Windows\\explorer.exe".to_string()
                } else if cls.starts_with("Chrome_WidgetWin") {
                    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe".to_string()
                } else {
                    format!("C:\\Windows\\System32\\{}.exe", cls)
                };
                snap.windows.push(WindowInfo {
                    hwnd: h,
                    pid,
                    minimized: false,
                    title,
                    app_name: exe_path
                        .rsplit('\\')
                        .next()
                        .unwrap_or("app")
                        .to_string(),
                    exe_path,
                    rect: Some(rect),
                    ..Default::default()
                });
            }
        }
        log_line(
            &mut log_file,
            &format!(
                "SNAP windows={} has_explorer={} has_peer={}",
                snap.windows.len(),
                snap.windows.iter().any(|w| w.hwnd == explorer_id),
                snap.windows.iter().any(|w| w.hwnd == peer_id)
            ),
        );
        if !snap.windows.iter().any(|w| w.hwnd == explorer_id) {
            return Err(anyhow::anyhow!("explorer hwnd not in snap.windows"));
        }
        if !snap.windows.iter().any(|w| w.hwnd == peer_id) {
            return Err(anyhow::anyhow!("peer hwnd not in snap.windows"));
        }

        let mut wall = StageWallView::new(3840, 2160)?;
        wall.open_with_config(&cfg);
        wall.layout_mode = CockpitLayoutMode::Focus;
        test_focus_select_card(&mut wall, explorer_id);

        let mut actions: Vec<AppAction> = Vec::new();
        let state_path = format!("{out_dir}\\harness-state.txt");
        let render_map_path = format!("{out_dir}\\render-map.csv");
        let mut render_map = std::io::BufWriter::new(
            std::fs::File::create(&render_map_path)?,
        );
        let _ = writeln!(render_map, "epoch_ms,exp_mode,dl,dt,dr,db");
        let step_loop = |wall: &mut StageWallView,
                         snap: &mut AppSnapshot,
                         actions: &mut Vec<AppAction>,
                         log_file: &mut std::fs::File,
                         render_map: &mut std::io::BufWriter<std::fs::File>,
                         dur_ms: u64,
                         last_snap_at: &mut Instant| {
            let start = Instant::now();
            let mut last_state_write = Instant::now() - Duration::from_millis(50);
            while start.elapsed() < Duration::from_millis(dur_ms) {
                pump_preview(3);
                if last_snap_at.elapsed() >= Duration::from_millis(200) {
                    for win in &mut snap.windows {
                        win.minimized = macdesk_win32::windows::is_window_minimized(win.hwnd);
                        if let Some(r) = get_window_screen_rect(win.hwnd) {
                            win.rect = Some(r);
                        }
                    }
                    *last_snap_at = Instant::now();
                }
                wall.tick();
                wall.handle_events(snap, actions);
                actions.clear();
                if wall.dirty {
                    wall.render(&gpu, &cfg, snap, &Theme::LIGHT, actions);
                    actions.clear();
                    gpu.commit_composition();
                    wall.flush_deferred_releases();
                    let mut dl = wall.monitor_rect().left;
                    let mut dt = wall.monitor_rect().top;
                    let mut dr = dl;
                    let mut db = dt;
                    let mut emode = "None";
                    let dpi = wall.win.dpi_scale;
                    for &(vp, h) in &wall.card_viewports {
                        if h == explorer_id {
                            dl = wall.monitor_rect().left + (vp.x * dpi).round() as i32;
                            dt = wall.monitor_rect().top + (vp.y * dpi).round() as i32;
                            dr = wall.monitor_rect().left + (vp.right() * dpi).round() as i32;
                            db = wall.monitor_rect().top + (vp.bottom() * dpi).round() as i32;
                            emode = "DwmLive";
                        }
                    }
                    if let Some(r) = wall.mounted_rects.get(&explorer_id) {
                        dl = r.left;
                        dt = r.top;
                        dr = r.right;
                        db = r.bottom;
                        emode = "Real";
                    }
                    let _ = writeln!(
                        render_map,
                        "{},{},{},{},{},{}",
                        unix_ms(),
                        emode,
                        dl,
                        dt,
                        dr,
                        db
                    );
                    let _ = std::io::Write::flush(render_map);
                    for line in wall.take_diagnostics() {
                        log_line(log_file, &format!("DIAG {line}"));
                    }
                }
                if last_state_write.elapsed() >= Duration::from_millis(8) {
                    last_state_write = Instant::now();
                    let mut sl = wall.monitor_rect().left;
                    let mut st = wall.monitor_rect().top;
                    let mut sr = sl;
                    let mut sb = st;
                    let mut mode = "None".to_string();
                    let dpi = wall.win.dpi_scale;
                    for &(vp, h) in &wall.card_viewports {
                        if h == explorer_id {
                            sl = wall.monitor_rect().left + (vp.x * dpi).round() as i32;
                            st = wall.monitor_rect().top + (vp.y * dpi).round() as i32;
                            sr = wall.monitor_rect().left + (vp.right() * dpi).round() as i32;
                            sb = wall.monitor_rect().top + (vp.bottom() * dpi).round() as i32;
                            mode = "DwmLive".into();
                        }
                    }
                    if let Some(r) = wall.mounted_rects.get(&explorer_id) {
                        sl = r.left;
                        st = r.top;
                        sr = r.right;
                        sb = r.bottom;
                        mode = "Real".into();
                    }
                    let state = format!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                        unix_ms(),
                        sl,
                        st,
                        sr,
                        sb,
                        mode,
                        wall.focused_hero_hwnd
                    );
                    let tmp = format!("{state_path}.tmp");
                    if std::fs::write(&tmp, state).is_ok() {
                        let _ = std::fs::rename(&tmp, &state_path);
                    }
                }
            }
        };

        let mut last_snap_at = Instant::now() - Duration::from_millis(300);
        step_loop(
            &mut wall,
            &mut snap,
            &mut actions,
            &mut log_file,
            &mut render_map,
            3200,
            &mut last_snap_at,
        );
        // Three fullscreen magenta calibration flashes (custom class WM_ERASEBKGND paints true magenta).
        #[repr(C)]
        struct RawRect { l: i32, t: i32, r: i32, b: i32 }
        #[link(name = "gdi32")]
        unsafe extern "system" {
            fn CreateSolidBrush(color: u32) -> *mut core::ffi::c_void;
            fn DeleteObject(obj: *mut core::ffi::c_void) -> i32;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn FillRect(hdc: *mut core::ffi::c_void, rc: *const RawRect, brush: *mut core::ffi::c_void) -> i32;
            fn RegisterClassW(wc: *const RawWndClass) -> u16;
        }
        #[repr(C)]
        struct RawWndClass {
            style: u32, wndproc: usize, cb_cls: i32, cb_wnd: i32, inst: isize, icon: isize, cursor: isize, bg: isize, menu: *const u16, name: *const u16,
        }
        unsafe extern "system" fn cal_proc(h: HWND, msg: u32, wp: windows::Win32::Foundation::WPARAM, lp: windows::Win32::Foundation::LPARAM) -> isize {
            if msg == 0x0014 { // WM_ERASEBKGND
                let b = unsafe { CreateSolidBrush(0x00FF00FF) };
                let rc = RawRect { l: -10, t: -10, r: 10000, b: 10000 };
                unsafe { FillRect(wp.0 as *mut core::ffi::c_void, &rc, b); let _ = DeleteObject(b); }
                return 1;
            }
            unsafe { DefWindowProcW(h, msg, wp, lp).0 as isize }
        }
        let cls_name: Vec<u16> = "MacDeskCalMagenta\0".encode_utf16().collect();
        let wnd_proc_ptr = cal_proc as *const () as usize;
        let _ = unsafe { RegisterClassW(&RawWndClass { style: 3, wndproc: wnd_proc_ptr, cb_cls: 0, cb_wnd: 0, inst: 0, icon: 0, cursor: 0, bg: 0, menu: core::ptr::null(), name: cls_name.as_ptr() }) };
        let cal_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                windows::core::PCWSTR(cls_name.as_ptr()),
                windows::core::w!("cal-magenta"),
                WS_POPUP,
                0,
                0,
                3840,
                2160,
                None,
                None,
                None,
                None,
            )?
        };
        let run_flash = |idx: usize, log_file: &mut std::fs::File| {
            unsafe {
                let _ = ShowWindow(cal_hwnd, SW_SHOWNA);
                let _ = SetWindowPos(cal_hwnd, Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST), 0, 0, 3840, 2160, SWP_SHOWWINDOW | SWP_NOACTIVATE);
            }
            pump_preview(30);
            let t_on = unix_ms();
            pump_preview(220);
            let t_off = unix_ms();
            unsafe { let _ = ShowWindow(cal_hwnd, SW_HIDE); }
            pump_preview(60);
            log_line(log_file, &format!("CAL_FLASH {} on={} off={}", idx, t_on, t_off));
        };

        log_line(&mut log_file, "PHASE_WARMUP_DONE");
        run_flash(0, &mut log_file);
        for i in 0..cycles {
            // Irregular but deterministic intervals (avoid periodic aliasing in video alignment).
            let off_a = ((i * 53 + 29) % 360) as u64;
            let off_b = ((i * 37 + 113) % 360) as u64;
            // Switch Explorer -> peer (Explorer returns to sidebar DWM thumbnail).
            test_focus_select_card(&mut wall, peer_id);
            log_line(&mut log_file, &format!("SWITCH {i} explorer_to_peer"));
            step_loop(
                &mut wall,
                &mut snap,
                &mut actions,
                &mut log_file,
                &mut render_map,
                interval_ms + off_a,
                &mut last_snap_at,
            );
            // Switch peer -> Explorer (Explorer becomes hero again).
            test_focus_select_card(&mut wall, explorer_id);
            log_line(&mut log_file, &format!("SWITCH {i} peer_to_explorer"));
            step_loop(
                &mut wall,
                &mut snap,
                &mut actions,
                &mut log_file,
                &mut render_map,
                interval_ms + off_b,
                &mut last_snap_at,
            );
            if i == cycles / 2 {
                run_flash(1, &mut log_file);
            }
        }
        run_flash(2, &mut log_file);
        unsafe {
            let _ = DestroyWindow(cal_hwnd);
        }
        wall.close();
        pump_preview(600);
        log_line(&mut log_file, "HARNESS_DONE");
        Ok(())
    }
}
