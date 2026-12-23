//! Short-lived Shell work. Avoid keeping Explorer extensions and icon decoders
//! resident in the desktop process. Only trusted parent-generated batches are sent.
use anyhow::{Result, ensure};
use macdesk_core::state::AppCatalogItem;
use macdesk_win32::icons::{IconBitmap, extract_icon_bgra};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

pub const ARG: &str = "--macdesk-shell-batch";
const MAX_REQUEST: u64 = 1024 * 1024;
const MAX_ITEMS: usize = 64;

pub fn serve() -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin().take(MAX_REQUEST + 1).read_to_end(&mut input)?;
    ensure!(input.len() <= MAX_REQUEST as usize);
    let (px, paths): (i32, Vec<String>) = serde_json::from_slice(&input)?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if px == 0 && paths.is_empty() {
        let apps = macdesk_win32::apps::scan_app_catalog();
        let rows: Vec<_> = apps.iter().map(|a| (&a.name, &a.path, &a.icon_key)).collect();
        serde_json::to_writer(&mut out, &rows)?;
    } else if px == BACKDROP {
        let [path, width, height, blur] = paths.as_slice() else {
            anyhow::bail!("Invalid backdrop request")
        };
        let bitmap = macdesk_win32::wallpapers::build_frosted_wallpaper_bgra_with_blur(
            path, width.parse()?, height.parse()?, blur.parse()?,
        );
        write_image(&mut out, bitmap)?;
    } else {
        ensure!(matches!(px, 96 | 112 | 144) && paths.len() <= MAX_ITEMS);
        for path in paths {
            let image = extract_icon_bgra(&path, px);
            write_image(&mut out, image)?;
        }
    }
    out.flush()?;
    Ok(())
}

fn write_image(out: &mut impl Write, image: Option<IconBitmap>) -> Result<()> {
    let (width, height) = image.as_ref().map_or((0, 0), |b| (b.width, b.height));
    out.write_all(&width.to_le_bytes())?;
    out.write_all(&height.to_le_bytes())?;
    if let Some(bitmap) = image {
        out.write_all(&bitmap.pixels)?;
    }
    Ok(())
}

// Decode the initial wallpaper once outside the desktop process. Interactive
// adjustments still share the normal in-process base image for fast previews.
const BACKDROP: i32 = -1;

pub fn initial_backdrop(path: &str, width: i32, height: i32, blur: u8) -> Option<IconBitmap> {
    let args = [path.to_owned(), width.to_string(), height.to_string(), blur.to_string()];
    batch(BACKDROP, &args)
        .and_then(|bytes| decode(&bytes, 1))
        .map(|mut images| images.pop().flatten())
        .unwrap_or_else(|_| {
            macdesk_win32::wallpapers::build_frosted_wallpaper_bgra_with_blur(path, width, height, blur)
        })
}

fn batch(px: i32, keys: &[String]) -> Result<Vec<u8>> {
    // A test harness is not a GUI executable. Its own test dispatcher must never recurse.
    ensure!(!cfg!(test));
    let request = serde_json::to_vec(&(px, keys))?;
    ensure!(request.len() <= MAX_REQUEST as usize);
    let mut child = Command::new(std::env::current_exe()?)
        .arg(ARG)
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let sent = child.stdin.take().unwrap().write_all(&request);
    let output = child.wait_with_output()?;
    sent?;
    ensure!(output.status.success());
    Ok(output.stdout)
}

pub fn catalog() -> Vec<AppCatalogItem> {
    type Row = (String, String, String);
    batch(0, &[])
        .and_then(|bytes| Ok(serde_json::from_slice::<Vec<Row>>(&bytes)?))
        .map(|items| items.into_iter().map(|(name, path, icon_key)| AppCatalogItem {
            name, path, icon_key,
        }).collect())
        .unwrap_or_else(|_| macdesk_win32::apps::scan_app_catalog())
}

fn decode(mut data: &[u8], count: usize) -> Result<Vec<Option<IconBitmap>>> {
    let mut images = Vec::with_capacity(count);
    for _ in 0..count {
        let mut header = [0; 8];
        data.read_exact(&mut header)?;
        let width = u32::from_le_bytes(header[..4].try_into()?);
        let height = u32::from_le_bytes(header[4..].try_into()?);
        if (width, height) == (0, 0) {
            images.push(None);
            continue;
        }
        ensure!((1..=512).contains(&width) && (1..=512).contains(&height));
        let mut pixels = vec![0; (width * height * 4) as usize];
        data.read_exact(&mut pixels)?;
        images.push(Some(IconBitmap { width, height, pixels }));
    }
    ensure!(data.is_empty());
    Ok(images)
}

pub fn icons(keys: &[String], px: i32) -> Vec<Option<IconBitmap>> {
    keys.chunks(MAX_ITEMS).flat_map(|chunk| {
        batch(px, chunk)
            .and_then(|data| decode(&data, chunk.len()))
            .unwrap_or_else(|_| chunk.iter().map(|key| extract_icon_bgra(key, px)).collect())
    }).collect()
}

/// Keep a small, lossless second-level cache for Launchpad only. Rebuilding the
/// GPU grid should not have to restart Shell extensions after every idle trim.
#[derive(Default)]
pub struct PackedIcons {
    entries: std::collections::VecDeque<(String, i32, Vec<u8>)>,
    bytes: usize,
}

impl PackedIcons {
    /// Hold every Launchpad page's compressed icons (about 190 catalog entries on a
    /// typical machine) instead of evicting after the first two pages.
    const MAX_ENTRIES: usize = 512;
    const LIMIT: usize = 8 * 1024 * 1024;

    pub fn insert(&mut self, key: &str, px: i32, bitmap: &IconBitmap) {
        if !matches!(px, 96 | 112 | 144) || bitmap.width != px as u32
            || bitmap.height != px as u32 || bitmap.pixels.len() != (px * px * 4) as usize
        {
            return;
        }
        let Some(data) = codec::transform(&bitmap.pixels, bitmap.pixels.len(), false) else {
            return;
        };
        while self.bytes + data.len() > Self::LIMIT || self.entries.len() >= Self::MAX_ENTRIES {
            let Some((_, _, old)) = self.entries.pop_front() else { return };
            self.bytes -= old.len();
        }
        self.bytes += data.len();
        self.entries.push_back((key.to_owned(), px, data));
    }

    pub fn get(&mut self, key: &str, px: i32) -> Option<IconBitmap> {
        let index = self.entries.iter().position(|(k, size, _)| k == key && *size == px)?;
        let entry = self.entries.remove(index)?;
        let size = (px * px * 4) as usize;
        let pixels = codec::transform(&entry.2, size, true);
        self.entries.push_back(entry);
        Some(IconBitmap {
            width: px as u32,
            height: px as u32,
            pixels: pixels.filter(|p| p.len() == size)?,
        })
    }

    pub fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }
}

mod codec {
    use std::ffi::c_void;
    type Handle = *mut c_void;

    #[link(name = "cabinet")]
    unsafe extern "system" {
        fn CreateCompressor(algorithm: u32, alloc: Handle, handle: *mut Handle) -> i32;
        fn CreateDecompressor(algorithm: u32, alloc: Handle, handle: *mut Handle) -> i32;
        fn Compress(h: Handle, src: *const u8, len: usize, dst: *mut u8, cap: usize, written: *mut usize) -> i32;
        fn Decompress(h: Handle, src: *const u8, len: usize, dst: *mut u8, cap: usize, written: *mut usize) -> i32;
        fn CloseCompressor(h: Handle) -> i32;
        fn CloseDecompressor(h: Handle) -> i32;
    }

    pub(super) fn transform(bytes: &[u8], cap: usize, decode: bool) -> Option<Vec<u8>> {
        const XPRESS: u32 = 3;
        let mut output = vec![0; cap];
        let mut handle = std::ptr::null_mut();
        let mut written = 0;
        let create = if decode { CreateDecompressor } else { CreateCompressor };
        let run = if decode { Decompress } else { Compress };
        let close = if decode { CloseDecompressor } else { CloseCompressor };
        // SAFETY: one matching handle per operation. Input and output are disjoint,
        // fully allocated slices and the API receives their exact byte lengths.
        unsafe {
            if create(XPRESS, std::ptr::null_mut(), &mut handle) == 0 {
                return None;
            }
            let ok = run(handle, bytes.as_ptr(), bytes.len(), output.as_mut_ptr(), cap, &mut written);
            close(handle);
            if ok == 0 || written > cap {
                return None;
            }
        }
        output.truncate(written);
        output.shrink_to_fit();
        Some(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_icons_are_lossless_bounded_and_dpi_specific() {
        let mut cache = PackedIcons::default();
        let bitmap = IconBitmap { width: 112, height: 112, pixels: [1, 2, 30, 255].repeat(112 * 112) };
        for i in 0..80 {
            cache.insert(&i.to_string(), 112, &bitmap);
        }
        assert!(cache.get("0", 112).is_some());
        assert!(cache.get("79", 144).is_none());
        assert_eq!(cache.get("79", 112).unwrap().pixels, bitmap.pixels);
        for i in 80..PackedIcons::MAX_ENTRIES + 4 {
            cache.insert(&i.to_string(), 112, &bitmap);
        }
        assert!(cache.get("1", 112).is_none());
        assert!(cache.get(&(PackedIcons::MAX_ENTRIES + 3).to_string(), 112).is_some());
        assert!(cache.bytes <= PackedIcons::LIMIT);
        assert_eq!(cache.bytes, cache.entries.iter().map(|e| e.2.len()).sum::<usize>());
    }

    #[test]
    fn missing_icons_do_not_shift_following_images() {
        let mut bytes = vec![0; 8];
        bytes.extend([1,0,0,0,1,0,0,0,7,8,9,255]);
        let icons = decode(&bytes, 2).unwrap();
        assert!(icons[0].is_none());
        assert_eq!(icons[1].as_ref().unwrap().pixels, [7,8,9,255]);
        assert!(decode(&bytes[..19], 2).is_err());
        assert!(decode(&bytes, 1).is_err());
        assert!(decode(&[255; 8], 1).is_err());
        assert!(super::icons(&[], 112).is_empty());
    }
}
