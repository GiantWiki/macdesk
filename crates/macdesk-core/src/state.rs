use crate::ai_quota::AiQuotaSnapshot;
use crate::dock_metrics::ScreenRect;
use crate::stage_model::StageCategory;
use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub exe_path: String,
    pub app_name: String,
    /// Canonical launch executable declared by the window via
    /// `System.AppUserModel.RelaunchCommand`. A window hosted by a helper process
    /// (e.g. `steamwebhelper.exe`) points back to the app's real executable.
    pub relaunch_exe: String,
    /// `System.AppUserModel.ID` declared by the window (if any), used to match
    /// pinned shortcuts/AppUserModel identities the way the Windows taskbar does.
    pub app_user_model_id: String,
    pub minimized: bool,
    pub maximized: bool,
    pub rect: Option<ScreenRect>,
    pub is_active: bool,
}

#[derive(Debug, Clone)]
pub struct DockAppEntry {
    pub uid: String,
    pub name: String,
    pub exe_path: String,
    pub icon_key: String,
    pub pinned: bool,
    pub running: bool,
    pub active: bool,
    pub windows: Vec<WindowInfo>,
    pub kind: DockEntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEntryKind {
    Finder,
    Launchpad,
    App,
    Downloads,
    Trash,
    Settings,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MediaKind {
    #[default]
    Unknown,
    Music,
    Video,
    Image,
}

#[derive(Debug, Clone, Default)]
pub struct MediaState {
    pub seekable: bool,
    pub active: bool,
    pub playing: bool,
    pub kind: MediaKind,
    pub title: String,
    pub artist: String,
    pub app_name: String,
    pub pos_sec: f64,
    pub dur_sec: f64,
}

impl MediaState {
    pub fn has_lyrics_duration(&self) -> bool {
        self.dur_sec.is_finite() && self.dur_sec >= 10.0
    }

    pub fn is_browser_source(&self) -> bool {
        let name = self.app_name.rsplit(['\\', '/']).next().unwrap_or_default();
        let stem = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name);
        ["msedge", "chrome", "firefox", "brave", "vivaldi",
            "opera", "opera_gx", "chromium", "arc", "zen",
            "Microsoft.MicrosoftEdge_8wekyb3d8bbwe!MicrosoftEdge"]
            .iter().any(|browser| stem.eq_ignore_ascii_case(browser) || name.eq_ignore_ascii_case(browser))
    }

    pub fn can_lookup_lyrics(&self) -> bool {
        let title = self.title.trim();
        let artist = self.artist.trim();
        if !self.active || title.is_empty() || title.len() > 300 || artist.len() > 300 {
            return false;
        }
        let has_duration = self.has_lyrics_duration();
        if !self.is_browser_source() {
            return !matches!(self.kind, MediaKind::Video | MediaKind::Image)
                && !artist.is_empty() && has_duration;
        }
        match self.kind {
            MediaKind::Image => false,
            MediaKind::Video => !artist.is_empty() && has_duration,
            MediaKind::Music => !artist.is_empty() || has_duration,
            MediaKind::Unknown => !artist.is_empty(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AudioAppSession {
    pub key: String,
    pub pid: u32,
    pub name: String,
    pub volume: u8,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Debug, Clone, Default)]
pub struct AudioState {
    pub volume: u8,
    pub muted: bool,
    pub device_name: String,
    pub default_id: String,
    pub devices: Vec<AudioDeviceInfo>,
    pub sessions: Vec<AudioAppSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PeripheralKind {
    #[default]
    Device,
    Laptop,
    Mouse,
    Keyboard,
    Headphones,
    Speaker,
    Gamepad,
    Stylus,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PeripheralBattery {
    pub id: String,
    pub name: String,
    pub kind: PeripheralKind,
    pub percent: u8,
    pub charging: bool,
    pub connected: bool,
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct SystemStats {
    pub cpu_pct: u8,
    pub ram_pct: u8,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub battery_pct: u8,
    pub battery_charging: bool,
    pub has_battery: bool,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub brightness: i32, // -1 if unavailable
    pub recycle_count: u64,
    pub process_mem_mb: f32,
}

#[derive(Debug, Clone, Default)]
pub struct TrayAppItem {
    pub id: String,
    pub hwnd: isize,
    pub uid: u32,
    pub callback_msg: u32,
    pub u_version: u32,
    pub pid: u32,
    pub h_icon: isize,
    pub title: String,
    pub status: String,
    pub tooltip: String,
    pub exe_path: String,
    pub icon_key: String,
    pub is_system: bool,
}

impl TrayAppItem {
    /// Returns a durable, reboot-resilient identifier used to pin favorite tray icons
    /// permanently onto the right side of the top MenuBar.
    pub fn pin_key(&self) -> String {
        if self.is_system {
            let t = self.title.trim().to_ascii_lowercase();
            return format!("sys:{}", if t.is_empty() { "device" } else { &t });
        }
        if !self.exe_path.trim().is_empty() {
            if let Some(stem) = std::path::Path::new(&self.exe_path)
                .file_stem()
                .and_then(|s| s.to_str())
            {
                let low = stem.trim().to_ascii_lowercase();
                if !low.is_empty() {
                    let norm = match low.as_str() {
                        "wechat" | "weixin" => "wechat",
                        "qq" | "qqnt" | "qqsclauncher" => "qq",
                        "dingtalk" | "dingtalklauncher" => "dingtalk",
                        "feishu" | "lark" => "feishu",
                        other => other,
                    };
                    return format!("exe:{norm}");
                }
            }
        }
        let t = self.title.trim().to_ascii_lowercase();
        format!("title:{}", if t.is_empty() { &self.id } else { &t })
    }
}

#[derive(Debug, Clone, Default)]
pub struct NotificationItem {
    pub id: i64,
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub timestamp_sec: i64,
}

#[derive(Debug, Clone)]
pub struct AppCatalogItem {
    pub name: String,
    pub path: String,
    pub icon_key: String,
}

#[derive(Debug, Clone, Default)]
pub struct WallpaperItem {
    pub id: String,
    pub name: String,
    pub path: String,
    pub thumb_key: String,
    pub accent_top: [u8; 3],
    pub accent_mid: [u8; 3],
    pub accent_bot: [u8; 3],
    /// Optional remote metadata. The settings UI intentionally keeps these out of the card label,
    /// while the app retains the original page and author source for traceability.
    pub remote: bool,
    pub download_url: String,
    pub thumbnail_url: String,
    pub source_author: String,
    pub source_url: String,
    pub resolution: String,
}

#[derive(Debug, Clone)]
pub struct StageWindowCard {
    pub hwnd: isize,
    pub title: String,
    pub app_name: String,
    pub exe_path: String,
    pub category: StageCategory,
    pub unread: u32,
    pub minimized: bool,
    pub is_active: bool,
    pub recently_updated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct IslandRuntimeState {
    pub media: MediaState,
    pub subtitle_active: bool,
    pub subtitle_text: String,
    pub timer_running: bool,
    pub timer_remaining_sec: u32,
    pub timer_total_sec: u32,
    pub notif_unread: usize,
    pub dnd: bool,
    pub keep_awake: bool,
    pub night_shift: bool,
    pub desktop_icons_visible: bool,
    pub dark_mode: bool,
    pub cam_in_use: bool,
    pub mic_in_use: bool,
    pub net_rx_bps: u64,
    pub shelf_files: Vec<String>,
    pub note: String,
    pub ai_compact_text: String,
    pub ai_has_data: bool,
    pub ai_is_low: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ProxyStatus {
    pub active: bool,
    pub controllable: bool,
    pub controller_url: String,
    pub secret: String,
    pub mode: String,       // rule | global | direct
    pub mode_label: String, // 规则 | 全局 | 直连
    pub node_name: String,
    pub delay_ms: Option<u32>,
    pub server: String,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateStatus {
    pub checking: bool,
    pub downloading: bool,
    pub installing: bool,
    pub has_update: bool,
    pub current_version: String,
    pub latest_version: String,
    pub release_notes: String,
    pub release_url: String,
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    /// SHA-256 from the GitHub asset or its official release manifest.
    /// Without one, only the manual release page is available.
    pub asset_sha256: Option<[u8; 32]>,
    pub downloaded_path: String,
    pub checked_at: String,
    pub status_text: String,
    pub error: String,
}

impl UpdateStatus {
    pub fn can_download(&self) -> bool {
        self.has_update
            && !self.asset_url.trim().is_empty()
            && !self.asset_name.trim().is_empty()
            && self.asset_sha256.is_some()
    }
}

#[derive(Debug, Clone, Default)]
pub struct WeatherSnapshot {
    pub city: String,
    pub temp_c: i32,
    pub min_c: Option<i32>,
    pub max_c: Option<i32>,
    pub humidity: u8,
    pub wind_kmh: u8,
    pub condition: String,
    pub icon: String,
    pub updated_at: String,
    pub ok: bool,
    pub error: String,
}

#[derive(Debug, Clone, Default)]
pub struct AppSnapshot {
    pub active_hwnd: isize,
    pub active_exe_path: String,
    pub active_class: String,
    pub native_compatibility: bool,
    pub active_app_name: String,
    pub active_window_title: String,
    pub fullscreen_active: bool,
    pub primary_has_maximized: bool,
    pub foreground_overlaps_menubar: bool,
    pub dock_overlapped: bool,
    pub windows: Vec<WindowInfo>,
    pub audio: AudioState,
    pub media: MediaState,
    pub media_lyric: Option<String>,
    pub stats: SystemStats,
    pub peripherals: Vec<PeripheralBattery>,
    pub notifications: Vec<NotificationItem>,
    pub tray_items: Vec<TrayAppItem>,
    pub ai_quota: AiQuotaSnapshot,
    pub weather_by_city: HashMap<String, WeatherSnapshot>,
    pub proxy: ProxyStatus,
    pub update: UpdateStatus,
    pub recent_logs: Vec<String>,
    pub log_file_path: String,
    pub log_file_size_kb: u64,
    pub catalog: Vec<AppCatalogItem>,
    pub wallpapers: Vec<WallpaperItem>,
    pub current_wallpaper: String,
    pub downloads: Vec<String>,
    pub dark_mode_os: bool,
    pub desktop_icons_visible: bool,
    pub keep_awake: bool,
    pub night_shift: bool,
    /// Windows actually offers hibernate (registry `HibernateEnabled` + hibernate file), so the
    /// Control Center can show a stable 休眠 tile instead of a button that silently sleeps.
    pub hibernate_available: bool,
    /// The Windows overflow flyout is on screen right now (issue #17 close affordance).
    pub native_tray_visible: bool,
    pub cam_in_use: bool,
    pub mic_in_use: bool,
}

impl AppSnapshot {
    pub fn shell_suspended(&self) -> bool {
        self.fullscreen_active || self.native_compatibility
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_pin_key_normalizes_aliases_and_system_items() {
        let wx = TrayAppItem {
            exe_path: r"C:\Program Files\Tencent\Weixin\Weixin.exe".into(),
            title: "微信".into(),
            ..Default::default()
        };
        let wx_old = TrayAppItem {
            exe_path: r"D:\Apps\WeChat\WeChat.exe".into(),
            title: "WeChat".into(),
            ..Default::default()
        };
        assert_eq!(wx.pin_key(), "exe:wechat");
        assert_eq!(wx_old.pin_key(), "exe:wechat");

        let qq = TrayAppItem {
            exe_path: r"C:\QQNT\QQNT.exe".into(),
            title: "QQ".into(),
            ..Default::default()
        };
        assert_eq!(qq.pin_key(), "exe:qq");

        let bt = TrayAppItem {
            exe_path: r"C:\Windows\explorer.exe".into(),
            title: "蓝牙设备".into(),
            is_system: true,
            ..Default::default()
        };
        assert_eq!(bt.pin_key(), "sys:蓝牙设备");
    }

    #[test]
    fn netease_web_track_is_eligible_for_synced_lyrics() {
        let track = MediaState {
            active: true,
            playing: true,
            kind: MediaKind::Music,
            title: "原点 (Stasis)".into(),
            artist: "TREEZY".into(),
            app_name: "msedge.exe".into(),
            dur_sec: 160.0,
            ..MediaState::default()
        };
        assert!(track.is_browser_source());
        assert!(track.can_lookup_lyrics());

        let mut paused = track.clone();
        paused.playing = false;
        paused.app_name = "MSEdge".into();
        assert!(paused.is_browser_source());
        assert!(paused.can_lookup_lyrics());

        let mut missing_duration = track.clone();
        missing_duration.dur_sec = 0.0;
        missing_duration.artist.clear();
        assert!(!missing_duration.can_lookup_lyrics());
    }
}
