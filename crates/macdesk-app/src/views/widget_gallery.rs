use crate::actions::AppAction;
use crate::views::widgets::render_widget_card;
use chrono::{Datelike, Local};
use macdesk_core::config::{MacDeskConfig, WidgetItemConfig};
use macdesk_core::state::AppSnapshot;
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_gfx::widgets_ui::draw_pill_button;
use std::time::{Duration, Instant};

struct GalleryEntry {
    kind: &'static str,
    name: &'static str,
    desc: &'static str,
    default_size: &'static str,
    default_title: &'static str,
    default_subtitle: &'static str,
    badge_color: Color,
}

impl GalleryEntry {
    fn initial_content(&self, year: i32) -> (String, String) {
        if self.kind == "countdown" {
            let next = year + 1;
            (format!("{next} 元旦"), format!("{next}-01-01"))
        } else {
            (self.default_title.into(), self.default_subtitle.into())
        }
    }
}

const GALLERY: &[GalleryEntry] = &[
    GalleryEntry {
        kind: "clock",
        name: "数字时钟",
        desc: "大字号 macOS 时钟与星期显示",
        default_size: "small",
        default_title: "时钟",
        default_subtitle: "",
        badge_color: Color::rgb_u8(0, 122, 255, 1.0),
    },
    GalleryEntry {
        kind: "calendar",
        name: "农历日历",
        desc: "经典红顶日历 + 中国农历与节庆",
        default_size: "small",
        default_title: "农历日历",
        default_subtitle: "",
        badge_color: Color::rgb_u8(255, 59, 48, 1.0),
    },
    GalleryEntry {
        kind: "stats",
        name: "性能监测环",
        desc: "CPU / 内存 / 实时下行网速 GPU 环形仪表",
        default_size: "wide",
        default_title: "系统性能",
        default_subtitle: "",
        badge_color: Color::rgb_u8(52, 199, 89, 1.0),
    },
    GalleryEntry {
        kind: "media",
        name: "媒体播放卡",
        desc: "显示当前曲目和同步歌词，支持桌面切歌",
        default_size: "wide",
        default_title: "正在播放",
        default_subtitle: "",
        badge_color: Color::rgb_u8(255, 45, 85, 1.0),
    },
    GalleryEntry {
        kind: "ai_quota",
        name: "AI 额度监控",
        desc: "实时展示本机 Claude / Codex / AGY 额度与费用",
        default_size: "wide",
        default_title: "AI 额度监控",
        default_subtitle: "",
        badge_color: Color::rgb_u8(175, 82, 222, 1.0),
    },
    GalleryEntry {
        kind: "countdown",
        name: "倒数日",
        desc: "重要目标日期倒计时卡片",
        default_size: "small",
        default_title: "",
        default_subtitle: "",
        badge_color: Color::rgb_u8(255, 149, 0, 1.0),
    },
    GalleryEntry {
        kind: "todo",
        name: "待办清单",
        desc: "桌面直接勾选、删除、清理已完成，支持重要标记与进度条",
        default_size: "wide",
        default_title: "今日待办",
        default_subtitle: "! 优先处理核心任务\n点击「+ 新建待办」快速添加\n喝水休息 5 分钟",
        badge_color: Color::rgb_u8(48, 209, 88, 1.0),
    },
    GalleryEntry {
        kind: "note",
        name: "备忘录",
        desc: "经典黄顶 macOS 桌面便签，双击编辑、右键改尺寸与配色",
        default_size: "wide",
        default_title: "桌面备忘录",
        default_subtitle: "双击卡片或右键即可自由编辑\n支持中文输入、换行与粘贴",
        badge_color: Color::rgb_u8(245, 194, 48, 1.0),
    },
    GalleryEntry {
        kind: "weather",
        name: "实时天气",
        desc: "自动定位或自定义任意城市实时天气，双击切换城市",
        default_size: "small",
        default_title: "自动定位",
        default_subtitle: "",
        badge_color: Color::rgb_u8(50, 173, 230, 1.0),
    },
    GalleryEntry {
        kind: "battery",
        name: "电池与外设",
        desc: "macOS 四环风格：本机电池、蓝牙与 2.4G 无线键鼠/耳机/手柄电量",
        default_size: "wide",
        default_title: "电池与外设",
        default_subtitle: "",
        badge_color: Color::rgb_u8(52, 199, 89, 1.0),
    },
];

#[derive(Clone)]
enum GalHit {
    Close,
    Select(usize),
    SetSize(&'static str),
    AddNow,
}

/// Native GPU-Rendered Liquid-Glass Widget Gallery ("小组件库"):
/// Browse all 9 widget types with live real-time Direct2D preview, pick 1×1 or 2×1 size,
/// and click「+ 添加到桌面」to customize your Desktop Widget Deck instantly.
pub struct WidgetGalleryView {
    pub win: ComposedWindow,
    pub open: bool,
    pub opened_at: Option<Instant>,
    selected: usize,
    chosen_size: String,
    hits: Vec<(RectF, GalHit)>,
    hover_pos: Option<(f32, f32)>,
    last_hover_idx: Option<usize>,
    dragging: bool,
    drag_offset: (f32, f32),
    last_drag_paint: Instant,
    last_added: Option<(&'static str, Instant)>,
    pub dirty: bool,
}

impl WidgetGalleryView {
    const W: i32 = 660;
    const H: i32 = 468;

    pub fn new(screen_w: i32, screen_h: i32) -> anyhow::Result<Self> {
        let mut win = ComposedWindow::new(
            "MacDesk 小组件库",
            WindowSpec {
                x: 0,
                y: 0,
                width: Self::W,
                height: Self::H,
                topmost: true,
                no_activate: false,
                accept_drops: false,
                desktop_layer: false,
            },
        )?;
        let dpi = win.dpi_scale.max(0.5);
        let pw = (Self::W as f32 * dpi).round() as i32;
        let ph = (Self::H as f32 * dpi).round() as i32;
        win.set_bounds(
            ((screen_w - pw) / 2).max(0),
            ((screen_h - ph) / 2).max(0),
            Self::W,
            Self::H,
        );
        Ok(Self {
            win,
            open: false,
            opened_at: None,
            selected: 0,
            chosen_size: "small".into(),
            hits: Vec::new(),
            hover_pos: None,
            last_hover_idx: None,
            dragging: false,
            drag_offset: (0.0, 0.0),
            last_drag_paint: Instant::now() - std::time::Duration::from_secs(1),
            last_added: None,
            dirty: false,
        })
    }

    pub fn open_gallery(&mut self) {
        self.open = true;
        self.opened_at = Some(Instant::now());
        self.last_added = None;
        self.chosen_size = GALLERY[self.selected].default_size.into();
        self.dirty = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.opened_at = None;
        self.dragging = false;
        self.hover_pos = None;
        self.last_hover_idx = None;
        self.last_added = None;
        self.win.hide_and_release();
        self.dirty = false;
    }

    pub fn tick(&mut self) {
        if let Some((_, at)) = self.last_added {
            if at.elapsed() >= Duration::from_millis(1500) {
                self.last_added = None;
                self.dirty = true;
            }
        }
    }

    /// Mirrors `WidgetsView::clock_shows_seconds` for the live preview card:
    /// a clock preview at `wide`/`large` renders `:SS` and needs a 1 Hz repaint.
    pub fn preview_shows_seconds(&self) -> bool {
        self.open
            && GALLERY
                .get(self.selected)
                .is_some_and(|g| g.kind == "clock" && self.chosen_size != "small")
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        let (_, at) = self.last_added?;
        let rem = Duration::from_millis(1500).saturating_sub(at.elapsed());
        Some(rem.as_millis().clamp(20, 1500) as u32)
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32, screen_h: i32) {
        self.win.refresh_dpi_scale();
        let dpi = self.win.dpi_scale.max(0.5);
        let pw = (Self::W as f32 * dpi).round() as i32;
        let ph = (Self::H as f32 * dpi).round() as i32;
        self.win.set_bounds(
            ((screen_w - pw) / 2).max(0),
            ((screen_h - ph) / 2).max(0),
            Self::W,
            Self::H,
        );
        if self.open {
            self.dirty = true;
        }
    }

    pub fn contains_screen_point(&self, gx_phys: i32, gy_phys: i32) -> bool {
        if !self.open {
            return false;
        }
        let scale = self.win.dpi_scale.max(0.5);
        let pw = (Self::W as f32 * scale).round() as i32;
        let ph = (Self::H as f32 * scale).round() as i32;
        gx_phys >= self.win.x
            && gx_phys <= self.win.x + pw
            && gy_phys >= self.win.y
            && gy_phys <= self.win.y + ph
    }

    pub fn handle_events(&mut self, actions: &mut Vec<AppAction>) {
        for ev in self.win.drain_events() {
            match ev {
                WindowEvent::CloseRequested | WindowEvent::KeyDown { vk: 0x1B } => self.close(),
                WindowEvent::PointerMove { x, y } => {
                    self.hover_pos = Some((x, y));
                    if self.dragging {
                        let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                        let nx = gx - (self.drag_offset.0 * self.win.dpi_scale).round() as i32;
                        let ny = gy - (self.drag_offset.1 * self.win.dpi_scale).round() as i32;
                        if nx != self.win.x || ny != self.win.y {
                            self.win.set_bounds(nx, ny, Self::W, Self::H);
                            if self.last_drag_paint.elapsed() >= std::time::Duration::from_millis(16) {
                                self.last_drag_paint = Instant::now();
                                self.dirty = true;
                            }
                        }
                    } else {
                        let next = self.hits.iter().position(|(r, _)| r.contains(x, y));
                        if next != self.last_hover_idx {
                            self.last_hover_idx = next;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerLeave => {
                    self.hover_pos = None;
                    if self.last_hover_idx.take().is_some() {
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerUp {
                    button: MouseButton::Left,
                    ..
                } => self.dragging = false,
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    ..
                } => {
                    if let Some((_, hit)) = self.hits.iter().find(|(r, _)| r.contains(x, y)).cloned()
                    {
                        match hit {
                            GalHit::Close => self.close(),
                            GalHit::Select(idx) => {
                                self.selected = idx;
                                self.chosen_size = GALLERY[idx].default_size.into();
                                self.dirty = true;
                            }
                            GalHit::SetSize(sz) => {
                                self.chosen_size = sz.into();
                                self.dirty = true;
                            }
                            GalHit::AddNow => {
                                let g = &GALLERY[self.selected];
                                let (title, subtitle) = g.initial_content(Local::now().year());
                                actions.push(AppAction::WidgetAdd {
                                    kind: g.kind.into(),
                                    size: self.chosen_size.clone(),
                                    title,
                                    subtitle,
                                });
                                // Keep gallery open so users can add multiple widgets smoothly!
                                self.last_added = Some((g.kind, Instant::now()));
                                self.dirty = true;
                            }
                        }
                    } else if y <= 46.0 {
                        self.dragging = true;
                        self.drag_offset = (x, y);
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
        theme: &Theme,
    ) {
        if !self.open {
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }
        if self.opened_at.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(120)) {
            self.win.bring_to_front();
        } else {
            self.win.show();
        }

        let sel = self.selected;
        let chosen_size = self.chosen_size.clone();
        let hover_pos = self.hover_pos;
        let just_added = self
            .last_added
            .is_some_and(|(k, at)| k == GALLERY[sel].kind && at.elapsed() < Duration::from_millis(1500));
        let mut hits = Vec::new();

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| {
            let root = RectF::new(8.0, 8.0, Self::W as f32 - 16.0, Self::H as f32 - 16.0);
            c.draw_liquid_glass(root, 22.0, theme, true);

            // Sidebar (10 widget categories — compact 39.5px pitch fits cleanly inside 452px height)
            let sb = RectF::new(root.x, root.y, 192.0, root.h);
            c.fill_rounded_rect(sb, 22.0, theme.surface_card);
            c.draw_line(sb.right(), root.y + 8.0, sb.right(), root.bottom() - 8.0, theme.glass_divider, 0.8);

            let close_r = RectF::new(sb.x + 14.0, sb.y + 14.0, 14.0, 14.0);
            c.fill_circle(close_r.cx(), close_r.cy(), 6.0, theme.danger);
            hits.push((close_r.inset(-4.0, -4.0), GalHit::Close));
            c.draw_text("小组件库", RectF::new(sb.x + 40.0, sb.y + 10.0, 130.0, 22.0), 14.0, TextWeight::Bold, theme.text, TextAlign::Left);

            for (idx, g) in GALLERY.iter().enumerate() {
                let row = RectF::new(sb.x + 10.0, sb.y + 44.0 + idx as f32 * 39.5, sb.w - 20.0, 34.0);
                let active = idx == sel;
                let hov = hover_pos.is_some_and(|(x, y)| row.contains(x, y));
                if active {
                    c.fill_rounded_rect(row, 10.0, theme.accent);
                } else if hov {
                    c.fill_rounded_rect(row, 10.0, theme.glass_hover);
                }
                c.fill_circle(
                    row.x + 16.0,
                    row.cy(),
                    6.0,
                    if active { Color::rgba(1.0, 1.0, 1.0, 0.92) } else { g.badge_color },
                );
                c.draw_text(
                    g.name,
                    RectF::new(row.x + 30.0, row.y, 100.0, row.h),
                    12.5,
                    if active { TextWeight::SemiBold } else { TextWeight::Medium },
                    if active { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.text },
                    TextAlign::Left,
                );
                let on_desk = cfg.widgets.items.iter().filter(|w| w.kind == g.kind).count();
                if on_desk > 0 {
                    let pill = RectF::new(row.right() - 40.0, row.cy() - 9.0, 34.0, 18.0);
                    c.fill_rounded_rect(
                        pill,
                        9.0,
                        if active {
                            Color::rgba(1.0, 1.0, 1.0, 0.24)
                        } else {
                            theme.success.with_alpha(0.16)
                        },
                    );
                    c.draw_text(
                        &format!("×{on_desk}"),
                        pill,
                        9.8,
                        TextWeight::Bold,
                        if active { Color::rgba(1.0, 1.0, 1.0, 0.96) } else { theme.success },
                        TextAlign::Center,
                    );
                } else {
                    let tag = if g.default_size == "wide" { "2×1" } else { "1×1" };
                    c.draw_text(
                        tag,
                        RectF::new(row.right() - 36.0, row.y, 28.0, row.h),
                        10.0,
                        TextWeight::SemiBold,
                        if active { Color::rgba(1.0, 1.0, 1.0, 0.85) } else { theme.text_tertiary },
                        TextAlign::Right,
                    );
                }
                hits.push((row, GalHit::Select(idx)));
            }

            // Right Live Showcase Stage + Explicit Top-Right Close '×' Button
            let g = &GALLERY[sel];
            let main = RectF::new(sb.right() + 20.0, root.y + 18.0, root.w - sb.w - 40.0, root.h - 36.0);
            c.draw_text(g.name, RectF::new(main.x, main.y, main.w - 40.0, 24.0), 18.0, TextWeight::Bold, theme.text, TextAlign::Left);
            let cls_btn = RectF::new(main.right() - 28.0, main.y, 28.0, 28.0);
            let hov_cls = hover_pos.is_some_and(|(x, y)| cls_btn.contains(x, y));
            c.fill_rounded_rect(cls_btn, 8.0, if hov_cls { theme.danger } else { theme.surface_card });
            c.draw_text("×", cls_btn, 16.0, TextWeight::SemiBold, if hov_cls { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.text }, TextAlign::Center);
            hits.push((cls_btn, GalHit::Close));
            c.draw_text(g.desc, RectF::new(main.x, main.y + 26.0, main.w, 18.0), 12.0, TextWeight::Normal, theme.text_muted, TextAlign::Left);

            // Wallpaper Showcase Stage Backdrop
            let stage = RectF::new(main.x, main.y + 56.0, main.w, 224.0);
            c.fill_gradient_rounded_rect(
                stage,
                18.0,
                Color::rgb_u8(15, 36, 86, 1.0),
                Color::rgb_u8(28, 110, 196, 1.0),
            );
            let (pw, ph) = match chosen_size.as_str() {
                "wide" => (320.0, 148.0),
                "large" => (294.0, 212.0),
                _ => (160.0, 150.0),
            };
            let pv_rect = RectF::new(stage.cx() - pw * 0.5, stage.cy() - ph * 0.5, pw, ph);
            let (title, subtitle) = g.initial_content(Local::now().year());
            let demo_item = WidgetItemConfig {
                id: "preview".into(),
                kind: g.kind.into(),
                size: chosen_size.clone(),
                title,
                subtitle,
                checked_mask: 1,
                x: None,
                y: None,
                accent: String::new(),
                ..Default::default()
            };
            let mut dummy_hits = Vec::new();
            render_widget_card(c, &demo_item, pv_rect, snap, theme, true, None, &mut dummy_hits);

            // Size Selector: 小号 1×1 | 宽幅 2×1 | 大号 2×2
            let sy = stage.bottom() + 22.0;
            c.draw_text("卡片尺寸", RectF::new(main.x, sy, 74.0, 30.0), 12.8, TextWeight::SemiBold, theme.text, TextAlign::Left);
            let s1 = RectF::new(main.x + 80.0, sy, 92.0, 30.0);
            let s2 = RectF::new(main.x + 178.0, sy, 92.0, 30.0);
            let s3 = RectF::new(main.x + 276.0, sy, 92.0, 30.0);
            draw_pill_button(c, s1, "小号 1×1", chosen_size == "small", hover_pos.is_some_and(|(x, y)| s1.contains(x, y)), theme);
            draw_pill_button(c, s2, "宽幅 2×1", chosen_size == "wide", hover_pos.is_some_and(|(x, y)| s2.contains(x, y)), theme);
            draw_pill_button(c, s3, "大号 2×2", chosen_size == "large", hover_pos.is_some_and(|(x, y)| s3.contains(x, y)), theme);
            hits.push((s1, GalHit::SetSize("small")));
            hits.push((s2, GalHit::SetSize("wide")));
            hits.push((s3, GalHit::SetSize("large")));

            // Primary Add Button + Done Button (keeps gallery open for effortless multi-widget picking!)
            let done_w = 78.0f32;
            let add_btn = RectF::new(main.x, main.bottom() - 42.0, main.w - done_w - 8.0, 40.0);
            let done_btn = RectF::new(add_btn.right() + 8.0, main.bottom() - 42.0, done_w, 40.0);
            let add_bg = if just_added { theme.success } else { theme.accent };
            let add_txt = if just_added {
                format!("✓ 已添加「{}」到桌面", g.name)
            } else {
                format!("+ 添加「{}」到桌面", g.name)
            };
            c.fill_rounded_rect(add_btn, 14.0, add_bg);
            c.draw_text(
                &add_txt,
                add_btn,
                13.8,
                TextWeight::Bold,
                Color::rgba(1.0, 1.0, 1.0, 0.98),
                TextAlign::Center,
            );
            hits.push((add_btn, GalHit::AddNow));

            let hov_done = hover_pos.is_some_and(|(x, y)| done_btn.contains(x, y));
            c.fill_rounded_rect(
                done_btn,
                14.0,
                if hov_done { theme.surface_card_hover } else { theme.surface_card },
            );
            c.draw_text("完成", done_btn, 13.0, TextWeight::SemiBold, theme.text, TextAlign::Center);
            hits.push((done_btn, GalHit::Close));
        });

        self.hits = hits;
        self.dirty = false;
    }
}

#[cfg(test)]
mod content_tests {
    use super::*;

    #[test]
    #[ignore = "isolated WARP rendering and repeated gallery opens"]
    fn gallery_and_scaled_widget_frames() -> anyhow::Result<()> {
        let gpu = GpuDevice::new_with_mode(macdesk_gfx::device::RendererMode::Warp)?;
        let cfg = MacDeskConfig::default();
        let snap = AppSnapshot::default();
        let mut view = WidgetGalleryView::new(1920,1080)?;
        for i in 0..50 {
            view.selected = i % GALLERY.len();
            view.open_gallery();
            view.render(&gpu,&cfg,&snap,&Theme::LIGHT);
            assert!(view.win.visible && !view.hits.is_empty());
            view.close();
            assert!(!view.win.visible);
        }
        view.win.set_bounds(0,0,1450,360);
        view.win.show();
        for scale in [1.0,1.5,2.0] {
            for theme in [&Theme::LIGHT,&Theme::DARK] {
                view.win.render(&gpu, |canvas| {
                    canvas.draw_scaled(scale,|c| {
                        c.fill_rounded_rect(RectF::new(0.,0.,720.,172.),0.,theme.surface_card);
                        for (kind,x,width) in [("clock",8.,164.),("weather",184.,164.),("stats",360.,340.)] {
                            let item = WidgetItemConfig { kind:kind.into(), ..Default::default() };
                            render_widget_card(c,&item,RectF::new(x,8.,width,154.),&snap,theme,true,None,&mut vec![]);
                        }
                    });
                    crate::views::island::capture_test_frame(canvas);
                })?;
            }
        }
        view.close();
        Ok(())
    }

    #[test]
    fn countdown_preview_and_creation_use_next_new_year() {
        let entry = GALLERY.iter().find(|g| g.kind == "countdown").unwrap();
        for year in [2026, 2027, 2030] {
            let next = year + 1;
            assert_eq!(entry.initial_content(year), (format!("{next} 元旦"), format!("{next}-01-01")));
        }
    }
}
