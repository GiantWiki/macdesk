mod visual;
#[cfg(test)]
pub(super) use visual::capture as capture_test_frame;
use crate::actions::AppAction;
use super::media_controls::draw_transport;
use macdesk_core::config::{
    should_reserve_menubar_work_area, LyricsOnlineDecision, MacDeskConfig,
};
use macdesk_core::dock_metrics::Spring;
use macdesk_core::island_model::{
    centered_island_lane, get_visible_tabs, is_island_visible, resolve_compact_slot,
    subtitle_compact_width, ISLAND_EDGE_GAP, ISLAND_MAX_WIDTH,
};
use macdesk_core::state::{AppSnapshot, IslandRuntimeState, MediaState};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_gfx::widgets_ui::draw_pill_button;
use std::path::Path;
use std::time::{Duration, Instant};

// Only the island uses this motion profile. Keep the Dock spring unchanged.
fn animate_axis(axis: &mut Spring, target: f32, dt: f32) -> bool {
    if axis.target != target && (target - axis.value) * axis.velocity < 0.0 {
        axis.velocity *= 0.30;
    }
    let changed = axis.target != target;
    axis.set_target(target);
    if !changed && axis.velocity == 0.0 && axis.value == target { return false; }
    let dt = dt.clamp(0.0005, 0.05);
    let steps = (dt * 240.0).ceil() as usize;
    for _ in 0..steps {
        if !axis.step(dt / steps as f32) { break; }
    }
    true
}

struct Hit {
    rect: RectF,
    action: AppAction,
}

#[derive(Clone)]
struct ExternalSubtitle {
    text: String,
    translation: Option<String>,
    source: String,
    expires_at: Instant,
    shown_at: Instant,
    layout: Option<SubtitleLayout>,
    compact_layout: Option<SubtitleLayout>,
}

#[derive(Clone, Copy)]
struct SubtitleLayout {
    main_h: f32,
    translation_h: f32,
    content_h: f32,
    band_h: f32,
    /// True when the wrapped content is taller than the band and must scroll.
    overflows: bool,
}

const SUBTITLE_TEXT_WIDTH: f32 = 380.0; // 436px pill - 32 body inset - 24 band padding
const SUBTITLE_MAIN_SIZE: f32 = 15.0;
const SUBTITLE_TRANSLATION_SIZE: f32 = 13.0;
const SUBTITLE_LINE_GAP: f32 = 3.0;
const SUBTITLE_PAD_Y: f32 = 8.0;
const SUBTITLE_BAND_MIN_H: f32 = 46.0;
const SUBTITLE_BAND_MAX_H: f32 = 360.0;
const ISLAND_MEDIA_BASE_H: f32 = 252.0;
const ISLAND_MEDIA_BAND_BASE_H: f32 = 46.0;
const ISLAND_WINDOW_HEIGHT_SLACK: f32 = 18.0;
const SUBTITLE_SCROLL_SPEED: f32 = 28.0;
const SUBTITLE_SCROLL_TOP_HOLD: f32 = 1.4;
const SUBTITLE_SCROLL_BOTTOM_HOLD: f32 = 1.4;
const SUBTITLE_SCROLL_FRAME_MS: u32 = 33;
const SUBTITLE_COMPACT_MAIN_SIZE: f32 = 14.0;
const SUBTITLE_COMPACT_TRANSLATION_SIZE: f32 = 12.0;
const SUBTITLE_COMPACT_LINE_GAP: f32 = 2.0;
const SUBTITLE_COMPACT_PAD_Y: f32 = 5.0;
const SUBTITLE_COMPACT_MIN_H: f32 = 30.0;
const SUBTITLE_COMPACT_MAX_H: f32 = 260.0;

fn subtitle_layout_with(
    main_h: f32,
    translation_h: Option<f32>,
    gap: f32,
    pad_y: f32,
    min_h: f32,
    max_h: f32,
) -> SubtitleLayout {
    let gap = if translation_h.is_some() { gap } else { 0.0 };
    let translation_h = translation_h.unwrap_or(0.0);
    let content_h = main_h + gap + translation_h;
    let needed_h = content_h + pad_y * 2.0;
    let overflows = needed_h > max_h + 0.01;
    let band_h = needed_h.max(min_h).min(max_h);
    SubtitleLayout {
        main_h,
        translation_h,
        content_h,
        band_h,
        overflows,
    }
}

fn subtitle_layout(main_h: f32, translation_h: Option<f32>) -> SubtitleLayout {
    subtitle_layout_with(
        main_h,
        translation_h,
        SUBTITLE_LINE_GAP,
        SUBTITLE_PAD_Y,
        SUBTITLE_BAND_MIN_H,
        SUBTITLE_BAND_MAX_H,
    )
}

fn compact_subtitle_layout(main_h: f32, translation_h: Option<f32>) -> SubtitleLayout {
    subtitle_layout_with(
        main_h,
        translation_h,
        SUBTITLE_COMPACT_LINE_GAP,
        SUBTITLE_COMPACT_PAD_Y,
        SUBTITLE_COMPACT_MIN_H,
        SUBTITLE_COMPACT_MAX_H,
    )
}

/// Smooth vertical caption scroll for text taller than the expanded subtitle
/// band: hold at top, scroll down, hold at bottom, then scroll back up.
fn subtitle_scroll_offset(elapsed: Duration, max_scroll: f32) -> f32 {
    if max_scroll <= 0.5 {
        return 0.0;
    }
    let travel = max_scroll / SUBTITLE_SCROLL_SPEED;
    let cycle = SUBTITLE_SCROLL_TOP_HOLD
        + travel
        + SUBTITLE_SCROLL_BOTTOM_HOLD
        + travel;
    if cycle <= f32::EPSILON {
        return 0.0;
    }
    let t = elapsed.as_secs_f32().rem_euclid(cycle);
    let offset = if t < SUBTITLE_SCROLL_TOP_HOLD {
        0.0
    } else if t < SUBTITLE_SCROLL_TOP_HOLD + travel {
        (t - SUBTITLE_SCROLL_TOP_HOLD) * SUBTITLE_SCROLL_SPEED
    } else if t < SUBTITLE_SCROLL_TOP_HOLD + travel + SUBTITLE_SCROLL_BOTTOM_HOLD {
        max_scroll
    } else {
        max_scroll - (t - SUBTITLE_SCROLL_TOP_HOLD - travel - SUBTITLE_SCROLL_BOTTOM_HOLD)
            * SUBTITLE_SCROLL_SPEED
    };
    offset.clamp(0.0, max_scroll)
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum LyricsLookup {
    #[default]
    Idle,
    Searching,
    NoMatch,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum BannerKind { Track, Wechat, Message, Output, Headphones, Control, Battery }

#[derive(Clone)]
struct IslandOsdBanner {
    kind: BannerKind,
    charge: Option<u8>,
    pub label: String,
    pub pct: u8,
    pub muted: bool,
    pub is_warning: bool,
    pub expires_at: Instant,
}

/// True 180Hz Spring-Morphing Dynamic Island (Split / Below / Notch) with:
/// Media Player, Pomodoro Focus Timer, Notifications + Mic/Cam Privacy, File Shelf (drag-in & OLE drag-out),
/// 3x3 Quick Actions Grid, and transient Volume/Brightness OSD takeover!
pub struct DynamicIslandView {
    pub win: ComposedWindow,
    screen_w: i32,
    w_spring: Spring,
    h_spring: Spring,
    pub expanded: bool,
    pub active_tab: String,
    osd_banner: Option<IslandOsdBanner>,
    waiting: Vec<IslandOsdBanner>,
    motion: visual::Motion,
    lyric_layout: visual::LyricLayout,
    latest_notification: Option<(i64, i64)>,
    pending_wechat: Option<(u32, Instant)>,
    last_wechat_signal: Option<Instant>,
    wechat_attention: Option<(u32, Instant)>,
    wechat_toast: Option<i64>,
    cover: Option<Vec<u8>>,
    previous_cover: Option<Vec<u8>>,
    fade_at: Option<Instant>,
    locked: bool,
    hover_since: Option<Instant>,
    leave_since: Option<Instant>,
    hover_open: bool,
    hover_blocked: bool,
    seek_foreground: isize,
    file_drag: bool,
    seek_rect: Option<RectF>,
    seeking: Option<f64>,
    highlighted: Option<usize>,
    pub timer_running: bool,
    pub timer_remaining_sec: u32,
    pub timer_total_sec: u32,
    pub shelf_files: Vec<String>,
    last_timer_tick: Instant,
    media_sample_at: Instant,
    lyrics: Option<macdesk_core::lyrics::Lyrics>,
    lyrics_lookup: LyricsLookup,
    lyric_refresh_at: Option<Instant>,
    external_subtitle: Option<ExternalSubtitle>,
    compact_media_slot: bool,
    compact_subtitle_slot: bool,
    current_lyric: Option<String>,
    pill_rect: RectF,
    hits: Vec<Hit>,
    tab_hits: Vec<(RectF, String)>,
    hover_pos: Option<(f32, f32)>,
    last_hover_sig: Option<(u8, usize)>,
    cached_compact_w: f32,
    slot_dirty: bool,
    pub dirty: bool,
}

impl DynamicIslandView {
    const WIN_W: i32 = 460;
    const WIN_H_COMPACT: i32 = 42;
    const WIN_H_EXPANDED: i32 = 270;

    pub fn new(screen_w: i32) -> anyhow::Result<Self> {
        let mut win = ComposedWindow::new(
            "MacDesk Dynamic Island",
            WindowSpec {
                x: 0,
                y: 2,
                width: Self::WIN_W,
                height: Self::WIN_H_COMPACT,
                topmost: true,
                no_activate: true,
                accept_drops: true,
                desktop_layer: false,
            },
        )?;
        let dpi = win.dpi_scale.max(0.5);
        let phys_w = (Self::WIN_W as f32 * dpi).round() as i32;
        win.set_bounds(
            ((screen_w - phys_w) / 2).max(0),
            (2.0 * dpi).round() as i32,
            Self::WIN_W,
            Self::WIN_H_COMPACT,
        );
        // Start click-through outside the compact pill so top of apps is NEVER blocked!
        win.set_click_through(true);
        Ok(Self {
            win,
            screen_w,
            w_spring: Spring::new(148.0, 290.0, 26.0),
            h_spring: Spring::new(28.0, 290.0, 26.0),
            expanded: false,
            active_tab: "media".into(),
            osd_banner: None,
            waiting: Vec::new(),
            motion: visual::Motion::default(),
            lyric_layout: visual::LyricLayout::default(),
            latest_notification: None,
            pending_wechat: None,
            last_wechat_signal: None,
            wechat_attention: None,
            wechat_toast: None,
            cover: None,
            previous_cover: None,
            fade_at: None,
            locked: false,
            hover_since: None,
            leave_since: None,
            hover_open: false,
            hover_blocked: false,
            seek_foreground: 0,
            file_drag: false,
            seek_rect: None,
            seeking: None,
            highlighted: None,
            timer_running: false,
            timer_remaining_sec: 25 * 60,
            timer_total_sec: 25 * 60,
            shelf_files: Vec::new(),
            last_timer_tick: Instant::now(),
            media_sample_at: Instant::now(),
            lyrics: None,
            lyrics_lookup: LyricsLookup::Idle,
            lyric_refresh_at: None,
            external_subtitle: None,
            compact_media_slot: false,
            compact_subtitle_slot: false,
            current_lyric: None,
            pill_rect: RectF::new(156.0, 2.0, 148.0, 28.0),
            hits: Vec::new(),
            tab_hits: Vec::new(),
            hover_pos: None,
            last_hover_sig: None,
            cached_compact_w: 148.0,
            slot_dirty: true,
            dirty: true,
        })
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32) {
        self.win.refresh_dpi_scale();
        self.screen_w = screen_w;
        let dpi = self.win.dpi_scale.max(0.5);
        let phys_w = (Self::WIN_W as f32 * dpi).round() as i32;
        let target_h = if self.expanded || self.h_spring.value > 38.0 {
            Self::WIN_H_EXPANDED
        } else {
            Self::WIN_H_COMPACT
        };
        self.win.set_bounds(
            ((screen_w - phys_w) / 2).max(0),
            (2.0 * dpi).round() as i32,
            Self::WIN_W,
            target_h,
        );
        self.dirty = true;
    }

    pub fn mark_state_dirty(&mut self) {
        self.slot_dirty = true;
        self.dirty = true;
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        let mut best = self.motion.due.map(|t| t.saturating_duration_since(Instant::now())
            .as_millis().clamp(1, 40) as u32);
        if self.seeking.is_some() { best = Some(best.unwrap_or(16).min(16)); }
        for (since, delay) in [(self.hover_since, 380u32), (self.leave_since, 420)] {
            if let Some(t) = since {
                let ms = delay.saturating_sub(t.elapsed().as_millis() as u32).max(1);
                best = Some(best.map_or(ms, |b| b.min(ms)));
            }
        }
        if let Some(ref osd) = self.osd_banner {
            let rem = osd.expires_at.saturating_duration_since(Instant::now());
            let ms = rem.as_millis().min(5000) as u32;
            best = Some(best.map_or(ms, |b| b.min(ms)));
        }
        if self.timer_running {
            let rem = std::time::Duration::from_secs(1)
                .saturating_sub(self.last_timer_tick.elapsed());
            let ms = rem.as_millis().clamp(20, 1000) as u32;
            best = Some(best.map_or(ms, |b| b.min(ms)));
        }
        if let Some((_, since)) = self.wechat_attention {
            let ms = 90_000u128.saturating_sub(since.elapsed().as_millis()).max(1) as u32;
            best = Some(best.map_or(ms, |previous| previous.min(ms)));
        }
        if let Some((_, due)) = self.pending_wechat {
            let ms = due.saturating_duration_since(Instant::now()).as_millis().max(1) as u32;
            best = Some(best.map_or(ms, |previous| previous.min(ms)));
        }
        if let Some(due) = self.lyric_refresh_at {
            let ms = due.saturating_duration_since(Instant::now()).as_millis().max(1) as u32;
            best = Some(best.map_or(ms, |previous| previous.min(ms)));
        }
        if let Some(subtitle) = &self.external_subtitle {
            let ms = subtitle
                .expires_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, u32::MAX as u128) as u32;
            best = Some(best.map_or(ms, |previous| previous.min(ms)));
        }
        if self.external_subtitle_should_scroll(Instant::now()) {
            best = Some(
                best.map_or(SUBTITLE_SCROLL_FRAME_MS, |previous| {
                    previous.min(SUBTITLE_SCROLL_FRAME_MS)
                }),
            );
        }
        best
    }

    pub fn media_updated(&mut self, track_changed: bool, summary_changed: bool) {
        self.media_sample_at = Instant::now();
        self.lyric_refresh_at = None;
        if track_changed {
            self.motion.accent = None;
            self.motion.angle = 0.0;
            self.motion.previous.clear();
            self.lyric_layout = visual::LyricLayout::default();
            self.motion.lyric_start = None;
            self.cancel_seek();
            self.seek_rect = None;
            self.previous_cover = self.cover.take();
            self.fade_at = self.previous_cover.as_ref().map(|_| Instant::now());
            self.highlighted = None;
            self.lyrics = None;
            self.lyrics_lookup = LyricsLookup::Idle;
            self.current_lyric = None;
        }
        if summary_changed {
            self.mark_state_dirty();
        } else if self.expanded && self.active_tab == "media" {
            self.dirty = true;
        }
    }

    pub fn set_lyrics(&mut self, lyrics: macdesk_core::lyrics::Lyrics) {
        self.lyrics = Some(lyrics);
        self.lyric_refresh_at = None;
        self.dirty = true;
    }

    pub fn has_loaded_lyrics(&self) -> bool {
        self.lyrics.is_some()
    }

    /// Show a subtitle pushed by another local program through the subtitle API.
    /// It never touches SMTC playback state and automatically expires after `ttl_ms`.
    pub fn show_external_subtitle(
        &mut self,
        text: String,
        translation: Option<String>,
        source: String,
        ttl_ms: u64,
    ) {
        if self.locked || text.trim().is_empty() {
            return;
        }
        let ttl = ttl_ms.clamp(1, 600_000);
        let now = Instant::now();
        self.external_subtitle = Some(ExternalSubtitle {
            text,
            translation: translation.filter(|value| !value.is_empty()),
            source,
            expires_at: now + Duration::from_millis(ttl),
            shown_at: now,
            layout: None,
            compact_layout: None,
        });
        if !self.expanded {
            // Make a click on the compact subtitle pill open the subtitle panel.
            self.active_tab = "media".into();
        }
        self.mark_state_dirty();
    }

    /// Measure the active external subtitle with the real DirectWrite font for
    /// both the expanded media panel and the collapsed compact pill. Long text
    /// wraps inside the collapsed pill; this never changes `expanded` itself.
    pub fn measure_external_subtitle(&mut self, gpu: &GpuDevice) {
        {
            let Some(subtitle) = self.external_subtitle.as_mut() else {
                return;
            };
            let (_, main_h) = gpu.measure_text_extent(
                &subtitle.text,
                SUBTITLE_TEXT_WIDTH,
                SUBTITLE_MAIN_SIZE,
                TextWeight::SemiBold,
                true,
            );
            let translation_h = subtitle
                .translation
                .as_deref()
                .filter(|text| !text.is_empty())
                .map(|text| {
                    gpu.measure_text_extent(
                        text,
                        SUBTITLE_TEXT_WIDTH,
                        SUBTITLE_TRANSLATION_SIZE,
                        TextWeight::Normal,
                        true,
                    )
                    .1
                });
            subtitle.layout = Some(subtitle_layout(main_h, translation_h));
            let compact_text_width = (subtitle_compact_width(&subtitle.text) - 40.0).max(1.0);
            let (_, compact_main_h) = gpu.measure_text_extent(
                &subtitle.text,
                compact_text_width,
                SUBTITLE_COMPACT_MAIN_SIZE,
                TextWeight::SemiBold,
                true,
            );
            let compact_translation_h = subtitle
                .translation
                .as_deref()
                .filter(|text| !text.is_empty())
                .map(|text| {
                    gpu.measure_text_extent(
                        text,
                        compact_text_width,
                        SUBTITLE_COMPACT_TRANSLATION_SIZE,
                        TextWeight::Normal,
                        true,
                    )
                    .1
                });
            subtitle.compact_layout = Some(compact_subtitle_layout(
                compact_main_h,
                compact_translation_h,
            ));
        }
        self.mark_state_dirty();
    }

    fn take_external_subtitle(&mut self) -> bool {
        let had = self.external_subtitle.take().is_some();
        if had {
            self.mark_state_dirty();
        }
        had
    }

    pub fn clear_external_subtitle(&mut self) {
        let _ = self.take_external_subtitle();
    }

    pub fn external_subtitle_active(&self) -> bool {
        self.external_subtitle
            .as_ref()
            .is_some_and(|subtitle| Instant::now() < subtitle.expires_at)
    }

    fn external_subtitle_should_scroll(&self, now: Instant) -> bool {
        let Some(subtitle) = self
            .external_subtitle
            .as_ref()
            .filter(|subtitle| now < subtitle.expires_at)
        else {
            return false;
        };
        if self.expanded && self.active_tab == "media" {
            subtitle.layout.is_some_and(|layout| layout.overflows)
        } else if !self.expanded && self.osd_banner.is_none() && self.compact_subtitle_slot {
            subtitle
                .compact_layout
                .is_some_and(|layout| layout.overflows)
        } else {
            false
        }
    }

    /// Height of the collapsed subtitle capsule. It grows with wrapped lines up
    /// to SUBTITLE_COMPACT_MAX_H; beyond that the compact text scrolls internally.
    fn compact_subtitle_pill_height(&self, now: Instant) -> f32 {
        if !self.expanded && self.osd_banner.is_none() && self.compact_subtitle_slot {
            self.external_subtitle
                .as_ref()
                .filter(|subtitle| now < subtitle.expires_at)
                .and_then(|subtitle| subtitle.compact_layout)
                .map_or(30.0, |layout| layout.band_h)
        } else {
            30.0
        }
    }

    /// Height of the expanded media panel. Normal blues = 252 DIP; external
    /// subtitles that wrap beyond the 46 DIP lyric strip grow the panel by the
    /// same amount, so progress and transport controls shift down instead of
    /// being overpainted.
    fn expanded_media_panel_height(&self, now: Instant) -> f32 {
        let band_h = self
            .external_subtitle
            .as_ref()
            .filter(|subtitle| now < subtitle.expires_at)
            .and_then(|subtitle| subtitle.layout)
            .map(|layout| layout.band_h)
            .unwrap_or(ISLAND_MEDIA_BAND_BASE_H);
        ISLAND_MEDIA_BASE_H + (band_h - ISLAND_MEDIA_BAND_BASE_H).max(0.0)
    }

    pub fn begin_lyrics_lookup(&mut self) -> bool {
        if self.lyrics.is_some() || self.lyrics_lookup != LyricsLookup::Idle {
            return false;
        }
        self.lyrics_lookup = LyricsLookup::Searching;
        self.dirty = true;
        true
    }

    pub fn complete_lyrics_lookup(&mut self, lyrics: Option<macdesk_core::lyrics::Lyrics>) {
        if self.lyrics_lookup != LyricsLookup::Searching {
            return;
        }
        self.lyrics_lookup = LyricsLookup::NoMatch;
        if self.lyrics.is_none() {
            self.lyrics = lyrics;
            self.lyric_refresh_at = None;
            self.dirty |= self.shows_media();
        }
    }

    pub fn shows_media(&self) -> bool {
        if self.expanded {
            self.active_tab == "media"
        } else {
            self.compact_media_slot && self.osd_banner.is_none()
        }
    }

    pub fn current_lyric(&self) -> Option<&str> {
        self.current_lyric.as_deref()
    }

    fn media_position(&self, media: &MediaState) -> f64 {
        media.pos_sec + if media.playing {
            self.media_sample_at.elapsed().as_secs_f64()
        } else {
            0.0
        }
    }

    fn tick_lyrics(&mut self, cfg: &MacDeskConfig, snap: &AppSnapshot, widget_shows_lyrics: bool) {
        let island_shows_lyrics = self.shows_media() && self.visible_for_media(cfg, snap);
        if self.locked || (!island_shows_lyrics && !widget_shows_lyrics) || snap.shell_suspended() {
            self.lyric_refresh_at = None;
            return;
        }
        let show_transport = island_shows_lyrics && self.expanded && snap.media.dur_sec > 1.0;
        let now = Instant::now();
        if self.lyric_refresh_at.is_some_and(|due| {
            now < due && (!show_transport || due - now <= Duration::from_millis(250))
        }) {
            return;
        }
        if self.lyrics.is_none() && !show_transport {
            self.lyric_refresh_at = None;
            return;
        }
        let pos = self.media_position(&snap.media);
        let line = self.lyrics.as_ref().and_then(|lyrics| lyrics.line_at(pos))
            .filter(|line| !line.is_empty());
        if self.current_lyric.as_deref() != line {
            self.motion.previous = self.current_lyric.take().unwrap_or_default();
            self.motion.lyric_start = (island_shows_lyrics && snap.media.playing && line.is_some())
                .then(Instant::now);
            self.current_lyric = line.map(str::to_owned);
            self.dirty |= island_shows_lyrics;
        }
        if island_shows_lyrics {
            let next = self.lyrics.as_ref().and_then(|l| l.highlighted_units(pos));
            if next != self.highlighted {
                self.highlighted = next;
                self.dirty = true;
            }
        }
        if show_transport && snap.media.playing {
            self.dirty = true;
        }
        self.lyric_refresh_at = if !snap.media.playing {
            None
        } else {
            let next_line = self.lyrics.as_ref().and_then(|lyrics| if island_shows_lyrics { lyrics.next_cue_time(pos) } else { lyrics.next_line_time(pos) })
                .map(|next| now + Duration::from_secs_f64((next - pos).max(0.001)));
            if show_transport {
                let refresh = now + Duration::from_millis(250);
                Some(next_line.map_or(refresh, |due| due.min(refresh)))
            } else {
                next_line
            }
        };
    }

    pub fn cancel_lyrics_lookup(&mut self) {
        if self.lyrics_lookup != LyricsLookup::Idle {
            self.lyrics_lookup = LyricsLookup::Idle;
            self.dirty |= self.expanded && self.active_tab == "media";
        }
    }

    /// Bring the media panel forward for an explicit online-lyrics consent prompt.
    /// The caller offers this once per undecided source app / track generation so the
    /// user can still switch tabs or collapse the island afterwards.
    pub fn request_lyrics_consent(&mut self) {
        if self.locked {
            return;
        }
        let changed = !self.expanded || self.active_tab != "media";
        self.expanded = true;
        self.active_tab = "media".into();
        self.hover_open = false;
        if changed {
            self.mark_state_dirty();
        }
    }

    pub fn visible_for_media(&self, cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
        !self.locked && is_island_visible(&cfg.island) && !snap.shell_suspended()
            && !(cfg.menubar.enabled && cfg.island.placement != "below"
                && should_reserve_menubar_work_area(&cfg.menubar) && snap.foreground_overlaps_menubar)
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
        self.pending_wechat = None;
        if locked {
            self.clear_wechat_banner();
            self.cancel_seek();
            self.expanded = false;
            self.waiting.clear();
            self.osd_banner = None;
            self.hover_pos = None;
            self.motion.reset_output();
        }
        self.mark_state_dirty();
    }

    fn interrupted_seek(&self) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        self.seeking.is_some() && (self.seek_foreground != macdesk_win32::windows::foreground_window_hwnd()
            || unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) } < 0)
    }

    fn cancel_seek(&mut self) {
        if self.seeking.take().is_some() {
            self.win.release_capture();
            self.dirty = true;
        }
    }

    fn seek_position(bar: RectF, x: f32, duration: f64) -> f64 {
        ((x - bar.x) / bar.w.max(1.0)).clamp(0.0, 1.0) as f64 * duration
    }

    pub fn needs_cover(&self) -> bool {
        self.shows_media()
            || self.osd_banner.as_ref().is_some_and(|b| b.kind == BannerKind::Track)
    }

    pub fn set_cover(&mut self, pixels: Option<Vec<u8>>) {
        self.motion.accent = pixels.as_deref().and_then(visual::tint);
        if self.previous_cover.is_some() { self.fade_at = Some(Instant::now()); }
        self.cover = pixels;
        self.dirty |= self.needs_cover();
    }

    pub fn clear_track_banner(&mut self) {
        self.waiting.retain(|b| b.kind != BannerKind::Track);
        if self.osd_banner.as_ref().is_some_and(|b| b.kind == BannerKind::Track) {
            self.osd_banner = None;
            self.mark_state_dirty();
        }
    }

    // Keep only the newest event per kind. Deadlines also apply while queued.
    fn schedule(&mut self, banner: IslandOsdBanner) {
        self.waiting.retain(|b| b.kind != banner.kind && b.expires_at > Instant::now());
        if self.osd_banner.as_ref().is_some_and(|current|
            current.kind > banner.kind && current.expires_at > Instant::now()) {
            self.waiting.push(banner);
            return;
        }
        let kind = banner.kind;
        if self.osd_banner.as_ref().is_none_or(|old| old.kind != kind || old.label != banner.label) {
            self.motion.arrival = Some(Instant::now());
        }
        if let Some(old) = self.osd_banner.replace(banner) {
            if old.kind < kind && old.expires_at > Instant::now() {
                self.waiting.push(old);
            }
        }
        self.mark_state_dirty();
    }

    fn notice(&mut self, kind: BannerKind, label: String, charge: Option<u8>) {
        if self.expanded { return; }
        self.schedule(IslandOsdBanner {
            kind, label, charge, pct: 0, muted: false, is_warning: false,
            expires_at: Instant::now() + Duration::from_millis(2800),
        });
    }

    fn allows_alerts(&self, cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
        self.visible_for_media(cfg, snap) && cfg.notifications.enabled && cfg.notifications.island_alert
            && !cfg.notifications.dnd && cfg.island.notif_badge
            && cfg.island.modules.notif.enabled && cfg.island.modules.notif.display == "compact"
    }

    pub fn wechat_flash(&mut self, pid: u32, cfg: &MacDeskConfig, snap: &AppSnapshot) {
        if !self.allows_alerts(cfg, snap) || self.expanded { return; }
        let now = Instant::now();
        // Windows repeats a flash while the taskbar button is blinking.
        let previous = self.last_wechat_signal.replace(now);
        if previous.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(4)) {
            // Let the normal debounced notification scan win first.
            self.pending_wechat = Some((pid, now + Duration::from_millis(650)));
        }
    }

    pub fn wechat_attention(&self) -> Option<u32> {
        self.wechat_attention.map(|(pid, _)| pid)
    }

    fn show_wechat(&mut self, pid: u32, toast: Option<i64>, snap: &AppSnapshot) {
        self.pending_wechat = None;
        self.wechat_toast = toast;
        self.wechat_attention = Some((pid, Instant::now()));
        // Only count real notification records. Shell flashes can repeat indefinitely.
        let count = if toast.is_some() {
            snap.notifications.iter().filter(|n| n.app_name == "微信").count()
        } else { 0 };
        let label = match count {
            0 => "微信有提醒".to_owned(),
            1 => "微信 · 新通知".to_owned(),
            n => format!("微信 · {n} 条通知"),
        };
        if !self.expanded {
            self.schedule(IslandOsdBanner {
                kind: BannerKind::Wechat, label, charge: None, pct: 0, muted: false,
                is_warning: false, expires_at: Instant::now() + Duration::from_millis(4500),
            });
        }
    }

    fn clear_wechat_banner(&mut self) {
        self.pending_wechat = None;
        self.wechat_attention = None;
        self.wechat_toast = None;
        self.waiting.retain(|b| b.kind != BannerKind::Wechat);
        if self.osd_banner.as_ref().is_some_and(|b| b.kind == BannerKind::Wechat) {
            self.osd_banner = None;
            self.mark_state_dirty();
        }
    }

    pub fn show_track(&mut self, title: &str) {
        self.notice(BannerKind::Track, title.to_owned(), None);
    }

    pub fn show_output(&mut self, name: &str) {
        self.motion.reset_output();
        self.notice(BannerKind::Output, format!("音频输出 · {name}"), None);
    }

    pub fn show_headphones(&mut self, name: &str, charge: Option<u8>) {
        self.notice(BannerKind::Headphones, format!("已连接 · {name}"), charge.filter(|v| *v <= 100));
    }

    pub fn trigger_osd(&mut self, label: &str, pct: u8, muted: bool) {
        self.schedule(IslandOsdBanner {
            kind: BannerKind::Control,
            charge: None,
            label: label.to_string(),
            pct,
            muted,
            is_warning: false,
            expires_at: Instant::now() + std::time::Duration::from_millis(1750),
        });
    }

    pub fn trigger_low_battery_alert(&mut self, device_name: &str, pct: u8) {
        self.schedule(IslandOsdBanner {
            kind: BannerKind::Battery,
            charge: None,
            label: format!("低电量 {device_name}"),
            pct: pct.min(100),
            muted: false,
            is_warning: true,
            expires_at: Instant::now() + std::time::Duration::from_millis(3600),
        });
    }

    pub fn update_global_cursor(&mut self, gx: f32, gy: f32) {
        let scale = self.win.dpi_scale.max(0.5);
        let win_lx = self.win.x as f32 / scale;
        let win_ly = self.win.y as f32 / scale;
        let lx = gx - win_lx;
        let ly = gy - win_ly;
        let inside = self.pill_rect.inset(-4.0, -2.0).contains(lx, ly);
        self.win.set_click_through(!inside && self.seeking.is_none());
        if !inside && self.hover_pos.is_some() {
            self.hover_pos = None;
            if self.expanded && self.last_hover_sig.take().is_some_and(|(k, _)| k != 0) {
                self.dirty = true;
            }
        }
    }

    pub fn contains_screen_point(&self, gx_phys: i32, gy_phys: i32) -> bool {
        let scale = self.win.dpi_scale.max(0.5);
        let lx = gx_phys as f32 / scale - self.win.x as f32 / scale;
        let ly = gy_phys as f32 / scale - self.win.y as f32 / scale;
        self.pill_rect.inset(-4.0, -4.0).contains(lx, ly)
    }

    pub fn handle_events(&mut self, actions: &mut Vec<AppAction>, media: &MediaState) {
        if !media.seekable || !self.expanded || self.active_tab != "media" { self.cancel_seek(); }
        for ev in self.win.drain_events() {
            match ev {
                WindowEvent::CaptureLost | WindowEvent::Deactivated | WindowEvent::KeyDown { vk: 27 } => {
                    self.cancel_seek();
                }
                WindowEvent::FileDrag(point) => self.file_drag = point.is_some(),
                WindowEvent::PointerUp { x, button: MouseButton::Left, .. } if self.seeking.is_some() => {
                    if let Some(bar) = self.seek_rect.filter(|_| media.seekable && !self.interrupted_seek()) {
                        actions.push(AppAction::SeekMedia(Self::seek_position(bar, x, media.dur_sec)));
                    }
                    self.cancel_seek();
                }
                WindowEvent::PointerMove { x, y } => {
                    if self.seeking.is_some() {
                        if let Some(bar) = self.seek_rect {
                            self.seeking = Some(Self::seek_position(bar, x, media.dur_sec));
                            self.dirty = true;
                        }
                        continue;
                    }
                    self.hover_pos = Some((x, y));
                    // Compact pill has no hover highlight — skip needless 180Hz repaints unless expanded
                    // AND hovered control inside the expanded island actually changed!
                    if self.expanded {
                        let sig = if let Some(idx) =
                            self.tab_hits.iter().position(|(r, _)| r.contains(x, y))
                        {
                            (1u8, idx)
                        } else if let Some(idx) =
                            self.hits.iter().position(|h| h.rect.contains(x, y))
                        {
                            (2u8, idx)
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
                    self.hover_pos = None;
                    if self.expanded && self.last_hover_sig.take().is_some_and(|(k, _)| k != 0) {
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    ..
                } => {
                    if !self.pill_rect.contains(x, y) {
                        if self.expanded {
                            self.expanded = false;
                            self.dirty = true;
                        }
                        continue;
                    }
                    self.hover_open = false;
                    if !self.expanded {
                        if self.osd_banner.as_ref().is_some_and(|b| b.kind == BannerKind::Wechat) {
                            if let Some(pid) = self.wechat_attention() {
                                actions.push(AppAction::OpenWechatAlert(pid));
                            }
                            self.clear_wechat_banner();
                            continue;
                        }
                        if self.osd_banner.as_ref().is_some_and(|b| b.kind == BannerKind::Message) {
                            self.active_tab = "notif".into();
                            self.osd_banner = None;
                        }
                        self.expanded = true;
                        self.dirty = true;
                        continue;
                    }
                    if let Some(bar) = self.seek_rect.filter(|r| media.seekable
                        && self.active_tab == "media" && r.inset(0.0,-9.0).contains(x,y)) {
                        self.seeking = Some(Self::seek_position(bar, x, media.dur_sec));
                        self.seek_foreground = macdesk_win32::windows::foreground_window_hwnd();
                        self.win.set_capture();
                        self.dirty = true;
                        continue;
                    }
                    // Tab switch
                    if let Some((_, tid)) = self.tab_hits.iter().find(|(r, _)| r.contains(x, y)) {
                        self.active_tab = tid.clone();
                        self.dirty = true;
                        continue;
                    }
                    // Interactive button inside expanded island
                    if let Some(hit) = self.hits.iter().find(|h| h.rect.contains(x, y)) {
                        actions.push(hit.action.clone());
                        continue;
                    }
                }
                WindowEvent::PointerDown {
                    button: MouseButton::Right,
                    ..
                } => {
                    self.hover_open = false;
                    self.cancel_seek();
                    self.expanded = !self.expanded;
                    self.hover_blocked = !self.expanded;
                    self.dirty = true;
                }
                WindowEvent::DroppedFiles { paths, .. } => {
                    self.file_drag = false;
                    self.hover_open = false;
                    actions.push(AppAction::IslandShelfAdd(paths));
                    self.expanded = true;
                    self.active_tab = "shelf".into();
                    self.dirty = true;
                }
                _ => {}
            }
        }
    }

    pub fn runtime_state(&self, cfg: &MacDeskConfig, snap: &AppSnapshot) -> IslandRuntimeState {
        let now = Instant::now();
        let active_subtitle = self
            .external_subtitle
            .as_ref()
            .filter(|subtitle| now < subtitle.expires_at);
        IslandRuntimeState {
            media: snap.media.clone(),
            subtitle_active: active_subtitle.is_some(),
            subtitle_text: active_subtitle
                .map(|subtitle| subtitle.text.clone())
                .unwrap_or_default(),
            timer_running: self.timer_running,
            timer_remaining_sec: self.timer_remaining_sec,
            timer_total_sec: self.timer_total_sec,
            notif_unread: snap.notifications.len(),
            dnd: cfg.notifications.dnd,
            keep_awake: snap.keep_awake,
            night_shift: cfg.night_shift.enabled,
            desktop_icons_visible: snap.desktop_icons_visible,
            dark_mode: match cfg.theme.as_str() {
                "dark" => true,
                "light" => false,
                _ => snap.dark_mode_os,
            },
            cam_in_use: snap.cam_in_use,
            mic_in_use: snap.mic_in_use,
            net_rx_bps: snap.stats.net_rx_bps,
            shelf_files: self.shelf_files.clone(),
            note: cfg.island.note.clone(),
            ai_compact_text: snap.ai_quota.compact_text.clone(),
            ai_has_data: snap.ai_quota.has_data,
            ai_is_low: snap.ai_quota.primary_is_low,
        }
    }

    pub fn tick(&mut self, dt: f32, cfg: &MacDeskConfig, snap: &AppSnapshot, widget_shows_lyrics: bool) -> bool {
        let mut animating = false;
        let now = Instant::now();
        if self
            .external_subtitle
            .as_ref()
            .is_some_and(|subtitle| now >= subtitle.expires_at)
        {
            let _ = self.take_external_subtitle();
        }
        if self.osd_banner.as_ref().is_some_and(|b| now >= b.expires_at)
            || (self.osd_banner.is_none() && !self.waiting.is_empty()) {
            self.waiting.retain(|b| b.expires_at > now);
            self.waiting.sort_by_key(|b| b.kind);
            self.osd_banner = self.waiting.pop();
            self.motion.arrival = Some(now);
            self.mark_state_dirty();
        }
        if self.timer_running && self.last_timer_tick.elapsed().as_secs() >= 1 {
            self.last_timer_tick = Instant::now();
            if self.timer_remaining_sec > 0 {
                self.timer_remaining_sec -= 1;
            } else {
                self.timer_running = false;
            }
            self.slot_dirty = true;
            self.dirty = true;
        }

        let visible = self.visible_for_media(cfg, snap);
        if visible && self.external_subtitle_should_scroll(now) {
            self.dirty = true;
        }
        let style = cfg.island.appearance;
        if self.hover_pos.is_none() { self.hover_blocked = false; }
        if !self.expanded { self.hover_open = false; }
        if self.interrupted_seek() || !visible || !self.expanded || !snap.media.seekable || self.active_tab != "media" {
            self.cancel_seek();
        }
        if self.hover_blocked || !visible || !cfg.island.hover_expand || self.file_drag || self.seeking.is_some() {
            self.hover_since = None;
            self.leave_since = None;
        } else if self.hover_pos.is_some() {
            self.leave_since = None;
            if !self.expanded && self.osd_banner.is_none() {
                if self.hover_since.get_or_insert(now).elapsed() >= Duration::from_millis(380) {
                    self.expanded = true;
                    self.hover_open = true;
                    self.hover_since = None;
                    self.dirty = true;
                }
            } else { self.hover_since = None; }
        } else {
            self.hover_since = None;
            if self.hover_open && self.expanded && self.active_tab != "shelf" && self.active_tab != "note" {
                if self.leave_since.get_or_insert(now).elapsed() >= Duration::from_millis(420) {
                    self.expanded = false;
                    self.hover_open = false;
                    self.leave_since = None;
                    self.dirty = true;
                }
            } else { self.leave_since = None; }
        }
        let alerts = self.allows_alerts(cfg, snap);
        let current = snap.notifications.first().map(|n| (n.id, n.timestamp_sec));
        if !alerts || current.is_none() || self.latest_notification != current {
            self.waiting.retain(|b| b.kind != BannerKind::Message);
            if self.osd_banner.as_ref().is_some_and(|b| b.kind == BannerKind::Message) {
                self.osd_banner = None;
                self.mark_state_dirty();
            }
        }
        if let Some((id, at)) = current {
            let fresh = self.latest_notification.replace((id, at))
                .is_some_and(|(old, time)| id > old || (id == old && at > time));
            if fresh && alerts {
                if snap.notifications[0].app_name == "微信" {
                    self.last_wechat_signal = Some(now);
                    let pid = self.pending_wechat.map_or(0, |(pid, _)| pid);
                    self.show_wechat(pid, Some(id), snap);
                } else {
                    self.notice(BannerKind::Message, format!("{} 条未读通知", snap.notifications.len()), None);
                }
            }
        } else if self.latest_notification.is_none() {
            self.latest_notification = Some((0, 0));
        }
        let owner = self.pending_wechat.map(|(pid, _)| pid).or_else(|| self.wechat_attention());
        let acknowledged = owner.is_some_and(|pid| {
            (pid == 0 || snap.windows.iter().any(|w| w.hwnd == snap.active_hwnd && w.pid == pid))
                && macdesk_win32::windows::tray_chat_group_for_exe_path(&snap.active_exe_path) == Some("wechat")
        });
        if !alerts || acknowledged {
            self.clear_wechat_banner();
        } else if self.wechat_attention.is_some_and(|(_, since)| since.elapsed() >= Duration::from_secs(90))
            || self.wechat_toast.is_some_and(|id| !snap.notifications.iter().any(|n| n.id == id && n.app_name == "微信"))
        {
            let next = self.pending_wechat.take();
            self.clear_wechat_banner();
            self.pending_wechat = next;
        }
        if let Some((pid, due)) = self.pending_wechat {
            if now >= due {
                self.pending_wechat = None;
                if now.duration_since(due) < Duration::from_secs(2)
                    && !macdesk_win32::windows::is_process_foreground(pid)
                {
                    self.show_wechat(pid, None, snap);
                }
            }
        }
        // Zero-allocation fast path when idle & state unchanged!
        if self.slot_dirty {
            self.slot_dirty = false;
            let st = self.runtime_state(cfg, snap);
            let slot = resolve_compact_slot(&cfg.island, &st);
            self.cached_compact_w = if slot.slot == "media" { style.width.clamp(252,320) as f32 } else { slot.width };
            self.compact_media_slot = slot.slot == "media";
            self.compact_subtitle_slot = slot.slot == "subtitle";
        }
        self.tick_lyrics(cfg, snap, widget_shows_lyrics);

        let playing = snap.media.active && snap.media.playing && self.needs_cover();
        self.dirty |= self.motion.tick(now, playing, visible && !style.reduced_motion);
        if let Some(start) = self.fade_at {
            if !visible || style.reduced_motion || !self.needs_cover() || start.elapsed() >= Duration::from_millis(210) {
                self.previous_cover = None;
                self.fade_at = None;
            } else {
                animating = true;
            }
            self.dirty = true;
        }
        let (target_w, target_h) = if self.expanded {
            (
                436.0,
                if self.active_tab == "media" {
                    self.expanded_media_panel_height(now)
                } else {
                    ISLAND_MEDIA_BASE_H
                },
            )
        } else if let Some(ref osd) = self.osd_banner {
            if osd.kind <= BannerKind::Headphones {
                (318.0, 38.0)
            } else if osd.is_warning {
                (312.0, 38.0)
            } else {
                (256.0, 36.0)
            }
        } else if self.compact_subtitle_slot {
            (self.cached_compact_w, self.compact_subtitle_pill_height(now))
        } else {
            (self.cached_compact_w, 30.0)
        };

        if style.reduced_motion {
            self.dirty |= self.w_spring.value != target_w || self.h_spring.value != target_h;
            self.w_spring.snap(target_w);
            self.h_spring.snap(target_h);
            return false;
        }
        let dt = dt * style.speed.clamp(75,125) as f32 / 100.0;
        animating |= animate_axis(&mut self.w_spring, target_w, dt);
        animating |= animate_axis(&mut self.h_spring, target_h, dt);
        if animating {
            self.dirty = true;
        }
        animating
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
    ) {
        let centered_with_menubar = cfg.menubar.enabled && cfg.island.placement != "below";
        let menu_reserved = centered_with_menubar && should_reserve_menubar_work_area(&cfg.menubar);
        if self.previous_cover.is_none() { gpu.forget_bitmap("island:previous"); }
        if self.locked || !is_island_visible(&cfg.island)
            || snap.shell_suspended()
            || (menu_reserved && snap.foreground_overlaps_menubar)
        {
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }
        let dpi = self.win.dpi_scale.max(0.5);
        let lane = centered_island_lane(self.screen_w as f32 / dpi);
        let panel_open = self.expanded || self.h_spring.value > 44.0;
        let fit_top = menu_reserved && snap.primary_has_maximized && !panel_open && lane > 0.0;
        let move_below = centered_with_menubar
            && (lane == 0.0 || (panel_open && lane < ISLAND_MAX_WIDTH + ISLAND_EDGE_GAP * 2.0));
        let target_y_log = if cfg.island.placement == "below" || move_below {
            34.0
        } else if fit_top || cfg.island.placement == "notch" {
            0.0
        } else {
            2.0
        };
        let target_y = (target_y_log * dpi).round() as i32;
        let now = Instant::now();
        let target_pill_h = if self.expanded {
            if self.active_tab == "media" {
                self.expanded_media_panel_height(now)
            } else {
                ISLAND_MEDIA_BASE_H
            }
        } else if let Some(ref osd) = self.osd_banner {
            if osd.kind <= BannerKind::Headphones || osd.is_warning {
                38.0
            } else {
                36.0
            }
        } else {
            self.compact_subtitle_pill_height(now)
        };
        let max_pill_h = self.h_spring.value.max(target_pill_h);
        let slack = if max_pill_h > 44.0 || self.expanded {
            ISLAND_WINDOW_HEIGHT_SLACK
        } else {
            12.0
        };
        let target_win_h = ((max_pill_h + slack).ceil() as i32).max(Self::WIN_H_COMPACT);
        let phys_w = (Self::WIN_W as f32 * dpi).round() as i32;
        self.win.set_bounds(
            ((self.screen_w - phys_w) / 2).max(0),
            target_y,
            Self::WIN_W,
            target_win_h,
        );
        self.win.show();

        let st = self.runtime_state(cfg, snap);
        let slot = resolve_compact_slot(&cfg.island, &st);
        let mut tabs = get_visible_tabs(&cfg.island);
        if self.external_subtitle_active() && !tabs.iter().any(|t| t.id == "media") {
            // Keep external subtitles reachable even when the media module is off.
            tabs.insert(0, macdesk_core::island_model::IslandTab {
                id: "media".into(),
                label: "字幕".into(),
            });
        }
        if !tabs.iter().any(|t| t.id == self.active_tab) {
            if let Some(first) = tabs.first() {
                self.active_tab = first.id.clone();
            }
        }

        let width_limit = if centered_with_menubar && !move_below && !panel_open {
            lane - ISLAND_EDGE_GAP * 2.0
        } else {
            ISLAND_MAX_WIDTH
        };
        let pw = self.w_spring.value.clamp(120.0, width_limit);
        let max_media_h = ISLAND_MEDIA_BASE_H
            + (SUBTITLE_BAND_MAX_H - ISLAND_MEDIA_BAND_BASE_H);
        let compact_subtitle_h = self.compact_subtitle_pill_height(now);
        let max_height = if fit_top {
            28.0
        } else if self.active_tab == "media" {
            max_media_h
        } else {
            212.0_f32.max(compact_subtitle_h)
        };
        let ph = self.h_spring.value.clamp(28.0, max_height);
        let px = (Self::WIN_W as f32 - pw) * 0.5;
        let py = 2.0;
        let pill = RectF::new(px, py, pw, ph);
        self.pill_rect = pill;

        let is_expanded = ph > 60.0
            && pw >= 280.0
            && (self.expanded || !self.compact_subtitle_slot);
        let previous = self.previous_cover.as_ref().and_then(|pixels|
            gpu.get_or_upload_bgra("island:previous", 96, 96, pixels));
        let fade = visual::phase(self.fade_at, 0.21);
        let mut seek_rect = None;
        let osd_opt = self.osd_banner.as_ref();
        let wechat_pid = self.wechat_attention();
        let cover = self.cover.as_ref().filter(|_| self.needs_cover())
            .and_then(|pixels| gpu.get_or_upload_bgra("island:cover", 96, 96, pixels));
        let active_tab = self.active_tab.clone();
        let media_pos = self.seeking.unwrap_or_else(|| self.media_position(&st.media));
        let lyric_line = self.lyrics.as_ref().and_then(|lyrics| lyrics.line_at(media_pos));
        let has_lyrics = self.lyrics.is_some();
        let external_subtitle = self
            .external_subtitle
            .as_ref()
            .filter(|subtitle| now < subtitle.expires_at)
            .map(|subtitle| {
                (
                    subtitle.text.clone(),
                    subtitle.translation.clone(),
                    subtitle.source.clone(),
                    subtitle.layout,
                    subtitle.shown_at,
                    subtitle.compact_layout,
                )
            });
        let lyrics_policy = cfg.island.lyrics_online_decision(&st.media.app_name);
        let lyrics_ask = lyrics_policy == LyricsOnlineDecision::Ask && !has_lyrics
            && external_subtitle.is_none()
            && st.media.active && !st.media.title.is_empty();
        let translation = self.lyrics.as_ref().and_then(|l| l.translation_at(media_pos).or_else(|| l.following_line(media_pos)));
        let highlighted = self.lyrics.as_ref().and_then(|l| l.highlighted_units(media_pos));
        let current_lyric = self.current_lyric.as_deref();
        let hover_pos = self.hover_pos;
        let mut hits = Vec::new();
        let mut tab_hits = Vec::new();

        let accent = self.motion.accent();
        let arrival = if cfg.island.appearance.reduced_motion { 1.0 } else { visual::phase(self.motion.arrival, 0.36) };
        let slide = if st.media.playing && !cfg.island.appearance.reduced_motion { visual::phase(self.motion.lyric_start, 0.24) } else { 1.0 };
        let mut lyric = |c: &GlassCanvas<'_>, text: &str, rect: RectF| {
            self.lyric_layout.draw(c,text,rect,highlighted,st.media.playing,accent);
        };
        let mut draw = |c: &mut GlassCanvas<'_>| {
            let radius = if is_expanded { (cfg.island.appearance.radius.clamp(14,34) as f32).min(ph * 0.5) } else { ph * 0.5 };
            if !fit_top {
                c.fill_rounded_rect(
                    RectF::new(pill.x - 2.0, pill.y + 3.0, pill.w + 4.0, pill.h + 2.0),
                    radius + 2.0,
                    Color::rgba(0.0, 0.0, 0.0, 0.36),
                );
            }
            let black = Color::rgb_u8(5, 6, 9, 1.0);
            if is_expanded && active_tab == "media" {
                c.fill_gradient_rounded_rect(pill, radius, black.lerp(accent, 0.26), black);
            } else if !is_expanded {
                c.fill_gradient_rounded_rect(pill, radius, Color::rgb_u8(20, 21, 25, 1.0), Color::rgb_u8(2, 2, 4, 1.0));
            } else {
                c.fill_rounded_rect(pill, radius, theme.island_bg);
            }
            c.stroke_gradient_rounded_rect(pill.inset(0.5, 0.5), radius,
                Color::rgba(1.0, 1.0, 1.0, 0.24), Color::rgba(1.0, 1.0, 1.0, 0.04), 1.0);

            let white = Color::rgba(0.98, 0.98, 1.0, 0.96);
            let muted = Color::rgba(0.86, 0.88, 0.94, 0.68);

            if !is_expanded {
                if let Some(banner) = osd_opt.filter(|b| b.kind <= BannerKind::Headphones) {
                    let side = (pill.h - 8.0).clamp(18.0, 30.0) * (0.75 + arrival * 0.25);
                    let icon = RectF::new(pill.x + 7.0, pill.cy() - side * 0.5, side, side);
                    let mut right = pill.right() - 14.0;
                    match banner.kind {
                        BannerKind::Wechat => {
                            let bitmap = snap.tray_items.iter().find(|item| {
                                wechat_pid.is_none_or(|pid| pid == 0 || item.pid == pid)
                                    && macdesk_win32::windows::tray_chat_group_for_exe_path(&item.exe_path) == Some("wechat")
                            }).and_then(|item| gpu.get_cached_bitmap(&item.icon_key));
                            if let Some(bmp) = bitmap {
                                c.draw_bitmap(&bmp, icon, 1.0);
                            } else {
                                c.fill_rounded_rect(icon, side * 0.3, Color::rgb_u8(7, 181, 90, 1.0));
                                for offset in [-0.18, 0.0, 0.18] {
                                    c.fill_circle(icon.cx() + offset * side, icon.cy(), side * 0.06, white);
                                }
                            }
                            if pill.w > 220.0 {
                                right -= 26.0;
                                c.draw_text("›", RectF::new(right, pill.y, 24.0, pill.h),
                                    22.0, TextWeight::SemiBold, white, TextAlign::Center);
                            }
                        }
                        BannerKind::Track => {
                            visual::disc(c,cover.as_ref(),previous.as_ref(),fade, icon, self.motion.angle, accent);
                            visual::waveform(c, right-9.0, pill.cy(), &self.motion.bars, accent, 1.0);
                            right -= 30.0;
                        }
                        BannerKind::Headphones => {
                            visual::headphones(c, icon, white);
                            if let Some(charge) = banner.charge {
                                let green = if charge <= 15 { theme.danger } else { Color::rgb_u8(86, 232, 142, 1.0) };
                                c.draw_arc_ring(right - 5.0, pill.cy(), side * 0.36, 2.8,
                                    arrival * charge as f32 / 100.0, white.with_alpha(0.19), green);
                                right -= 22.0;
                                if pill.w > 190.0 {
                                    c.draw_text(&format!("{charge}%"), RectF::new(right-50.0, pill.y, 46.0, pill.h),
                                        14.0, TextWeight::SemiBold, green, TextAlign::Right);
                                    right -= 54.0;
                                }
                            }
                        }
                        BannerKind::Output => visual::waveform(c, icon.cx(), icon.cy(),
                            &[0.2, 0.45, 0.7, 1.0, 0.5, 0.2, 0.4], accent, 0.8),
                        _ => {
                            c.fill_rounded_rect(icon.inset(3.0, 5.0), 7.0, accent);
                            for j in [-1.0,0.0,1.0] { c.fill_circle(icon.cx()+j*5.0,icon.cy(),1.4,black); }
                        }
                    }
                    let r = RectF::new(icon.right()+8.0, pill.y+(1.0-arrival)*5.0,
                        (right-icon.right()-8.0).max(1.0), pill.h);
                    c.push_clip(r);
                    c.draw_text_ex(&banner.label, r, 14.0, TextWeight::SemiBold,
                        white.with_alpha(0.45+0.55*arrival), TextAlign::Left, false, true);
                    c.pop_clip();
                } else if let Some(osd) = osd_opt {
                    let label_w = if osd.is_warning { 132.0_f32 } else { 64.0_f32 }
                        .min((pill.w - 108.0).max(34.0));
                    c.draw_text_ex(
                        &osd.label,
                        RectF::new(pill.x + 14.0, pill.y, label_w, pill.h),
                        11.5,
                        TextWeight::SemiBold,
                        if osd.is_warning { theme.danger } else { white },
                        TextAlign::Left,
                        false,
                        true,
                    );
                    let bar_x = pill.x + 18.0 + label_w;
                    let bar_w = (pill.right() - 50.0 - bar_x).max(40.0);
                    let bar = RectF::new(bar_x, pill.cy() - 3.0, bar_w, 6.0);
                    c.fill_rounded_rect(bar, 3.0, Color::rgba(1.0, 1.0, 1.0, 0.22));
                    let fill_col = if osd.muted || osd.is_warning {
                        theme.danger
                    } else {
                        theme.accent
                    };
                    c.fill_rounded_rect(
                        RectF::new(bar.x, bar.y, bar.w * (osd.pct as f32 / 100.0), bar.h),
                        3.0,
                        fill_col,
                    );
                    let pct_str = if osd.muted {
                        "静音".to_string()
                    } else {
                        format!("{}%", osd.pct)
                    };
                    c.draw_text(
                        &pct_str,
                        RectF::new(pill.right() - 46.0, pill.y, 36.0, pill.h),
                        11.0,
                        TextWeight::Bold,
                        if osd.is_warning { theme.danger } else { white },
                        TextAlign::Right,
                    );
                } else {
                    if slot.slot == "media" {
                        let d = (pill.h-7.0).clamp(19.0,25.0);
                        let art = RectF::new(pill.x+5.0,pill.cy()-d*0.5,d,d);
                        visual::disc(c,cover.as_ref(),previous.as_ref(),fade,art,self.motion.angle,accent);
                        visual::waveform(c,pill.right()-23.0,pill.cy(),&self.motion.bars,accent,1.0);
                        let r = RectF::new(art.right()+8.0,pill.y,pill.right()-art.right()-51.0,pill.h);
                        c.push_clip(r);
                        if let Some(text)=current_lyric {
                            let dy = (1.0-slide)*r.h;
                            if slide < 1.0 {
                                c.draw_text_ex(&self.motion.previous,RectF::new(r.x,r.y+dy-r.h,r.w,r.h),
                                    14.0,TextWeight::Medium,muted,TextAlign::Center,false,true);
                            }
                            lyric(c,text,RectF::new(r.x,r.y+dy,r.w,r.h));
                        } else {
                            c.draw_text_ex(&slot.badge_text,r,14.0,TextWeight::Medium,white,TextAlign::Center,false,true);
                        }
                        c.pop_clip();
                    } else if slot.slot == "subtitle" {
                        let dot = Color::rgb_u8(159, 147, 255, 1.0);
                        c.fill_circle(pill.x + 17.0, pill.cy(), 6.5, dot.with_alpha(0.18));
                        c.fill_circle(pill.x + 17.0, pill.cy(), 3.2, dot);
                        if let Some((subtitle_text, subtitle_translation, _, _, shown_at, compact_layout)) =
                            &external_subtitle
                        {
                            if let Some(layout) = compact_layout {
                                let inner = RectF::new(
                                    pill.x + 28.0,
                                    pill.y + SUBTITLE_COMPACT_PAD_Y,
                                    (pill.w - 40.0).max(1.0),
                                    (pill.h - SUBTITLE_COMPACT_PAD_Y * 2.0).max(16.0),
                                );
                                let max_scroll = (layout.content_h - inner.h).max(0.0);
                                let scroll = if layout.overflows && max_scroll > 0.3 {
                                    subtitle_scroll_offset(shown_at.elapsed(), max_scroll)
                                } else {
                                    0.0
                                };
                                c.push_clip(inner);
                                let mut y = inner.y - scroll
                                    + (inner.h - layout.content_h).max(0.0) * 0.5;
                                c.draw_text_ex(
                                    subtitle_text,
                                    RectF::new(inner.x, y, inner.w, layout.main_h),
                                    SUBTITLE_COMPACT_MAIN_SIZE,
                                    TextWeight::SemiBold,
                                    white,
                                    TextAlign::Left,
                                    true,
                                    false,
                                );
                                y += layout.main_h;
                                if let Some(translation_text) = subtitle_translation
                                    .as_deref()
                                    .filter(|text| !text.is_empty())
                                {
                                    y += SUBTITLE_COMPACT_LINE_GAP;
                                    c.draw_text_ex(
                                        translation_text,
                                        RectF::new(inner.x, y, inner.w, layout.translation_h),
                                        SUBTITLE_COMPACT_TRANSLATION_SIZE,
                                        TextWeight::Normal,
                                        white.with_alpha(0.82),
                                        TextAlign::Left,
                                        true,
                                        false,
                                    );
                                }
                                c.pop_clip();
                                if layout.overflows && max_scroll > 0.3 {
                                    let track = RectF::new(pill.right() - 5.0, inner.y, 2.0, inner.h);
                                    c.fill_rounded_rect(track, 1.0, white.with_alpha(0.14));
                                    let thumb_h = (inner.h * inner.h / layout.content_h.max(1.0))
                                        .clamp(14.0, inner.h);
                                    let thumb_y = inner.y
                                        + (inner.h - thumb_h) * (scroll / max_scroll).clamp(0.0, 1.0);
                                    c.fill_rounded_rect(
                                        RectF::new(track.x, thumb_y, track.w, thumb_h),
                                        1.0,
                                        dot.with_alpha(0.95),
                                    );
                                }
                            } else {
                                // Fallback before GPU measurement (unit tests): one line preview.
                                let r = RectF::new(pill.x + 28.0, pill.y, pill.w - 40.0, pill.h);
                                c.push_clip(r);
                                c.draw_text_ex(
                                    subtitle_text,
                                    r,
                                    14.0,
                                    TextWeight::SemiBold,
                                    white,
                                    TextAlign::Left,
                                    false,
                                    true,
                                );
                                c.pop_clip();
                            }
                        }
                    } else if slot.slot == "idle" {
                        let x = pill.cx()-40.0;
                        for (i,h) in [7.0,14.0,10.0,16.0,8.0].into_iter().enumerate() {
                            let col = Color::rgb_u8(118,240,217,1.0).lerp(Color::rgb_u8(159,147,255,1.0),i as f32*0.25);
                            c.fill_rounded_rect(RectF::new(x+i as f32*4.0,pill.cy()-h*0.5,2.6,h),1.3,col);
                        }
                        c.draw_text("MacDesk",RectF::new(x+26.0,pill.y,69.0,pill.h),14.0,TextWeight::SemiBold,white,TextAlign::Left);
                    } else {
                        let col = if slot.is_alert {theme.warn} else {accent};
                        c.fill_circle(pill.x+17.0,pill.cy(),6.0,col.with_alpha(0.16));
                        c.fill_circle(pill.x+17.0,pill.cy(),3.0,col);
                        c.draw_text_ex(&slot.badge_text,RectF::new(pill.x+26.0,pill.y,pill.w-41.0,pill.h),
                            14.0,TextWeight::Medium,white,TextAlign::Center,false,true);
                    }
                }
                return;
            }

            // ---- Expanded Multi-Tab Panel ----
            let reveal = |start: f32, span: f32| ((ph - start) / span).clamp(0.0,1.0);
            let tab_alpha = reveal(60.0, 34.0);
            let tab_y = pill.y + 12.0 + (1.0 - tab_alpha) * 5.0;
            let mut tx = pill.x + 14.0;
            let tab_w = ((pill.w - 28.0 + 4.0) / tabs.len().max(1) as f32 - 4.0).max(1.0);
            for t in &tabs {
                let tw = tab_w;
                let tr = RectF::new(tx, tab_y, tw, 24.0);
                let active = t.id == active_tab;
                let hov = hover_pos.is_some_and(|(hx, hy)| tr.contains(hx, hy));
                let bg = if active {
                    Color::rgba(1.0, 1.0, 1.0, 0.20 * tab_alpha)
                } else if hov {
                    Color::rgba(1.0, 1.0, 1.0, 0.10)
                } else {
                    Color::rgba(0.0, 0.0, 0.0, 0.0)
                };
                c.fill_rounded_rect(tr, 12.0, bg);
                c.draw_text(
                    &t.label,
                    tr,
                    14.0,
                    if active { TextWeight::SemiBold } else { TextWeight::Normal },
                    white.with_alpha(tab_alpha * if active { 0.96 } else { 0.68 }),
                    TextAlign::Center,
                );
                if tab_alpha >= 0.95 { tab_hits.push((tr, t.id.clone())); }
                tx += tw + 4.0;
            }

            let body = RectF::new(pill.x + 16.0, pill.y + 44.0, pill.w - 32.0, pill.h - 58.0);
            if active_tab != "media" && ph < 208.0 { return; }
            match active_tab.as_str() {
                "media" => {
                    if ph < 128.0 || pw < 350.0 { return; }
                    let has_track = st.media.active && !st.media.title.is_empty();
                    let meta_alpha = reveal(128.0,32.0);
                    let inset = (1.0 - meta_alpha) * 24.0;
                    let art = RectF::new(body.x+2.0, body.y+6.0, 66.0, 66.0).inset(inset,inset);
                    c.fill_circle(art.cx(),art.cy()+2.0,35.0,black.with_alpha(0.55));
                    visual::disc(c,cover.as_ref(),previous.as_ref(),fade,art,self.motion.angle,accent);
                    let x = body.x + 83.0;
                    let meta_w = body.right()-x-48.0;
                    let title = if has_track { &st.media.title }
                        else if external_subtitle.is_some() { "外部字幕" }
                        else { "暂无播放" };
                    let artist = if !st.media.artist.is_empty() { &st.media.artist }
                        else if has_track { "正在播放的媒体" }
                        else if let Some((_, _, source, _, _, _)) = &external_subtitle {
                            if source.is_empty() { "通过本机字幕接口推送" } else { source.as_str() }
                        } else { "播放音乐后自动同步" };
                    let metadata = RectF::new(x, body.y+10.0, meta_w, 56.0);
                    c.push_clip(metadata);
                    c.draw_text_ex(title,RectF::new(x,body.y+11.0,meta_w,28.0),
                        19.0,TextWeight::Bold,white.with_alpha(meta_alpha),TextAlign::Left,false,true);
                    c.draw_text_ex(artist,RectF::new(x,body.y+41.0,meta_w,22.0),
                        14.0,TextWeight::Medium,white.with_alpha(0.82*meta_alpha),TextAlign::Left,false,true);
                    c.pop_clip();
                    visual::waveform(c,body.right()-21.0,art.cy(),&self.motion.bars,accent,1.25);

                    let subtitle_layout = external_subtitle
                        .as_ref()
                        .and_then(|(_, _, _, layout, _, _)| *layout);
                    let external_band_h = subtitle_layout
                        .map_or(ISLAND_MEDIA_BAND_BASE_H, |layout| layout.band_h);
                    let extra = (external_band_h - ISLAND_MEDIA_BAND_BASE_H).max(0.0);
                    let band_reveal_at = 182.0 + extra;
                    if ph < band_reveal_at { return; }
                    let band = RectF::new(body.x,body.y+82.0,body.w,external_band_h);
                    let lyric_alpha = reveal(band_reveal_at,22.0);
                    c.fill_rounded_rect(band,12.0,white.with_alpha(0.075*lyric_alpha));
                    if let Some((subtitle_text, subtitle_translation, _, layout_opt, shown_at, _)) = &external_subtitle {
                        if let Some(layout) = layout_opt {
                            let inner = RectF::new(
                                band.x + 12.0,
                                band.y + SUBTITLE_PAD_Y,
                                band.w - 24.0,
                                (band.h - SUBTITLE_PAD_Y * 2.0).max(20.0),
                            );
                            c.push_clip(inner);
                            let max_scroll = (layout.content_h - inner.h).max(0.0);
                            let scroll = if layout.overflows && max_scroll > 0.5 {
                                subtitle_scroll_offset(shown_at.elapsed(), max_scroll)
                            } else {
                                0.0
                            };
                            let mut y = inner.y - scroll
                                + (inner.h - layout.content_h).max(0.0) * 0.5;
                            c.draw_text_ex(
                                subtitle_text,
                                RectF::new(inner.x, y, inner.w, layout.main_h),
                                SUBTITLE_MAIN_SIZE,
                                TextWeight::SemiBold,
                                white,
                                TextAlign::Center,
                                true,
                                false,
                            );
                            y += layout.main_h;
                            if let Some(translation_text) = subtitle_translation
                                .as_deref()
                                .filter(|text| !text.is_empty())
                            {
                                y += SUBTITLE_LINE_GAP;
                                c.draw_text_ex(
                                    translation_text,
                                    RectF::new(inner.x, y, inner.w, layout.translation_h),
                                    SUBTITLE_TRANSLATION_SIZE,
                                    TextWeight::Normal,
                                    white.with_alpha(0.84),
                                    TextAlign::Center,
                                    true,
                                    false,
                                );
                            }
                            c.pop_clip();
                            if layout.overflows && max_scroll > 0.5 {
                                let track = RectF::new(band.right() - 6.0, inner.y, 2.5, inner.h);
                                c.fill_rounded_rect(track, 1.25, white.with_alpha(0.14));
                                let thumb_h = (inner.h * inner.h / layout.content_h.max(1.0))
                                    .clamp(16.0, inner.h);
                                let thumb_y = inner.y
                                    + (inner.h - thumb_h) * (scroll / max_scroll).clamp(0.0, 1.0);
                                c.fill_rounded_rect(
                                    RectF::new(track.x, thumb_y, track.w, thumb_h),
                                    1.25,
                                    accent.with_alpha(0.85),
                                );
                            }
                        } else {
                            // Not measured yet (e.g. a unit test without a GPU) — keep the
                            // original single-line preview until the real layout arrives.
                            let row = RectF::new(band.x+12.0, band.y+2.0, band.w-24.0, band.h-4.0);
                            c.push_clip(row);
                            if let Some(translation_text) = subtitle_translation
                                .as_deref()
                                .filter(|text| !text.is_empty())
                            {
                                c.draw_text_ex(
                                    subtitle_text,
                                    RectF::new(row.x, row.y, row.w, row.h * 0.52),
                                    15.0,
                                    TextWeight::SemiBold,
                                    white,
                                    TextAlign::Center,
                                    false,
                                    true,
                                );
                                c.draw_text_ex(
                                    translation_text,
                                    RectF::new(row.x, row.y + row.h * 0.52, row.w, row.h * 0.48),
                                    13.0,
                                    TextWeight::Normal,
                                    white.with_alpha(0.84),
                                    TextAlign::Center,
                                    false,
                                    true,
                                );
                            } else {
                                c.draw_text_ex(
                                    subtitle_text,
                                    row,
                                    15.5,
                                    TextWeight::SemiBold,
                                    white,
                                    TextAlign::Center,
                                    false,
                                    true,
                                );
                            }
                            c.pop_clip();
                        }
                    } else if lyrics_ask {
                        let app_name = st.media.app_name.trim();
                        let deny = RectF::new(band.right()-56.0, band.cy()-13.0, 46.0, 26.0);
                        let allow = RectF::new(deny.x-6.0-50.0, band.cy()-13.0, 50.0, 26.0);
                        let text_r = RectF::new(band.x+10.0, band.y+4.0, (allow.x-band.x-16.0).max(40.0), 38.0);
                        c.push_clip(text_r);
                        c.draw_text_ex(
                            &format!("允许「{app_name}」联网匹配歌词？"),
                            RectF::new(text_r.x, text_r.y, text_r.w, 20.0),
                            12.0, TextWeight::SemiBold, white, TextAlign::Left, false, true,
                        );
                        c.draw_text_ex(
                            "将发送歌名和歌手给 LRCLIB / 网易云",
                            RectF::new(text_r.x, text_r.y+20.0, text_r.w, 16.0),
                            10.0, TextWeight::Normal, muted, TextAlign::Left, false, true,
                        );
                        c.pop_clip();
                        let dark_t = Theme::DARK;
                        draw_pill_button(
                            c, allow, "允许", true,
                            hover_pos.is_some_and(|(x, y)| allow.contains(x, y)), &dark_t,
                        );
                        draw_pill_button(
                            c, deny, "拒绝", false,
                            hover_pos.is_some_and(|(x, y)| deny.contains(x, y)), &dark_t,
                        );
                        if lyric_alpha >= 0.95 {
                            hits.push(Hit { rect: allow, action: AppAction::LyricsAllowApp(app_name.to_string()) });
                            hits.push(Hit { rect: deny, action: AppAction::LyricsDenyApp(app_name.to_string()) });
                        }
                    } else {
                        let row_width = band.w-if has_track {106.0} else {20.0};
                        let row = RectF::new(band.x+10.0,band.y+2.0,row_width,band.h-4.0);
                        c.push_clip(row);
                        let dy=(1.0-slide*lyric_alpha)*row.h;
                        if slide < 1.0 {
                            c.draw_text_ex(&self.motion.previous,RectF::new(row.x,row.y+dy-row.h,row.w,row.h),
                                14.0,TextWeight::Medium,muted,TextAlign::Center,false,true);
                        }
                        if let Some(line)=lyric_line.filter(|t|!t.is_empty()) {
                            let h=if translation.is_some(){row.h*0.5}else{row.h};
                            lyric(c,line,RectF::new(row.x,row.y+dy,row.w,h));
                            if let Some(t)=translation {
                                c.draw_text_ex(t,RectF::new(row.x,row.y+dy+h,row.w,h),14.0,
                                    TextWeight::Normal,white.with_alpha(0.84),TextAlign::Center,false,true);
                            }
                        } else {
                            let hint=if !has_track { "播放后可在这里查看歌词" }
                                else if has_lyrics { "等待歌词开始" }
                                else if !cfg.island.auto_lyrics { "支持导入 LRC 歌词" }
                                else { match lyrics_policy {
                                    LyricsOnlineDecision::Blocked => "当前应用未允许联网匹配歌词",
                                    _ => match self.lyrics_lookup {
                                        LyricsLookup::Searching => "正在匹配歌词…",
                                        LyricsLookup::NoMatch => "未匹配到同步歌词",
                                        LyricsLookup::Idle => "可导入同步歌词",
                                    },
                                }};
                            c.draw_text(hint,row,14.0,TextWeight::Medium,white,TextAlign::Center);
                        }
                        c.pop_clip();
                        if has_track && lyric_alpha >= 0.95 {
                            let import=RectF::new(band.right()-88.0,band.cy()-16.0,80.0,32.0);
                            let hov=hover_pos.is_some_and(|(x,y)| import.contains(x,y));
                            c.fill_rounded_rect(import,9.0,accent.with_alpha(if hov {0.23}else{0.11}));
                            c.draw_text(if has_lyrics {"更换歌词"} else {"导入歌词"},import,
                                14.0,TextWeight::SemiBold,accent,TextAlign::Center);
                            hits.push(Hit{rect:import,action:AppAction::PickMediaLyrics});
                        }
                    }
                    if ph < 208.0 + extra { return; }
                    if !has_track && external_subtitle.is_some() {
                        c.draw_text(
                            "由本机字幕接口推送 · 到期自动隐藏",
                            RectF::new(body.x, band.bottom()+23.0, body.w, 24.0),
                            12.0,
                            TextWeight::Normal,
                            muted,
                            TextAlign::Center,
                        );
                        return;
                    }
                    let ratio=if st.media.dur_sec>1.0{(media_pos/st.media.dur_sec).clamp(0.0,1.0) as f32}else{0.0};
                    let bar=RectF::new(body.x+3.0,band.bottom()+13.0,body.w-6.0,3.5);
                    c.fill_rounded_rect(bar,1.75,white.with_alpha(0.2));
                    if ratio>0.0 {
                        c.fill_rounded_rect(RectF::new(bar.x,bar.y,bar.w*ratio,bar.h),1.75,accent);
                        c.fill_circle(bar.x+bar.w*ratio,bar.cy(),3.6,white);
                    }
                    if st.media.seekable && has_track && self.expanded {
                        seek_rect = Some(bar);
                        c.fill_circle(bar.x+bar.w*ratio,bar.cy(),if self.seeking.is_some(){6.0}else{4.5},white);
                    }
                    if ph < 233.0 + extra { return; }
                    let control_alpha = reveal(233.0 + extra, 16.0);
                    let y = band.bottom() + 46.0 - (1.0-control_alpha)*11.0;
                    let white = white.with_alpha(0.96 * control_alpha);
                    if st.media.dur_sec>1.0 {
                        for (sec,x,align) in [(media_pos.min(st.media.dur_sec),body.x,TextAlign::Left),
                            (st.media.dur_sec,body.right()-70.0,TextAlign::Right)] {
                            let sec=sec.max(0.0) as u64;
                            c.draw_text(&format!("{:02}:{:02}",sec/60,sec%60),RectF::new(x,y-10.0,70.0,20.0),
                                14.0,TextWeight::Medium,white.with_alpha(0.82),align);
                        }
                    }
                    for (rect,action) in draw_transport(c,body.cx(),y,40.0,hover_pos,st.media.playing,
                        white,accent.with_alpha(0.25)) {
                        if control_alpha >= 0.95 { hits.push(Hit{rect,action:AppAction::MediaControl(action)}); }
                    }
                }
                "focus" => {
                    let mins = self.timer_remaining_sec / 60;
                    let secs = self.timer_remaining_sec % 60;
                    let prog = if self.timer_total_sec > 0 {
                        1.0 - (self.timer_remaining_sec as f32 / self.timer_total_sec as f32)
                    } else {
                        0.0
                    };
                    c.draw_arc_ring(
                        body.x + 52.0,
                        body.cy() - 4.0,
                        38.0,
                        6.0,
                        prog,
                        Color::rgba(1.0, 1.0, 1.0, 0.16),
                        theme.accent,
                    );
                    c.draw_text(
                        &format!("{mins:02}:{secs:02}"),
                        RectF::new(body.x + 12.0, body.cy() - 16.0, 80.0, 24.0),
                        16.0,
                        TextWeight::Bold,
                        white,
                        TextAlign::Center,
                    );

                    let b1 = RectF::new(body.x + 114.0, body.y + 12.0, 96.0, 32.0);
                    let b2 = RectF::new(body.x + 220.0, body.y + 12.0, 74.0, 32.0);
                    let b3 = RectF::new(body.x + 302.0, body.y + 12.0, 74.0, 32.0);
                    let dark_t = Theme::DARK;
                    draw_pill_button(
                        c,
                        b1,
                        if self.timer_running { "暂停专注" } else { "开始专注" },
                        self.timer_running,
                        hover_pos.is_some_and(|(x, y)| b1.contains(x, y)),
                        &dark_t,
                    );
                    draw_pill_button(
                        c,
                        b2,
                        "25 分钟",
                        false,
                        hover_pos.is_some_and(|(x, y)| b2.contains(x, y)),
                        &dark_t,
                    );
                    draw_pill_button(
                        c,
                        b3,
                        "5 分钟",
                        false,
                        hover_pos.is_some_and(|(x, y)| b3.contains(x, y)),
                        &dark_t,
                    );
                    hits.push(Hit { rect: b1, action: AppAction::IslandTimerToggle });
                    hits.push(Hit { rect: b2, action: AppAction::IslandTimerReset(25 * 60) });
                    hits.push(Hit { rect: b3, action: AppAction::IslandTimerReset(5 * 60) });

                    // Quick note display
                    let note_r = RectF::new(body.x + 114.0, body.y + 56.0, body.w - 118.0, 76.0);
                    c.fill_rounded_rect(note_r, 12.0, Color::rgba(1.0, 1.0, 1.0, 0.08));
                    let note_txt = if cfg.island.note.is_empty() {
                        "专注番茄钟 · 原生 GPU 计时"
                    } else {
                        &cfg.island.note
                    };
                    c.draw_text_ex(
                        note_txt,
                        note_r.inset(10.0, 8.0),
                        12.0,
                        TextWeight::Normal,
                        muted,
                        TextAlign::Left,
                        true,
                        false,
                    );
                }
                "shelf" => {
                    if self.shelf_files.is_empty() {
                        let drop_r = body.inset(4.0, 8.0);
                        c.stroke_rounded_rect(drop_r, 14.0, Color::rgba(1.0, 1.0, 1.0, 0.24), 1.2);
                        c.draw_text(
                            "将任意文件拖放到此处暂存\n点击文件即可直接拖出到微信 / QQ / 桌面",
                            drop_r,
                            12.5,
                            TextWeight::Medium,
                            muted,
                            TextAlign::Center,
                        );
                    } else {
                        for (idx, path) in self.shelf_files.iter().take(4).enumerate() {
                            let row = RectF::new(body.x, body.y + idx as f32 * 30.0, body.w - 52.0, 26.0);
                            let del = RectF::new(body.right() - 46.0, row.y, 44.0, 26.0);
                            let name = Path::new(path)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or(path);
                            c.fill_rounded_rect(row, 8.0, Color::rgba(1.0, 1.0, 1.0, 0.10));
                            c.draw_text(
                                &format!("📄 {name}（按住拖出）"),
                                row.inset(8.0, 0.0),
                                11.5,
                                TextWeight::Medium,
                                white,
                                TextAlign::Left,
                            );
                            c.fill_rounded_rect(del, 8.0, theme.danger.with_alpha(0.28));
                            c.draw_text("移除", del, 11.0, TextWeight::Medium, white, TextAlign::Center);
                            hits.push(Hit {
                                rect: row,
                                action: AppAction::IslandShelfDragOut(path.clone()),
                            });
                            hits.push(Hit {
                                rect: del,
                                action: AppAction::IslandShelfRemove(idx),
                            });
                        }
                        let clr = RectF::new(body.right() - 68.0, body.bottom() - 22.0, 68.0, 22.0);
                        draw_pill_button(c, clr, "清空暂存", false, false, &Theme::DARK);
                        hits.push(Hit { rect: clr, action: AppAction::IslandShelfClear });
                    }
                }
                "notif" => {
                    let hdr = RectF::new(body.x, body.y, body.w, 24.0);
                    let priv_str = match (st.cam_in_use, st.mic_in_use) {
                        (true, true) => "摄像头 & 麦克风使用中",
                        (true, false) => "摄像头使用中",
                        (false, true) => "麦克风使用中",
                        _ => "隐私传感器空闲",
                    };
                    c.draw_text(priv_str, hdr, 11.5, TextWeight::Medium, muted, TextAlign::Left);
                    let clr_btn = RectF::new(body.right() - 134.0, body.y, 50.0, 22.0);
                    let dnd_btn = RectF::new(body.right() - 78.0, body.y, 78.0, 22.0);
                    if !snap.notifications.is_empty() {
                        draw_pill_button(
                            c,
                            clr_btn,
                            "清空",
                            false,
                            hover_pos.is_some_and(|(x, y)| clr_btn.contains(x, y)),
                            &Theme::DARK,
                        );
                        hits.push(Hit { rect: clr_btn.inset(-3.0, -3.0), action: AppAction::NotifClearAll });
                    }
                    draw_pill_button(
                        c,
                        dnd_btn,
                        if st.dnd { "勿扰已开" } else { "开启勿扰" },
                        st.dnd,
                        hover_pos.is_some_and(|(x, y)| dnd_btn.contains(x, y)),
                        &Theme::DARK,
                    );
                    hits.push(Hit { rect: dnd_btn, action: AppAction::ToggleDnd });

                    if snap.notifications.is_empty() {
                        c.draw_text(
                            "暂无新系统通知",
                            RectF::new(body.x, body.y + 42.0, body.w, 40.0),
                            13.0,
                            TextWeight::Normal,
                            muted,
                            TextAlign::Center,
                        );
                    } else {
                        for (idx, n) in snap.notifications.iter().take(3).enumerate() {
                            let row = RectF::new(body.x, body.y + 30.0 + idx as f32 * 36.0, body.w, 32.0);
                            c.fill_rounded_rect(row, 9.0, Color::rgba(1.0, 1.0, 1.0, 0.08));
                            c.draw_text(
                                &format!("[{}] {}  {}", n.app_name, n.title, n.body),
                                RectF::new(row.x + 10.0, row.y, row.w - 38.0, row.h),
                                11.5,
                                TextWeight::Normal,
                                white,
                                TextAlign::Left,
                            );
                            let xb = RectF::new(row.right() - 24.0, row.cy() - 9.0, 18.0, 18.0);
                            c.fill_circle(xb.cx(), xb.cy(), 8.0, Color::rgba(1.0, 1.0, 1.0, 0.14));
                            c.draw_text("×", xb, 11.0, TextWeight::Bold, white, TextAlign::Center);
                            hits.push(Hit { rect: xb.inset(-3.0, -3.0), action: AppAction::NotifDismiss(n.id) });
                        }
                    }
                }
                _ => {
                    // Quick actions 3x3 grid
                    let actions_grid: &[(&str, bool, AppAction)] = &[
                        ("启动台", false, AppAction::ToggleLaunchpad),
                        ("台前调度", false, AppAction::ToggleStageWall),
                        ("屏幕取色", false, AppAction::StartColorPicker),
                        ("区域截图", false, AppAction::StartScreenshot),
                        ("屏幕常亮", st.keep_awake, AppAction::ToggleKeepAwake),
                        ("护眼夜览", st.night_shift, AppAction::ToggleNightShift),
                        ("勿扰模式", st.dnd, AppAction::ToggleDnd),
                        ("桌面图标", st.desktop_icons_visible, AppAction::ToggleDesktopIcons),
                        ("切换深浅", st.dark_mode, AppAction::ToggleDarkMode),
                        ("锁定屏幕", false, AppAction::PowerAction("lock")),
                    ];
                    let cols = 3;
                    let gap = 8.0;
                    let cw = (body.w - gap * 2.0) / 3.0;
                    let ch = 36.0;
                    let dark_t = Theme::DARK;
                    for (idx, (lbl, act_on, action)) in actions_grid.iter().enumerate() {
                        let r = idx / cols;
                        let col = idx % cols;
                        let rect = RectF::new(
                            body.x + col as f32 * (cw + gap),
                            body.y + 8.0 + r as f32 * (ch + gap),
                            cw,
                            ch,
                        );
                        let hov = hover_pos.is_some_and(|(x, y)| rect.contains(x, y));
                        draw_pill_button(c, rect, lbl, *act_on, hov, &dark_t);
                        hits.push(Hit {
                            rect,
                            action: action.clone(),
                        });
                    }
                }
            }
        };
        let rendered = self.win.render(gpu, |c| {
            draw(c);
            #[cfg(test)]
            visual::capture(c);
        });

        #[cfg(test)]
        assert!(rendered.is_ok(), "island render failed");
        #[cfg(not(test))]
        let _ = rendered;
        if !self.expanded {
            hits.clear();
            tab_hits.clear();
        }
        self.seek_rect = seek_rect;
        self.hits = hits;
        self.tab_hits = tab_hits;
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_preview_clamps_and_preserves_fractional_duration() {
        let bar = RectF::new(20.0, 0.0, 200.0, 4.0);
        for (x, ratio) in [(0.,0.),(40.,0.1),(120.,0.5),(200.,0.9),(240.,1.)] {
            assert!((DynamicIslandView::seek_position(bar,x,123.5)-ratio*123.5).abs()<0.0001);
        }
    }

    #[test]
    fn hover_click_lock_and_hidden_media_stop_scheduling() -> anyhow::Result<()> {
        let mut view = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        cfg.island.hover_expand = true;
        let mut snap = AppSnapshot::default();
        snap.media.active = true;
        snap.media.playing = true;
        snap.media.dur_sec = 180.;
        view.hover_pos = Some((8.,8.));
        view.tick(0.016,&cfg,&snap,false);
        assert!(!view.expanded);
        view.hover_since = Some(Instant::now()-Duration::from_millis(500));
        view.tick(0.016,&cfg,&snap,false);
        assert!(view.hover_open && view.expanded);
        view.hover_pos = None;
        view.leave_since = Some(Instant::now()-Duration::from_millis(500));
        view.tick(0.016,&cfg,&snap,false);
        assert!(!view.expanded);
        view.expanded = true;
        view.tick(0.016,&cfg,&snap,false);
        assert!(view.expanded && view.leave_since.is_none());
        view.set_locked(true);
        view.tick(0.016,&cfg,&snap,true);
        assert!(view.motion.due.is_none() && view.lyric_refresh_at.is_none());
        view.set_locked(false);
        snap.fullscreen_active = true;
        view.tick(0.016,&cfg,&snap,false);
        assert!(view.motion.due.is_none());
        Ok(())
    }

    #[test]
    fn revoked_notifications_do_not_keep_a_banner_or_replay_on_unlock() -> anyhow::Result<()> {
        let mut v = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        cfg.island.notif_badge = true;
        cfg.island.modules.notif.enabled = true;
        cfg.island.modules.notif.display = "compact".into();
        let mut snap = AppSnapshot::default();
        v.tick(0.016, &cfg, &snap, false);
        snap.notifications.push(Default::default());
        snap.notifications[0].id = 50;
        snap.notifications[0].body = "private notification".into();
        v.tick(0.016, &cfg, &snap, false);
        let banner = v.osd_banner.as_ref().unwrap();
        assert_eq!(banner.kind, BannerKind::Message);
        assert!(!banner.label.contains("private"));
        snap.notifications.clear();
        v.tick(0.016, &cfg, &snap, false);
        assert!(v.osd_banner.is_none() && v.waiting.is_empty());
        v.set_locked(true);
        snap.notifications.push(Default::default());
        snap.notifications[0].id = 51;
        v.tick(0.016, &cfg, &snap, false);
        v.set_locked(false);
        v.tick(0.016, &cfg, &snap, false);
        assert!(v.osd_banner.is_none() && v.waiting.is_empty());
        Ok(())
    }

    #[test]
    fn wechat_attention_merges_clears_and_routes_clicks() -> anyhow::Result<()> {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_LBUTTONDOWN};
        let mut view = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        let mut snap = AppSnapshot::default();
        view.tick(0.016, &cfg, &snap, false);
        snap.notifications.push(macdesk_core::state::NotificationItem {
            id: 1, app_name: "Other".into(), ..Default::default()
        });
        for id in [2, 3] {
            snap.notifications.insert(0, macdesk_core::state::NotificationItem {
                id, app_name: "微信".into(), title: "private".into(), ..Default::default()
            });
            view.tick(0.016, &cfg, &snap, false);
        }
        assert_eq!(view.osd_banner.as_ref().unwrap().label, "微信 · 2 条通知");
        assert!(view.waiting.is_empty());
        let mut actions = Vec::new();
        let x = (view.pill_rect.cx() * view.win.dpi_scale) as isize;
        let y = (view.pill_rect.cy() * view.win.dpi_scale) as isize;
        unsafe {
            let _ = SendMessageW(view.win.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(1)), Some(LPARAM(x | (y << 16))));
        }
        view.handle_events(&mut actions, &snap.media);
        assert!(matches!(actions.as_slice(), [AppAction::OpenWechatAlert(0)]));
        assert!(view.wechat_attention().is_none() && !view.expanded);
        view.show_wechat(12, None, &snap);
        snap.active_exe_path = "Weixin.exe".into();
        snap.active_hwnd = 42;
        snap.windows.push(macdesk_core::state::WindowInfo { hwnd: 42, pid: 99, ..Default::default() });
        view.tick(0.016, &cfg, &snap, false);
        assert_eq!(view.wechat_attention(), Some(12));
        snap.windows[0].pid = 12;
        view.tick(0.016, &cfg, &snap, false);
        assert!(view.wechat_attention().is_none());
        snap.active_exe_path.clear();
        view.wechat_attention = Some((12, Instant::now() - Duration::from_secs(91)));
        view.tick(0.016, &cfg, &snap, false);
        assert!(view.wechat_attention().is_none());
        cfg.notifications.island_alert = false;
        view.wechat_flash(12, &cfg, &snap);
        assert!(view.pending_wechat.is_none());
        Ok(())
    }

    #[test]
    fn wechat_alerts_prefer_toast_and_suppress_repeats() -> anyhow::Result<()> {
        let mut view = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        let mut snap = AppSnapshot::default();
        view.tick(0.016, &cfg, &snap, false);
        view.wechat_flash(123, &cfg, &snap);
        let pending = view.pending_wechat.unwrap();
        view.wechat_flash(123, &cfg, &snap);
        assert_eq!(view.pending_wechat, Some(pending));
        assert!(view.next_deadline_ms().is_some());
        snap.notifications.push(macdesk_core::state::NotificationItem {
            id: 11, timestamp_sec: 7, app_name: "微信".into(), body: "private".into(), ..Default::default()
        });
        view.tick(0.016, &cfg, &snap, false);
        assert!(view.pending_wechat.is_none());
        let msg = view.osd_banner.take().unwrap();
        assert_eq!(msg.kind, BannerKind::Wechat);
        assert!(!msg.label.contains("private"));
        view.wechat_flash(123, &cfg, &snap);
        view.tick(0.016, &cfg, &snap, false);
        assert!(view.pending_wechat.is_none() && view.osd_banner.is_none());
        snap.notifications[0].timestamp_sec += 1;
        view.tick(0.016, &cfg, &snap, false);
        assert_eq!(view.osd_banner.take().unwrap().kind, BannerKind::Wechat);
        snap.notifications.clear();
        view.pending_wechat = Some((u32::MAX, Instant::now()));
        view.tick(0.016, &cfg, &snap, false);
        assert_eq!(view.osd_banner.as_ref().unwrap().kind, BannerKind::Wechat);
        assert!(snap.notifications.is_empty());
        cfg.notifications.dnd = true;
        view.tick(0.016, &cfg, &snap, false);
        view.last_wechat_signal = None;
        view.wechat_flash(123, &cfg, &snap);
        assert!(view.osd_banner.is_none() && view.pending_wechat.is_none());
        cfg.notifications.dnd = false;
        snap.fullscreen_active = true;
        view.wechat_flash(123, &cfg, &snap);
        assert!(view.pending_wechat.is_none());
        snap.fullscreen_active = false;
        view.wechat_flash(123, &cfg, &snap);
        view.set_locked(true);
        assert!(view.pending_wechat.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "isolated desktop, synthetic Weixin.exe or unrelated process"]
    fn wechat_shell_flash_fixture() -> anyhow::Result<()> {
        use macdesk_win32::windows::{spawn_desktop_window_event_hook, stop_desktop_window_event_hook, take_wechat_flash};
        use windows::Win32::Foundation::{CloseHandle, WPARAM, LPARAM};
        use windows::Win32::System::Threading::CreateEventW;
        use windows::Win32::UI::WindowsAndMessaging::*;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        let mut view = DynamicIslandView::new(1280)?;
        let snap = AppSnapshot::default();
        view.tick(0.016, &cfg, &snap, false);
        let expected = std::env::var("MACDESK_EXPECT_CHAT").unwrap() == "1";
        unsafe {
            let event = CreateEventW(None, false, false, None)?;
            let hook = spawn_desktop_window_event_hook(event).unwrap();
            let target = CreateWindowExW(WS_EX_NOACTIVATE, windows::core::w!("STATIC"),
                windows::core::w!("Synthetic chat"), WS_POPUP, 0, 0, 200, 120, None, None, None, None)?;
            let mut sink = None;
            for _ in 0..100 {
                if let Ok(h) = FindWindowW(windows::core::w!("MacDeskRS_ShellHookSink"), None) {
                    sink = Some(h);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let sink = sink.unwrap();
            let msg = RegisterWindowMessageW(windows::core::w!("SHELLHOOK"));
            for code in [6, 0x8006] {
                let _ = SendMessageW(sink, msg, Some(WPARAM(code)), Some(LPARAM(target.0 as isize)));
                let signal = take_wechat_flash();
                assert_eq!(signal.is_some(), expected && code == 0x8006);
                if let Some(pid) = signal { view.wechat_flash(pid, &cfg, &snap); }
                assert!(take_wechat_flash().is_none());
            }
            DestroyWindow(target)?;
            stop_desktop_window_event_hook();
            hook.join().unwrap();
            CloseHandle(event)?;
        }
        std::thread::sleep(Duration::from_millis(720));
        view.tick(0.016, &cfg, &snap, false);
        assert_eq!(view.osd_banner.as_ref().map(|b| b.kind), expected.then_some(BannerKind::Wechat));
        Ok(())
    }

    #[test]
    fn notification_banner_respects_dnd_and_does_not_repeat() -> anyhow::Result<()> {
        let mut v = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        cfg.island.notif_badge = true;
        cfg.island.modules.notif.enabled = true;
        cfg.island.modules.notif.display = "compact".into();
        let mut snap = AppSnapshot::default();
        v.tick(0.016,&cfg,&snap,false);
        cfg.notifications.dnd = true;
        snap.notifications.push(Default::default());
        snap.notifications[0].id = 4;
        v.tick(0.016,&cfg,&snap,false);
        assert!(v.osd_banner.is_none());
        cfg.notifications.dnd = false;
        snap.notifications[0].id = 5;
        v.tick(0.016,&cfg,&snap,false);
        assert_eq!(v.osd_banner.as_ref().unwrap().kind,BannerKind::Message);
        cfg.notifications.dnd = true;
        v.tick(0.016,&cfg,&snap,false);
        assert!(v.osd_banner.is_none());
        cfg.notifications.dnd = false;
        v.tick(0.016,&cfg,&snap,false);
        assert!(v.osd_banner.is_none());
        Ok(())
    }

    #[test]
    fn playback_clock_stops_when_paused_hidden_or_idle() -> anyhow::Result<()> {
        let mut v = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        let mut snap = AppSnapshot::default();
        v.tick(0.016, &cfg, &snap, false);
        assert!(v.motion.due.is_none());
        snap.media.active = true;
        snap.media.title = "music".into();
        snap.media.playing = true;
        v.mark_state_dirty();
        v.tick(0.016, &cfg, &snap, false);
        assert!(v.motion.due.is_some());
        snap.media.playing = false;
        v.tick(0.016, &cfg, &snap, false);
        assert!(v.motion.due.is_none());
        snap.media.playing = true;
        cfg.island.enabled = false;
        v.tick(0.016, &cfg, &snap, false);
        assert!(v.motion.due.is_none());
        Ok(())
    }

    #[test]
    fn island_motion_reverses_and_rests_after_a_long_frame() {
        let mut s = Spring::new(148.0, 290.0, 26.0);
        animate_axis(&mut s, 436.0, 0.05);
        let speed = s.velocity;
        animate_axis(&mut s, 148.0, 0.002);
        assert!(s.velocity < speed * 0.31);
        for _ in 0..120 { animate_axis(&mut s, 148.0, 0.016); }
        assert!(!animate_axis(&mut s, 148.0, 0.05));
        assert_eq!(s.value, 148.0);
    }

    #[test]
    fn latest_track_waits_for_controls_and_stale_banners_expire() -> anyhow::Result<()> {
        let mut view = DynamicIslandView::new(1280)?;
        let cfg = MacDeskConfig::default();
        let snap = AppSnapshot::default();
        view.show_track("A");
        view.show_output("USB");
        view.show_headphones("Buds", Some(80));
        assert_eq!(view.osd_banner.as_ref().unwrap().charge, Some(80));
        view.trigger_osd("音量", 25, false);
        view.trigger_low_battery_alert("Mouse", 5);
        view.show_track("B");
        view.show_track("C");
        assert_eq!(view.waiting.len(), 4);
        assert_eq!(view.osd_banner.as_ref().unwrap().kind, BannerKind::Battery);
        for expected in [BannerKind::Control, BannerKind::Headphones, BannerKind::Output, BannerKind::Track] {
            view.osd_banner.as_mut().unwrap().expires_at = Instant::now();
            view.tick(0.016, &cfg, &snap, false);
            assert_eq!(view.osd_banner.as_ref().unwrap().kind, expected);
        }
        assert_eq!(view.osd_banner.as_ref().unwrap().label, "C");
        view.trigger_osd("音量", 40, false);
        view.waiting[0].expires_at = Instant::now();
        view.osd_banner.as_mut().unwrap().expires_at = Instant::now();
        view.tick(0.016, &cfg, &snap, false);
        assert!(view.osd_banner.is_none());
        assert!(view.waiting.is_empty());
        Ok(())
    }

    #[test]
    fn timed_cues_seek_and_pause_without_an_idle_timer() -> anyhow::Result<()> {
        let mut view = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        view.expanded = true;
        let mut snap = AppSnapshot::default();
        snap.media.active = true;
        snap.media.playing = true;
        view.set_lyrics(macdesk_core::lyrics::Lyrics::parse("[00:00]<00:00>蓝<00:05>天").unwrap());
        view.tick_lyrics(&cfg, &snap, false);
        assert_eq!(view.highlighted, Some(1));
        assert!(view.lyric_refresh_at.is_some());
        snap.media.playing = false;
        snap.media.pos_sec = 5.1;
        view.media_updated(false, true);
        view.tick_lyrics(&cfg, &snap, false);
        assert_eq!(view.highlighted, Some(2));
        assert!(view.lyric_refresh_at.is_none());
        view.set_cover(Some(vec![0; 96*96*4]));
        view.media_updated(true, true);
        assert!(view.cover.is_none() && view.lyrics.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "opens a real island window; run on an isolated Windows desktop"]
    fn island_live_render_sequence() -> anyhow::Result<()> {
        use macdesk_gfx::device::RendererMode;
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = true;
        cfg.island.placement = "below".into();
        let mut snap = AppSnapshot::default();
        snap.media.active = true;
        snap.media.title = "远方的海".into();
        snap.media.artist = "测试音乐".into();
        snap.media.pos_sec = 1.0;
        snap.media.dur_sec = 180.0;
        let mut v = DynamicIslandView::new(1280)?;
        v.set_lyrics(macdesk_core::lyrics::Lyrics::parse(
            "[00:00]<00:00>远方<00:02>的海\n[00:00]The distant sea").unwrap());
        let mut art=Vec::new();
        for y in 0..96 {
            for x in 0..96 {
                let sky = y < 49;
                let sun = (x-56i32).pow(2)+(y-31i32).pow(2)<11*11;
                art.extend_from_slice(&if sun { [160,231,255,255] }
                    else if sky { [180,100+y*2,240,255] }
                    else { [170-y/2,95-y/2,48,255] }.map(|v| v as u8));
            }
        }
        v.set_cover(Some(art));
        if std::env::var_os("MACDESK_ISLAND_STRESS").is_some() {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_KEYDOWN};
            v.expanded = true;
            snap.media.seekable = true;
            v.w_spring.snap(436.0);
            v.h_spring.snap(252.0);
            v.render(&gpu,&cfg,&snap,&Theme::DARK);
            let bar = v.seek_rect.expect("seek bar");
            let hwnd = HWND(v.win.hwnd_isize() as *mut _);
            let scale = v.win.dpi_scale;
            let click = |msg, fraction:f32| unsafe {
                let x = ((bar.x+bar.w*fraction)*scale).round() as isize;
                let y = (bar.cy()*scale).round() as isize;
                SendMessageW(hwnd,msg,Some(WPARAM(usize::from(msg==WM_LBUTTONDOWN))),Some(LPARAM(x|(y<<16))));
            };
            for ratio in [0.1,0.5,0.9] {
                let mut actions = vec![];
                click(WM_LBUTTONDOWN,0.0);
                v.handle_events(&mut actions,&snap.media);
                assert!(v.seeking.is_some() && actions.is_empty());
                click(WM_LBUTTONUP,ratio);
                v.handle_events(&mut actions,&snap.media);
                assert!(matches!(actions.as_slice(),[AppAction::SeekMedia(sec)] if (*sec - ratio as f64*180.0).abs() < 1.0));
            }
            for change in [false,true] {
                let mut actions = vec![];
                click(WM_LBUTTONDOWN,0.5);
                v.handle_events(&mut actions,&snap.media);
                if change { v.media_updated(true,true); }
                else { unsafe { SendMessageW(hwnd,WM_KEYDOWN,Some(WPARAM(27)),None); } }
                click(WM_LBUTTONUP,0.9);
                v.handle_events(&mut actions,&snap.media);
                assert!(actions.is_empty() && v.seeking.is_none());
            }
            snap.media.seekable = false;
            v.render(&gpu,&cfg,&snap,&Theme::DARK);
            assert!(v.seek_rect.is_none());
            for i in 0..40 {
                v.expanded = i % 2 == 0;
                for _ in 0..9 {
                    v.tick(1.0/60.0,&cfg,&snap,false);
                    v.render(&gpu,&cfg,&snap,&Theme::DARK);
                    if !v.expanded { assert!(v.hits.is_empty() && v.tab_hits.is_empty()); }
                    assert!(v.hits.iter().all(|h| h.rect.bottom() <= v.pill_rect.bottom()));
                }
            }
            v.expanded = true;
            for i in 0..10 {
                v.media_updated(true,true);
                gpu.forget_bitmap("island:cover");
                gpu.forget_bitmap("island:previous");
                v.set_cover(Some(vec![i;96*96*4]));
                v.tick(0.016,&cfg,&snap,false);
                v.render(&gpu,&cfg,&snap,&Theme::DARK);
            }
            v.fade_at = Some(Instant::now()-Duration::from_millis(250));
            v.tick(0.016,&cfg,&snap,false);
            v.render(&gpu,&cfg,&snap,&Theme::DARK);
            assert!(v.previous_cover.is_none() && gpu.get_cached_bitmap("island:previous").is_none());
            assert_eq!(v.cover.as_ref().unwrap()[0],9);
            let line = "风与星空 Song 👋 ".repeat(30);
            let long = line.trim();
            let lyrics = format!("[00:00]{long}\n[00:00]Translation\n[00:03]下一句\n[00:08]终点");
            v.set_lyrics(macdesk_core::lyrics::Lyrics::parse(&lyrics).unwrap());
            snap.media.playing = false;
            for (pos, expected) in [(0.5, long), (9.0, "终点"), (3.1, "下一句"), (0.1, long)] {
                snap.media.pos_sec = pos;
                v.media_updated(false, true);
                v.tick_lyrics(&cfg, &snap, false);
                v.render(&gpu, &cfg, &snap, &Theme::DARK);
                assert_eq!(v.current_lyric(), Some(expected));
                assert!(v.lyric_refresh_at.is_none());
            }
            return Ok(());
        }
        if std::env::var_os("MACDESK_ISLAND_SEQUENCE").is_some() {
            snap.media.active = false;
            snap.media.artist = "海岸线".into();
            snap.media.dur_sec = 114.0;
            v.set_lyrics(macdesk_core::lyrics::Lyrics::parse(
                "[00:00]<00:00>风<00:00.6>吹<00:01.1>过<00:01.6>海<00:02.1>面\n[00:00]Wind sweeps across the sea\n[00:02.6]<00:02.6>远<00:03.0>方<00:03.45>的<00:03.8>灯<00:04.2>亮<00:04.6>了\n[00:02.6]Lights appear in the distance\n[00:05.1]沿着夜色回家\n[00:05.1]Heading home through the night").unwrap());
            let mut frames=0;
            let mut angle=0.0;
            for i in 0..240 {
                let start=Instant::now();
                match i {
                    0 => { v.w_spring.snap(136.0); v.mark_state_dirty(); },
                    22 => {snap.media.active=true; snap.media.playing=true; v.show_track("远方的海");}
                    65 => {v.osd_banner=None; v.mark_state_dirty();}
                    99 => {v.expanded=true; v.mark_state_dirty();}
                    166 => {v.expanded=false; v.mark_state_dirty();}
                    186 => {v.show_headphones("无线耳机",Some(82));}
                    222 => {v.osd_banner=None; snap.media.playing=false; v.mark_state_dirty();}
                    _=>{}
                }
                snap.media.pos_sec=((i as f64-22.)/25.).max(0.);
                v.media_updated(false,false);
                v.tick(0.04,&cfg,&snap,false);
                if snap.media.playing {
                    for (j,b) in v.motion.bars.iter_mut().enumerate() {
                        let t=i as f32*0.36+j as f32*1.59;
                        *b=(0.45+0.27*t.sin()+0.20*(t*0.57).cos()).clamp(0.,1.);
                    }
                }
                if i==100 {angle=v.motion.angle;}
                v.render(&gpu,&cfg,&snap,&Theme::DARK);
                frames+=1;
                std::thread::sleep(Duration::from_millis(40).saturating_sub(start.elapsed()));
            }
            assert!(v.motion.angle>angle);
            assert!(v.motion.due.is_none());
            assert_eq!(frames,240);
            return Ok(());
        }
        v.show_track(&snap.media.title);
        for i in 0..6 {
            match i {
                1 => v.show_output("USB 音箱"),
                2 => v.show_headphones("无线耳机", Some(82)),
                3 => { v.osd_banner = None; v.waiting.clear(); v.motion.arrival = None; }
                4 => { snap.media.active = false; v.mark_state_dirty(); }
                5 => { snap.media.active = true; v.expanded = true; v.mark_state_dirty(); }
                _ => {}
            }
            for _ in 0..90 { v.tick(1.0/60.0, &cfg, &snap, false); }
            v.motion.arrival = None;
            v.motion.bars = [0.23,0.62,0.40,0.92,0.52,0.70,0.24];
            v.render(&gpu, &cfg, &snap, &Theme::DARK);
            assert!(v.pill_rect.w > 120.0);
            assert!(gpu.get_cached_bitmap("island:cover").is_some());
            println!("frame {i}");
            std::thread::sleep(Duration::from_millis(600));
        }
        assert!(v.pill_rect.h > 180.0);
        Ok(())
    }

    #[test]
    fn media_widget_keeps_lyrics_in_sync_when_the_island_is_disabled() -> anyhow::Result<()> {
        let mut island = DynamicIslandView::new(1280)?;
        let mut cfg = MacDeskConfig::default();
        cfg.island.enabled = false;
        let mut snap = AppSnapshot::default();
        snap.media.active = true;
        snap.media.pos_sec = 2.0;
        island.set_lyrics(macdesk_core::lyrics::Lyrics::parse("[00:01]First\n[00:05]Second").unwrap());
        island.dirty = false;
        island.tick_lyrics(&cfg, &snap, true);
        assert_eq!(island.current_lyric(), Some("First"));
        assert!(!island.dirty);

        snap.media.pos_sec = 6.0;
        island.media_updated(false, false);
        island.tick_lyrics(&cfg, &snap, true);
        assert_eq!(island.current_lyric(), Some("Second"));
        island.media_updated(true, true);
        assert_eq!(island.current_lyric(), None);
        Ok(())
    }

    #[test]
    fn collapsed_media_shows_lyrics_and_repaints_only_when_the_line_changes() -> anyhow::Result<()> {
        let mut island = DynamicIslandView::new(1280)?;
        let cfg = MacDeskConfig::default();
        let mut snap = AppSnapshot::default();
        snap.media.active = true;
        snap.media.title = "Browser track".into();
        snap.media.pos_sec = 1.5;
        island.set_lyrics(macdesk_core::lyrics::Lyrics::parse("[00:01]First\n[00:05]Second").unwrap());
        island.tick(0.01, &cfg, &snap, false);
        assert!(island.shows_media());
        assert_eq!(island.current_lyric(), Some("First"));

        island.dirty = false;
        snap.media.pos_sec = 2.5;
        island.media_updated(false, false);
        island.tick_lyrics(&cfg, &snap, false);
        assert!(!island.dirty);
        snap.media.pos_sec = 6.0;
        island.media_updated(false, false);
        island.tick_lyrics(&cfg, &snap, false);
        assert_eq!(island.current_lyric(), Some("Second"));
        assert!(island.dirty);
        Ok(())
    }

    #[test]
    fn media_progress_only_repaints_the_expanded_media_tab() -> anyhow::Result<()> {
        let mut island = DynamicIslandView::new(1280)?;
        island.dirty = false;
        island.slot_dirty = false;
        island.media_updated(false, false);
        assert!(!island.dirty);
        assert!(!island.slot_dirty);

        island.expanded = true;
        island.active_tab = "focus".into();
        island.media_updated(false, false);
        assert!(!island.dirty);
        island.active_tab = "media".into();
        island.media_updated(false, false);
        assert!(island.dirty);
        assert!(!island.slot_dirty);

        island.set_lyrics(macdesk_core::lyrics::Lyrics::parse("[00:00.00]test").unwrap());
        island.media_updated(true, true);
        assert!(island.slot_dirty);
        assert!(island.lyrics.is_none());
        Ok(())
    }

    #[test]
    fn lyrics_consent_request_expands_media_only_when_needed() -> anyhow::Result<()> {
        let mut island = DynamicIslandView::new(1280)?;
        island.dirty = false;
        island.request_lyrics_consent();
        assert!(island.expanded);
        assert_eq!(island.active_tab, "media");
        assert!(island.dirty);

        island.dirty = false;
        island.request_lyrics_consent();
        assert!(!island.dirty, "already-visible prompt must not force repaint loops");

        island.set_locked(true);
        island.request_lyrics_consent();
        assert!(!island.expanded, "locked island must not surface prompts");
        Ok(())
    }

    #[test]
    fn external_subtitle_shows_without_media_expires_and_clears() -> anyhow::Result<()> {
        let mut island = DynamicIslandView::new(1280)?;
        let cfg = MacDeskConfig::default();
        let snap = AppSnapshot::default();
        island.expanded = false;
        island.active_tab = "focus".into();
        island.show_external_subtitle(
            "Hello subtitles".into(),
            Some("你好，字幕".into()),
            "demo-player".into(),
            900,
        );
        assert!(island.external_subtitle.is_some());
        assert_eq!(island.active_tab, "media");
        assert!(island.dirty && island.slot_dirty);
        let state = island.runtime_state(&cfg, &snap);
        assert!(state.subtitle_active);
        assert_eq!(state.subtitle_text, "Hello subtitles");
        assert!(island.next_deadline_ms().is_some_and(|ms| ms <= 900));

        // Expired subtitles are removed by tick even without any media events.
        island.external_subtitle.as_mut().unwrap().expires_at =
            Instant::now() - Duration::from_millis(1);
        island.tick(0.016, &cfg, &snap, false);
        assert!(island.external_subtitle.is_none());
        assert!(!island.runtime_state(&cfg, &snap).subtitle_active);

        island.show_external_subtitle("Second".into(), None, String::new(), 5_000);
        island.clear_external_subtitle();
        assert!(island.external_subtitle.is_none());
        island.clear_external_subtitle();

        island.set_locked(true);
        island.show_external_subtitle("Hidden while locked".into(), None, String::new(), 5_000);
        assert!(island.external_subtitle.is_none());
        Ok(())
    }

    #[test]
    fn subtitle_scroll_offset_holds_top_scrolls_down_and_returns() {
        let max_scroll = 100.0;
        let travel = max_scroll / SUBTITLE_SCROLL_SPEED;
        let at = |t: f32| subtitle_scroll_offset(Duration::from_secs_f32(t), max_scroll);
        assert_eq!(at(0.0), 0.0);
        assert_eq!(at(SUBTITLE_SCROLL_TOP_HOLD * 0.5), 0.0);
        assert!((at(SUBTITLE_SCROLL_TOP_HOLD + travel * 0.5) - max_scroll * 0.5).abs() < 0.1);
        assert_eq!(at(SUBTITLE_SCROLL_TOP_HOLD + travel + 0.2), max_scroll);
        let back = SUBTITLE_SCROLL_TOP_HOLD
            + travel
            + SUBTITLE_SCROLL_BOTTOM_HOLD
            + travel * 0.5;
        assert!((at(back) - max_scroll * 0.5).abs() < 0.2);
        assert_eq!(subtitle_scroll_offset(Duration::from_secs(5), 0.0), 0.0);
    }

    #[test]
    fn subtitle_layout_grows_band_and_marks_overflow_only_beyond_cap() {
        let short = subtitle_layout(20.0, None);
        assert_eq!(short.band_h, SUBTITLE_BAND_MIN_H);
        assert!(!short.overflows);

        let long = subtitle_layout(82.8, Some(54.0));
        assert!((long.content_h - (82.8 + SUBTITLE_LINE_GAP + 54.0)).abs() < 0.01);
        assert!(long.band_h > SUBTITLE_BAND_MIN_H && !long.overflows);

        let huge = subtitle_layout(900.0, None);
        assert_eq!(huge.band_h, SUBTITLE_BAND_MAX_H);
        assert!(huge.overflows);

        let compact = compact_subtitle_layout(38.6, Some(24.0));
        assert!(compact.content_h > 38.6);
        assert!(compact.band_h > SUBTITLE_COMPACT_MIN_H && !compact.overflows);
        let compact_huge = compact_subtitle_layout(900.0, None);
        assert_eq!(compact_huge.band_h, SUBTITLE_COMPACT_MAX_H);
        assert!(compact_huge.overflows);
    }

    #[test]
    fn long_external_subtitle_wraps_in_collapsed_pill_without_expanding() -> anyhow::Result<()> {
        use macdesk_gfx::device::RendererMode;
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp)?;
        let mut island = DynamicIslandView::new(1280)?;
        let cfg = MacDeskConfig::default();
        let snap = AppSnapshot::default();
        assert!(!island.expanded);
        let long_text = "这是一段注入到灵动岛的长字幕，用来验证它不会再被截断，而是会完整换行显示。".repeat(3);
        island.show_external_subtitle(
            long_text.clone(),
            Some("This long injected subtitle must wrap completely instead of being clipped.".repeat(2)),
            "demo-player".into(),
            5_000,
        );
        island.measure_external_subtitle(&gpu);
        assert!(!island.expanded, "long subtitles must never auto-open the island");
        assert_eq!(island.active_tab, "media");
        let layout = island.external_subtitle.as_ref().unwrap().layout.expect("measured layout");
        assert!(layout.main_h > 40.0, "long CJK line must wrap to multiple lines");
        assert!(layout.translation_h > 30.0);
        assert!(layout.band_h > SUBTITLE_BAND_MIN_H && !layout.overflows);
        assert!(island.expanded_media_panel_height(Instant::now()) > ISLAND_MEDIA_BASE_H);

        let compact = island
            .external_subtitle
            .as_ref()
            .unwrap()
            .compact_layout
            .expect("compact measured layout");
        assert!(compact.main_h > 28.0, "collapsed pill must wrap long CJK text");
        assert!(compact.translation_h > 20.0);
        assert!(compact.band_h > SUBTITLE_COMPACT_MIN_H && compact.band_h <= SUBTITLE_COMPACT_MAX_H);
        island.tick(0.016, &cfg, &snap, false);
        assert!(island.compact_subtitle_slot);
        assert!(!island.expanded);
        assert!((island.compact_subtitle_pill_height(Instant::now()) - compact.band_h).abs() < 0.01);

        // Clicking expands only when the user asks; measuring never flips `expanded`.
        island.expanded = true;
        island.show_external_subtitle("短字幕".into(), None, "demo-player".into(), 5_000);
        island.measure_external_subtitle(&gpu);
        assert!(island.expanded, "measuring a push must respect the user's expanded state");
        island.expanded = false;
        island.show_external_subtitle("短字幕".into(), None, "demo-player".into(), 5_000);
        island.measure_external_subtitle(&gpu);
        assert!(!island.expanded);
        let short_layout = island.external_subtitle.as_ref().unwrap().layout.unwrap();
        assert_eq!(short_layout.band_h, SUBTITLE_BAND_MIN_H);
        let short_compact = island.external_subtitle.as_ref().unwrap().compact_layout.unwrap();
        assert!(short_compact.band_h <= 32.0 && !short_compact.overflows);

        // Extreme input is capped and marked for vertical scrolling instead of hard truncation.
        let huge = "超长字幕内容测试。".repeat(60);
        island.show_external_subtitle(huge, None, "demo-player".into(), 5_000);
        island.measure_external_subtitle(&gpu);
        let subtitle = island.external_subtitle.as_ref().unwrap();
        let huge_layout = subtitle.layout.unwrap();
        assert!(huge_layout.overflows);
        assert_eq!(huge_layout.band_h, SUBTITLE_BAND_MAX_H);
        let huge_compact = subtitle.compact_layout.unwrap();
        assert!(huge_compact.overflows);
        assert_eq!(huge_compact.band_h, SUBTITLE_COMPACT_MAX_H);
        assert!(!island.expanded);
        Ok(())
    }
}
