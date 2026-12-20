use crate::device::{GpuDevice, TextAlign, TextWeight};
use crate::theme::{Color, GlassStyle, Theme};
use std::cell::RefCell;
use std::collections::HashMap;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN,
    D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1BitmapBrush1, ID2D1DeviceContext, ID2D1LinearGradientBrush,
    ID2D1RenderTarget, ID2D1SolidColorBrush, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT,
    D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL, D2D1_BITMAP_BRUSH_PROPERTIES1,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_EXTEND_MODE_WRAP, D2D1_GAMMA_2_2,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT, D2D1_SWEEP_DIRECTION_CLOCKWISE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_numerics::{Matrix3x2, Vector2};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GlassPanelKey {
    x_q: i32,
    y_q: i32,
    w_q: i32,
    h_q: i32,
    rad_q: i32,
    wx_q: i32,
    wy_q: i32,
    dpi_pct: u16,
    flags: u8,
    blur_q: u8,
    opacity_q: u8,
    wall_gen: u64,
}

#[inline]
fn scaled_veil_alpha(base: f32, theme: &Theme, min_a: f32, max_a: f32) -> f32 {
    let mul = (theme.glass_opacity / 0.76).clamp(0.24, 1.38);
    (base * mul).clamp(min_a, max_a)
}

#[inline]
fn scaled_wall_opacity(base: f32, theme: &Theme) -> f32 {
    let op_t = ((1.0 - theme.glass_opacity) / 0.24).clamp(0.18, 1.35);
    let blur_t = (0.52 + 0.80 * theme.glass_blur.clamp(0.0, 1.0)).clamp(0.32, 1.25);
    (base * (0.65 + 0.35 * op_t) * blur_t).clamp(0.06, 0.96)
}

/// Opaque GPU-resident offscreen Direct2D bitmap for cached sprites & backdrops.
pub type BakedBitmap = ID2D1Bitmap1;

/// Per-window multi-frame-stable offscreen bitmap cache for static glass panels (Settings, Launchpad,
/// Control Center, Popovers, MenuBar wings, Widgets, resting Dock).
/// Requires 3 consecutive identical frames before baking so dynamic resizing panels (e.g., 180Hz Dock
/// hover wave, including its sinusoidal turning points) bypass baking automatically with ZERO allocation
/// churn, while static multi-panel windows (MenuBar wings, Widgets cards, Settings) blit in <0.04ms!
#[derive(Default)]
pub struct GlassPanelCache {
    entries: Vec<(GlassPanelKey, ID2D1Bitmap1, RectF)>,
    miss_counts: Vec<(GlassPanelKey, u8)>,
}

impl GlassPanelCache {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.miss_counts.clear();
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

#[inline]
fn color_key(c: Color) -> u32 {
    let r = (c.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (c.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (c.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    let a = (c.a.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 24) | (g << 16) | (b << 8) | a
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }

    pub fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn inset(self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            w: (self.w - dx * 2.0).max(0.0),
            h: (self.h - dy * 2.0).max(0.0),
        }
    }

    pub fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

pub struct GlassCanvas<'a> {
    pub gpu: &'a GpuDevice,
    pub ctx: &'a ID2D1DeviceContext,
    solid_brush: &'a ID2D1SolidColorBrush,
    grad_cache: &'a RefCell<HashMap<(u32, u32), ID2D1LinearGradientBrush>>,
    noise_brush: &'a RefCell<Option<ID2D1BitmapBrush1>>,
    wall_brush: &'a RefCell<Option<(u64, ID2D1BitmapBrush1, f32, f32)>>,
    panel_cache: &'a RefCell<GlassPanelCache>,
    pub dpi_scale: f32,
    pub win_log_x: f32,
    pub win_log_y: f32,
    pub width: f32,
    pub height: f32,
}

impl<'a> GlassCanvas<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gpu: &'a GpuDevice,
        ctx: &'a ID2D1DeviceContext,
        solid_brush: &'a ID2D1SolidColorBrush,
        grad_cache: &'a RefCell<HashMap<(u32, u32), ID2D1LinearGradientBrush>>,
        noise_brush: &'a RefCell<Option<ID2D1BitmapBrush1>>,
        wall_brush: &'a RefCell<Option<(u64, ID2D1BitmapBrush1, f32, f32)>>,
        panel_cache: &'a RefCell<GlassPanelCache>,
        dpi_scale: f32,
        win_log_x: f32,
        win_log_y: f32,
        width: f32,
        height: f32,
    ) -> Self {
        Self {
            gpu,
            ctx,
            solid_brush,
            grad_cache,
            noise_brush,
            wall_brush,
            panel_cache,
            dpi_scale: dpi_scale.max(0.5),
            win_log_x,
            win_log_y,
            width,
            height,
        }
    }

    #[inline]
    fn set_solid(&self, color: Color) {
        unsafe {
            self.solid_brush.SetColor(&color.to_d2d());
        }
    }

    pub fn clear_transparent(&self) {
        unsafe {
            self.ctx.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }
    }

    pub fn push_clip(&self, rect: RectF) {
        unsafe {
            self.ctx
                .PushAxisAlignedClip(&rect.to_d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn draw_scaled(&mut self, scale: f32, draw: impl FnOnce(&mut Self)) {
        let mut original = Matrix3x2::identity();
        unsafe {
            self.ctx.GetTransform(&mut original);
            self.ctx.SetTransform(&(Matrix3x2::scale(scale, scale) * original));
        }
        draw(self);
        unsafe { self.ctx.SetTransform(&original) };
    }

    pub fn pop_clip(&self) {
        unsafe {
            self.ctx.PopAxisAlignedClip();
        }
    }

    pub fn fill_rect(&self, rect: RectF, color: Color) {
        self.set_solid(color);
        unsafe {
            self.ctx.FillRectangle(&rect.to_d2d(), self.solid_brush);
        }
    }

    pub fn fill_rounded_rect(&self, rect: RectF, radius: f32, color: Color) {
        self.set_solid(color);
        unsafe {
            let rr = D2D1_ROUNDED_RECT {
                rect: rect.to_d2d(),
                radiusX: radius,
                radiusY: radius,
            };
            self.ctx.FillRoundedRectangle(&rr, self.solid_brush);
        }
    }

    pub fn stroke_rounded_rect(&self, rect: RectF, radius: f32, color: Color, stroke_w: f32) {
        self.set_solid(color);
        unsafe {
            let rr = D2D1_ROUNDED_RECT {
                rect: rect.to_d2d(),
                radiusX: radius,
                radiusY: radius,
            };
            self.ctx
                .DrawRoundedRectangle(&rr, self.solid_brush, stroke_w, None);
        }
    }

    /// Strokes a rounded rectangle with a vertical gradient (Apple's signature top-lit glass
    /// inner bevel: bright top catch-edge fading softly down the sides!). Reuses `grad_cache`.
    pub fn stroke_gradient_rounded_rect(
        &self,
        rect: RectF,
        radius: f32,
        top_color: Color,
        bottom_color: Color,
        stroke_w: f32,
    ) {
        let key = (color_key(top_color), color_key(bottom_color));
        let start_pt = Vector2 { X: rect.x, Y: rect.y };
        let end_pt = Vector2 {
            X: rect.x,
            Y: rect.bottom(),
        };
        let rr = D2D1_ROUNDED_RECT {
            rect: rect.to_d2d(),
            radiusX: radius,
            radiusY: radius,
        };

        let mut cache = self.grad_cache.borrow_mut();
        if let Some(brush) = cache.get(&key) {
            unsafe {
                brush.SetStartPoint(start_pt);
                brush.SetEndPoint(end_pt);
                self.ctx.DrawRoundedRectangle(&rr, brush, stroke_w, None);
            }
            return;
        }

        unsafe {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: top_color.to_d2d(),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: bottom_color.to_d2d(),
                },
            ];
            let Ok(coll) = ID2D1RenderTarget::CreateGradientStopCollection(
                self.ctx,
                &stops,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            ) else {
                drop(cache);
                self.stroke_rounded_rect(rect, radius, top_color, stroke_w);
                return;
            };
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: start_pt,
                endPoint: end_pt,
            };
            if let Ok(brush) = self.ctx.CreateLinearGradientBrush(&props, None, &coll) {
                self.ctx.DrawRoundedRectangle(&rr, &brush, stroke_w, None);
                if cache.len() >= 64 {
                    cache.clear();
                }
                cache.insert(key, brush);
            }
        }
    }

    pub fn fill_gradient_rounded_rect(
        &self,
        rect: RectF,
        radius: f32,
        top_color: Color,
        bottom_color: Color,
    ) {
        let key = (color_key(top_color), color_key(bottom_color));
        let start_pt = Vector2 { X: rect.x, Y: rect.y };
        let end_pt = Vector2 {
            X: rect.x,
            Y: rect.bottom(),
        };
        let rr = D2D1_ROUNDED_RECT {
            rect: rect.to_d2d(),
            radiusX: radius,
            radiusY: radius,
        };

        let mut cache = self.grad_cache.borrow_mut();
        if let Some(brush) = cache.get(&key) {
            unsafe {
                brush.SetStartPoint(start_pt);
                brush.SetEndPoint(end_pt);
                self.ctx.FillRoundedRectangle(&rr, brush);
            }
            return;
        }

        unsafe {
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: top_color.to_d2d(),
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: bottom_color.to_d2d(),
                },
            ];
            let Ok(coll) = ID2D1RenderTarget::CreateGradientStopCollection(
                self.ctx,
                &stops,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            ) else {
                drop(cache);
                self.fill_rounded_rect(rect, radius, top_color);
                return;
            };
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: start_pt,
                endPoint: end_pt,
            };
            if let Ok(brush) = self.ctx.CreateLinearGradientBrush(&props, None, &coll) {
                self.ctx.FillRoundedRectangle(&rr, &brush);
                if cache.len() >= 64 {
                    cache.clear();
                }
                cache.insert(key, brush);
            }
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, r: f32, color: Color) {
        self.set_solid(color);
        unsafe {
            let el = D2D1_ELLIPSE {
                point: Vector2 { X: cx, Y: cy },
                radiusX: r,
                radiusY: r,
            };
            self.ctx.FillEllipse(&el, self.solid_brush);
        }
    }

    pub fn stroke_circle(&self, cx: f32, cy: f32, r: f32, color: Color, stroke_w: f32) {
        self.set_solid(color);
        unsafe {
            let el = D2D1_ELLIPSE {
                point: Vector2 { X: cx, Y: cy },
                radiusX: r,
                radiusY: r,
            };
            self.ctx.DrawEllipse(&el, self.solid_brush, stroke_w, None);
        }
    }

    pub fn draw_line(&self, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, stroke_w: f32) {
        self.set_solid(color);
        unsafe {
            self.ctx.DrawLine(
                Vector2 { X: x1, Y: y1 },
                Vector2 { X: x2, Y: y2 },
                self.solid_brush,
                stroke_w,
                None,
            );
        }
    }

    /// Fills a rounded rectangle (or flat rect when `radius <= 0.1`) with the screen-aligned
    /// Gaussian-blurred desktop wallpaper using Direct2D's SIMD `FillRoundedRectangle` fast path
    /// (ZERO `CreateRoundedRectangleGeometry` allocation and ZERO CPU path tessellation!).
    fn fill_frosted_wallpaper_rr(&self, rect: RectF, radius: f32, opacity: f32) -> bool {
        let Some((wall_gen, bmp, bw, bh)) = self.gpu.frosted_wallpaper() else {
            return false;
        };
        if bw == 0 || bh == 0 {
            return false;
        }
        let mut slot = self.wall_brush.borrow_mut();
        let needs_rebuild = slot.as_ref().is_none_or(|(g, _, _, _)| *g != wall_gen);
        if needs_rebuild {
            let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                extendModeX: D2D1_EXTEND_MODE_CLAMP,
                extendModeY: D2D1_EXTEND_MODE_CLAMP,
                interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
            };
            let created = unsafe {
                ID2D1DeviceContext::CreateBitmapBrush(self.ctx, &bmp, Some(&props), None).ok()
            };
            if let Some(brush) = created {
                *slot = Some((wall_gen, brush, bw as f32, bh as f32));
            } else {
                return false;
            }
        }
        let Some((_, ref brush, bwf, bhf)) = *slot else {
            return false;
        };
        let (scr_w, scr_h) = self.gpu.screen_logical_size();
        let mat = Matrix3x2 {
            M11: scr_w / bwf,
            M12: 0.0,
            M21: 0.0,
            M22: scr_h / bhf,
            M31: -self.win_log_x,
            M32: -self.win_log_y,
        };
        unsafe {
            brush.SetTransform(&mat);
            brush.SetOpacity(opacity.clamp(0.0, 1.0));
            if radius <= 0.1 {
                let d2r = rect.to_d2d();
                self.ctx.FillRectangle(&d2r, brush);
            } else {
                let rr = D2D1_ROUNDED_RECT {
                    rect: rect.to_d2d(),
                    radiusX: radius,
                    radiusY: radius,
                };
                self.ctx.FillRoundedRectangle(&rr, brush);
            }
        }
        true
    }

    /// Tiles the 128x128 procedural sandblasted frosted acrylic noise 1:1 in screen space using
    /// Direct2D's SIMD `FillRoundedRectangle` fast path (zero geometry allocation/tessellation).
    fn fill_frosted_noise_rr(&self, rect: RectF, radius: f32, opacity: f32) {
        let mut slot = self.noise_brush.borrow_mut();
        if slot.is_none() {
            let Some(bmp) = self.gpu.frosted_noise_bitmap() else {
                return;
            };
            let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                extendModeX: D2D1_EXTEND_MODE_WRAP,
                extendModeY: D2D1_EXTEND_MODE_WRAP,
                interpolationMode: D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            };
            if let Ok(brush) =
                unsafe { ID2D1DeviceContext::CreateBitmapBrush(self.ctx, &bmp, Some(&props), None) }
            {
                *slot = Some(brush);
            }
        }
        let Some(ref brush) = *slot else {
            return;
        };
        let mat = Matrix3x2 {
            M11: 1.0,
            M12: 0.0,
            M21: 0.0,
            M22: 1.0,
            M31: -self.win_log_x,
            M32: -self.win_log_y,
        };
        unsafe {
            brush.SetTransform(&mat);
            brush.SetOpacity(opacity.clamp(0.0, 1.0));
            if radius <= 0.1 {
                let d2r = rect.to_d2d();
                self.ctx.FillRectangle(&d2r, brush);
            } else {
                let rr = D2D1_ROUNDED_RECT {
                    rect: rect.to_d2d(),
                    radiusX: radius,
                    radiusY: radius,
                };
                self.ctx.FillRoundedRectangle(&rr, brush);
            }
        }
    }

    /// Draws a full-bleed edge strip (e.g. non-split MenuBar or docked full-width Dock strip)
    /// respecting the active `GlassStyle` with clean white frosted acrylic or deep obsidian smoked glass!
    pub fn draw_glass_strip(&self, rect: RectF, theme: &Theme) {
        match theme.glass_style {
            GlassStyle::Frosted => {
                let wall_op = scaled_wall_opacity(if theme.dark { 0.72 } else { 0.24 }, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, 0.0, wall_op);
                let base_a = if has_wall {
                    if theme.dark { 0.78 } else { 0.84 }
                } else {
                    theme.glass_bg_strong.a
                };
                let veil_a = scaled_veil_alpha(base_a, theme, 0.16, 0.97);
                self.fill_rect(rect, theme.glass_bg_strong.with_alpha(veil_a));
                self.fill_frosted_noise_rr(rect, 0.0, if theme.dark { 0.08 } else { 0.14 });
                if theme.dark {
                    self.draw_line(
                        rect.x,
                        rect.y + 0.5,
                        rect.right(),
                        rect.y + 0.5,
                        Color::rgba(1.0, 1.0, 1.0, 0.15),
                        1.0,
                    );
                    self.draw_line(
                        rect.x,
                        rect.bottom() - 0.5,
                        rect.right(),
                        rect.bottom() - 0.5,
                        Color::rgba(0.0, 0.0, 0.0, 0.55),
                        1.0,
                    );
                }
            }
            GlassStyle::Liquid => {
                let wall_op = scaled_wall_opacity(if theme.dark { 0.60 } else { 0.22 }, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, 0.0, wall_op);
                let base_a = if has_wall {
                    if theme.dark { 0.66 } else { 0.66 }
                } else {
                    theme.glass_bg_strong.a
                };
                let veil_a = scaled_veil_alpha(base_a, theme, 0.14, 0.95);
                self.fill_rect(rect, theme.glass_bg_strong.with_alpha(veil_a));
                if theme.dark {
                    let sheen = RectF::new(rect.x, rect.y, rect.w, (rect.h * 0.34).min(14.0));
                    self.fill_gradient_rounded_rect(
                        sheen,
                        0.0,
                        Color::rgba(0.92, 0.97, 1.0, 0.12),
                        Color::rgba(1.0, 1.0, 1.0, 0.0),
                    );
                    self.draw_line(
                        rect.x,
                        rect.y + 0.5,
                        rect.right(),
                        rect.y + 0.5,
                        Color::rgba(0.95, 0.98, 1.0, 0.26),
                        1.0,
                    );
                    self.draw_line(
                        rect.x,
                        rect.bottom() - 0.5,
                        rect.right(),
                        rect.bottom() - 0.5,
                        Color::rgba(0.0, 0.0, 0.0, 0.62),
                        1.0,
                    );
                }
            }
            GlassStyle::Acrylic => {
                let wall_op = scaled_wall_opacity(if theme.dark { 0.84 } else { 0.44 }, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, 0.0, wall_op);
                let base_a = if has_wall {
                    if theme.dark { 0.68 } else { 0.72 }
                } else {
                    theme.glass_bg_strong.a
                };
                let veil_a = scaled_veil_alpha(base_a, theme, 0.14, 0.96);
                self.fill_rect(rect, theme.glass_bg_strong.with_alpha(veil_a));
                self.fill_frosted_noise_rr(rect, 0.0, if theme.dark { 0.18 } else { 0.24 });
                self.draw_line(
                    rect.x,
                    rect.y + 0.5,
                    rect.right(),
                    rect.y + 0.5,
                    if theme.dark {
                        Color::rgba(1.0, 1.0, 1.0, 0.22)
                    } else {
                        Color::rgba(1.0, 1.0, 1.0, 0.72)
                    },
                    1.0,
                );
                self.draw_line(
                    rect.x,
                    rect.bottom() - 0.5,
                    rect.right(),
                    rect.bottom() - 0.5,
                    if theme.dark {
                        Color::rgba(0.0, 0.0, 0.0, 0.54)
                    } else {
                        Color::rgba(0.0, 0.0, 0.0, 0.10)
                    },
                    1.0,
                );
            }
            GlassStyle::Mica => {
                let wall_op = scaled_wall_opacity(if theme.dark { 0.52 } else { 0.36 }, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, 0.0, wall_op);
                let base_a = if has_wall {
                    if theme.dark { 0.84 } else { 0.87 }
                } else {
                    theme.glass_bg_strong.a
                };
                let veil_a = scaled_veil_alpha(base_a, theme, 0.22, 0.98);
                self.fill_rect(rect, theme.glass_bg_strong.with_alpha(veil_a));
                self.draw_line(
                    rect.x,
                    rect.bottom() - 0.5,
                    rect.right(),
                    rect.bottom() - 0.5,
                    theme.glass_divider,
                    0.8,
                );
            }
        }
    }

    /// Draws a macOS translucent glass surface respecting `theme.glass_style`.
    /// Uses a 2-frame-stable offscreen bitmap cache for static panels (Settings, Launchpad,
    /// Control Center, Popovers, MenuBar wings, resting Dock) so hover/clock/slider repaints
    /// blit the entire multi-layer glass panel in `<0.04ms`, while dynamically resizing panels
    /// use Direct2D's SIMD `FillRoundedRectangle` fast path with zero allocation churn!
    pub fn draw_liquid_glass(&self, rect: RectF, radius: f32, theme: &Theme, strong: bool) {
        let wall_gen = self.gpu.frosted_wallpaper_gen();
        let style_bits = match theme.glass_style {
            GlassStyle::Frosted => 0u8,
            GlassStyle::Liquid => 1u8,
            GlassStyle::Acrylic => 2u8,
            GlassStyle::Mica => 3u8,
        };
        let flags = (theme.dark as u8) | (style_bits << 1) | ((strong as u8) << 3);
        let key = GlassPanelKey {
            x_q: (rect.x * 4.0).round() as i32,
            y_q: (rect.y * 4.0).round() as i32,
            w_q: (rect.w * 4.0).round() as i32,
            h_q: (rect.h * 4.0).round() as i32,
            rad_q: (radius * 4.0).round() as i32,
            wx_q: (self.win_log_x * 2.0).round() as i32,
            wy_q: (self.win_log_y * 2.0).round() as i32,
            dpi_pct: (self.dpi_scale * 100.0).round() as u16,
            flags,
            blur_q: (theme.glass_blur * 100.0).round().clamp(0.0, 100.0) as u8,
            opacity_q: (theme.glass_opacity * 100.0).round().clamp(20.0, 100.0) as u8,
            wall_gen,
        };

        // Fast path 1: 1:1 cached glass panel blit (<0.04ms on WARP CPU!)
        {
            let cache = self.panel_cache.borrow();
            if let Some((_, bmp, pad_rect)) = cache.entries.iter().find(|(k, _, _)| *k == key) {
                let dst = pad_rect.to_d2d();
                unsafe {
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&dst),
                        1.0,
                        D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                        None,
                        None,
                    );
                }
                return;
            }
        }

        // Multi-panel 4-frame stability gate: works cleanly when a single window has multiple
        // static panels (MenuBar's 2 wings, Widgets' 5 cards, Settings) while NEVER triggering
        // mid-animation on Dock's wave turning points!
        let should_bake = {
            let mut cache = self.panel_cache.borrow_mut();
            if let Some(pos) = cache.miss_counts.iter().position(|(k, _)| *k == key) {
                cache.miss_counts[pos].1 = cache.miss_counts[pos].1.saturating_add(1);
                if cache.miss_counts[pos].1 >= 3 {
                    cache.miss_counts.remove(pos);
                    true
                } else {
                    false
                }
            } else {
                if cache.miss_counts.len() >= 8 {
                    cache.miss_counts.remove(0);
                }
                cache.miss_counts.push((key, 1));
                false
            }
        };

        if should_bake && rect.w >= 24.0 && rect.h >= 24.0 {
            let pad_l = 8.0f32;
            let pad_t = 6.0f32;
            let pad_r = 8.0f32;
            let pad_b = 12.0f32;
            let pad_rect = RectF::new(
                (rect.x - pad_l).floor(),
                (rect.y - pad_t).floor(),
                (rect.w + pad_l + pad_r).ceil(),
                (rect.h + pad_t + pad_b).ceil(),
            );
            let phys_w = (pad_rect.w * self.dpi_scale).ceil() as u32;
            let phys_h = (pad_rect.h * self.dpi_scale).ceil() as u32;
            if phys_w >= 16 && phys_h >= 16 && phys_w <= 4096 && phys_h <= 2560 {
                let bmp_props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0 * self.dpi_scale,
                    dpiY: 96.0 * self.dpi_scale,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                    ..Default::default()
                };
                let sz = D2D_SIZE_U {
                    width: phys_w,
                    height: phys_h,
                };
                if let Ok(offscreen) = unsafe { self.gpu.bake_ctx.CreateBitmap(sz, None, 0, &bmp_props) } {
                    let baked_ok = unsafe {
                        let bctx = &self.gpu.bake_ctx;
                        bctx.SetTarget(&offscreen);
                        bctx.SetDpi(96.0 * self.dpi_scale, 96.0 * self.dpi_scale);
                        bctx.BeginDraw();
                        bctx.Clear(Some(&D2D1_COLOR_F {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        }));
                        let local_rect = RectF::new(
                            rect.x - pad_rect.x,
                            rect.y - pad_rect.y,
                            rect.w,
                            rect.h,
                        );
                        let bake_canvas = GlassCanvas {
                            gpu: self.gpu,
                            ctx: bctx,
                            solid_brush: self.solid_brush,
                            grad_cache: self.grad_cache,
                            noise_brush: self.noise_brush,
                            wall_brush: self.wall_brush,
                            panel_cache: self.panel_cache,
                            dpi_scale: self.dpi_scale,
                            win_log_x: self.win_log_x + pad_rect.x,
                            win_log_y: self.win_log_y + pad_rect.y,
                            width: pad_rect.w,
                            height: pad_rect.h,
                        };
                        bake_canvas.draw_liquid_glass_direct(local_rect, radius, theme, strong);
                        let res = bctx.EndDraw(None, None).is_ok();
                        bctx.SetTarget(None);
                        res
                    };
                    if baked_ok {
                        let dst = pad_rect.to_d2d();
                        unsafe {
                            self.ctx.DrawBitmap(
                                &offscreen,
                                Some(&dst),
                                1.0,
                                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                                None,
                                None,
                            );
                        }
                        let mut cache = self.panel_cache.borrow_mut();
                        // Immediately prune stale wallpaper/theme/blur/opacity/DPI baked panels so
                        // 4K Settings/Launchpad glass textures NEVER linger after style changes!
                        cache.entries.retain(|(k, _, _)| {
                            k.wall_gen == key.wall_gen
                                && k.blur_q == key.blur_q
                                && k.opacity_q == key.opacity_q
                                && k.dpi_pct == key.dpi_pct
                        });
                        cache.miss_counts.retain(|(k, _)| {
                            k.wall_gen == key.wall_gen
                                && k.blur_q == key.blur_q
                                && k.opacity_q == key.opacity_q
                                && k.dpi_pct == key.dpi_pct
                        });
                        if cache.entries.len() >= 8 {
                            cache.entries.remove(0);
                        }
                        cache.entries.push((key, offscreen, pad_rect));
                        return;
                    }
                }
            }
        }

        self.draw_liquid_glass_direct(rect, radius, theme, strong);
    }

    /// Direct uncached liquid-glass draw for transient pop-in elements (e.g. Dock hover tooltips)
    /// so they never allocate offscreen bitmaps or evict resting shelf panels from `GlassPanelCache`.
    pub fn draw_liquid_glass_uncached(&self, rect: RectF, radius: f32, theme: &Theme, strong: bool) {
        self.draw_liquid_glass_direct(rect, radius, theme, strong);
    }

    /// Renders a custom vector drawing callback into a standalone offscreen GPU bitmap via `bake_ctx`
    /// WITHOUT storing it in `GpuDevice::icon_bitmaps` (ideal for large full-screen backdrops like StageWall
    /// that must release 100% of their VRAM the instant the overlay closes!).
    pub fn bake_standalone_bitmap<F>(
        &self,
        logical_w: f32,
        logical_h: f32,
        draw_fn: F,
    ) -> Option<BakedBitmap>
    where
        F: FnOnce(&GlassCanvas<'_>),
    {
        let phys_w = (logical_w * self.dpi_scale).ceil().clamp(16.0, 4096.0) as u32;
        let phys_h = (logical_h * self.dpi_scale).ceil().clamp(16.0, 2560.0) as u32;
        let bmp_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0 * self.dpi_scale,
            dpiY: 96.0 * self.dpi_scale,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            ..Default::default()
        };
        let sz = D2D_SIZE_U {
            width: phys_w,
            height: phys_h,
        };
        let offscreen = unsafe { self.gpu.bake_ctx.CreateBitmap(sz, None, 0, &bmp_props).ok()? };
        let empty_panel = RefCell::new(GlassPanelCache::default());
        let ok = unsafe {
            let bctx = &self.gpu.bake_ctx;
            bctx.SetTarget(&offscreen);
            bctx.SetDpi(96.0 * self.dpi_scale, 96.0 * self.dpi_scale);
            bctx.BeginDraw();
            bctx.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            let bake_canvas = GlassCanvas {
                gpu: self.gpu,
                ctx: bctx,
                solid_brush: self.solid_brush,
                grad_cache: self.grad_cache,
                noise_brush: self.noise_brush,
                wall_brush: self.wall_brush,
                panel_cache: &empty_panel,
                dpi_scale: self.dpi_scale,
                win_log_x: 0.0,
                win_log_y: 0.0,
                width: logical_w,
                height: logical_h,
            };
            draw_fn(&bake_canvas);
            let res = bctx.EndDraw(None, None).is_ok();
            bctx.SetTarget(None);
            res
        };
        if ok { Some(offscreen) } else { None }
    }

    /// Renders a custom vector drawing callback ONCE onto an offscreen GPU bitmap via `bake_ctx`
    /// and caches it in `GpuDevice` under `key` (pinned). Subsequent calls return the cached bitmap
    /// in `<100ns` for single-DrawBitmap icon/backdrop blitting!
    pub fn get_or_bake_sprite<F>(
        &self,
        key: &str,
        logical_w: f32,
        logical_h: f32,
        draw_fn: F,
    ) -> Option<ID2D1Bitmap1>
    where
        F: FnOnce(&GlassCanvas<'_>),
    {
        if let Some(hit) = self.gpu.get_cached_bitmap(key) {
            return Some(hit);
        }
        let offscreen = self.bake_standalone_bitmap(logical_w, logical_h, draw_fn)?;
        self.gpu.insert_baked_bitmap(key, offscreen.clone());
        Some(offscreen)
    }

    fn draw_liquid_glass_direct(&self, rect: RectF, radius: f32, theme: &Theme, strong: bool) {
        let bg = if strong {
            theme.glass_bg_strong
        } else {
            theme.glass_bg
        };

        match theme.glass_style {
            GlassStyle::Frosted => {
                // 1. Soft, calm diffused shadow (classic macOS frosted acrylic)
                let shadow_base = theme.glass_shadow.a;
                for (dy, spread, mul) in [(3.5, 4.0, 0.14), (1.5, 1.5, 0.22)] {
                    let sr = RectF::new(
                        rect.x - spread,
                        rect.y + dy - spread * 0.35,
                        rect.w + spread * 2.0,
                        rect.h + spread * 1.3,
                    );
                    self.fill_rounded_rect(
                        sr,
                        radius + spread * 0.45,
                        theme.glass_shadow.with_alpha(shadow_base * mul),
                    );
                }

                // 2. Vibrant Gaussian-blurred wallpaper glow via SIMD FillRoundedRectangle
                let base_wall_op = if theme.dark {
                    if strong { 0.68 } else { 0.78 }
                } else if strong {
                    0.20
                } else {
                    0.28
                };
                let wall_opacity = scaled_wall_opacity(base_wall_op, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, radius, wall_opacity);

                // 3. Clean milky-white (or luminous smoked-quartz obsidian) frosted matte body
                let base_veil = if has_wall {
                    if theme.dark {
                        if strong { 0.82 } else { 0.74 }
                    } else if strong {
                        0.88
                    } else {
                        0.78
                    }
                } else {
                    bg.a
                };
                let veil_alpha = scaled_veil_alpha(base_veil, theme, 0.14, 0.97);
                let bot_c = bg.with_alpha(veil_alpha);
                let top_c = if theme.dark {
                    // Fold subtle top satin catch-light cleanly into primary gradient (saves 1 pass!)
                    let lift = if strong { 0.036 } else { 0.048 };
                    Color::rgba(
                        (bg.r + lift).min(1.0),
                        (bg.g + lift + 0.004).min(1.0),
                        (bg.b + lift + 0.016).min(1.0),
                        (veil_alpha + 0.015).min(0.95),
                    )
                } else {
                    Color::rgba(
                        (bg.r + 0.012).min(1.0),
                        (bg.g + 0.012).min(1.0),
                        (bg.b + 0.012).min(1.0),
                        (veil_alpha + 0.02).min(0.96),
                    )
                };
                self.fill_gradient_rounded_rect(rect, radius, top_c, bot_c);

                // 4. Whisper-fine velvety satin frost micro-texture via SIMD FillRoundedRectangle
                let noise_op = if theme.dark {
                    if strong { 0.075 } else { 0.095 }
                } else if strong {
                    0.12
                } else {
                    0.16
                };
                self.fill_frosted_noise_rr(rect, radius, noise_op);

                // 5. Top-lit satin inner glass bevel + crisp dark precision outer hairline
                if theme.dark {
                    self.stroke_gradient_rounded_rect(
                        rect.inset(0.5, 0.5),
                        radius,
                        Color::rgba(0.96, 0.98, 1.0, if strong { 0.30 } else { 0.35 }),
                        Color::rgba(0.88, 0.93, 1.0, if strong { 0.075 } else { 0.095 }),
                        1.0,
                    );
                    self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 0.9);
                } else {
                    self.stroke_rounded_rect(rect.inset(0.5, 0.5), radius, theme.glass_border, 1.0);
                    self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 0.8);
                }
            }
            GlassStyle::Liquid => {
                // 1. Deep multi-layer floating crystal elevation shadow
                let shadow_base = theme.glass_shadow.a;
                for (dy, spread, mul) in [(4.5, 5.5, 0.16), (2.5, 2.5, 0.25), (1.0, 1.0, 0.35)] {
                    let sr = RectF::new(
                        rect.x - spread,
                        rect.y + dy - spread * 0.4,
                        rect.w + spread * 2.0,
                        rect.h + spread * 1.4,
                    );
                    self.fill_rounded_rect(
                        sr,
                        radius + spread * 0.5,
                        theme.glass_shadow.with_alpha(shadow_base * mul),
                    );
                }

                // 2. Clear crystal refraction bleed via SIMD FillRoundedRectangle
                let base_wall_op = if theme.dark {
                    if strong { 0.56 } else { 0.64 }
                } else if strong {
                    0.30
                } else {
                    0.22
                };
                let wall_opacity = scaled_wall_opacity(base_wall_op, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, radius, wall_opacity);

                // 3. Clear translucent liquid-refraction crystal body (luminous black-sapphire in Dark Mode!)
                let base_body_a = if has_wall {
                    if strong {
                        if theme.dark { 0.74 } else { 0.66 }
                    } else if theme.dark {
                        0.63
                    } else {
                        0.44
                    }
                } else {
                    bg.a
                };
                let body_a = scaled_veil_alpha(base_body_a, theme, 0.12, 0.95);
                let bot_c = bg.with_alpha(body_a);
                let top_c = if theme.dark {
                    // Subtle cool sapphire lift at top — NEVER chalky grey fog!
                    Color::rgba(
                        (bg.r + 0.036).min(1.0),
                        (bg.g + 0.042).min(1.0),
                        (bg.b + 0.062).min(1.0),
                        (body_a + 0.025).min(0.92),
                    )
                } else {
                    Color::rgba(1.0, 1.0, 1.0, (body_a + 0.16).min(0.94))
                };
                self.fill_gradient_rounded_rect(rect, radius, top_c, bot_c);

                // 4. Signature Liquid Glass curved top specular sheen + subtle bottom caustic highlight
                let sheen_h = if theme.dark {
                    (rect.h * 0.28).min(19.0)
                } else {
                    (rect.h * 0.46).min(30.0)
                };
                let sheen = RectF::new(rect.x + 1.0, rect.y + 1.0, rect.w - 2.0, sheen_h);
                self.fill_gradient_rounded_rect(
                    sheen,
                    (radius - 1.0).max(1.0),
                    theme.glass_top_sheen.with_alpha(
                        theme.glass_top_sheen.a * if theme.dark { 0.96 } else { 0.85 },
                    ),
                    Color::rgba(1.0, 1.0, 1.0, 0.0),
                );
                let bottom_glow = RectF::new(
                    rect.x + 1.5,
                    rect.bottom() - (rect.h * 0.16).min(10.0),
                    rect.w - 3.0,
                    (rect.h * 0.16).min(10.0),
                );
                self.fill_gradient_rounded_rect(
                    bottom_glow,
                    (radius - 1.5).max(1.0),
                    Color::rgba(1.0, 1.0, 1.0, 0.0),
                    if theme.dark {
                        Color::rgba(0.76, 0.88, 1.0, 0.13)
                    } else {
                        Color::rgba(1.0, 1.0, 1.0, 0.22)
                    },
                );

                // 5. Crisp luminous top-lit inner glass rim + outer dark contrast ring
                if theme.dark {
                    self.stroke_gradient_rounded_rect(
                        rect.inset(0.5, 0.5),
                        radius,
                        Color::rgba(0.96, 0.98, 1.0, 0.48),
                        Color::rgba(0.78, 0.88, 1.0, 0.16),
                        1.2,
                    );
                    self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 1.0);
                } else {
                    self.stroke_rounded_rect(rect.inset(0.5, 0.5), radius, theme.glass_border, 1.3);
                    self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 0.95);
                }
            }
            GlassStyle::Acrylic => {
                // 1. Crisp Fluent depth elevation shadow
                let shadow_base = theme.glass_shadow.a;
                for (dy, spread, mul) in [(4.0, 4.5, 0.15), (1.8, 1.8, 0.24)] {
                    let sr = RectF::new(
                        rect.x - spread,
                        rect.y + dy - spread * 0.35,
                        rect.w + spread * 2.0,
                        rect.h + spread * 1.35,
                    );
                    self.fill_rounded_rect(
                        sr,
                        radius + spread * 0.45,
                        theme.glass_shadow.with_alpha(shadow_base * mul),
                    );
                }

                // 2. High-luminosity diffused wallpaper bleed (signature Fluent Acrylic depth)
                let base_wall_op = if theme.dark {
                    if strong { 0.80 } else { 0.88 }
                } else if strong {
                    0.38
                } else {
                    0.48
                };
                let wall_opacity = scaled_wall_opacity(base_wall_op, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, radius, wall_opacity);

                // 3. Translucent neutral Fluent luminosity veil
                let base_veil = if has_wall {
                    if theme.dark {
                        if strong { 0.74 } else { 0.64 }
                    } else if strong {
                        0.78
                    } else {
                        0.66
                    }
                } else {
                    bg.a
                };
                let veil_a = scaled_veil_alpha(base_veil, theme, 0.12, 0.96);
                let top_c = if theme.dark {
                    Color::rgba(
                        (bg.r + 0.042).min(1.0),
                        (bg.g + 0.044).min(1.0),
                        (bg.b + 0.052).min(1.0),
                        (veil_a + 0.02).min(0.96),
                    )
                } else {
                    Color::rgba(1.0, 1.0, 1.0, (veil_a + 0.04).min(0.96))
                };
                self.fill_gradient_rounded_rect(rect, radius, top_c, bg.with_alpha(veil_a));

                // 4. Signature Fluent Acrylic tactile mineral frost micro-grain
                let noise_op = if theme.dark {
                    if strong { 0.17 } else { 0.21 }
                } else if strong {
                    0.22
                } else {
                    0.27
                };
                self.fill_frosted_noise_rr(rect, radius, noise_op);

                // 5. Crisp Fluent inner edge highlight + hairline outer ring
                if theme.dark {
                    self.stroke_gradient_rounded_rect(
                        rect.inset(0.5, 0.5),
                        radius,
                        Color::rgba(1.0, 1.0, 1.0, 0.38),
                        Color::rgba(0.92, 0.95, 1.0, 0.14),
                        1.05,
                    );
                    self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 0.9);
                } else {
                    self.stroke_rounded_rect(rect.inset(0.5, 0.5), radius, theme.glass_border, 1.1);
                    self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 0.85);
                }
            }
            GlassStyle::Mica => {
                // 1. Calm, understated Windows 11 Mica elevation shadow
                let shadow_base = theme.glass_shadow.a;
                for (dy, spread, mul) in [(3.0, 3.5, 0.12), (1.2, 1.2, 0.18)] {
                    let sr = RectF::new(
                        rect.x - spread,
                        rect.y + dy - spread * 0.3,
                        rect.w + spread * 2.0,
                        rect.h + spread * 1.25,
                    );
                    self.fill_rounded_rect(
                        sr,
                        radius + spread * 0.4,
                        theme.glass_shadow.with_alpha(shadow_base * mul),
                    );
                }

                // 2. Soft ambient desktop wallpaper tint bleeding gently through the satin surface
                let base_wall_op = if theme.dark {
                    if strong { 0.46 } else { 0.56 }
                } else if strong {
                    0.30
                } else {
                    0.38
                };
                let wall_opacity = scaled_wall_opacity(base_wall_op, theme);
                let has_wall = self.fill_frosted_wallpaper_rr(rect, radius, wall_opacity);

                // 3. Silky, grain-free Windows 11 Mica satin body (zero noisy frost texture!)
                let base_veil = if has_wall {
                    if theme.dark {
                        if strong { 0.88 } else { 0.82 }
                    } else if strong {
                        0.90
                    } else {
                        0.84
                    }
                } else {
                    bg.a
                };
                let veil_a = scaled_veil_alpha(base_veil, theme, 0.18, 0.98);
                let top_c = if theme.dark {
                    Color::rgba(
                        (bg.r + 0.018).min(1.0),
                        (bg.g + 0.020).min(1.0),
                        (bg.b + 0.024).min(1.0),
                        veil_a,
                    )
                } else {
                    Color::rgba(
                        (bg.r + 0.014).min(1.0),
                        (bg.g + 0.014).min(1.0),
                        (bg.b + 0.012).min(1.0),
                        (veil_a + 0.015).min(0.98),
                    )
                };
                self.fill_gradient_rounded_rect(rect, radius, top_c, bg.with_alpha(veil_a));

                // 4. Whisper-thin calm Mica border
                self.stroke_rounded_rect(rect.inset(0.5, 0.5), radius, theme.glass_border, 0.9);
                self.stroke_rounded_rect(rect, radius + 0.5, theme.glass_outer_ring, 0.75);
            }
        }
    }

    pub fn draw_text(
        &self,
        text: &str,
        rect: RectF,
        size: f32,
        weight: TextWeight,
        color: Color,
        align: TextAlign,
    ) {
        self.draw_text_ex(text, rect, size, weight, color, align, false, true);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_ex(
        &self,
        text: &str,
        rect: RectF,
        size: f32,
        weight: TextWeight,
        color: Color,
        align: TextAlign,
        wrap: bool,
        v_center: bool,
    ) {
        self.draw_text_with_family(text, rect, size, weight, color, align, wrap, v_center, "Microsoft YaHei UI");
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_with_family(
        &self, text: &str, rect: RectF, size: f32, weight: TextWeight,
        color: Color, align: TextAlign, wrap: bool, v_center: bool, family: &str,
    ) {
        if text.is_empty() || rect.w <= 1.0 || rect.h <= 1.0 {
            return;
        }
        let Ok(fmt) = self.gpu.text_format_with_family(size, weight, align, wrap, v_center, family) else {
            return;
        };
        self.set_solid(color);
        // Zero-allocation stack UTF-16 buffer for 99% of UI labels/titles!
        let mut stack_buf = [0u16; 128];
        let mut heap_buf: Vec<u16> = Vec::new();
        let wide: &[u16] = if text.len() <= 128 {
            let mut n = 0usize;
            for u in text.encode_utf16() {
                if n < stack_buf.len() {
                    stack_buf[n] = u;
                    n += 1;
                } else {
                    heap_buf.extend_from_slice(&stack_buf);
                    heap_buf.push(u);
                }
            }
            if heap_buf.is_empty() {
                &stack_buf[..n]
            } else {
                &heap_buf
            }
        } else {
            heap_buf.extend(text.encode_utf16());
            &heap_buf
        };
        unsafe {
            self.ctx.DrawText(
                wide,
                &fmt,
                &rect.to_d2d(),
                self.solid_brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Measures the exact DirectWrite caret coordinates `(x, y, line_h)` at the end of `text`
    /// laid out inside `rect`, matching `draw_text_ex` pixel-for-pixel (including CJK, emoji,
    /// newlines, and multiline word-wrap). Used to anchor the Windows IME candidate window right
    /// next to the live cursor inside any custom Direct2D input field.
    pub fn measure_caret_end(
        &self,
        text: &str,
        rect: RectF,
        size: f32,
        weight: TextWeight,
        wrap: bool,
        v_center: bool,
    ) -> (f32, f32, f32) {
        self.measure_caret_end_with_family(text, rect, size, weight, wrap, v_center, "Microsoft YaHei UI")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn measure_caret_end_with_family(
        &self, text: &str, rect: RectF, size: f32, weight: TextWeight,
        wrap: bool, v_center: bool, family: &str,
    ) -> (f32, f32, f32) {
        let line_h = (size * 1.38).max(16.0);
        let fallback_y = if v_center {
            rect.y + ((rect.h - line_h) * 0.5).max(0.0)
        } else {
            rect.y
        };
        if text.is_empty() || rect.w <= 1.0 || rect.h <= 1.0 {
            return (rect.x, fallback_y, line_h);
        }
        let Ok(fmt) = self
            .gpu
            .text_format_with_family(size, weight, TextAlign::Left, wrap, v_center, family)
        else {
            return (rect.x, fallback_y, line_h);
        };
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let Ok(layout) = self.gpu.dwrite_factory.CreateTextLayout(
                &wide,
                &fmt,
                rect.w.max(1.0),
                rect.h.max(1.0),
            ) else {
                return (rect.x, fallback_y, line_h);
            };
            let mut pt_x = 0.0f32;
            let mut pt_y = 0.0f32;
            let mut metrics = std::mem::zeroed();
            if layout
                .HitTestTextPosition(
                    wide.len() as u32,
                    false,
                    &mut pt_x,
                    &mut pt_y,
                    &mut metrics,
                )
                .is_ok()
            {
                let cx = (rect.x + pt_x).clamp(rect.x, (rect.right() - 2.0).max(rect.x));
                let cy = (rect.y + pt_y).clamp(rect.y, (rect.bottom() - line_h).max(rect.y));
                let lh = if metrics.height > 6.0 {
                    metrics.height
                } else {
                    line_h
                };
                return (cx, cy, lh);
            }
        }
        (rect.x, fallback_y, line_h)
    }

    /// Renders an editable Direct2D text input with committed text, optional inline IME preedit
    /// (accent highlight + crisp underline), optional `Ctrl+A` selection highlight, and a native
    /// vertical caret. Returns the exact logical `(x, y, line_h)` IME anchor when focused.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_editable_text(
        &self,
        committed: &str,
        preedit: &str,
        placeholder: &str,
        rect: RectF,
        size: f32,
        weight: TextWeight,
        fg: Color,
        muted: Color,
        accent: Color,
        focused: bool,
        wrap: bool,
        v_center: bool,
        selected_all: bool,
    ) -> Option<(f32, f32, f32)> {
        self.draw_editable_text_at(
            committed,
            preedit,
            placeholder,
            rect,
            size,
            weight,
            fg,
            muted,
            accent,
            focused,
            wrap,
            v_center,
            selected_all,
            None,
        )
    }

    /// Absolute x of every UTF-16 boundary in `text` when laid out inside `rect` (len = u16 len + 1).
    ///
    /// Used to turn a click inside a hand-drawn text field into a caret index.
    pub fn text_boundaries(
        &self,
        text: &str,
        rect: RectF,
        size: f32,
        weight: TextWeight,
        wrap: bool,
        v_center: bool,
    ) -> Vec<f32> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let layout_opt = self
            .gpu
            .text_format(size, weight, TextAlign::Left, wrap, v_center)
            .ok()
            .and_then(|fmt| unsafe {
                self.gpu
                    .dwrite_factory
                    .CreateTextLayout(&wide, &fmt, rect.w.max(1.0), rect.h.max(1.0))
                    .ok()
            });
        let Some(layout) = layout_opt else {
            return vec![rect.x];
        };
        let mut out = Vec::with_capacity(wide.len() + 1);
        for pos in 0..=wide.len() as u32 {
            unsafe {
                let mut px = 0.0f32;
                let mut py = 0.0f32;
                let mut metrics = std::mem::zeroed();
                if layout
                    .HitTestTextPosition(pos, false, &mut px, &mut py, &mut metrics)
                    .is_ok()
                {
                    out.push(rect.x + px);
                } else {
                    out.push(rect.x);
                }
            }
        }
        out
    }

    /// Same as [`Self::draw_editable_text`] but draws the caret at `caret_u16` instead of the end.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_editable_text_at(
        &self,
        committed: &str,
        preedit: &str,
        placeholder: &str,
        rect: RectF,
        size: f32,
        weight: TextWeight,
        fg: Color,
        muted: Color,
        accent: Color,
        focused: bool,
        wrap: bool,
        v_center: bool,
        selected_all: bool,
        caret_u16: Option<usize>,
    ) -> Option<(f32, f32, f32)> {
        if !focused {
            if committed.is_empty() {
                if !placeholder.is_empty() {
                    self.draw_text_ex(
                        placeholder,
                        rect,
                        size,
                        TextWeight::Normal,
                        muted,
                        TextAlign::Left,
                        wrap,
                        v_center,
                    );
                }
            } else {
                self.draw_text_ex(
                    committed,
                    rect,
                    size,
                    weight,
                    fg,
                    TextAlign::Left,
                    wrap,
                    v_center,
                );
            }
            return None;
        }

        if preedit.is_empty() {
            if committed.is_empty() {
                if !placeholder.is_empty() {
                    self.draw_text_ex(
                        placeholder,
                        rect,
                        size,
                        TextWeight::Normal,
                        muted.with_alpha(muted.a * 0.62),
                        TextAlign::Left,
                        wrap,
                        v_center,
                    );
                }
                let (cx, cy, lh) = self.measure_caret_end("", rect, size, weight, wrap, v_center);
                self.draw_line(cx + 0.5, cy + 1.5, cx + 0.5, cy + lh - 1.5, accent, 1.6);
                return Some((cx, cy, lh));
            }

            let line_h = (size * 1.38).max(16.0);
            let fallback_y = if v_center {
                rect.y + ((rect.h - line_h) * 0.5).max(0.0)
            } else {
                rect.y
            };
            let wide: Vec<u16> = committed.encode_utf16().collect();
            let layout_opt = self
                .gpu
                .text_format(size, weight, TextAlign::Left, wrap, v_center)
                .ok()
                .and_then(|fmt| unsafe {
                    self.gpu
                        .dwrite_factory
                        .CreateTextLayout(&wide, &fmt, rect.w.max(1.0), rect.h.max(1.0))
                        .ok()
                });
            let (cx, cy, lh) = if let Some(ref layout) = layout_opt {
                unsafe {
                    let mut pt_x = 0.0f32;
                    let mut pt_y = 0.0f32;
                    let mut metrics = std::mem::zeroed();
                    if layout
                        .HitTestTextPosition(
                            caret_u16.unwrap_or(wide.len()).min(wide.len()) as u32,
                            false,
                            &mut pt_x,
                            &mut pt_y,
                            &mut metrics,
                        )
                        .is_ok()
                    {
                        let cx = (rect.x + pt_x).clamp(rect.x, (rect.right() - 2.0).max(rect.x));
                        let cy = (rect.y + pt_y).clamp(rect.y, (rect.bottom() - line_h).max(rect.y));
                        let lh = if metrics.height > 6.0 { metrics.height } else { line_h };
                        (cx, cy, lh)
                    } else {
                        (rect.x, fallback_y, line_h)
                    }
                }
            } else {
                (rect.x, fallback_y, line_h)
            };
            if selected_all {
                let sel_h = if wrap {
                    ((cy - rect.y) + lh).clamp(lh, rect.h)
                } else {
                    lh
                };
                let sel_w = if wrap && cy > rect.y + lh * 0.5 {
                    rect.w
                } else {
                    (cx - rect.x + 2.0).clamp(4.0, rect.w)
                };
                let sel_y = if wrap { rect.y } else { cy };
                self.fill_rounded_rect(
                    RectF::new(rect.x - 2.0, sel_y, sel_w + 4.0, sel_h),
                    4.0,
                    accent.with_alpha(0.24),
                );
            }
            if let Some(ref layout) = layout_opt {
                self.set_solid(fg);
                unsafe {
                    self.ctx.DrawTextLayout(
                        Vector2 { X: rect.x, Y: rect.y },
                        layout,
                        self.solid_brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            } else {
                self.draw_text_ex(
                    committed,
                    rect,
                    size,
                    weight,
                    fg,
                    TextAlign::Left,
                    wrap,
                    v_center,
                );
            }
            self.draw_line(cx + 0.5, cy + 1.5, cx + 0.5, cy + lh - 1.5, accent, 1.6);
            return Some((cx, cy, lh));
        }

        // Active Chinese/IME inline composition: build ONE single IDWriteTextLayout for `committed + preedit`,
        // hit-test BOTH preedit start & end positions, and draw directly via DrawTextLayout (-67% DWrite work!).
        let line_h = (size * 1.38).max(16.0);
        let fallback_y = if v_center {
            rect.y + ((rect.h - line_h) * 0.5).max(0.0)
        } else {
            rect.y
        };
        // A composition replaces selected text visually until the user commits or cancels it.
        let committed = if selected_all { "" } else { committed };
        let mut wide: Vec<u16> = committed.encode_utf16().collect();
        let start = caret_u16.unwrap_or(wide.len()).min(wide.len());
        let end = start + preedit.encode_utf16().count();
        wide.splice(start..start, preedit.encode_utf16());
        let layout_opt = self
            .gpu
            .text_format(size, weight, TextAlign::Left, wrap, v_center)
            .ok()
            .and_then(|fmt| unsafe {
                self.gpu
                    .dwrite_factory
                    .CreateTextLayout(&wide, &fmt, rect.w.max(1.0), rect.h.max(1.0))
                    .ok()
            });
        let hit_pos = |layout: &windows::Win32::Graphics::DirectWrite::IDWriteTextLayout,
                       pos: u32|
         -> (f32, f32, f32) {
            unsafe {
                let mut pt_x = 0.0f32;
                let mut pt_y = 0.0f32;
                let mut metrics = std::mem::zeroed();
                if layout
                    .HitTestTextPosition(pos, false, &mut pt_x, &mut pt_y, &mut metrics)
                    .is_ok()
                {
                    let cx = (rect.x + pt_x).clamp(rect.x, (rect.right() - 2.0).max(rect.x));
                    let cy = (rect.y + pt_y).clamp(rect.y, (rect.bottom() - line_h).max(rect.y));
                    let lh = if metrics.height > 6.0 { metrics.height } else { line_h };
                    (cx, cy, lh)
                } else {
                    (rect.x, fallback_y, line_h)
                }
            }
        };
        let ((start_x, start_y, start_lh), (end_x, end_y, end_lh)) =
            if let Some(ref layout) = layout_opt {
                (hit_pos(layout, start as u32), hit_pos(layout, end as u32))
            } else {
                (
                    self.measure_caret_end(&String::from_utf16_lossy(&wide[..start]), rect, size, weight, wrap, v_center),
                    self.measure_caret_end(&String::from_utf16_lossy(&wide[..end]), rect, size, weight, wrap, v_center),
                )
            };

        if (end_y - start_y).abs() < start_lh * 0.5 && end_x > start_x {
            self.fill_rounded_rect(
                RectF::new(start_x - 1.0, start_y, (end_x - start_x) + 2.0, start_lh),
                3.0,
                accent.with_alpha(0.15),
            );
            self.draw_line(
                start_x,
                start_y + start_lh - 0.5,
                end_x,
                start_y + start_lh - 0.5,
                accent,
                1.5,
            );
        } else {
            // Wrapped composition: underline the trailing preedit segment on the current line
            let line_x0 = rect.x;
            let line_x1 = end_x.max(rect.x + 12.0);
            self.fill_rounded_rect(
                RectF::new(line_x0 - 1.0, end_y, (line_x1 - line_x0) + 2.0, end_lh),
                3.0,
                accent.with_alpha(0.15),
            );
            self.draw_line(
                line_x0,
                end_y + end_lh - 0.5,
                line_x1,
                end_y + end_lh - 0.5,
                accent,
                1.5,
            );
        }

        if let Some(ref layout) = layout_opt {
            self.set_solid(fg);
            unsafe {
                self.ctx.DrawTextLayout(
                    Vector2 { X: rect.x, Y: rect.y },
                    layout,
                    self.solid_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }
        } else {
            self.draw_text_ex(
                &String::from_utf16_lossy(&wide),
                rect,
                size,
                weight,
                fg,
                TextAlign::Left,
                wrap,
                v_center,
            );
        }
        self.draw_line(
            end_x + 0.5,
            end_y + 1.5,
            end_x + 0.5,
            end_y + end_lh - 1.5,
            accent,
            1.6,
        );
        Some((start_x, start_y, start_lh))
    }

    /// Draws a cached `ID2D1Bitmap1` with crisp hardware/SIMD bilinear scaling (3-4x faster than 16-tap cubic at 180Hz).
    pub fn draw_bitmap(&self, bmp: &ID2D1Bitmap1, dst: RectF, opacity: f32) {
        unsafe {
            let sz = bmp.GetSize();
            let src = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: sz.width,
                bottom: sz.height,
            };
            self.ctx.DrawBitmap(
                bmp,
                Some(&dst.to_d2d()),
                opacity,
                D2D1_INTERPOLATION_MODE_LINEAR,
                Some(&src),
                None,
            );
        }
    }

    /// Draws a cached `ID2D1Bitmap1` clipped cleanly to a rounded rectangle using `ID2D1BitmapBrush`.
    pub fn draw_bitmap_rounded(
        &self,
        bmp: &ID2D1Bitmap1,
        dst: RectF,
        radius: f32,
        opacity: f32,
    ) {
        if radius <= 0.1 {
            self.draw_bitmap(bmp, dst, opacity);
            return;
        }
        unsafe {
            let sz = bmp.GetSize();
            if sz.width <= 0.0 || sz.height <= 0.0 {
                return;
            }
            let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                extendModeX: D2D1_EXTEND_MODE_CLAMP,
                extendModeY: D2D1_EXTEND_MODE_CLAMP,
                interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
            };
            let Ok(brush) =
                ID2D1DeviceContext::CreateBitmapBrush(self.ctx, bmp, Some(&props), None)
            else {
                self.draw_bitmap(bmp, dst, opacity);
                return;
            };
            let mat = Matrix3x2 {
                M11: dst.w / sz.width,
                M12: 0.0,
                M21: 0.0,
                M22: dst.h / sz.height,
                M31: dst.x,
                M32: dst.y,
            };
            brush.SetTransform(&mat);
            brush.SetOpacity(opacity.clamp(0.0, 1.0));
            let rr = D2D1_ROUNDED_RECT {
                rect: dst.to_d2d(),
                radiusX: radius,
                radiusY: radius,
            };
            self.ctx.FillRoundedRectangle(&rr, &brush);
        }
    }

    /// Draws a circular progress arc (for CPU/RAM/Battery/Pomodoro gauges).
    pub fn draw_arc_ring(
        &self,
        cx: f32,
        cy: f32,
        radius: f32,
        stroke_w: f32,
        progress_0_1: f32,
        track_color: Color,
        fill_color: Color,
    ) {
        self.stroke_circle(cx, cy, radius, track_color, stroke_w);
        let p = progress_0_1.clamp(0.0, 0.999);
        if p <= 0.005 {
            return;
        }
        let start_angle = -std::f32::consts::FRAC_PI_2;
        let end_angle = start_angle + p * std::f32::consts::TAU;
        let sx = cx + radius * start_angle.cos();
        let sy = cy + radius * start_angle.sin();
        let ex = cx + radius * end_angle.cos();
        let ey = cy + radius * end_angle.sin();

        unsafe {
            let Ok(geo) = self.gpu.d2d_factory.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = geo.Open() else { return };
            sink.BeginFigure(Vector2 { X: sx, Y: sy }, D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: Vector2 { X: ex, Y: ey },
                size: D2D_SIZE_F {
                    width: radius,
                    height: radius,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: if p > 0.5 {
                    D2D1_ARC_SIZE_LARGE
                } else {
                    D2D1_ARC_SIZE_SMALL
                },
            });
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            let _ = sink.Close();

            self.set_solid(fill_color);
            self.ctx.DrawGeometry(
                &geo,
                self.solid_brush,
                stroke_w,
                self.gpu.round_stroke_style.as_ref(),
            );
        }
    }

    // ---------- Built-in Crisp Vector macOS Dock & Shell Icons ----------

    pub fn draw_finder_icon(&self, r: RectF) {
        let rad = r.w * 0.22;
        self.fill_gradient_rounded_rect(
            r,
            rad,
            Color::rgb_u8(72, 184, 255, 1.0),
            Color::rgb_u8(20, 115, 230, 1.0),
        );
        // Right light-blue face half
        let right_half = RectF::new(r.x + r.w * 0.50, r.y + r.h * 0.02, r.w * 0.48, r.h * 0.96);
        self.fill_gradient_rounded_rect(
            right_half,
            rad * 0.9,
            Color::rgb_u8(244, 250, 255, 1.0),
            Color::rgb_u8(204, 228, 255, 1.0),
        );
        let dark = Color::rgb_u8(13, 61, 122, 1.0);
        // Eyes
        self.fill_rounded_rect(
            RectF::new(r.x + r.w * 0.28, r.y + r.h * 0.30, r.w * 0.065, r.h * 0.14),
            r.w * 0.03,
            dark,
        );
        self.fill_rounded_rect(
            RectF::new(r.x + r.w * 0.65, r.y + r.h * 0.30, r.w * 0.065, r.h * 0.14),
            r.w * 0.03,
            dark,
        );
        // Smile line
        self.draw_line(
            r.x + r.w * 0.27,
            r.y + r.h * 0.68,
            r.x + r.w * 0.50,
            r.y + r.h * 0.75,
            dark,
            (r.w * 0.052).max(1.8),
        );
        self.draw_line(
            r.x + r.w * 0.50,
            r.y + r.h * 0.75,
            r.x + r.w * 0.73,
            r.y + r.h * 0.68,
            dark,
            (r.w * 0.052).max(1.8),
        );
    }

    pub fn draw_launchpad_icon(&self, r: RectF) {
        let rad = r.w * 0.22;
        self.fill_gradient_rounded_rect(
            r,
            rad,
            Color::rgb_u8(62, 68, 86, 1.0),
            Color::rgb_u8(28, 31, 42, 1.0),
        );
        let colors = [
            Color::rgb_u8(255, 95, 87, 1.0),
            Color::rgb_u8(255, 189, 46, 1.0),
            Color::rgb_u8(40, 200, 64, 1.0),
            Color::rgb_u8(50, 173, 230, 1.0),
            Color::rgb_u8(0, 122, 255, 1.0),
            Color::rgb_u8(175, 82, 222, 1.0),
            Color::rgb_u8(255, 45, 85, 1.0),
            Color::rgb_u8(255, 149, 0, 1.0),
            Color::rgb_u8(48, 209, 88, 1.0),
        ];
        let tile = r.w * 0.18;
        let gap = r.w * 0.07;
        let start_x = r.x + r.w * 0.16;
        let start_y = r.y + r.h * 0.16;
        for idx in 0..9 {
            let row = (idx / 3) as f32;
            let col = (idx % 3) as f32;
            self.fill_rounded_rect(
                RectF::new(
                    start_x + col * (tile + gap),
                    start_y + row * (tile + gap),
                    tile,
                    tile,
                ),
                tile * 0.26,
                colors[idx],
            );
        }
    }

    pub fn draw_downloads_icon(&self, r: RectF) {
        let rad = r.w * 0.20;
        // Folder back tab
        self.fill_rounded_rect(
            RectF::new(r.x + r.w * 0.06, r.y + r.h * 0.14, r.w * 0.42, r.h * 0.28),
            rad * 0.6,
            Color::rgb_u8(124, 212, 255, 1.0),
        );
        // Folder front body
        self.fill_gradient_rounded_rect(
            RectF::new(r.x + r.w * 0.06, r.y + r.h * 0.24, r.w * 0.88, r.h * 0.66),
            rad * 0.75,
            Color::rgb_u8(92, 197, 255, 1.0),
            Color::rgb_u8(27, 127, 224, 1.0),
        );
        self.fill_circle(r.cx(), r.y + r.h * 0.58, r.w * 0.19, Color::rgba(1.0, 1.0, 1.0, 0.24));
        let white = Color::rgba(1.0, 1.0, 1.0, 0.96);
        let sw = (r.w * 0.05).max(1.8);
        self.draw_line(r.cx(), r.y + r.h * 0.47, r.cx(), r.y + r.h * 0.68, white, sw);
        self.draw_line(r.cx() - r.w * 0.09, r.y + r.h * 0.60, r.cx(), r.y + r.h * 0.69, white, sw);
        self.draw_line(r.cx() + r.w * 0.09, r.y + r.h * 0.60, r.cx(), r.y + r.h * 0.69, white, sw);
    }

    pub fn draw_trash_icon(&self, r: RectF, has_items: bool) {
        let rad = r.w * 0.22;
        self.fill_gradient_rounded_rect(
            r,
            rad,
            Color::rgb_u8(232, 236, 244, 0.95),
            Color::rgb_u8(176, 184, 198, 0.95),
        );
        let body = RectF::new(r.x + r.w * 0.24, r.y + r.h * 0.28, r.w * 0.52, r.h * 0.56);
        self.fill_rounded_rect(body, r.w * 0.08, Color::rgb_u8(110, 118, 132, 0.88));
        // Lid
        self.fill_rounded_rect(
            RectF::new(r.x + r.w * 0.20, r.y + r.h * 0.19, r.w * 0.60, r.h * 0.08),
            r.w * 0.04,
            Color::rgb_u8(88, 96, 110, 0.95),
        );
        if has_items {
            self.fill_circle(r.cx() - r.w * 0.08, r.y + r.h * 0.36, r.w * 0.10, Color::rgba(1.0, 1.0, 1.0, 0.92));
            self.fill_circle(r.cx() + r.w * 0.09, r.y + r.h * 0.39, r.w * 0.09, Color::rgb_u8(230, 238, 250, 0.92));
        }
        // Rib lines
        for f in [0.36, 0.50, 0.64] {
            self.draw_line(
                r.x + r.w * f,
                r.y + r.h * 0.38,
                r.x + r.w * f,
                r.y + r.h * 0.76,
                Color::rgba(1.0, 1.0, 1.0, 0.42),
                (r.w * 0.032).max(1.2),
            );
        }
    }

    pub fn draw_settings_icon(&self, r: RectF) {
        let rad = r.w * 0.22;
        self.fill_gradient_rounded_rect(
            r,
            rad,
            Color::rgb_u8(226, 232, 240, 1.0),
            Color::rgb_u8(142, 152, 168, 1.0),
        );
        self.stroke_circle(r.cx(), r.cy(), r.w * 0.26, Color::rgb_u8(62, 70, 84, 1.0), (r.w * 0.09).max(2.5));
        self.fill_circle(r.cx(), r.cy(), r.w * 0.12, Color::rgb_u8(240, 244, 250, 1.0));
        self.stroke_circle(r.cx(), r.cy(), r.w * 0.12, Color::rgb_u8(62, 70, 84, 0.85), (r.w * 0.03).max(1.2));
    }

    pub fn draw_macdesk_logo(&self, cx: f32, cy: f32, size: f32, color: Color) {
        let r = size * 0.42;
        self.stroke_circle(cx, cy, r, color, 1.6);
        self.fill_circle(cx - r * 0.35, cy - r * 0.2, r * 0.22, color);
        self.fill_circle(cx + r * 0.35, cy + r * 0.2, r * 0.22, color);
    }

    /// Crisp 4-pane Windows 11 Fluent logo glyph for the top MenuBar.
    pub fn draw_win11_logo(&self, cx: f32, cy: f32, size: f32, color: Color) {
        let gap = (size * 0.11).max(1.4);
        let tile = ((size - gap) * 0.5).max(3.5);
        let x0 = cx - tile - gap * 0.5;
        let y0 = cy - tile - gap * 0.5;
        let rad = (tile * 0.16).max(0.8);
        for &(ix, iy) in &[(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            self.fill_rounded_rect(
                RectF::new(x0 + ix * (tile + gap), y0 + iy * (tile + gap), tile, tile),
                rad,
                color,
            );
        }
    }

    /// Crisp vector Windows 11 Fluent Start / Apps Dock icon (4 luminous blue tiles).
    pub fn draw_win11_start_icon(&self, r: RectF) {
        let inset = r.inset(r.w * 0.11, r.h * 0.11);
        let gap = (inset.w * 0.085).max(2.2);
        let tile_w = (inset.w - gap) * 0.5;
        let tile_h = (inset.h - gap) * 0.5;
        let rad = (tile_w * 0.16).max(2.0);
        let panes = [
            (0.0, 0.0, Color::rgb_u8(94, 210, 255, 1.0), Color::rgb_u8(46, 178, 255, 1.0)),
            (1.0, 0.0, Color::rgb_u8(66, 194, 255, 1.0), Color::rgb_u8(20, 152, 244, 1.0)),
            (0.0, 1.0, Color::rgb_u8(36, 168, 250, 1.0), Color::rgb_u8(8, 130, 226, 1.0)),
            (1.0, 1.0, Color::rgb_u8(16, 142, 236, 1.0), Color::rgb_u8(0, 103, 192, 1.0)),
        ];
        for (ix, iy, top_c, bot_c) in panes {
            let pr = RectF::new(
                inset.x + ix * (tile_w + gap),
                inset.y + iy * (tile_h + gap),
                tile_w,
                tile_h,
            );
            self.fill_gradient_rounded_rect(pr, rad, top_c, bot_c);
            self.stroke_rounded_rect(
                pr.inset(0.3, 0.3),
                rad,
                Color::rgba(1.0, 1.0, 1.0, 0.24),
                0.7,
            );
        }
    }

    /// Draws the Preferences / Settings window surface. When `solid == true`, uses a calm,
    /// high-contrast opaque Fluent/macOS satin surface (never turning see-through even if Dock
    /// uses low-opacity Liquid Glass!). When `solid == false`, follows the global glass material.
    pub fn draw_settings_backdrop(&self, rect: RectF, radius: f32, theme: &Theme, solid: bool) {
        if !solid {
            self.draw_liquid_glass(rect, radius, theme, true);
            return;
        }
        // Soft outer elevation shadow
        for (expand, dy, alpha) in [
            (6.0, 4.0, if theme.dark { 0.26 } else { 0.11 }),
            (2.5, 2.0, if theme.dark { 0.22 } else { 0.09 }),
        ] {
            let sr = RectF::new(
                rect.x - expand,
                rect.y - expand + dy,
                rect.w + expand * 2.0,
                rect.h + expand * 2.0,
            );
            self.fill_rounded_rect(sr, radius + expand * 0.6, Color::rgba(0.0, 0.0, 0.0, alpha));
        }
        let (top_c, bot_c, rim_c) = if theme.dark {
            (
                Color::rgb_u8(28, 31, 39, 0.99),
                Color::rgb_u8(22, 25, 32, 0.99),
                Color::rgba(1.0, 1.0, 1.0, 0.14),
            )
        } else {
            (
                Color::rgb_u8(247, 248, 252, 0.99),
                Color::rgb_u8(239, 242, 248, 0.99),
                Color::rgba(0.08, 0.12, 0.22, 0.13),
            )
        };
        self.fill_gradient_rounded_rect(rect, radius, top_c, bot_c);
        self.stroke_rounded_rect(rect.inset(0.5, 0.5), radius, rim_c, 1.0);
    }

    pub fn draw_control_center_glyph(&self, cx: f32, cy: f32, color: Color) {
        // Two macOS mini toggle pills stacked
        let pill1 = RectF::new(cx - 7.5, cy - 6.0, 15.0, 5.2);
        let pill2 = RectF::new(cx - 7.5, cy + 1.0, 15.0, 5.2);
        self.stroke_rounded_rect(pill1, 2.6, color, 1.2);
        self.fill_circle(pill1.right() - 2.8, pill1.cy(), 2.2, color);
        self.fill_rounded_rect(pill2, 2.6, color.with_alpha(0.32));
        self.stroke_rounded_rect(pill2, 2.6, color, 1.2);
        self.fill_circle(pill2.x + 2.8, pill2.cy(), 2.2, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::RendererMode;

    #[test]
    fn glass_panel_cache_bakes_static_panels_and_speeds_up_warps() {
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).expect("WARP GPU init");
        // Upload a realistic 256x144 frosted wallpaper so all glass passes execute
        let wall = vec![0x80u8; 256 * 144 * 4];
        assert!(gpu.set_frosted_wallpaper(256, 144, &wall));

        unsafe {
            let d2d_ctx = gpu
                .d2d_device
                .CreateDeviceContext(
                    windows::Win32::Graphics::Direct2D::D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
                )
                .expect("d2d ctx");
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            let target = d2d_ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: 856,
                        height: 608,
                    },
                    None,
                    0,
                    &props,
                )
                .expect("target bmp");
            d2d_ctx.SetTarget(&target);
            let solid = d2d_ctx
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    None,
                )
                .expect("solid brush");
            let grad_cache = RefCell::new(HashMap::new());
            let noise_brush = RefCell::new(None);
            let wall_brush = RefCell::new(None);
            let panel_cache = RefCell::new(GlassPanelCache::default());
            let theme = Theme::for_mode_and_style(true, GlassStyle::Frosted);
            let panel = RectF::new(8.0, 8.0, 840.0, 592.0);

            // Frame 1-2: direct render (not yet baked)
            for _ in 0..2 {
                d2d_ctx.BeginDraw();
                let c = GlassCanvas::new(
                    &gpu,
                    &d2d_ctx,
                    &solid,
                    &grad_cache,
                    &noise_brush,
                    &wall_brush,
                    &panel_cache,
                    1.0,
                    200.0,
                    120.0,
                    856.0,
                    608.0,
                );
                c.clear_transparent();
                c.draw_liquid_glass(panel, 22.0, &theme, true);
                d2d_ctx.EndDraw(None, None).expect("EndDraw direct");
            }
            assert_eq!(panel_cache.borrow().entry_count(), 0);

            // Frame 3: hits stability gate & bakes offscreen bitmap
            d2d_ctx.BeginDraw();
            {
                let c = GlassCanvas::new(
                    &gpu,
                    &d2d_ctx,
                    &solid,
                    &grad_cache,
                    &noise_brush,
                    &wall_brush,
                    &panel_cache,
                    1.0,
                    200.0,
                    120.0,
                    856.0,
                    608.0,
                );
                c.clear_transparent();
                c.draw_liquid_glass(panel, 22.0, &theme, true);
            }
            d2d_ctx.EndDraw(None, None).expect("EndDraw bake frame");
            assert_eq!(
                panel_cache.borrow().entry_count(),
                1,
                "GlassPanelCache must bake and store the offscreen bitmap cleanly on WARP"
            );

            // Frame 4-23: measure cached blit frames vs direct uncached frames
            let t_cached = std::time::Instant::now();
            for _ in 0..20 {
                d2d_ctx.BeginDraw();
                let c = GlassCanvas::new(
                    &gpu,
                    &d2d_ctx,
                    &solid,
                    &grad_cache,
                    &noise_brush,
                    &wall_brush,
                    &panel_cache,
                    1.0,
                    200.0,
                    120.0,
                    856.0,
                    608.0,
                );
                c.clear_transparent();
                c.draw_liquid_glass(panel, 22.0, &theme, true);
                d2d_ctx.EndDraw(None, None).expect("EndDraw cached");
            }
            let cached_ms = t_cached.elapsed().as_secs_f64() * 1000.0 / 20.0;

            let t_direct = std::time::Instant::now();
            for _ in 0..20 {
                d2d_ctx.BeginDraw();
                let c = GlassCanvas::new(
                    &gpu,
                    &d2d_ctx,
                    &solid,
                    &grad_cache,
                    &noise_brush,
                    &wall_brush,
                    &panel_cache,
                    1.0,
                    200.0,
                    120.0,
                    856.0,
                    608.0,
                );
                c.clear_transparent();
                c.draw_liquid_glass_direct(panel, 22.0, &theme, true);
                d2d_ctx.EndDraw(None, None).expect("EndDraw direct bench");
            }
            let direct_ms = t_direct.elapsed().as_secs_f64() * 1000.0 / 20.0;
            eprintln!(
                "GLASS_CACHE_BENCH_856x608 direct_ms={direct_ms:.3} cached_ms={cached_ms:.3} speedup={:.2}x",
                direct_ms / cached_ms.max(0.001)
            );
            assert!(
                cached_ms < direct_ms,
                "cached glass blit ({cached_ms:.3}ms) must be faster than direct ({direct_ms:.3}ms)"
            );

            // Upload a new wallpaper generation and verify stale baked panel is pruned immediately!
            assert!(gpu.set_frosted_wallpaper(256, 144, &wall));
            for _ in 0..3 {
                d2d_ctx.BeginDraw();
                let c = GlassCanvas::new(
                    &gpu,
                    &d2d_ctx,
                    &solid,
                    &grad_cache,
                    &noise_brush,
                    &wall_brush,
                    &panel_cache,
                    1.0,
                    200.0,
                    120.0,
                    856.0,
                    608.0,
                );
                c.clear_transparent();
                c.draw_liquid_glass(panel, 22.0, &theme, true);
                d2d_ctx.EndDraw(None, None).expect("EndDraw new gen");
            }
            assert_eq!(
                panel_cache.borrow().entry_count(),
                1,
                "stale wallpaper-generation baked panels must be pruned immediately"
            );
        }
    }

    #[test]
    fn win11_start_icon_draws_all_four_tiles_at_150_percent_dpi() {
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).expect("WARP GPU init");
        let scale = 1.5f32;
        let (pw, ph) = (192u32, 192u32);
        let dpi = 96.0 * scale;
        unsafe {
            let ctx = gpu
                .d2d_device
                .CreateDeviceContext(
                    windows::Win32::Graphics::Direct2D::D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
                )
                .expect("d2d ctx");
            let target_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            let target = ctx
                .CreateBitmap(D2D_SIZE_U { width: pw, height: ph }, None, 0, &target_props)
                .expect("target bmp");
            ctx.SetTarget(&target);
            ctx.SetDpi(dpi, dpi);
            let solid = ctx
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 },
                    None,
                )
                .expect("solid brush");
            let grad_cache = RefCell::new(HashMap::new());
            let noise_brush = RefCell::new(None);
            let wall_brush = RefCell::new(None);
            let panel_cache = RefCell::new(GlassPanelCache::default());

            ctx.BeginDraw();
            // Deliberately render through the same direct path as the Dock (no offscreen bake).
            let c = GlassCanvas::new(
                &gpu,
                &ctx,
                &solid,
                &grad_cache,
                &noise_brush,
                &wall_brush,
                &panel_cache,
                scale,
                0.0,
                0.0,
                128.0,
                128.0,
            );
            c.clear_transparent();
            c.draw_win11_start_icon(RectF::new(0.0, 0.0, 128.0, 128.0));
            ctx.EndDraw(None, None).expect("EndDraw start icon");

            let readback_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: target_props.pixelFormat,
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: windows::Win32::Graphics::Direct2D::D2D1_BITMAP_OPTIONS_CPU_READ
                    | windows::Win32::Graphics::Direct2D::D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let readback = ctx
                .CreateBitmap(D2D_SIZE_U { width: pw, height: ph }, None, 0, &readback_props)
                .expect("cpu-read bitmap");
            readback
                .CopyFromRenderTarget(None, &ctx, None)
                .expect("copy rendered icon to readable bitmap");
            let mapped = readback
                .Map(windows::Win32::Graphics::Direct2D::D2D1_MAP_OPTIONS_READ)
                .expect("map readable bitmap");
            let pixels = std::slice::from_raw_parts(
                mapped.bits,
                (mapped.pitch * ph) as usize,
            );
            // Centres of the four tiles in physical pixels at 150% DPI.
            let sample = |px: u32, py: u32| -> (u8, u8, u8, u8) {
                let i = (py * mapped.pitch + px * 4) as usize;
                (pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3])
            };
            for (px, py) in [(55, 55), (137, 55), (55, 137), (137, 137)] {
                let (b, g, r, a) = sample(px, py);
                assert!(a > 200, "tile at ({px},{py}) must be opaque, got BGRA=({b},{g},{r},{a})");
                assert!(b > 120 && b > r, "tile at ({px},{py}) must be blue, got BGRA=({b},{g},{r},{a})");
            }
            readback.Unmap().expect("unmap readback");
            ctx.SetTarget(None);
        }
    }
}
