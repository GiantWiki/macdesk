use crate::util::{from_wide_slice, hwnd_from_isize, to_wide};
use std::path::Path;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDIBits, GetObjectW,
    SelectObject, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IBindCtx, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, STGM,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, IShellLinkW, SHCreateItemFromParsingName, SHGetFileInfoW, ShellLink,
    SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SIIGBF, SIIGBF_ICONONLY, SLGP_RAWPATH,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DrawIconEx, FindWindowExW, GetClassLongPtrW, GetIconInfo, PrivateExtractIconsW,
    SendMessageTimeoutW, DI_NORMAL, GCLP_HICON, GCLP_HICONSM, HICON, ICONINFO, ICON_BIG,
    ICON_SMALL, ICON_SMALL2, SMTO_ABORTIFHUNG, WM_GETICON,
};

#[derive(Debug, Clone, Default)]
pub struct ResolvedShortcut {
    pub target_path: String,
    pub arguments: String,
    pub icon_path: String,
    pub icon_index: i32,
}

pub(crate) fn expand_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var_name = &after[..end];
            if !var_name.is_empty() {
                if let Ok(val) = std::env::var(var_name) {
                    out.push_str(&val);
                } else {
                    out.push('%');
                    out.push_str(var_name);
                    out.push('%');
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Resolves a `.lnk` Windows Start Menu shortcut via COM `IShellLinkW` + `IPersistFile`
/// so we can extract crisp, arrow-free native app icons from the underlying `.exe`/`.ico`
/// and deduplicate shortcuts pointing to the exact same executable.
pub fn resolve_shortcut(lnk_path: &str) -> Option<ResolvedShortcut> {
    if !lnk_path.to_ascii_lowercase().ends_with(".lnk") {
        return None;
    }
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let res = (|| -> Option<ResolvedShortcut> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            let persist: IPersistFile = link.cast().ok()?;
            let wide = to_wide(lnk_path);
            persist.Load(PCWSTR(wide.as_ptr()), STGM(0)).ok()?;

            let mut target_buf = [0u16; 520];
            let mut target = String::new();
            if link
                .GetPath(&mut target_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                .is_ok()
            {
                let s = from_wide_slice(&target_buf);
                if !s.is_empty() {
                    target = expand_env_vars(s.trim());
                }
            }

            let mut icon_buf = [0u16; 520];
            let mut icon_idx = 0i32;
            let mut icon_path = String::new();
            if link.GetIconLocation(&mut icon_buf, &mut icon_idx).is_ok() {
                let s = from_wide_slice(&icon_buf);
                if !s.is_empty() {
                    icon_path = expand_env_vars(s.trim());
                }
            }

            let mut arguments = [0u16; 32768];
            let _ = link.GetArguments(&mut arguments);
            Some(ResolvedShortcut {
                target_path: target,
                arguments: from_wide_slice(&arguments),
                icon_path,
                icon_index: icon_idx,
            })
        })();
        if com_ok {
            CoUninitialize();
        }
        res
    }
}

/// Reads `System.AppUserModel.ID` stored on a shortcut (if the shortcut declares one).
/// This is the same identity Windows uses to associate a pinned shortcut with its windows.
pub fn shortcut_app_user_model_id(lnk_path: &str) -> String {
    if !lnk_path.to_ascii_lowercase().ends_with(".lnk") {
        return String::new();
    }
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let result = (|| -> Option<String> {
            let wide = to_wide(lnk_path);
            let store: IPropertyStore = SHGetPropertyStoreFromParsingName(
                PCWSTR(wide.as_ptr()),
                None::<&IBindCtx>,
                GPS_DEFAULT,
            )
            .ok()?;
            Some(crate::windows::prop_store_string(
                &store,
                &crate::launch::APP_USER_MODEL_ID,
            ))
        })()
        .unwrap_or_default();
        if com_ok {
            CoUninitialize();
        }
        result
    }
}

/// Premultiplied BGRA32 bitmap ready for zero-copy upload to Direct2D (`DXGI_FORMAT_B8G8R8A8_UNORM`).
#[derive(Debug, Clone)]
pub struct IconBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Extracts a live system tray `HICON` (including cross-process Explorer/Bluetooth/USB/WeChat tray icons)
/// by drawing onto two 32-bit top-down DIBs (black & white matte) so even monochrome/legacy masked
/// tray icons get razor-sharp true alpha transparency without ever falling back to Explorer's yellow folder!
pub fn extract_tray_hicon_bgra(hicon_raw: isize, out_size: u32) -> Option<IconBitmap> {
    if hicon_raw == 0 {
        return None;
    }
    let dim = out_size.clamp(24, 64);
    let hicon = HICON(hicon_raw as *mut _);
    unsafe {
        // Primary: dual-matte DrawIconEx (mathematically exact alpha recovery for ALL Win32 HICON formats:
        // 32-bit ARGB, 24-bit+mask, 8-bit+mask, and Win10 monochrome Explorer glyphs!)
        if let (Some(black), Some(white)) = (
            draw_hicon_on_bg(hicon, dim, 0x00),
            draw_hicon_on_bg(hicon, dim, 0xFF),
        ) {
            let mut out = vec![0u8; (dim * dim * 4) as usize];
            let mut visible_px = 0usize;
            for i in (0..out.len()).step_by(4) {
                let db = (white[i] as i32 - black[i] as i32).clamp(0, 255);
                let dg = (white[i + 1] as i32 - black[i + 1] as i32).clamp(0, 255);
                let dr = (white[i + 2] as i32 - black[i + 2] as i32).clamp(0, 255);
                let inv_a = ((db + dg + dr + 1) / 3).clamp(0, 255);
                let a = (255 - inv_a) as u8;
                if a > 12 {
                    visible_px += 1;
                }
                // Output is already premultiplied against black background: C_premul = black[c]
                out[i] = black[i].min(a);
                out[i + 1] = black[i + 1].min(a);
                out[i + 2] = black[i + 2].min(a);
                out[i + 3] = a;
            }
            if visible_px >= 4 {
                return Some(IconBitmap {
                    width: dim,
                    height: dim,
                    pixels: out,
                });
            }
        }
        // Fallback: direct 32-bit ARGB color bitmap via GetIconInfo
        if let Some(raw) = hicon_to_straight_bgra(hicon) {
            if raw.pixels.chunks_exact(4).any(|p| p[3] > 16) {
                return Some(resize_and_premultiply_tray(raw, dim));
            }
        }
        None
    }
}

unsafe fn draw_hicon_on_bg(hicon: HICON, dim: u32, bg_byte: u8) -> Option<Vec<u8>> {
    unsafe {
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: dim as i32,
                biHeight: -(dim as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(hdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp.into());
            let _ = DeleteDC(hdc);
            return None;
        }
        let len = (dim * dim * 4) as usize;
        let slice = std::slice::from_raw_parts_mut(bits as *mut u8, len);
        slice.fill(bg_byte);
        let old = SelectObject(hdc, hbmp.into());
        let ok = DrawIconEx(hdc, 0, 0, hicon, dim as i32, dim as i32, 0, None, DI_NORMAL).is_ok();
        let copy = if ok { Some(slice.to_vec()) } else { None };
        SelectObject(hdc, old);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(hdc);
        copy
    }
}

fn resize_and_premultiply_tray(src: IconBitmap, dim: u32) -> IconBitmap {
    let mut out = vec![0u8; (dim * dim * 4) as usize];
    let sw = src.width.max(1) as f32;
    let sh = src.height.max(1) as f32;
    let d = dim as f32;
    for y in 0..dim {
        let sy = ((y as f32 + 0.5) * sh / d - 0.5).clamp(0.0, sh - 1.0);
        let y0 = sy.floor() as u32;
        let y1 = (y0 + 1).min(src.height - 1);
        let fy = sy - y0 as f32;
        for x in 0..dim {
            let sx = ((x as f32 + 0.5) * sw / d - 0.5).clamp(0.0, sw - 1.0);
            let x0 = sx.floor() as u32;
            let x1 = (x0 + 1).min(src.width - 1);
            let fx = sx - x0 as f32;
            let idx = |ix: u32, iy: u32| ((iy * src.width + ix) * 4) as usize;
            let p00 = &src.pixels[idx(x0, y0)..idx(x0, y0) + 4];
            let p10 = &src.pixels[idx(x1, y0)..idx(x1, y0) + 4];
            let p01 = &src.pixels[idx(x0, y1)..idx(x0, y1) + 4];
            let p11 = &src.pixels[idx(x1, y1)..idx(x1, y1) + 4];
            let sample = |ch: usize| -> f32 {
                let top = p00[ch] as f32 * (1.0 - fx) + p10[ch] as f32 * fx;
                let bot = p01[ch] as f32 * (1.0 - fx) + p11[ch] as f32 * fx;
                top * (1.0 - fy) + bot * fy
            };
            let a = (sample(3) / 255.0).clamp(0.0, 1.0);
            let di = ((y * dim + x) * 4) as usize;
            out[di] = (sample(0) * a).round().clamp(0.0, 255.0) as u8;
            out[di + 1] = (sample(1) * a).round().clamp(0.0, 255.0) as u8;
            out[di + 2] = (sample(2) * a).round().clamp(0.0, 255.0) as u8;
            out[di + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    IconBitmap {
        width: dim,
        height: dim,
        pixels: out,
    }
}

pub fn extract_window_icon_bgra(hwnd_id: isize, out_size: u32) -> Option<IconBitmap> {
    if hwnd_id == 0 {
        return None;
    }
    let query_one = |target: windows::Win32::Foundation::HWND| -> usize {
        unsafe {
            let mut res = 0usize;
            for kind in [ICON_BIG as usize, ICON_SMALL2 as usize, ICON_SMALL as usize] {
                if SendMessageTimeoutW(
                    target,
                    WM_GETICON,
                    WPARAM(kind),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    120,
                    Some(&mut res),
                )
                .0 != 0
                    && res != 0
                {
                    return res;
                }
            }
            let cls_big = GetClassLongPtrW(target, GCLP_HICON);
            if cls_big != 0 {
                return cls_big;
            }
            GetClassLongPtrW(target, GCLP_HICONSM)
        }
    };
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        let mut raw_icon = query_one(hwnd);
        if raw_icon == 0 {
            // UWP / MSIX apps hosted in ApplicationFrameHost put their real icon on child CoreWindow
            let core_cls = to_wide("Windows.UI.Core.CoreWindow");
            if let Ok(child) =
                FindWindowExW(Some(hwnd), None, PCWSTR(core_cls.as_ptr()), PCWSTR::null())
            {
                if !child.0.is_null() {
                    raw_icon = query_one(child);
                }
            }
        }
        if raw_icon == 0 {
            return None;
        }
        let hicon = HICON(raw_icon as *mut _);
        let dim = out_size.clamp(64, 160);
        if let Some(raw) = hicon_to_straight_bgra(hicon) {
            if raw.pixels.chunks_exact(4).any(|p| p[3] > 8) {
                return Some(normalize_and_premultiply(raw, dim));
            }
        }
        // Fallback: dual-pass DrawIconEx recovers legacy mask-based HICONs cleanly
        extract_tray_hicon_bgra(raw_icon as isize, dim)
    }
}

/// Decodes raw image bytes (PNG / ICO / BMP stored in Win11 `NotifyIconSettings\IconSnapshot`)
/// into premultiplied BGRA32 via WIC so Win11 tray icons match native Explorer faithfully!
pub fn decode_icon_snapshot_bgra(bytes: &[u8], out_dim: u32) -> Option<IconBitmap> {
    if bytes.len() < 16 {
        return None;
    }
    let dim = out_dim.clamp(24, 128);
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = factory.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut sw = 0u32;
        let mut sh = 0u32;
        frame.GetSize(&mut sw, &mut sh).ok()?;
        if sw == 0 || sh == 0 || sw > 1024 || sh > 1024 {
            return None;
        }
        let scaler = factory.CreateBitmapScaler().ok()?;
        let frame_src: IWICBitmapSource = frame.into();
        scaler
            .Initialize(&frame_src, dim, dim, WICBitmapInterpolationModeFant)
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
        let stride = dim * 4;
        let mut pixels = vec![0u8; (stride * dim) as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut pixels).ok()?;
        if !pixels.chunks_exact(4).any(|p| p[3] > 8) {
            return None;
        }
        Some(IconBitmap {
            width: dim,
            height: dim,
            pixels,
        })
    }
}

fn extract_indexed_icon_bgra(path: &str, icon_index: i32, out_dim: u32) -> Option<IconBitmap> {
    if path.is_empty() || !Path::new(path).exists() {
        return None;
    }
    let wide = to_wide(path);
    if wide.len() > 260 {
        return None;
    }
    let mut path_buf = [0u16; 260];
    path_buf[..wide.len()].copy_from_slice(&wide);
    unsafe {
        let mut hicons = [HICON::default(); 1];
        let got = PrivateExtractIconsW(
            &path_buf,
            icon_index,
            256,
            256,
            Some(&mut hicons),
            None,
            0,
        );
        if got > 0 && !hicons[0].is_invalid() {
            let raw = hicon_to_straight_bgra(hicons[0]);
            let _ = DestroyIcon(hicons[0]);
            if let Some(img) = raw {
                return Some(normalize_and_premultiply(img, out_dim));
            }
        }
    }
    None
}

fn extract_direct_shell_image(path: &str, out_dim: u32) -> Option<IconBitmap> {
    let expanded = expand_env_vars(path.trim().trim_matches('"'));
    if expanded.is_empty() {
        return None;
    }
    let path = expanded.as_str();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wide = to_wide(path);

        // `.ico` files are icon containers: PrivateExtractIconsW reads the real image.
        // IShellItemImageFactory treats them as image documents and returns the generic
        // blank-page icon on some Windows 10 builds (issue #33); since the result has
        // visible alpha it used to short-circuit the fallbacks below.
        if path.to_ascii_lowercase().ends_with(".ico") {
            if let Some(bmp) = extract_indexed_icon_bgra(path, 0, out_dim) {
                return Some(bmp);
            }
        }

        // Preferred: IShellItemImageFactory at 256px (SIIGBF_ICONONLY first, then default)
        // Note: IShellItemImageFactory HBITMAP is ALREADY premultiplied PArgb!
        if let Ok(factory) =
            SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide.as_ptr()), None)
        {
            let req = SIZE { cx: 256, cy: 256 };
            let hbmp = factory
                .GetImage(req, SIIGBF_ICONONLY)
                .or_else(|_| factory.GetImage(req, SIIGBF(0)));
            if let Ok(hbmp) = hbmp {
                let raw = hbitmap_to_straight_bgra(hbmp, true);
                let _ = DeleteObject(hbmp.into());
                if let Some(img) = raw {
                    if img.pixels.chunks_exact(4).any(|p| p[3] > 8) {
                        return Some(normalize_and_premultiply(img, out_dim));
                    }
                }
            }
        }

        // Fallback 1: PrivateExtractIconsW at 256px (succeeds on many Win11 / Store / resource EXEs!)
        if let Some(bmp) = extract_indexed_icon_bgra(path, 0, out_dim) {
            return Some(bmp);
        }

        // Fallback 2: SHGetFileInfoW HICON (with dual-pass DrawIconEx fallback for mask-based icons)
        let mut sfi = SHFILEINFOW::default();
        let res = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        if res != 0 && !sfi.hIcon.is_invalid() {
            let raw = hicon_to_straight_bgra(sfi.hIcon);
            let dual = if raw
                .as_ref()
                .is_none_or(|r| !r.pixels.chunks_exact(4).any(|p| p[3] > 8))
            {
                extract_tray_hicon_bgra(sfi.hIcon.0 as isize, out_dim)
            } else {
                None
            };
            let _ = DestroyIcon(sfi.hIcon);
            if let Some(img) = raw {
                if img.pixels.chunks_exact(4).any(|p| p[3] > 8) {
                    return Some(normalize_and_premultiply(img, out_dim));
                }
            }
            if dual.is_some() {
                return dual;
            }
        }
    }
    None
}

/// Extracts crisp 128px native Windows 10/11 system icons directly from Windows shell &
/// `imageres.dll` (`explorer`, `downloads`, `trash_empty`, `trash_full`, `settings`) with zero
/// bundled image assets so the `win11` icon style matches the host OS natively!
pub fn extract_win11_system_icon(kind: &str, desired_size: i32) -> Option<IconBitmap> {
    let dim = desired_size.clamp(64, 160) as u32;
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let imageres = format!("{windir}\\System32\\imageres.dll");
    match kind {
        "explorer" => {
            let exp = format!("{windir}\\explorer.exe");
            extract_direct_shell_image(&exp, dim)
                .or_else(|| extract_indexed_icon_bgra(&exp, 0, dim))
        }
        "downloads" => {
            let dl_path = dirs::download_dir().map(|p| p.to_string_lossy().to_string());
            dl_path
                .as_deref()
                .and_then(|p| extract_direct_shell_image(p, dim))
                .or_else(|| extract_indexed_icon_bgra(&imageres, -184, dim))
                .or_else(|| extract_indexed_icon_bgra(&imageres, -3, dim))
        }
        "trash_empty" => extract_indexed_icon_bgra(&imageres, -55, dim)
            .or_else(|| {
                extract_direct_shell_image("shell:::{645FF040-5081-101B-9F08-00AA002F954E}", dim)
            }),
        "trash_full" => extract_indexed_icon_bgra(&imageres, -54, dim)
            .or_else(|| {
                extract_direct_shell_image("shell:::{645FF040-5081-101B-9F08-00AA002F954E}", dim)
            }),
        "settings" => {
            let sys_settings = format!("{windir}\\ImmersiveControlPanel\\SystemSettings.exe");
            extract_direct_shell_image(
                "shell:AppsFolder\\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
                dim,
            )
            .or_else(|| extract_direct_shell_image(&sys_settings, dim))
            .or_else(|| extract_indexed_icon_bgra(&imageres, -114, dim))
        }
        _ => None,
    }
}

pub fn extract_icon_bgra(path: &str, desired_size: i32) -> Option<IconBitmap> {
    if path.is_empty() {
        return None;
    }
    let out_dim = desired_size.clamp(64, 160) as u32;

    // For `.lnk` shortcuts, resolve the custom IconLocation or target `.exe` FIRST so we extract
    // crisp 256px native icons WITHOUT Windows' ugly shortcut-arrow overlay!
    if path.to_ascii_lowercase().ends_with(".lnk") {
        if let Some(res) = resolve_shortcut(path) {
            if !res.icon_path.is_empty() && Path::new(&res.icon_path).exists() {
                if res.icon_index != 0 {
                    if let Some(bmp) = extract_indexed_icon_bgra(&res.icon_path, res.icon_index, out_dim) {
                        return Some(bmp);
                    }
                } else if let Some(bmp) = extract_direct_shell_image(&res.icon_path, out_dim) {
                    return Some(bmp);
                }
            }
            if !res.target_path.is_empty()
                && res.target_path.to_ascii_lowercase().ends_with(".exe")
                && Path::new(&res.target_path).exists()
            {
                if let Some(bmp) = extract_direct_shell_image(&res.target_path, out_dim) {
                    return Some(bmp);
                }
            }
        }
    }

    extract_direct_shell_image(path, out_dim)
}

unsafe fn hicon_to_straight_bgra(hicon: HICON) -> Option<IconBitmap> {
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(hicon, &mut info).is_err() {
            return None;
        }
        let res = if !info.hbmColor.is_invalid() {
            hbitmap_to_straight_bgra(info.hbmColor, false)
        } else {
            None
        };
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }
        res
    }
}

/// Reads an HBITMAP into straight-alpha BGRA32 (un-premultiplying if `src_is_premul` is true
/// so our normalizer can crop/resize/squircle-mask cleanly without dark edge fringes).
unsafe fn hbitmap_to_straight_bgra(hbmp: HBITMAP, src_is_premul: bool) -> Option<IconBitmap> {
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
        if w == 0 || h == 0 || w > 512 || h > 512 {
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

        let has_alpha = pixels.chunks_exact(4).any(|p| p[3] != 0);
        if !has_alpha {
            for px in pixels.chunks_exact_mut(4) {
                if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                    px[3] = 255;
                }
            }
        } else if src_is_premul {
            for px in pixels.chunks_exact_mut(4) {
                let a = px[3] as u32;
                if a > 0 && a < 255 {
                    px[0] = ((px[0] as u32 * 255) / a).min(255) as u8;
                    px[1] = ((px[1] as u32 * 255) / a).min(255) as u8;
                    px[2] = ((px[2] as u32 * 255) / a).min(255) as u8;
                }
            }
        }

        Some(IconBitmap {
            width: w,
            height: h,
            pixels,
        })
    }
}

#[inline]
fn alpha_at(img: &IconBitmap, x: i32, y: i32) -> u8 {
    let cx = x.clamp(0, img.width as i32 - 1) as usize;
    let cy = y.clamp(0, img.height as i32 - 1) as usize;
    img.pixels[(cy * img.width as usize + cx) * 4 + 3]
}

/// Pure-Rust macOS Dock icon normalizer (ported from MacDesk icon-extractor.cs):
/// 1) Strips Windows 10's hollow 256px wireframe box around small 16px-48px legacy Win32 icons.
/// 2) Wraps tiny legacy icons cleanly inside a glossy macOS rounded-squircle badge.
/// 3) Insets full-bleed square UWP tiles (Settings/Calculator/etc.) to 86% with crisp squircle corners.
/// 4) Crops excessive transparent padding on medium icons so every Dock icon has identical visual weight.
/// 5) Outputs crisp premultiplied BGRA32 ready for Direct2D.
fn normalize_and_premultiply(src: IconBitmap, out_size: u32) -> IconBitmap {
    let bw = src.width as i32;
    let bh = src.height as i32;

    let mut min_x = bw;
    let mut min_y = bh;
    let mut max_x = -1i32;
    let mut max_y = -1i32;

    for y in 0..bh {
        let row = (y as usize) * (bw as usize) * 4;
        for x in 0..bw {
            if src.pixels[row + (x as usize) * 4 + 3] > 10 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    if max_x < 0 {
        return premultiply_resize(&src, 0, 0, bw, bh, out_size, false, false);
    }

    // Detect Windows 10 hollow 256px wireframe box around tiny 16px/32px legacy Win32 icons
    let mut stripped_wireframe = false;
    if bw >= 128
        && bh >= 128
        && ((max_x - min_x + 1) as f32) >= bw as f32 * 0.85
        && ((max_y - min_y + 1) as f32) >= bh as f32 * 0.85
    {
        let mut ring_total = 0u32;
        let mut ring_opaque = 0u32;
        for y in 12..(bh - 12) {
            let row = (y as usize) * (bw as usize) * 4;
            for x in 12..(bw - 12) {
                if x < 28 || x >= bw - 28 || y < 28 || y >= bh - 28 {
                    ring_total += 1;
                    if src.pixels[row + (x as usize) * 4 + 3] > 28 {
                        ring_opaque += 1;
                    }
                }
            }
        }
        if ring_total > 0 && (ring_opaque as f32) < (ring_total as f32) * 0.04 {
            let mut imin_x = bw;
            let mut imin_y = bh;
            let mut imax_x = -1;
            let mut imax_y = -1;
            for y in 16..(bh - 16) {
                let row = (y as usize) * (bw as usize) * 4;
                for x in 16..(bw - 16) {
                    if src.pixels[row + (x as usize) * 4 + 3] > 18 {
                        imin_x = imin_x.min(x);
                        imin_y = imin_y.min(y);
                        imax_x = imax_x.max(x);
                        imax_y = imax_y.max(y);
                    }
                }
            }
            if imax_x >= imin_x
                && ((imax_x - imin_x + 1) as f32) <= bw as f32 * 0.62
                && ((imax_y - imin_y + 1) as f32) <= bh as f32 * 0.62
            {
                min_x = imin_x;
                min_y = imin_y;
                max_x = imax_x;
                max_y = imax_y;
                stripped_wireframe = true;
            }
        }
    }

    let w = (max_x - min_x + 1).max(1);
    let h = (max_y - min_y + 1).max(1);
    let side = w.max(h);

    let corner_opaque = !stripped_wireframe
        && alpha_at(&src, min_x + 2, min_y + 2) > 200
        && alpha_at(&src, max_x - 2, min_y + 2) > 200
        && alpha_at(&src, min_x + 2, max_y - 2) > 200
        && alpha_at(&src, max_x - 2, max_y - 2) > 200;

    // Case 1: Full-bleed square tile -> inset 86% with crisp macOS squircle rounded corners
    if corner_opaque && (w as f32) >= bw as f32 * 0.84 && (h as f32) >= bh as f32 * 0.84 {
        return premultiply_resize(&src, min_x, min_y, w, h, out_size, true, false);
    }

    // Case 2: Tiny legacy Win32 icon (or wireframe-stripped) -> wrap inside refined macOS squircle tile
    if stripped_wireframe || side <= 44 {
        return premultiply_resize(&src, min_x, min_y, w, h, out_size, false, true);
    }

    // Case 3: Medium/normal icon -> trim excess transparent border cleanly preserving aspect ratio
    let pad = (side as f32 * 0.08).round() as i32;
    let crop_side = side + pad * 2;
    let cx = min_x + w / 2;
    let cy = min_y + h / 2;
    premultiply_resize(
        &src,
        cx - crop_side / 2,
        cy - crop_side / 2,
        crop_side,
        crop_side,
        out_size,
        false,
        false,
    )
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, r: f32) -> f32 {
    let qx = px.abs() - half_w + r;
    let qy = py.abs() - half_h + r;
    let out_d = (qx.max(0.0).hypot(qy.max(0.0))) - r;
    let in_d = qx.max(qy).min(0.0);
    out_d + in_d
}

fn sample_bilinear(img: &IconBitmap, fx: f32, fy: f32) -> [f32; 4] {
    if fx < -0.5 || fy < -0.5 || fx > img.width as f32 - 0.5 || fy > img.height as f32 - 0.5 {
        return [0.0; 4];
    }
    let x0 = fx.floor() as i32;
    let y0 = fy.floor() as i32;
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let get = |x: i32, y: i32| -> [f32; 4] {
        if x < 0 || y < 0 || x >= img.width as i32 || y >= img.height as i32 {
            return [0.0; 4];
        }
        let i = (y as usize * img.width as usize + x as usize) * 4;
        let a = img.pixels[i + 3] as f32 / 255.0;
        [
            img.pixels[i] as f32 * a,
            img.pixels[i + 1] as f32 * a,
            img.pixels[i + 2] as f32 * a,
            a,
        ]
    };

    let c00 = get(x0, y0);
    let c10 = get(x0 + 1, y0);
    let c01 = get(x0, y0 + 1);
    let c11 = get(x0 + 1, y0 + 1);

    let mut out = [0.0; 4];
    for k in 0..4 {
        let top = c00[k] + (c10[k] - c00[k]) * tx;
        let bot = c01[k] + (c11[k] - c01[k]) * tx;
        out[k] = top + (bot - top) * ty;
    }
    out
}

/// Exact area-averaging box filter for razor-sharp Retina downscaling (256px -> 96/112px)
/// without bilinear pixel-skipping aliasing or muddy edges!
fn sample_area(img: &IconBitmap, u0: f32, v0: f32, u1: f32, v1: f32) -> [f32; 4] {
    let w = img.width as i32;
    let h = img.height as i32;
    let ix0 = (u0.floor() as i32).max(0);
    let iy0 = (v0.floor() as i32).max(0);
    let ix1 = (u1.ceil() as i32).min(w);
    let iy1 = (v1.ceil() as i32).min(h);
    if ix0 >= ix1 || iy0 >= iy1 {
        return [0.0; 4];
    }
    let mut acc = [0.0f32; 4];
    let mut weight_sum = 0.0f32;
    for y in iy0..iy1 {
        let wy = ((y as f32 + 1.0).min(v1) - (y as f32).max(v0)).max(0.0);
        if wy <= 0.0 {
            continue;
        }
        let row = (y as usize) * (img.width as usize) * 4;
        for x in ix0..ix1 {
            let wx = ((x as f32 + 1.0).min(u1) - (x as f32).max(u0)).max(0.0);
            let wt = wx * wy;
            if wt <= 0.0 {
                continue;
            }
            let i = row + (x as usize) * 4;
            let a = img.pixels[i + 3] as f32 / 255.0;
            acc[0] += img.pixels[i] as f32 * a * wt;
            acc[1] += img.pixels[i + 1] as f32 * a * wt;
            acc[2] += img.pixels[i + 2] as f32 * a * wt;
            acc[3] += a * wt;
            weight_sum += wt;
        }
    }
    if weight_sum > 1e-6 {
        let inv = 1.0 / weight_sum;
        [acc[0] * inv, acc[1] * inv, acc[2] * inv, acc[3] * inv]
    } else {
        [0.0; 4]
    }
}

#[allow(clippy::too_many_arguments)]
fn premultiply_resize(
    src: &IconBitmap,
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    out_size: u32,
    squircle_inset: bool,
    glossy_tile_bg: bool,
) -> IconBitmap {
    let n = out_size as usize;
    let nf = out_size as f32;
    let mut pixels = vec![0u8; n * n * 4];

    let tile_pad = nf * 0.07;
    let tile_half = (nf - tile_pad * 2.0) * 0.5;
    let tile_rad = tile_half * 2.0 * 0.225;
    let center = nf * 0.5;

    let glyph_frac = if glossy_tile_bg {
        if sw.max(sh) <= 24 { 0.48 } else { 0.60 }
    } else if squircle_inset {
        0.86
    } else {
        0.94
    };
    let max_dim = sw.max(sh).max(1) as f32;
    let scale = (nf * glyph_frac) / max_dim;
    let dst_w = sw as f32 * scale;
    let dst_h = sh as f32 * scale;
    let dst_x0 = (nf - dst_w) * 0.5;
    let dst_y0 = (nf - dst_h) * 0.5;

    for y in 0..n {
        for x in 0..n {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            let mut bg_b = 0.0f32;
            let mut bg_g = 0.0f32;
            let mut bg_r = 0.0f32;
            let mut bg_a = 0.0f32;

            let mask_alpha = if squircle_inset || glossy_tile_bg {
                let d = sd_rounded_box(px - center, py - center, tile_half, tile_half, tile_rad);
                (0.5 - d).clamp(0.0, 1.0)
            } else {
                1.0
            };

            if glossy_tile_bg && mask_alpha > 0.001 {
                let t = ((py - tile_pad) / (nf - tile_pad * 2.0)).clamp(0.0, 1.0);
                // Glossy macOS silver-white squircle tile (#F8FAFE -> #DCE3EE)
                bg_r = (248.0 - 28.0 * t) * mask_alpha;
                bg_g = (250.0 - 23.0 * t) * mask_alpha;
                bg_b = (254.0 - 16.0 * t) * mask_alpha;
                bg_a = mask_alpha;
            }

            let fg = if scale < 0.85 {
                let u0 = sx as f32 + (px - 0.5 - dst_x0) / scale;
                let v0 = sy as f32 + (py - 0.5 - dst_y0) / scale;
                let u1 = sx as f32 + (px + 0.5 - dst_x0) / scale;
                let v1 = sy as f32 + (py + 0.5 - dst_y0) / scale;
                let bx0 = sx as f32;
                let by0 = sy as f32;
                let bx1 = (sx + sw) as f32;
                let by1 = (sy + sh) as f32;
                let cu0 = u0.max(bx0);
                let cv0 = v0.max(by0);
                let cu1 = u1.min(bx1);
                let cv1 = v1.min(by1);
                if cu1 > cu0 && cv1 > cv0 {
                    sample_area(src, cu0, cv0, cu1, cv1)
                } else {
                    [0.0; 4]
                }
            } else {
                let u = (px - dst_x0) / scale;
                let v = (py - dst_y0) / scale;
                if u >= 0.0 && v >= 0.0 && u <= sw as f32 && v <= sh as f32 {
                    sample_bilinear(src, sx as f32 + u - 0.5, sy as f32 + v - 0.5)
                } else {
                    [0.0; 4]
                }
            };

            let (mut out_b, mut out_g, mut out_r, mut out_a) = if glossy_tile_bg {
                let inv = 1.0 - fg[3];
                (
                    fg[0] + bg_b * inv,
                    fg[1] + bg_g * inv,
                    fg[2] + bg_r * inv,
                    fg[3] + bg_a * inv,
                )
            } else {
                (
                    fg[0] * mask_alpha,
                    fg[1] * mask_alpha,
                    fg[2] * mask_alpha,
                    fg[3] * mask_alpha,
                )
            };

            out_b = out_b.clamp(0.0, 255.0);
            out_g = out_g.clamp(0.0, 255.0);
            out_r = out_r.clamp(0.0, 255.0);
            out_a = (out_a * 255.0).clamp(0.0, 255.0);

            let idx = (y * n + x) * 4;
            pixels[idx] = out_b.round() as u8;
            pixels[idx + 1] = out_g.round() as u8;
            pixels[idx + 2] = out_r.round() as u8;
            pixels[idx + 3] = out_a.round() as u8;
        }
    }

    IconBitmap {
        width: out_size,
        height: out_size,
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a single-image 64x64 opaque 32-bit ICO with one solid colour.
    fn write_test_ico(path: &Path, bgr: [u8; 3]) {
        let size = 64u32;
        let mask_stride = size.div_ceil(32) * 4;
        let xor_len = size * size * 4;
        let mask_len = mask_stride * size;
        let mut out = Vec::new();
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&[size as u8, size as u8, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(40 + xor_len + mask_len).to_le_bytes());
        out.extend_from_slice(&22u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(size as i32).to_le_bytes());
        out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&xor_len.to_le_bytes());
        for _ in 0..4 {
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        for _ in 0..(size * size) {
            out.extend_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }
        out.resize(out.len() + mask_len as usize, 0);
        std::fs::write(path, out).unwrap();
    }

    /// Issue #33: on Windows 10, IShellItemImageFactory returns the generic blank-page
    /// icon for `.ico` files. A shortcut whose IconLocation is `foo.ico,0` must still
    /// extract the real icon instead of accepting that generic image.
    #[test]
    fn ico_icon_locations_extract_the_real_icon() {
        let stem = format!("macdesk-ico-test-{}", std::process::id());
        let dir = std::env::temp_dir();
        let ico = dir.join(format!("{stem}.ico"));
        let lnk = dir.join(format!("{stem}.lnk"));
        let expected = [0x10u8, 0x40u8, 0xE0u8];
        write_test_ico(&ico, expected);

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            let target = to_wide("C:\\Windows\\System32\\notepad.exe");
            link.SetPath(PCWSTR(target.as_ptr())).unwrap();
            let icon = to_wide(ico.to_str().unwrap());
            link.SetIconLocation(PCWSTR(icon.as_ptr()), 0).unwrap();
            let persist: IPersistFile = link.cast().unwrap();
            let lnk_wide = to_wide(lnk.to_str().unwrap());
            persist.Save(PCWSTR(lnk_wide.as_ptr()), true).unwrap();
            let _ = CoUninitialize();
        }

        for path in [&ico, &lnk] {
            let bmp = extract_icon_bgra(path.to_str().unwrap(), 112).expect("icon bitmap");
            assert_eq!((bmp.width, bmp.height), (112, 112), "{path:?}");
            let at = |x: usize, y: usize| {
                let i = (y * bmp.width as usize + x) * 4;
                [bmp.pixels[i], bmp.pixels[i + 1], bmp.pixels[i + 2], bmp.pixels[i + 3]]
            };
            let centre = at(56, 56);
            for (channel, wanted) in expected.iter().enumerate() {
                assert!(
                    (centre[channel] as i32 - *wanted as i32).abs() <= 4,
                    "{path:?} centre={centre:?} expected BGR={expected:?}"
                );
            }
            assert!(centre[3] >= 250, "{path:?} centre={centre:?}");
            assert_eq!(at(0, 0)[3], 0, "{path:?} squircle corner should be transparent");
        }

        let _ = std::fs::remove_file(&ico);
        let _ = std::fs::remove_file(&lnk);
    }

    #[test]
    fn extracts_native_win11_system_icons() {
        for kind in ["explorer", "downloads", "trash_empty", "trash_full", "settings"] {
            let bmp = extract_win11_system_icon(kind, 96)
                .unwrap_or_else(|| panic!("expected native Windows icon for {kind}"));
            assert_eq!(bmp.width, 96);
            assert_eq!(bmp.height, 96);
            assert!(
                bmp.pixels.chunks_exact(4).any(|p| p[3] > 24),
                "expected visible alpha pixels for {kind}"
            );
        }
    }
}
