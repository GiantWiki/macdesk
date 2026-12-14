use anyhow::{anyhow, Result};
use macdesk_core::state::WallpaperItem;
use serde::Deserialize;

use crate::wallpapers::wallpapers_dir;
use crate::winhttp::http_get_text_timeout_direct;

const FEATURED_URL: &str = "https://wallhaven.cc/api/v1/search?categories=111&purity=100&sorting=toplist&topRange=1M&atleast=2560x1440&order=desc&page=1";
const MAX_FEATURED: usize = 6;

#[derive(Debug, Deserialize)]
struct SearchResponse {
    data: Vec<WallpaperRecord>,
}

#[derive(Debug, Deserialize)]
struct WallpaperRecord {
    id: String,
    url: String,
    path: String,
    resolution: String,
    dimension_x: u32,
    dimension_y: u32,
    colors: Vec<String>,
    purity: String,
    #[serde(default)]
    source: String,
    thumbs: ThumbnailUrls,
}

#[derive(Debug, Deserialize)]
struct ThumbnailUrls {
    #[serde(default)]
    large: String,
}

/// Reads a small SFW high-resolution catalog from Wallhaven's documented API.
/// The catalog contains metadata only. Original files are downloaded after an explicit click.
pub fn fetch_featured_wallpapers() -> Result<Vec<WallpaperItem>> {
    let body = http_get_text_timeout_direct(FEATURED_URL, None, 8_000)?;
    let response: SearchResponse = serde_json::from_str(&body)
        .map_err(|err| anyhow!("Wallhaven API 返回无效 JSON: {err}"))?;
    let mut items = Vec::new();
    for record in response.data.into_iter().filter(|item| item.purity == "sfw").take(MAX_FEATURED) {
        if !is_allowed_image_url(&record.path) || record.id.trim().is_empty() {
            continue;
        }
        let resolution = if record.resolution.trim().is_empty() {
            format!("{}×{}", record.dimension_x, record.dimension_y)
        } else {
            record.resolution.clone()
        };
        let target = wallpapers_dir().join(format!("wallhaven-{}.jpg", record.id));
        let target_str = target.to_string_lossy().to_string();
        let colors = record
            .colors
            .iter()
            .filter_map(|color| parse_hex_color(color))
            .collect::<Vec<_>>();
        let top = colors.first().copied().unwrap_or([28, 38, 70]);
        let mid = colors.get(1).copied().unwrap_or([82, 112, 164]);
        let bot = colors.get(2).copied().unwrap_or([18, 24, 44]);
        items.push(WallpaperItem {
            id: format!("wallhaven-{}", record.id),
            name: format!("在线精选 · {resolution}"),
            path: target_str.clone(),
            thumb_key: format!("wall:{target_str}"),
            accent_top: top,
            accent_mid: mid,
            accent_bot: bot,
            remote: true,
            download_url: record.path,
            thumbnail_url: record.thumbs.large,
            source_author: record.source,
            source_url: record.url,
            resolution,
        });
    }
    Ok(items)
}

pub fn is_allowed_image_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://w.wallhaven.cc/")
        && (lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png"))
}

/// Wallhaven serves gallery thumbnails from a separate, read-only host. Keep
/// this allowlist separate from original downloads so cards can load previews
/// without ever widening the full-resolution download policy.
pub fn is_allowed_thumbnail_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://th.wallhaven.cc/")
        && (lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png"))
}

fn parse_hex_color(value: &str) -> Option<[u8; 3]> {
    let hex = value.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&hex[0..2], 16).ok()?,
        u8::from_str_radix(&hex[2..4], 16).ok()?,
        u8::from_str_radix(&hex[4..6], 16).ok()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::{
        fetch_featured_wallpapers, is_allowed_image_url, is_allowed_thumbnail_url, parse_hex_color,
    };

    #[test]
    #[ignore = "uses the live Wallhaven API"]
    fn live_catalog_returns_sfw_high_resolution_items() {
        let items = fetch_featured_wallpapers().expect("Wallhaven catalog");
        assert!(!items.is_empty());
        assert!(items.iter().all(|item| item.remote && item.download_url.starts_with("https://w.wallhaven.cc/")));
        assert!(items.iter().all(|item| is_allowed_thumbnail_url(&item.thumbnail_url)));
    }

    #[test]
    fn only_wallhaven_image_hosts_are_downloadable() {
        assert!(is_allowed_image_url("https://w.wallhaven.cc/full/ab/wallhaven-abcdef.jpg"));
        assert!(!is_allowed_image_url("https://example.com/wallhaven.jpg"));
        assert!(!is_allowed_image_url("http://w.wallhaven.cc/full/ab/wallhaven-abcdef.jpg"));
    }

    #[test]
    fn thumbnail_host_is_separate_from_original_download_host() {
        assert!(is_allowed_thumbnail_url("https://th.wallhaven.cc/lg/ab/abcdef.jpg"));
        assert!(!is_allowed_thumbnail_url("https://w.wallhaven.cc/full/ab/wallhaven-abcdef.jpg"));
        assert!(!is_allowed_thumbnail_url("https://example.com/abcdef.jpg"));
        assert!(!is_allowed_thumbnail_url("http://th.wallhaven.cc/lg/ab/abcdef.jpg"));
    }

    #[test]
    fn wallhaven_colors_parse_without_panicking() {
        assert_eq!(parse_hex_color("#12aBc3"), Some([0x12, 0xAB, 0xC3]));
        assert_eq!(parse_hex_color("invalid"), None);
    }
}
