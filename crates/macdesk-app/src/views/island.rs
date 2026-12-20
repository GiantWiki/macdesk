use crate::actions::AppAction;
use super::media_controls::{draw_media_tile, draw_transport};
use macdesk_core::config::{should_reserve_menubar_work_area, MacDeskConfig};
use macdesk_core::dock_metrics::Spring;
use macdesk_core::island_model::{
    centered_island_lane, get_visible_tabs, is_island_visible, resolve_compact_slot,
    ISLAND_EDGE_GAP, ISLAND_MAX_WIDTH,
};
use macdesk_core::state::{AppSnapshot, IslandRuntimeState, MediaState};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_gfx::widgets_ui::draw_pill_button;
use std::path::Path;
use std::time::{Duration, Instant};

struct Hit {
    rect: RectF,
    action: AppAction,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum LyricsLookup {
    #[default]
    Idle,
    Searching,
    NoMatch,
}

#[derive(Clone)]
pub struct IslandOsdBanner {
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
    pub osd_banner: Option<IslandOsdBanner>,
    pub timer_running: bool,
    pub timer_remaining_sec: u32,
    pub timer_total_sec: u32,
    pub shelf_files: Vec<String>,
    last_timer_tick: Instant,
    media_sample_at: Instant,
    lyrics: Option<macdesk_core::lyrics::Lyrics>,
    lyrics_lookup: LyricsLookup,
    lyric_refresh_at: Option<Instant>,
    compact_media_slot: bool,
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
            timer_running: false,
            timer_remaining_sec: 25 * 60,
            timer_total_sec: 25 * 60,
            shelf_files: Vec::new(),
            last_timer_tick: Instant::now(),
            media_sample_at: Instant::now(),
            lyrics: None,
            lyrics_lookup: LyricsLookup::Idle,
            lyric_refresh_at: None,
            compact_media_slot: false,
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
        let mut best: Option<u32> = None;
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
        if let Some(due) = self.lyric_refresh_at {
            let ms = due.saturating_duration_since(Instant::now()).as_millis().max(1) as u32;
            best = Some(best.map_or(ms, |previous| previous.min(ms)));
        }
        best
    }

    pub fn media_updated(&mut self, track_changed: bool, summary_changed: bool) {
        self.media_sample_at = Instant::now();
        self.lyric_refresh_at = None;
        if track_changed {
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
        let island_shows_lyrics = self.shows_media() && is_island_visible(&cfg.island);
        if (!island_shows_lyrics && !widget_shows_lyrics) || snap.shell_suspended() {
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
            self.current_lyric = line.map(str::to_owned);
            self.dirty |= island_shows_lyrics;
        }
        if show_transport && snap.media.playing {
            self.dirty = true;
        }
        self.lyric_refresh_at = if !snap.media.playing {
            None
        } else {
            let next_line = self.lyrics.as_ref().and_then(|lyrics| lyrics.next_line_time(pos))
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

    pub fn trigger_osd(&mut self, label: &str, pct: u8, muted: bool) {
        self.osd_banner = Some(IslandOsdBanner {
            label: label.to_string(),
            pct,
            muted,
            is_warning: false,
            expires_at: Instant::now() + std::time::Duration::from_millis(1750),
        });
        self.slot_dirty = true;
        self.dirty = true;
    }

    pub fn trigger_low_battery_alert(&mut self, device_name: &str, pct: u8) {
        self.osd_banner = Some(IslandOsdBanner {
            label: format!("低电量 {device_name}"),
            pct: pct.min(100),
            muted: false,
            is_warning: true,
            expires_at: Instant::now() + std::time::Duration::from_millis(3600),
        });
        self.slot_dirty = true;
        self.dirty = true;
    }

    pub fn update_global_cursor(&mut self, gx: f32, gy: f32) {
        let scale = self.win.dpi_scale.max(0.5);
        let win_lx = self.win.x as f32 / scale;
        let win_ly = self.win.y as f32 / scale;
        let lx = gx - win_lx;
        let ly = gy - win_ly;
        let inside = self.pill_rect.inset(-4.0, -2.0).contains(lx, ly);
        self.win.set_click_through(!inside);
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

    pub fn handle_events(&mut self, actions: &mut Vec<AppAction>) {
        for ev in self.win.drain_events() {
            match ev {
                WindowEvent::PointerMove { x, y } => {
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
                } => {
                    if !self.pill_rect.contains(x, y) {
                        if self.expanded {
                            self.expanded = false;
                            self.dirty = true;
                        }
                        continue;
                    }
                    if !self.expanded {
                        self.expanded = true;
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
                    self.expanded = !self.expanded;
                    self.dirty = true;
                }
                WindowEvent::DroppedFiles { paths, .. } => {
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
        IslandRuntimeState {
            media: snap.media.clone(),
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
        if let Some(ref osd) = self.osd_banner {
            if Instant::now() >= osd.expires_at {
                self.osd_banner = None;
                self.slot_dirty = true;
                self.dirty = true;
            }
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

        // Zero-allocation fast path when idle & state unchanged!
        if self.slot_dirty {
            self.slot_dirty = false;
            let st = self.runtime_state(cfg, snap);
            let slot = resolve_compact_slot(&cfg.island, &st);
            self.cached_compact_w = slot.width;
            self.compact_media_slot = slot.slot == "media";
        }
        self.tick_lyrics(cfg, snap, widget_shows_lyrics);

        let (target_w, target_h) = if self.expanded {
            (436.0, 252.0)
        } else if let Some(ref osd) = self.osd_banner {
            if osd.is_warning {
                (312.0, 38.0)
            } else {
                (256.0, 36.0)
            }
        } else {
            (self.cached_compact_w, 30.0)
        };

        self.w_spring.set_target(target_w);
        self.h_spring.set_target(target_h);
        if self.w_spring.step(dt) {
            animating = true;
        }
        if self.h_spring.step(dt) {
            animating = true;
        }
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
        if !is_island_visible(&cfg.island)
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
        // Keep the surface until the collapse animation settles to avoid resizing it twice.
        let currently_tall = self.win.height >= Self::WIN_H_EXPANDED;
        let need_tall = self.expanded
            || self.h_spring.value > 38.0
            || (currently_tall && (self.h_spring.value > 31.0 || self.h_spring.velocity.abs() > 0.4));
        let target_win_h = if need_tall {
            Self::WIN_H_EXPANDED
        } else {
            Self::WIN_H_COMPACT
        };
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
        let tabs = get_visible_tabs(&cfg.island);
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
        let ph = self.h_spring.value.clamp(28.0, if fit_top { 28.0 } else { 212.0 });
        let px = (Self::WIN_W as f32 - pw) * 0.5;
        let py = 2.0;
        let pill = RectF::new(px, py, pw, ph);
        self.pill_rect = pill;

        let is_expanded = self.expanded && ph > 90.0;
        let osd_opt = self.osd_banner.clone();
        let active_tab = self.active_tab.clone();
        let media_pos = self.media_position(&st.media);
        let lyric_line = self.lyrics.as_ref().and_then(|lyrics| lyrics.line_at(media_pos));
        let has_lyrics = self.lyrics.is_some();
        let current_lyric = self.current_lyric.as_deref();
        let hover_pos = self.hover_pos;
        let mut hits = Vec::new();
        let mut tab_hits = Vec::new();

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            let radius = if is_expanded { 24.0 } else { ph * 0.5 };
            if !fit_top {
                c.fill_rounded_rect(
                    RectF::new(pill.x - 2.0, pill.y + 3.0, pill.w + 4.0, pill.h + 2.0),
                    radius + 2.0,
                    Color::rgba(0.0, 0.0, 0.0, 0.36),
                );
            }
            c.fill_rounded_rect(pill, radius, theme.island_bg);
            c.stroke_rounded_rect(pill.inset(0.5, 0.5), radius, theme.island_border, 1.0);

            let white = Color::rgba(0.98, 0.98, 1.0, 0.96);
            let muted = Color::rgba(0.86, 0.88, 0.94, 0.68);

            if !is_expanded {
                if let Some(osd) = osd_opt {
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
                    // Compact slot
                    let dot_col = if slot.is_alert {
                        theme.warn
                    } else if slot.slot == "media" && st.media.playing {
                        theme.success
                    } else if slot.slot == "timer" {
                        theme.accent
                    } else {
                        Color::rgba(1.0, 1.0, 1.0, 0.35)
                    };
                    c.fill_circle(pill.x + 16.0, pill.cy(), 4.0, dot_col);
                    let text = if slot.slot == "media" {
                        current_lyric.unwrap_or(&slot.badge_text)
                    } else if slot.badge_text.is_empty() {
                        "MacDesk"
                    } else {
                        &slot.badge_text
                    };
                    c.draw_text_ex(
                        text,
                        RectF::new(pill.x + 26.0, pill.y, pill.w - 40.0, pill.h),
                        12.0,
                        TextWeight::Medium,
                        white,
                        TextAlign::Center,
                        false,
                        true,
                    );
                }
                return;
            }

            // ---- Expanded Multi-Tab Panel ----
            let tab_y = pill.y + 12.0;
            let mut tx = pill.x + 14.0;
            for t in &tabs {
                let tw = (t.label.chars().count() as f32 * 13.0 + 22.0).clamp(54.0, 84.0);
                let tr = RectF::new(tx, tab_y, tw, 24.0);
                let active = t.id == active_tab;
                let hov = hover_pos.is_some_and(|(hx, hy)| tr.contains(hx, hy));
                let bg = if active {
                    Color::rgba(1.0, 1.0, 1.0, 0.20)
                } else if hov {
                    Color::rgba(1.0, 1.0, 1.0, 0.10)
                } else {
                    Color::rgba(0.0, 0.0, 0.0, 0.0)
                };
                c.fill_rounded_rect(tr, 12.0, bg);
                c.draw_text(
                    &t.label,
                    tr,
                    11.5,
                    if active { TextWeight::SemiBold } else { TextWeight::Normal },
                    if active { white } else { muted },
                    TextAlign::Center,
                );
                tab_hits.push((tr, t.id.clone()));
                tx += tw + 6.0;
            }

            let body = RectF::new(pill.x + 16.0, pill.y + 44.0, pill.w - 32.0, pill.h - 58.0);
            match active_tab.as_str() {
                "media" => {
                    let title = if st.media.title.is_empty() {
                        "当前无媒体播放"
                    } else {
                        &st.media.title
                    };
                    let artist = if st.media.artist.is_empty() {
                        "打开音乐或视频应用自动同步"
                    } else {
                        &st.media.artist
                    };
                    let has_track = st.media.active && !st.media.title.is_empty();
                    let art = RectF::new(body.x, body.y, 44.0, 44.0);
                    draw_media_tile(c, art, Color::rgba(0.70, 0.76, 0.90, 0.17), white);
                    let metadata_x = art.right() + 12.0;
                    let metadata_right = body.right() - if has_track { 80.0 } else { 0.0 };
                    let metadata_w = metadata_right - metadata_x;
                    c.draw_text_ex(
                        title,
                        RectF::new(metadata_x, body.y + 1.0, metadata_w, 23.0),
                        16.0,
                        TextWeight::SemiBold,
                        white,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    c.draw_text_ex(
                        artist,
                        RectF::new(metadata_x, body.y + 25.0, metadata_w, 17.0),
                        11.5,
                        TextWeight::Normal,
                        muted,
                        TextAlign::Left,
                        false,
                        true,
                    );

                    if has_track {
                        let import = RectF::new(body.right() - 72.0, body.y + 8.0, 72.0, 28.0);
                        let hovered = hover_pos.is_some_and(|(x, y)| import.contains(x, y));
                        if hovered {
                            c.fill_rounded_rect(import, 8.0, Color::rgba(1.0, 1.0, 1.0, 0.08));
                        }
                        c.draw_text(
                            if has_lyrics { "更换歌词" } else { "导入歌词" },
                            import, 11.0, TextWeight::Medium,
                            if hovered { white } else { muted }, TextAlign::Center,
                        );
                        hits.push(Hit { rect: import, action: AppAction::PickMediaLyrics });
                        let lyric_band = RectF::new(body.x, body.y + 54.0, body.w, 37.0);
                        c.fill_rounded_rect(lyric_band, 10.0, Color::rgba(0.72, 0.77, 0.90, 0.10));
                        c.draw_text_ex(
                            lyric_line.unwrap_or(if has_lyrics {
                                "等待歌词开始"
                            } else if !cfg.island.auto_lyrics {
                                "支持 LRC 歌词"
                            } else {
                                match self.lyrics_lookup {
                                    LyricsLookup::Searching => "正在匹配歌词…",
                                    LyricsLookup::NoMatch => "未匹配到同步歌词",
                                    LyricsLookup::Idle => "曲目信息不足时可导入 LRC",
                                }
                            }),
                            lyric_band.inset(12.0, 0.0),
                            if has_lyrics { 15.0 } else { 12.0 },
                            TextWeight::Medium, if has_lyrics { white } else { muted },
                            TextAlign::Center, false, true,
                        );
                    }

                    // Timeline bar
                    let ratio = if st.media.dur_sec > 1.0 {
                        (media_pos / st.media.dur_sec).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    let pbar = RectF::new(body.x, body.y + 103.0, body.w, 2.5);
                    c.fill_rounded_rect(pbar, 2.0, Color::rgba(1.0, 1.0, 1.0, 0.18));
                    c.fill_rounded_rect(
                        RectF::new(pbar.x, pbar.y, pbar.w * ratio, pbar.h),
                        2.0,
                        white.with_alpha(0.70),
                    );

                    let controls_y = body.y + 131.0;
                    if st.media.dur_sec > 1.0 {
                        let format_time = |seconds: f64| {
                            let seconds = seconds.max(0.0) as u64;
                            format!("{}:{:02}", seconds / 60, seconds % 60)
                        };
                        for (time, x, align) in [
                            (media_pos.min(st.media.dur_sec), body.x, TextAlign::Left),
                            (st.media.dur_sec, body.right() - 58.0, TextAlign::Right),
                        ] {
                            c.draw_text(&format_time(time), RectF::new(x, controls_y - 9.0, 58.0, 18.0),
                                10.5, TextWeight::Normal, muted, align);
                        }
                    }
                    for (rect, action) in draw_transport(c, body.cx(), controls_y, 32.0,
                        hover_pos, st.media.playing, white, Color::rgba(1.0, 1.0, 1.0, 0.13))
                    {
                        hits.push(Hit { rect, action: AppAction::MediaControl(action) });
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
        });

        self.hits = hits;
        self.tab_hits = tab_hits;
        self.dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
