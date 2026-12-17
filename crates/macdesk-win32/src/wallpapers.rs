use crate::icons::IconBitmap;
use crate::util::{get_current_wallpaper_path, to_wide};
use macdesk_core::state::WallpaperItem;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GENERIC_READ, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    DesktopWallpaper, FileOpenDialog, IDesktopWallpaper, IFileOpenDialog, IShellItemImageFactory,
    SHCreateItemFromParsingName, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH, SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_SETDESKWALLPAPER,
};

/// Procedural gradient presets from older versions. They are intentionally hidden from the
/// gallery now — real high-resolution wallpapers replace them — and any leftover generated
/// BMPs are skipped during discovery.
fn is_legacy_studio_preset(stem: &str) -> bool {
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "studio-tahoe-glass"
            | "studio-midnight-aurora"
            | "studio-golden-sunset"
            | "studio-ocean-glass-4k"
            | "studio-violet-dawn-2k"
            | "studio-deep-space-4k"
            | "studio-forest-mist-2k"
    )
}

pub fn wallpapers_dir() -> PathBuf {
    macdesk_core::config::ConfigStore::default_data_dir().join("wallpapers")
}

fn legacy_wallpapers_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("macdesk").join("wallpapers"))
}

fn friendly_wallpaper_name(stem: &str) -> String {
    match stem.to_ascii_lowercase().as_str() {
        "sequoia-twilight" => "红杉暮色 Sequoia".into(),
        "sonoma-horizon" => "索诺玛地平线 Sonoma".into(),
        "monterey-silk" => "蒙特雷丝绸 Monterey".into(),
        "ventura-bloom" => "文图拉绽放 Ventura".into(),
        "4k-neon-canyon" => "霓虹峡谷 Neon Canyon · 4K".into(),
        "4k-autumn-lake" => "秋枫湖亭 Autumn Lake · 4K".into(),
        "4k-snow-town" => "雪夜小镇 Snow Town · 4K".into(),
        "4k-aurora-night" => "极光夜空 Aurora Night · 4K".into(),
        "4k-black-hole" => "星际黑洞 Black Hole · 4K".into(),
        "4k-london-night" => "伦敦夜色 London Night · 4K".into(),
        "4k-blue-wave" => "蔚蓝海浪 Blue Wave · 4K".into(),
        "6k-milky-way" => "星河山湖 Milky Way · 6K".into(),
        "2k-solar-system" => "太阳系图谱 Solar System · 2K".into(),
        other => other.replace(['-', '_'], " "),
    }
}

fn guess_palette(stem: &str) -> ([u8; 3], [u8; 3], [u8; 3]) {
    match stem.to_ascii_lowercase().as_str() {
        "sequoia-twilight" => ([24, 32, 68], [86, 56, 114], [188, 110, 86]),
        "sonoma-horizon" => ([22, 68, 132], [64, 136, 186], [204, 156, 110]),
        "monterey-silk" => ([44, 18, 86], [142, 42, 146], [234, 108, 142]),
        "ventura-bloom" => ([16, 52, 128], [228, 118, 42], [246, 198, 86]),
        _ => ([32, 56, 108], [64, 96, 156], [28, 36, 62]),
    }
}

/// Discovers local wallpapers in `%APPDATA%\MacDesk-RS\wallpapers` and the legacy
/// `%APPDATA%\macdesk\wallpapers` folder. Old generated gradient presets are skipped.
pub fn discover_wallpapers() -> Vec<WallpaperItem> {
    let mut out = Vec::new();
    let mut seen_stems = HashSet::new();

    let mut dirs_to_scan = vec![wallpapers_dir()];
    if let Some(leg) = legacy_wallpapers_dir() {
        dirs_to_scan.push(leg);
    }

    for dir in dirs_to_scan {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "bmp" | "webp"
                        )
                    })
            })
            .collect();
        // Prefer .jpg over .png for same stem so faster/lighter version wins cleanly
        files.sort_by(|a, b| {
            let ext_rank = |p: &Path| match p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "jpg" | "jpeg" => 0,
                "png" => 1,
                _ => 2,
            };
            a.file_stem()
                .cmp(&b.file_stem())
                .then_with(|| ext_rank(a).cmp(&ext_rank(b)))
        });

        for p in files {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if stem.is_empty()
                || is_legacy_studio_preset(&stem)
                || !seen_stems.insert(stem.to_ascii_lowercase())
            {
                continue;
            }
            let path_str = p.to_string_lossy().to_string();
            let (t, m, b) = guess_palette(&stem);
            out.push(WallpaperItem {
                id: stem.clone(),
                name: friendly_wallpaper_name(&stem),
                thumb_key: format!("wall:{}", path_str.to_ascii_lowercase()),
                path: path_str,
                accent_top: t,
                accent_mid: m,
                accent_bot: b,
                remote: false,
                download_url: String::new(),
                thumbnail_url: String::new(),
                source_author: String::new(),
                source_url: String::new(),
                resolution: String::new(),
            });
        }
    }

    out
}

/// Applies a wallpaper path to the Windows desktop.
pub fn apply_wallpaper(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let p = Path::new(path);
    if !p.exists() {
        return false;
    }
    let wide = to_wide(path);
    unsafe {
        // Prefer IDesktopWallpaper COM so Explorer updates only the wallpaper without
        // broadcasting WM_SETTINGCHANGE (which otherwise scrambles desktop icon positions).
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(dw) = CoCreateInstance::<_, IDesktopWallpaper>(&DesktopWallpaper, None, CLSCTX_ALL)
        {
            if dw.SetWallpaper(PCWSTR::null(), PCWSTR(wide.as_ptr())).is_ok() {
                return true;
            }
        }
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_ptr() as *mut _),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
        .is_ok()
    }
}

pub fn current_wallpaper() -> String {
    get_current_wallpaper_path()
}

/// Decodes any local `.jpg`/`.png`/`.bmp`/`.webp` wallpaper into a crisp premultiplied BGRA thumbnail
/// using Windows Shell's hardware-accelerated `IShellItemImageFactory` (zero external image crate bloat!).
pub fn extract_wallpaper_thumb_bgra(path: &str, w: i32, h: i32) -> Option<IconBitmap> {
    if path.is_empty() || !Path::new(path).exists() {
        return None;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wide = to_wide(path);
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let req = SIZE { cx: w, cy: h };
        let hbmp = factory
            .GetImage(req, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK)
            .or_else(|_| factory.GetImage(req, SIIGBF(0)))
            .ok()?;
        let res = read_hbitmap_premul_bgra(hbmp);
        let _ = DeleteObject(hbmp.into());
        res
    }
}

unsafe fn read_hbitmap_premul_bgra(hbmp: HBITMAP) -> Option<IconBitmap> {
    unsafe {
        let mut bm = BITMAP::default();
        if GetObjectW(
            hbmp.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut _),
        ) == 0
        {
            return None;
        }
        let w = bm.bmWidth.max(0) as u32;
        let h = bm.bmHeight.abs() as u32;
        if w == 0 || h == 0 || w > 1024 || h > 1024 {
            return None;
        }
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        let rows = GetDIBits(
            hdc,
            hbmp,
            0,
            h,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(hdc);
        if rows == 0 {
            return None;
        }
        // Wallpapers are opaque — force alpha = 255 for clean crisp Direct2D rendering
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Some(IconBitmap {
            width: w,
            height: h,
            pixels,
        })
    }
}

/// Opens a native Windows File Open Dialog (`IFileOpenDialog`) for choosing a wallpaper image or `.exe` app.
pub fn pick_file_dialog(title: &str, filter_label: &str, filter_pattern: &str) -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let t_wide = to_wide(title);
        let _ = dialog.SetTitle(PCWSTR(t_wide.as_ptr()));
        let opts = dialog.GetOptions().unwrap_or_default();
        let _ = dialog.SetOptions(opts | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM);

        let name_w = to_wide(filter_label);
        let spec_w = to_wide(filter_pattern);
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR(name_w.as_ptr()),
            pszSpec: PCWSTR(spec_w.as_ptr()),
        }];
        let _ = dialog.SetFileTypes(&filters);
        dialog.Show(None).ok()?;

        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = crate::util::pwstr_to_string(pwstr);
        CoTaskMemFree(Some(pwstr.0 as *const _));
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

/// Opens a native Windows Folder Picker dialog (`FOS_PICKFOLDERS`) for pinning a custom
/// Folder Box (收纳盒 / Stack) onto the right side of the Dock!
pub fn pick_folder_dialog(title: &str) -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let t_wide = to_wide(title);
        let _ = dialog.SetTitle(PCWSTR(t_wide.as_ptr()));
        let opts = dialog.GetOptions().unwrap_or_default();
        let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        dialog.Show(None).ok()?;
        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = crate::util::pwstr_to_string(pwstr);
        CoTaskMemFree(Some(pwstr.0 as *const _));
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

/// Decodes an image file (including extensionless `%APPDATA%\Microsoft\Windows\Themes\TranscodedWallpaper`)
/// via native Windows Imaging Component (WIC), center-cropped to match the primary monitor's exact
/// aspect ratio ("Fill" wallpaper alignment) and scaled down to `(dst_w, dst_h)` premultiplied BGRA.
fn decode_wallpaper_fill_wic(path: &str, dst_w: u32, dst_h: u32) -> Option<Vec<u8>> {
    if path.is_empty() || !Path::new(path).exists() || dst_w == 0 || dst_h == 0 {
        return None;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide = to_wide(path);
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut src_w = 0u32;
        let mut src_h = 0u32;
        frame.GetSize(&mut src_w, &mut src_h).ok()?;
        if src_w == 0 || src_h == 0 {
            return None;
        }

        // Aspect-ratio center-crop matching Windows desktop "Fill" mode
        let target_aspect = dst_w as f64 / dst_h as f64;
        let src_aspect = src_w as f64 / src_h as f64;
        let (crop_x, crop_y, crop_w, crop_h) = if src_aspect > target_aspect {
            let cw = ((src_h as f64 * target_aspect).round() as u32).clamp(1, src_w);
            (((src_w - cw) / 2) as i32, 0i32, cw as i32, src_h as i32)
        } else {
            let ch = ((src_w as f64 / target_aspect).round() as u32).clamp(1, src_h);
            (0i32, ((src_h - ch) / 2) as i32, src_w as i32, ch as i32)
        };

        let clipper = factory.CreateBitmapClipper().ok()?;
        let clip_rect = WICRect {
            X: crop_x,
            Y: crop_y,
            Width: crop_w,
            Height: crop_h,
        };
        let frame_src: IWICBitmapSource = frame.into();
        clipper.Initialize(&frame_src, &clip_rect).ok()?;

        let scaler = factory.CreateBitmapScaler().ok()?;
        let clip_src: IWICBitmapSource = clipper.into();
        scaler
            .Initialize(&clip_src, dst_w, dst_h, WICBitmapInterpolationModeFant)
            .ok()?;

        let conv = factory.CreateFormatConverter().ok()?;
        let scale_src: IWICBitmapSource = scaler.into();
        conv.Initialize(
            &scale_src,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;

        let stride = dst_w * 4;
        let mut pixels = vec![0u8; (stride * dst_h) as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut pixels).ok()?;
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Some(pixels)
    }
}

/// Fast O(1)-per-pixel 3-pass separable Gaussian-equivalent box blur + macOS vibrancy saturation boost.
/// On a `480×270` buffer with `radius=12`, produces a lush ~50px 1080p / ~100px 4K frosted glass blur
/// in <2ms on the background worker thread!
pub(crate) fn blur_and_boost_vibrancy_bgra(
    pixels: &mut [u8],
    w: usize,
    h: usize,
    radius: usize,
    saturation: f32,
) {
    if w < 4 || h < 4 || pixels.len() < w * h * 4 {
        return;
    }
    let r = radius.clamp(1, (w.min(h) / 3).max(1));
    let k = (r * 2 + 1) as u32;
    let mut tmp = vec![0u8; w * h * 4];

    for _pass in 0..3 {
        // Horizontal pass: pixels -> tmp
        for y in 0..h {
            let row = y * w;
            let mut sb = 0u32;
            let mut sg = 0u32;
            let mut sr = 0u32;
            // Prime window around x = 0 with edge clamping
            for dx in -(r as isize)..=(r as isize) {
                let sx = dx.clamp(0, (w - 1) as isize) as usize;
                let idx = (row + sx) * 4;
                sb += pixels[idx] as u32;
                sg += pixels[idx + 1] as u32;
                sr += pixels[idx + 2] as u32;
            }
            for x in 0..w {
                let out = (row + x) * 4;
                tmp[out] = (sb / k) as u8;
                tmp[out + 1] = (sg / k) as u8;
                tmp[out + 2] = (sr / k) as u8;
                tmp[out + 3] = 255;

                let old_x = (x as isize - r as isize).clamp(0, (w - 1) as isize) as usize;
                let new_x = (x + r + 1).min(w - 1);
                let old_i = (row + old_x) * 4;
                let new_i = (row + new_x) * 4;
                sb = sb + pixels[new_i] as u32 - pixels[old_i] as u32;
                sg = sg + pixels[new_i + 1] as u32 - pixels[old_i + 1] as u32;
                sr = sr + pixels[new_i + 2] as u32 - pixels[old_i + 2] as u32;
            }
        }

        // Vertical pass: tmp -> pixels
        for x in 0..w {
            let mut sb = 0u32;
            let mut sg = 0u32;
            let mut sr = 0u32;
            for dy in -(r as isize)..=(r as isize) {
                let sy = dy.clamp(0, (h - 1) as isize) as usize;
                let idx = (sy * w + x) * 4;
                sb += tmp[idx] as u32;
                sg += tmp[idx + 1] as u32;
                sr += tmp[idx + 2] as u32;
            }
            for y in 0..h {
                let out = (y * w + x) * 4;
                pixels[out] = (sb / k) as u8;
                pixels[out + 1] = (sg / k) as u8;
                pixels[out + 2] = (sr / k) as u8;
                pixels[out + 3] = 255;

                let old_y = (y as isize - r as isize).clamp(0, (h - 1) as isize) as usize;
                let new_y = (y + r + 1).min(h - 1);
                let old_i = (old_y * w + x) * 4;
                let new_i = (new_y * w + x) * 4;
                sb = sb + tmp[new_i] as u32 - tmp[old_i] as u32;
                sg = sg + tmp[new_i + 1] as u32 - tmp[old_i + 1] as u32;
                sr = sr + tmp[new_i + 2] as u32 - tmp[old_i + 2] as u32;
            }
        }
    }

    // macOS vibrancy saturation boost so frosted glass glows richly with the real wallpaper hues
    if (saturation - 1.0).abs() > 0.01 {
        for px in pixels.chunks_exact_mut(4) {
            let b = px[0] as f32;
            let g = px[1] as f32;
            let r = px[2] as f32;
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            px[0] = (luma + (b - luma) * saturation).clamp(0.0, 255.0) as u8;
            px[1] = (luma + (g - luma) * saturation).clamp(0.0, 255.0) as u8;
            px[2] = (luma + (r - luma) * saturation).clamp(0.0, 255.0) as u8;
            px[3] = 255;
        }
    }
}

#[derive(Clone)]
struct CachedBaseWallpaper {
    key: (String, u64, u64, u32, u32),
    pixels: Vec<u8>,
}

static BASE_WALLPAPER_CACHE: OnceLock<Mutex<Option<CachedBaseWallpaper>>> = OnceLock::new();

fn wallpaper_file_stamp(path: &str) -> (String, u64, u64) {
    let low = path.to_ascii_lowercase();
    let (mtime_ns, len) = fs::metadata(path)
        .ok()
        .map(|m| {
            let ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            (ns, m.len())
        })
        .unwrap_or((0, 0));
    (low, mtime_ns, len)
}

/// Builds a compact (~500 KB), monitor-aspect-aligned, Gaussian-blurred vibrant wallpaper
/// bitmap for authentic macOS frosted glass, Liquid Glass, Fluent Acrylic & Mica across all windows.
/// `blur_pct` in `0..=100` scales the 3-pass separable box blur radius cleanly (`0` = crystal clear,
/// `60` = classic creamy macOS blur, `100` = ultra-soft deep blur).
/// Caches the decoded 480p base pixels in RAM so live blur-slider drags perform ZERO disk I/O or WIC decode!
/// Automatically falls back to Windows' active `%APPDATA%\Microsoft\Windows\Themes\TranscodedWallpaper`
/// if the configured wallpaper path was moved or deleted!
pub fn build_frosted_wallpaper_bgra_with_blur(
    path: &str,
    screen_w: i32,
    screen_h: i32,
    blur_pct: u8,
) -> Option<IconBitmap> {
    let sw = screen_w.max(320) as f32;
    let sh = screen_h.max(240) as f32;
    let dst_w: u32 = 480;
    let dst_h: u32 = ((dst_w as f32 * sh / sw).round() as u32).clamp(135, 360);

    let transcoded = dirs::config_dir()
        .map(|d| d.join("Microsoft").join("Windows").join("Themes").join("TranscodedWallpaper"))
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let effective_path = if !path.is_empty() && Path::new(path).exists() {
        path
    } else {
        transcoded.as_str()
    };
    let (low, mtime_ns, len) = wallpaper_file_stamp(effective_path);
    let cache_key = (low, mtime_ns, len, dst_w, dst_h);

    let cache = BASE_WALLPAPER_CACHE.get_or_init(|| Mutex::new(None));
    let mut pixels = {
        let guard = cache.lock();
        if let Some(ref hit) = *guard {
            if hit.key == cache_key {
                Some(hit.pixels.clone())
            } else {
                None
            }
        } else {
            None
        }
    }
    .or_else(|| {
        let decoded = decode_wallpaper_fill_wic(path, dst_w, dst_h)
            .or_else(|| decode_wallpaper_fill_wic(&transcoded, dst_w, dst_h))?;
        *cache.lock() = Some(CachedBaseWallpaper {
            key: cache_key,
            pixels: decoded.clone(),
        });
        Some(decoded)
    })?;

    let pct = blur_pct.min(100);
    if pct > 2 {
        let radius = ((pct as f32 / 100.0) * 22.0).round().clamp(1.0, 24.0) as usize;
        let saturation = 1.12 + 0.30 * (pct as f32 / 100.0);
        blur_and_boost_vibrancy_bgra(&mut pixels, dst_w as usize, dst_h as usize, radius, saturation);
    }

    Some(IconBitmap {
        width: dst_w,
        height: dst_h,
        pixels,
    })
}

pub fn build_frosted_wallpaper_bgra(
    path: &str,
    screen_w: i32,
    screen_h: i32,
) -> Option<IconBitmap> {
    build_frosted_wallpaper_bgra_with_blur(path, screen_w, screen_h, 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_studio_gradient_presets_are_hidden_from_gallery() {
        assert!(is_legacy_studio_preset("studio-ocean-glass-4k"));
        assert!(is_legacy_studio_preset("studio-deep-space-4k"));
        assert!(is_legacy_studio_preset("studio-tahoe-glass"));
        assert!(!is_legacy_studio_preset("4k-autumn-lake"));
        assert!(!is_legacy_studio_preset("wallhaven-21j38m"));
    }

    #[test]
    fn downloaded_wallpapers_have_friendly_names() {
        assert_eq!(friendly_wallpaper_name("4k-autumn-lake"), "秋枫湖亭 Autumn Lake · 4K");
        assert_eq!(friendly_wallpaper_name("2k-solar-system"), "太阳系图谱 Solar System · 2K");
        assert_eq!(friendly_wallpaper_name("6k-milky-way"), "星河山湖 Milky Way · 6K");
    }

    #[test]
    fn blur_smooths_sharp_step_and_preserves_alpha() {
        let w = 24usize;
        let h = 16usize;
        let mut px = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                if x < w / 2 {
                    px[i] = 220;
                    px[i + 1] = 40;
                    px[i + 2] = 30;
                } else {
                    px[i] = 30;
                    px[i + 1] = 200;
                    px[i + 2] = 240;
                }
                px[i + 3] = 255;
            }
        }
        blur_and_boost_vibrancy_bgra(&mut px, w, h, 3, 1.25);
        // Center seam should now be smoothly blended rather than a hard step
        let mid_l = ((h / 2) * w + (w / 2 - 1)) * 4;
        let mid_r = ((h / 2) * w + (w / 2)) * 4;
        assert!((px[mid_l] as i32 - px[mid_r] as i32).abs() < 45);
        assert_eq!(px[mid_l + 3], 255);
    }
}
