use super::*;
use std::sync::mpsc::{self, Receiver, SyncSender};
use windows::Win32::Media::Audio::{
    Endpoints::IAudioMeterInformation, IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia,
    eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};

const MINT: Color = Color::rgb_u8(108, 230, 203, 1.0);

/// One outstanding request at most. CoreAudio activation and reads stay off the UI thread.
/// No recording client or microphone is opened.
struct Meter {
    request: SyncSender<()>,
    samples: Receiver<f32>,
}

impl Meter {
    fn start() -> Option<Self> {
        let (request, rx) = mpsc::sync_channel(1);
        let (tx, samples) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("island-meter".into())
            .spawn(move || unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                let open = || -> windows::core::Result<IAudioMeterInformation> {
                    let devices: IMMDeviceEnumerator =
                        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                    devices
                        .GetDefaultAudioEndpoint(eRender, eMultimedia)?
                        .Activate(CLSCTX_ALL, None)
                };
                if let Ok(meter) = open() {
                    while rx.recv_timeout(Duration::from_millis(850)).is_ok() {
                        let Ok(peak) = meter.GetPeakValue() else {
                            break;
                        };
                        let _ = tx.try_send(peak.clamp(0.0, 1.0));
                    }
                }
                CoUninitialize();
            })
            .ok()?;
        Some(Self { request, samples })
    }
}

#[derive(Default)]
pub(super) struct Motion {
    meter: Option<Meter>,
    retry: Option<Instant>,
    pub due: Option<Instant>,
    last: Option<Instant>,
    pub angle: f32,
    pub bars: [f32; 7],
    pub arrival: Option<Instant>,
    pub lyric_start: Option<Instant>,
    pub previous: String,
    pub accent: Option<Color>,
}

impl Motion {
    pub fn reset_output(&mut self) {
        self.meter = None;
        self.retry = None;
    }
    pub fn accent(&self) -> Color {
        self.accent.unwrap_or(MINT)
    }
    pub fn tick(&mut self, now: Instant, playing: bool, visible: bool) -> bool {
        let transient = visible
            && (self
                .arrival
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(360))
                || self
                    .lyric_start
                    .is_some_and(|t| now.duration_since(t) < Duration::from_millis(240)));
        if !visible || !playing {
            self.reset_output();
            self.bars = [0.; 7];
            self.last = None;
            if !transient {
                return self.due.take().is_some();
            }
        }
        if self.due.is_some_and(|t| t > now) {
            return false;
        }
        self.due = Some(now + Duration::from_millis(if transient { 16 } else { 40 }));
        if playing {
            let elapsed = self
                .last
                .replace(now)
                .map_or(0., |t| now.duration_since(t).as_secs_f32().min(0.12));
            self.angle = (self.angle + elapsed * 0.48) % std::f32::consts::TAU;
            if self.meter.is_none() && self.retry.is_none_or(|t| now >= t) {
                self.meter = Meter::start();
                self.retry = Some(now + Duration::from_secs(3));
            }
            if let Some(m) = &self.meter {
                if let Ok(value) = m.samples.try_recv() {
                    self.bars.rotate_left(1);
                    self.bars[6] = value.sqrt();
                }
                if matches!(
                    m.request.try_send(()),
                    Err(mpsc::TrySendError::Disconnected(_))
                ) {
                    self.meter = None;
                }
            }
        }
        true
    }
}

/// Prefer vivid midtones over letterboxing and white highlights.
pub(super) fn tint(data: &[u8]) -> Option<Color> {
    let mut sum = [0.0f32; 3];
    let mut total = 0.;
    for p in data.chunks_exact(4).step_by(5) {
        if p[3] < 192 {
            continue;
        }
        let rgb = [p[2] as f32 / 255., p[1] as f32 / 255., p[0] as f32 / 255.];
        let high = rgb[0].max(rgb[1]).max(rgb[2]);
        let low = rgb[0].min(rgb[1]).min(rgb[2]);
        let weight = (high - low).powi(2) * high;
        total += weight;
        for i in 0..3 {
            sum[i] += weight * rgb[i];
        }
    }
    if total < 1.0 {
        return None;
    }
    let max = sum[0].max(sum[1]).max(sum[2]);
    let channel = |i: usize| 0.39 + 0.61 * sum[i] / max;
    Some(Color::rgba(channel(0), channel(1), channel(2), 1.))
}

pub(super) fn waveform(
    c: &GlassCanvas<'_>,
    cx: f32,
    cy: f32,
    bars: &[f32; 7],
    accent: Color,
    scale: f32,
) {
    for (i, level) in bars.iter().enumerate() {
        let dx = i as f32 - 3.;
        let h = (3. + level * (18. - dx.abs() * 2.)) * scale;
        c.fill_rounded_rect(
            RectF::new(cx + (dx * 4. - 1.2) * scale, cy - h * 0.5, 2.4 * scale, h),
            1.2 * scale,
            accent,
        );
    }
}

pub(super) fn disc(
    c: &GlassCanvas<'_>,
    bmp: Option<&windows::Win32::Graphics::Direct2D::ID2D1Bitmap1>,
    previous: Option<&windows::Win32::Graphics::Direct2D::ID2D1Bitmap1>,
    fade: f32,
    rect: RectF,
    angle: f32,
    accent: Color,
) {
    let (cx, cy, r) = (rect.cx(), rect.cy(), rect.w / 2.);
    c.fill_circle(cx, cy, r, Color::rgb_u8(20, 22, 30, 1.));
    unsafe {
        let mut old = Default::default();
        c.ctx.GetTransform(&mut old);
        let mut m = old;
        let (sin, cos) = angle.sin_cos();
        m.M11 = cos;
        m.M12 = sin;
        m.M21 = -sin;
        m.M22 = cos;
        m.M31 = cx - cos * cx + sin * cy;
        m.M32 = cy - sin * cx - cos * cy;
        c.ctx.SetTransform(&(m * old));
        if let Some(b) = bmp {
            if let Some(old) = previous { c.draw_bitmap_rounded(old, rect, r, 1.); }
            c.draw_bitmap_rounded(b, rect, r, if previous.is_some() { fade } else { 1. });
        } else {
            for i in 1..=4 {
                c.stroke_circle(
                    cx,
                    cy,
                    r * (0.48 + i as f32 * 0.10),
                    accent.with_alpha(0.19),
                    0.7,
                );
            }
            c.draw_line(
                cx + r * 0.34,
                cy - r * 0.34,
                cx + r * 0.61,
                cy - r * 0.61,
                accent.with_alpha(0.8),
                r * 0.19,
            );
            c.fill_circle(cx, cy, r * 0.39, accent);
            if let Some(old) = previous { c.draw_bitmap_rounded(old, rect, r, 1. - fade); }
        }
        c.ctx.SetTransform(&old);
    }
    c.stroke_circle(cx, cy, r - 0.5, Color::rgba(1., 1., 1., 0.28), 1.);
    c.fill_circle(cx, cy, (r * 0.095).max(1.2), Color::rgb_u8(15, 16, 21, 1.));
}

pub(super) fn headphones(c: &GlassCanvas<'_>, icon: RectF, ink: Color) {
    let (x, y, r) = (icon.cx(), icon.cy(), icon.w * 0.34);
    c.push_clip(RectF::new(icon.x, icon.y, icon.w, icon.h * 0.55));
    c.stroke_circle(x, y, r, ink, 2.);
    c.pop_clip();
    for dx in [-1., 1.] {
        c.fill_rounded_rect(
            RectF::new(x + dx * (r - 1.5) - 2.5, y - 1., 5., r * 0.95),
            2.2,
            ink,
        );
    }
}

pub(super) fn phase(start: Option<Instant>, seconds: f32) -> f32 {
    start.map_or(1., |s| {
        1. - (1. - s.elapsed().as_secs_f32() / seconds)
            .clamp(0., 1.)
            .powi(3)
    })
}

#[cfg(test)]
pub(crate) fn capture(c: &GlassCanvas<'_>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows::Win32::Graphics::Direct2D::*;
    static FRAME: AtomicUsize = AtomicUsize::new(0);
    let Some(dir) = std::env::var_os("MACDESK_ISLAND_FRAMES") else {
        return;
    };
    let idx = FRAME.fetch_add(1, Ordering::Relaxed);
    unsafe {
        let size = c.ctx.GetPixelSize();
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: c.ctx.GetPixelFormat(),
            dpiX: 96.,
            dpiY: 96.,
            bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let staging = c.ctx.CreateBitmap(size, None, 0, &props).unwrap();
        c.ctx.Flush(None, None).unwrap();
        staging.CopyFromRenderTarget(None, c.ctx, None).unwrap();
        let map = staging.Map(D2D1_MAP_OPTIONS_READ).unwrap();
        let pixels = std::slice::from_raw_parts(map.bits, (map.pitch * size.height) as usize);
        let mut data = Vec::new();
        for row in pixels.chunks_exact(map.pitch as usize) {
            data.extend_from_slice(&row[..size.width as usize * 4]);
        }
        staging.Unmap().unwrap();
        assert!(data.chunks_exact(4).any(|p| p[3] > 200));
        std::fs::write(
            Path::new(&dir).join(format!("{idx}-{}-{}.bgra", size.width, size.height)),
            data,
        )
        .unwrap();
    }
}

/// Retain the DirectWrite positions for the current line, including surrogate pairs.
/// A moving clip leaves the shaping and kerning unchanged during each syllable.
#[derive(Default)]
pub(super) struct LyricLayout {
    text: String,
    bounds: Vec<f32>,
    from: f32,
    to: f32,
    start: Option<Instant>,
    line_start: Option<Instant>,
}
impl LyricLayout {
    pub fn draw(
        &mut self,
        c: &GlassCanvas<'_>,
        text: &str,
        r: RectF,
        units: Option<usize>,
        playing: bool,
        accent: Color,
    ) {
        let white = Color::rgba(0.98, 0.98, 1., 0.98);
        let draw = |rect, color| {
            c.draw_text_ex(
                text,
                rect,
                14.,
                TextWeight::Medium,
                color,
                TextAlign::Center,
                false,
                true,
            )
        };
        if text.len() > 1024 {
            draw(r, white);
            return;
        }
        if self.text != text {
            self.text.clear();
            self.text.push_str(text);
            self.bounds = c.text_boundaries(
                text,
                RectF::new(0., 0., 16384., 22.),
                14.,
                TextWeight::Medium,
                false,
                true,
            );
            self.from = 0.;
            self.to = 0.;
            self.line_start = Some(Instant::now());
        }
        let width = self.bounds.last().copied().unwrap_or_default();
        if width < 1.0 {
            draw(r, white);
            return;
        }
        let target = units
            .and_then(|n| self.bounds.get(n))
            .copied()
            .unwrap_or(0.);
        if target != self.to {
            self.from = self.to;
            self.to = target;
            self.start = (playing && target > self.from).then(Instant::now);
        }
        let end = if playing {
            self.from + (self.to - self.from) * phase(self.start, 0.19)
        } else {
            self.to
        };
        let overflow = (width - r.w).max(0.);
        let pan = if units.is_some() {
            (end - r.w * 0.68).clamp(0., overflow)
        } else if playing {
            self.line_start.map_or(0., |t| {
                ((t.elapsed().as_secs_f32() - 0.5) * 47.).clamp(0., overflow)
            })
        } else {
            0.
        };
        let x = if overflow == 0. {
            r.cx() - width * 0.5
        } else {
            r.x - pan
        };
        let rect = RectF::new(x - 2., r.y, width + 4., r.h);
        c.push_clip(r);
        draw(
            rect,
            if units.is_some() {
                Color::rgb_u8(218, 222, 234, 0.89)
            } else {
                white
            },
        );
        if end > 0. {
            c.push_clip(RectF::new(x, r.y, end, r.h));
            draw(rect, accent);
            c.pop_clip();
            let fade = phase(self.start, 0.19);
            if playing && fade < 1.0 {
                c.push_clip(RectF::new(x + (end - 9.).max(0.), r.y, end.min(9.), r.h));
                draw(rect, accent.lerp(white, (1. - fade) * 0.86));
                c.pop_clip();
            }
        }
        c.pop_clip();
    }
}
