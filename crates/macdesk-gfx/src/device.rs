use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1BitmapBrush1, ID2D1Device, ID2D1DeviceContext,
    ID2D1Factory, ID2D1Factory1, ID2D1LinearGradientBrush, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_CAP_STYLE_ROUND,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectComposition::{DCompositionCreateDevice, IDCompositionDevice};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIDevice3, IDXGIFactory1, IDXGIFactory2,
    DXGI_ADAPTER_FLAG_SOFTWARE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererMode {
    /// Zero hardware GPU drivers (Windows built-in SIMD WARP software D3D11 + DirectComposition):
    /// eliminates dual-GPU driver loading, cross-adapter PCIe copies, and dGPU wakeups on battery!
    Warp,
    /// Software rendering with explicit lower memory use in the shell.
    LowMemory,
    /// Single hardware GPU strictly matched to the adapter that owns the primary desktop monitor
    /// (fixes dual-GPU cross-adapter copies on Optimus/MUX laptops with external displays).
    MatchedHardware,
}

impl RendererMode {
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "warp" | "cpu" | "software" => Some(Self::Warp),
            "low-memory" => Some(Self::LowMemory),
            "hw" | "hardware" | "matched" | "gpu" => Some(Self::MatchedHardware),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextWeight {
    Normal,
    Medium,
    SemiBold,
    Bold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TextFormatKey {
    family: u8,
    /// Quantized to 0.5 DIP steps so 180Hz Dock magnification never leaks unbounded COM TextFormats.
    size_halves: u16,
    weight: TextWeight,
    align: TextAlign,
    wrap: bool,
    v_center: bool,
}

struct IconBitmapEntry {
    bmp: ID2D1Bitmap1,
    /// Uploaded pixel size; `0` for baked sprites. A different size replaces the entry so
    /// DPI-dependent icon requests (96 / 112 / 144 px) never reuse a stale resolution.
    width: u32,
    height: u32,
    last_used: u64,
    pinned: bool,
}

struct IconBitmapPool {
    entries: HashMap<String, IconBitmapEntry>,
    pinned_keys: HashSet<String>,
    /// Launchpad catalog icon keys (lower-cased). Loaded on demand and protected from
    /// LRU eviction so opening Launchpad never has to re-extract/re-upload its grid.
    catalog_keys: HashSet<String>,
    clock: u64,
    evicted: Vec<String>,
}

impl IconBitmapPool {
    fn new() -> Self {
        Self {
            entries: HashMap::with_capacity(96),
            pinned_keys: HashSet::with_capacity(32),
            catalog_keys: HashSet::with_capacity(256),
            clock: 0,
            evicted: Vec::new(),
        }
    }

    #[inline]
    fn is_protected(&self, key: &str) -> bool {
        key.starts_with("win11:")
            || key.starts_with("sys:")
            || self.pinned_keys.contains(key)
            || self.catalog_keys.contains(&key.to_ascii_lowercase())
    }

    fn evict_lru_if_needed(&mut self) {
        // The Start Menu catalog alone can exceed 200 icons; keep headroom so running-app
        // and tray icons are not churned every time an app starts.
        const MAX_ENTRIES: usize = 384;
        const EVICT_BATCH: usize = 32;
        if self.entries.len() < MAX_ENTRIES {
            return;
        }
        let mut victims: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(k, e)| !e.pinned && !self.is_protected(k))
            .map(|(k, e)| (e.last_used, k.clone()))
            .collect();
        victims.sort_unstable_by_key(|(ts, _)| *ts);
        for (_, k) in victims.into_iter().take(EVICT_BATCH) {
            if self.entries.remove(&k).is_some() {
                self.evicted.push(k);
            }
        }
    }
}

#[derive(Default)]
struct WindowPreviewPool {
    entries: HashMap<isize, (ID2D1Bitmap1, u64)>,
    clock: u64,
}

/// Shared singleton rendering device hosting Direct3D 11 + DXGI + DirectComposition + Direct2D 1.1 + DirectWrite.
/// Owns ONE shared `render_ctx` + brush pools across all MacDesk windows (eliminating 7-23 duplicate D2D contexts!).
pub struct GpuDevice {
    pub d3d_device: ID3D11Device,
    pub dxgi_device: IDXGIDevice,
    pub dxgi_factory: IDXGIFactory2,
    pub d2d_factory: ID2D1Factory1,
    pub d2d_device: ID2D1Device,
    pub dcomp_device: IDCompositionDevice,
    pub dwrite_factory: IDWriteFactory,
    pub render_ctx: ID2D1DeviceContext,
    pub bake_ctx: ID2D1DeviceContext,
    pub solid_brush: ID2D1SolidColorBrush,
    pub grad_cache: RefCell<HashMap<(u32, u32), ID2D1LinearGradientBrush>>,
    pub noise_brush: RefCell<Option<ID2D1BitmapBrush1>>,
    pub wall_brush: RefCell<Option<(u64, ID2D1BitmapBrush1, f32, f32)>>,
    pub round_stroke_style: Option<ID2D1StrokeStyle>,
    pub renderer_mode: RendererMode,
    pub renderer_name: String,
    text_formats: Mutex<HashMap<TextFormatKey, IDWriteTextFormat>>,
    icon_bitmaps: Mutex<IconBitmapPool>,
    window_previews: Mutex<WindowPreviewPool>,
    frosted_noise_bmp: Option<ID2D1Bitmap1>,
    frosted_wallpaper: Mutex<Option<(u64, ID2D1Bitmap1, u32, u32)>>,
    frosted_wallpaper_gen: std::sync::atomic::AtomicU64,
    screen_logical_size: Mutex<(f32, f32)>,
}

/// Generates a deterministic 128x128 tileable fine sandblasted frosted mineral acrylic noise bitmap
/// (premultiplied BGRA, 64 KB VRAM total, shared across all windows) — gives authentic tactile
/// matte frosted glass grain without hurting text legibility!
fn create_frosted_noise_bitmap(upload_ctx: &ID2D1DeviceContext) -> Option<ID2D1Bitmap1> {
    const N: u32 = 128;
    let mut pixels = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            // Crisp high-frequency integer hash (zero repeating bands)
            let mut h = x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263);
            h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
            h ^= h >> 16;
            let v = (h & 0xFF) as u8;
            let idx = ((y * N + x) * 4) as usize;
            if v >= 132 {
                // Fine white frost micro-crystal highlight (premultiplied BGRA)
                let a = (((v - 132) as u16 * 30) / 123) as u8;
                pixels[idx] = a;
                pixels[idx + 1] = a;
                pixels[idx + 2] = a;
                pixels[idx + 3] = a;
            } else if v < 96 {
                // Subtle etched dark micro-pore (premultiplied black)
                let a = (((96 - v) as u16 * 16) / 96) as u8;
                pixels[idx] = 0;
                pixels[idx + 1] = 0;
                pixels[idx + 2] = 0;
                pixels[idx + 3] = a;
            }
        }
    }
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    let sz = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
        width: N,
        height: N,
    };
    unsafe {
        upload_ctx
            .CreateBitmap(sz, Some(pixels.as_ptr() as *const _), N * 4, &props)
            .ok()
    }
}

/// Finds the hardware DXGI adapter that actually drives the primary desktop monitor (`AttachedToDesktop`
/// covering `(0, 0)`). Prevents dual-GPU laptops with external monitors from rendering on a headless iGPU
/// and copying every frame cross-adapter over PCIe to the dGPU!
unsafe fn find_primary_output_adapter() -> Option<IDXGIAdapter1> {
    let f1: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    let mut first_attached: Option<IDXGIAdapter1> = None;
    let mut first_hw: Option<IDXGIAdapter1> = None;
    for i in 0..16 {
        let Ok(adapter) = (unsafe { f1.EnumAdapters1(i) }) else {
            break;
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue;
        }
        if first_hw.is_none() {
            first_hw = Some(adapter.clone());
        }
        for o in 0..8 {
            let Ok(output) = (unsafe { adapter.EnumOutputs(o) }) else {
                break;
            };
            if let Ok(od) = unsafe { output.GetDesc() } {
                if od.AttachedToDesktop.as_bool() {
                    if first_attached.is_none() {
                        first_attached = Some(adapter.clone());
                    }
                    let rc = od.DesktopCoordinates;
                    if rc.left <= 0 && rc.top <= 0 && rc.right > 0 && rc.bottom > 0 {
                        return Some(adapter);
                    }
                }
            }
        }
    }
    first_attached.or(first_hw)
}

impl GpuDevice {
    pub fn new() -> Result<Self> {
        Self::new_with_mode(RendererMode::Warp)
    }

    pub fn new_with_mode(mode: RendererMode) -> Result<Self> {
        unsafe {
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut d3d_device: Option<ID3D11Device> = None;
            let mut actual_mode = mode;

            match mode {
                RendererMode::Warp | RendererMode::LowMemory => {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_WARP,
                        windows::Win32::Foundation::HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut d3d_device),
                        None,
                        None,
                    )
                    .context("D3D11CreateDevice (WARP)")?;
                }
                RendererMode::MatchedHardware => {
                    let matched_adapter = find_primary_output_adapter();
                    let hr = if let Some(ref adapter) = matched_adapter {
                        D3D11CreateDevice(
                            adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            windows::Win32::Foundation::HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&levels),
                            D3D11_SDK_VERSION,
                            Some(&mut d3d_device),
                            None,
                            None,
                        )
                    } else {
                        D3D11CreateDevice(
                            None,
                            D3D_DRIVER_TYPE_HARDWARE,
                            windows::Win32::Foundation::HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&levels),
                            D3D11_SDK_VERSION,
                            Some(&mut d3d_device),
                            None,
                            None,
                        )
                    };
                    if hr.is_err() || d3d_device.is_none() {
                        actual_mode = RendererMode::Warp;
                        D3D11CreateDevice(
                            None,
                            D3D_DRIVER_TYPE_WARP,
                            windows::Win32::Foundation::HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&levels),
                            D3D11_SDK_VERSION,
                            Some(&mut d3d_device),
                            None,
                            None,
                        )
                        .context("D3D11CreateDevice (MatchedHardware & WARP fallback)")?;
                    }
                }
            }

            let d3d_device = d3d_device.ok_or_else(|| anyhow!("missing ID3D11Device"))?;
            let dxgi_device: IDXGIDevice = d3d_device.cast()?;
            let dxgi_adapter = dxgi_device.GetAdapter()?;
            let dxgi_factory: IDXGIFactory2 = dxgi_adapter.GetParent()?;

            let adapter_desc = dxgi_adapter
                .GetDesc()
                .ok()
                .map(|d| {
                    let end = d
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..end])
                })
                .unwrap_or_else(|| "Unknown".into());
            let renderer_name = match actual_mode {
                RendererMode::Warp => format!("WARP ({adapter_desc})"),
                RendererMode::LowMemory => format!("LowMemory WARP ({adapter_desc})"),
                RendererMode::MatchedHardware => format!("MatchedGPU ({adapter_desc})"),
            };

            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .context("D2D1CreateFactory")?;
            let d2d_device = d2d_factory
                .CreateDevice(&dxgi_device)
                .context("CreateDevice(D2D)")?;
            let dcomp_device: IDCompositionDevice =
                DCompositionCreateDevice(&dxgi_device).context("DCompositionCreateDevice")?;
            let dwrite_factory: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).context("DWriteCreateFactory")?;
            let render_ctx = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .context("shared render D2D ctx")?;
            let bake_ctx = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .context("glass panel bake D2D ctx")?;
            let solid_brush = render_ctx
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    None,
                )
                .context("shared solid brush")?;

            let style_props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                ..Default::default()
            };
            let round_stroke_style =
                ID2D1Factory::CreateStrokeStyle(&d2d_factory, &style_props, None).ok();
            let frosted_noise_bmp = create_frosted_noise_bitmap(&render_ctx);

            Ok(Self {
                d3d_device,
                dxgi_device,
                dxgi_factory,
                d2d_factory,
                d2d_device,
                dcomp_device,
                dwrite_factory,
                render_ctx,
                bake_ctx,
                solid_brush,
                grad_cache: RefCell::new(HashMap::with_capacity(32)),
                noise_brush: RefCell::new(None),
                wall_brush: RefCell::new(None),
                round_stroke_style,
                renderer_mode: actual_mode,
                renderer_name,
                text_formats: Mutex::new(HashMap::with_capacity(32)),
                icon_bitmaps: Mutex::new(IconBitmapPool::new()),
                window_previews: Mutex::new(WindowPreviewPool::default()),
                frosted_noise_bmp,
                frosted_wallpaper: Mutex::new(None),
                frosted_wallpaper_gen: std::sync::atomic::AtomicU64::new(0),
                screen_logical_size: Mutex::new((1920.0, 1080.0)),
            })
        }
    }

    pub fn text_format(
        &self,
        size: f32,
        weight: TextWeight,
        align: TextAlign,
        wrap: bool,
        v_center: bool,
    ) -> Result<IDWriteTextFormat> {
        self.text_format_with_family(size, weight, align, wrap, v_center, "Microsoft YaHei UI")
    }

    pub fn text_format_with_family(
        &self, size: f32, weight: TextWeight, align: TextAlign,
        wrap: bool, v_center: bool, family: &str,
    ) -> Result<IDWriteTextFormat> {
        let family_id = match family { "Segoe UI" => 1, "Consolas" => 2, _ => 0 };
        let size_halves = (size * 2.0).round().clamp(12.0, 400.0) as u16;
        let q_size = size_halves as f32 * 0.5;
        let key = TextFormatKey {
            family: family_id,
            size_halves,
            weight,
            align,
            wrap,
            v_center,
        };
        if let Some(existing) = self.text_formats.lock().get(&key) {
            return Ok(existing.clone());
        }

        let dw_weight = match weight {
            TextWeight::Normal => DWRITE_FONT_WEIGHT_NORMAL,
            TextWeight::Medium => DWRITE_FONT_WEIGHT_MEDIUM,
            TextWeight::SemiBold => DWRITE_FONT_WEIGHT_SEMI_BOLD,
            TextWeight::Bold => DWRITE_FONT_WEIGHT_BOLD,
        };

        let family: Vec<u16> = match family_id { 1 => "Segoe UI\0", 2 => "Consolas\0", _ => "Microsoft YaHei UI\0" }.encode_utf16().collect();
        let locale: Vec<u16> = "zh-CN\0".encode_utf16().collect();

        unsafe {
            let fmt = self.dwrite_factory.CreateTextFormat(
                PCWSTR(family.as_ptr()),
                None,
                dw_weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                q_size,
                PCWSTR(locale.as_ptr()),
            )?;

            let ta = match align {
                TextAlign::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                TextAlign::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            };
            let _ = fmt.SetTextAlignment(ta);
            let _ = fmt.SetParagraphAlignment(if v_center {
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER
            } else {
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR
            });
            let _ = fmt.SetWordWrapping(if wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            });

            if !wrap {
                if let Ok(ellipsis) = self.dwrite_factory.CreateEllipsisTrimmingSign(&fmt) {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let _ = fmt.SetTrimming(&trim, &ellipsis);
                }
            }

            let mut map = self.text_formats.lock();
            if map.len() >= 64 {
                map.clear();
            }
            map.insert(key, fmt.clone());
            Ok(fmt)
        }
    }

    /// Measure the DirectWrite extent of `text` using the same font family, size
    /// rounding and wrapping rules as `GlassCanvas::draw_text_ex`.
    ///
    /// Returns `(used_width, used_height)`. For an unwrapped measurement pass a
    /// large `width` (e.g. 100_000) and `wrap = false`; the returned width is the
    /// actual line width, not the layout box width.
    pub fn measure_text_extent(
        &self,
        text: &str,
        width: f32,
        size: f32,
        weight: TextWeight,
        wrap: bool,
    ) -> (f32, f32) {
        if text.is_empty() {
            return (0.0, 0.0);
        }
        let fallback_h = (size * 1.38).max(16.0);
        let Ok(fmt) = self.text_format_with_family(
            size,
            weight,
            TextAlign::Center,
            wrap,
            false,
            "Microsoft YaHei UI",
        ) else {
            return (0.0, fallback_h);
        };
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            if let Ok(layout) = self.dwrite_factory.CreateTextLayout(
                &wide,
                &fmt,
                width.max(1.0),
                100_000.0,
            ) {
                let mut metrics = std::mem::zeroed();
                if layout
                    .GetMetrics(&mut metrics)
                    .is_ok()
                {
                    let measured_w: f32 = metrics.width;
                    let measured_h: f32 = metrics.height;
                    return (
                        measured_w.max(0.0),
                        measured_h.max(fallback_h),
                    );
                }
            }
        }
        (0.0, fallback_h)
    }

    /// Marks the active pinned Dock icon keys as protected from LRU eviction.
    pub fn set_pinned_icon_keys(&self, keys: &[String]) {
        let mut pool = self.icon_bitmaps.lock();
        pool.pinned_keys.clear();
        for k in keys {
            if !k.is_empty() {
                pool.pinned_keys.insert(k.clone());
            }
        }
        let pinned_snapshot = pool.pinned_keys.clone();
        for (k, e) in &mut pool.entries {
            e.pinned = k.starts_with("win11:")
                || k.starts_with("sys:")
                || pinned_snapshot.contains(k);
        }
    }

    /// Marks the Launchpad catalog icon keys as protected from LRU eviction. Keys are
    /// matched case-insensitively because shortcut targets and live window paths may differ
    /// only in casing on Windows.
    pub fn set_catalog_icon_keys(&self, keys: &[String]) {
        let mut pool = self.icon_bitmaps.lock();
        pool.catalog_keys.clear();
        for k in keys {
            if !k.is_empty() {
                pool.catalog_keys.insert(k.to_ascii_lowercase());
            }
        }
    }

    /// Returns any icon keys evicted by LRU since the last check so workers & overlays can re-fetch on demand.
    pub fn drain_evicted_icon_keys(&self) -> Vec<String> {
        let mut pool = self.icon_bitmaps.lock();
        std::mem::take(&mut pool.evicted)
    }

    /// Uploads a premultiplied BGRA32 icon bitmap ONCE onto the shared `ID2D1Device` so all windows
    /// can render it directly on the GPU with zero duplicate VRAM copies.
    /// Uses partitioned LRU eviction (protecting pinned Dock & built-in system sprites!).
    pub fn get_or_upload_bgra(
        &self,
        key: &str,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Option<ID2D1Bitmap1> {
        {
            let mut pool = self.icon_bitmaps.lock();
            pool.clock = pool.clock.wrapping_add(1);
            let now = pool.clock;
            if let Some(hit) = pool.entries.get_mut(key) {
                if hit.width == width && hit.height == height {
                    hit.last_used = now;
                    return Some(hit.bmp.clone());
                }
            }
        }
        if width == 0 || height == 0 || pixels.len() < (width * height * 4) as usize {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        let sz = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U { width, height };
        unsafe {
            let bmp = self
                .render_ctx
                .CreateBitmap(sz, Some(pixels.as_ptr() as *const _), width * 4, &props)
                .ok()?;
            let mut pool = self.icon_bitmaps.lock();
            pool.evict_lru_if_needed();
            pool.clock = pool.clock.wrapping_add(1);
            let now = pool.clock;
            let pinned = pool.is_protected(key);
            pool.entries.insert(
                key.to_string(),
                IconBitmapEntry {
                    bmp: bmp.clone(),
                    width,
                    height,
                    last_used: now,
                    pinned,
                },
            );
            Some(bmp)
        }
    }

    pub fn forget_bitmap(&self, key: &str) {
        self.icon_bitmaps.lock().entries.remove(key);
    }

    pub fn get_cached_bitmap(&self, key: &str) -> Option<ID2D1Bitmap1> {
        let mut pool = self.icon_bitmaps.lock();
        pool.clock = pool.clock.wrapping_add(1);
        let now = pool.clock;
        pool.entries.get_mut(key).map(|e| {
            e.last_used = now;
            e.bmp.clone()
        })
    }

    /// Inserts a pre-baked GPU bitmap sprite (e.g. built-in Dock vector icon) into the protected cache.
    pub fn insert_baked_bitmap(&self, key: &str, bmp: ID2D1Bitmap1) {
        let mut pool = self.icon_bitmaps.lock();
        pool.clock = pool.clock.wrapping_add(1);
        let now = pool.clock;
        pool.entries.insert(
            key.to_string(),
            IconBitmapEntry {
                bmp,
                width: 0,
                height: 0,
                last_used: now,
                pinned: true,
            },
        );
    }

    pub fn clear_bitmap_cache(&self) {
        let mut pool = self.icon_bitmaps.lock();
        pool.entries.clear();
        pool.evicted.clear();
    }

    /// Uploads a minimized-window snapshot into a small dedicated LRU (kept apart from app icons).
    pub fn create_preview_bitmap(&self, width: u32, height: u32, pixels: &[u8]) -> Option<ID2D1Bitmap1> {
        if width == 0 || height == 0 || pixels.len() < (width * height * 4) as usize {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        let sz = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U { width, height };
        let Ok(bmp) = (unsafe {
            self.render_ctx
                .CreateBitmap(sz, Some(pixels.as_ptr() as *const _), width * 4, &props)
        }) else {
            return None;
        };
        Some(bmp)
    }

    pub fn put_window_preview(&self, hwnd: isize, width: u32, height: u32, pixels: &[u8]) -> bool {
        if hwnd == 0 { return false; }
        let Some(bmp) = self.create_preview_bitmap(width, height, pixels) else { return false };
        let mut pool = self.window_previews.lock();
        let clock = pool.clock.wrapping_add(1);
        pool.clock = clock;
        if !pool.entries.contains_key(&hwnd) && pool.entries.len() >= 16 {
            if let Some(oldest) = pool
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| *k)
            {
                pool.entries.remove(&oldest);
            }
        }
        pool.entries.insert(hwnd, (bmp, clock));
        true
    }

    pub fn get_window_preview(&self, hwnd: isize) -> Option<ID2D1Bitmap1> {
        let mut pool = self.window_previews.lock();
        pool.clock = pool.clock.wrapping_add(1);
        let now = pool.clock;
        pool.entries.get_mut(&hwnd).map(|(bmp, used)| {
            *used = now;
            bmp.clone()
        })
    }

    pub fn forget_window_preview(&self, hwnd: isize) {
        self.window_previews.lock().entries.remove(&hwnd);
    }

    pub fn clear_window_previews(&self) {
        self.window_previews.lock().entries.clear();
    }

    /// Prunes stale dynamic `tray:*` AND `win11-snap:*` GPU bitmaps whose icon is no longer present,
    /// preventing unbounded VRAM growth across multi-day uptime. Returns number evicted.
    pub fn prune_stale_tray_bitmaps(&self, active_tray_keys: &HashSet<String>) -> usize {
        let mut pool = self.icon_bitmaps.lock();
        let before = pool.entries.len();
        pool.entries.retain(|k, _| {
            (!k.starts_with("tray:") && !k.starts_with("win11-snap:"))
                || active_tray_keys.contains(k)
        });
        before.saturating_sub(pool.entries.len())
    }

    pub fn cached_bitmap_count(&self) -> usize {
        self.icon_bitmaps.lock().entries.len()
    }

    pub fn set_screen_logical_size(&self, w: f32, h: f32) {
        *self.screen_logical_size.lock() = (w.max(320.0), h.max(240.0));
    }

    pub fn screen_logical_size(&self) -> (f32, f32) {
        *self.screen_logical_size.lock()
    }

    pub fn frosted_noise_bitmap(&self) -> Option<ID2D1Bitmap1> {
        self.frosted_noise_bmp.clone()
    }

    /// Uploads the Gaussian-blurred vibrant desktop wallpaper ONCE to the shared `ID2D1Device`
    /// so every MacDesk window can sample pixel-aligned frosted glass refraction at 180Hz!
    pub fn set_frosted_wallpaper(&self, width: u32, height: u32, pixels: &[u8]) -> bool {
        if width == 0 || height == 0 || pixels.len() < (width * height * 4) as usize {
            return false;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        let sz = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U { width, height };
        let bmp_opt = unsafe {
            self.render_ctx
                .CreateBitmap(sz, Some(pixels.as_ptr() as *const _), width * 4, &props)
                .ok()
        };
        if let Some(bmp) = bmp_opt {
            let next_gen = self
                .frosted_wallpaper_gen
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            *self.frosted_wallpaper.lock() = Some((next_gen, bmp, width, height));
            true
        } else {
            false
        }
    }

    pub fn frosted_wallpaper(&self) -> Option<(u64, ID2D1Bitmap1, u32, u32)> {
        self.frosted_wallpaper.lock().clone()
    }

    pub fn frosted_wallpaper_gen(&self) -> u64 {
        self.frosted_wallpaper_gen
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn commit_composition(&self) {
        unsafe {
            let _ = self.dcomp_device.Commit();
        }
    }

    pub fn trim_gpu_memory(&self) {
        unsafe {
            if let Ok(dev3) = self.dxgi_device.cast::<IDXGIDevice3>() {
                dev3.Trim();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_lru_evicts_dynamic_entries_while_protecting_pinned_and_system_keys() {
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).expect("WARP GPU");
        let px = vec![0xFFu8; 4 * 4 * 4];
        gpu.set_pinned_icon_keys(&["pinned:edge".into()]);
        assert!(gpu.get_or_upload_bgra("pinned:edge", 4, 4, &px).is_some());
        assert!(gpu.get_or_upload_bgra("win11:explorer", 4, 4, &px).is_some());
        assert!(gpu.get_or_upload_bgra("sys:finder", 4, 4, &px).is_some());

        // 384 entries is the current cap; fill past it to force LRU eviction of dynamic keys.
        for i in 0..400 {
            let k = format!("dyn:{i}");
            assert!(gpu.get_or_upload_bgra(&k, 4, 4, &px).is_some());
        }
        let evicted = gpu.drain_evicted_icon_keys();
        assert!(!evicted.is_empty(), "expected LRU eviction above 384 entries");
        assert!(gpu.get_cached_bitmap("pinned:edge").is_some());
        assert!(gpu.get_cached_bitmap("win11:explorer").is_some());
        assert!(gpu.get_cached_bitmap("sys:finder").is_some());
        assert!(gpu.cached_bitmap_count() <= 384);

        // Verify prune_stale_tray_bitmaps cleans BOTH tray:* and win11-snap:*
        assert!(gpu.get_or_upload_bgra("tray:old:1", 4, 4, &px).is_some());
        assert!(gpu.get_or_upload_bgra("win11-snap:stale", 4, 4, &px).is_some());
        assert!(gpu.get_or_upload_bgra("win11-snap:live", 4, 4, &px).is_some());
        let mut active = HashSet::new();
        active.insert("win11-snap:live".into());
        let pruned = gpu.prune_stale_tray_bitmaps(&active);
        assert_eq!(pruned, 2);
        assert!(gpu.get_cached_bitmap("win11-snap:live").is_some());
        assert!(gpu.get_cached_bitmap("win11-snap:stale").is_none());
    }

    #[test]
    fn catalog_icon_keys_are_protected_from_eviction_case_insensitively() {
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).expect("WARP GPU");
        let px = vec![0xFFu8; 4 * 4 * 4];
        gpu.set_catalog_icon_keys(&[
            r"C:\Apps\Alpha.lnk".into(),
            r"C:\Apps\Beta.exe".into(),
        ]);
        assert!(gpu.get_or_upload_bgra(r"C:\Apps\Alpha.lnk", 4, 4, &px).is_some());
        assert!(gpu.get_or_upload_bgra(r"c:\apps\beta.exe", 4, 4, &px).is_some());
        for i in 0..600 {
            let k = format!("dyn:{i}");
            assert!(gpu.get_or_upload_bgra(&k, 4, 4, &px).is_some());
        }
        assert!(!gpu.drain_evicted_icon_keys().is_empty());
        assert!(gpu.get_cached_bitmap(r"C:\Apps\Alpha.lnk").is_some());
        assert!(gpu.get_cached_bitmap(r"c:\apps\beta.exe").is_some());
    }
}
