use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static CONFIG_WRITE_LOCK: Mutex<()> = Mutex::new(());
static CONFIG_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Write a profile file through a sibling on the same volume. Never remove
/// the last good copy when the destination is locked or a write fails.
pub fn write_state_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = CONFIG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
    let mut file = File::create_new(&tmp)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct MacDeskConfig {
    pub version: u32,
    pub first_run: bool,
    pub theme: String,       // auto | light | dark
    pub glass_style: String, // frosted | liquid | acrylic | mica
    pub glass_blur: u8,      // 0..=100 (frosted backdrop Gaussian blur intensity)
    pub glass_opacity: u8,   // 20..=100 (glass surface body opacity)
    pub icon_style: String,  // macos | win11 (system Dock icons & labels)
    pub solid_settings: bool, // keep Settings window calm & opaque regardless of Dock glass opacity
    pub settings_win_w: i32, // last user-chosen logical width of the Settings window
    pub settings_win_h: i32, // last user-chosen logical height of the Settings window
    pub brand_style: String, // clean | classic
    pub renderer: String,    // warp | hw | low-memory
    /// Per-display animation cadence, keyed by Windows display-source name (`\\.\DISPLAY1`).
    /// Values: `display` (follow that display's refresh) | `30` | `60` | `90` | `120`.
    pub frame_rate_limits: HashMap<String, String>,
    pub launch_at_login: bool,
    pub start_as_admin: bool,
    pub dock: DockConfig,
    pub menubar: MenuBarConfig,
    pub taskbar: TaskbarConfig,
    pub tray: TrayConfig,
    pub launchpad: LaunchpadConfig,
    pub stage_wall: StageWallConfig,
    pub calendar: CalendarConfig,
    pub osd: OsdConfig,
    pub notifications: NotificationsConfig,
    pub ai_quota: AiQuotaConfig,
    pub island: IslandConfig,
    pub subtitle_api: SubtitleApiConfig,
    pub window_snap: WindowSnapConfig,
    pub night_shift: NightShiftConfig,
    pub live_wallpaper: LiveWallpaperConfig,
    pub widgets: WidgetsConfig,
    pub hot_corners: HotCornersConfig,
    pub keys: KeysConfig,
    pub compatibility: CompatibilityConfig,
    pub logging: LoggingConfig,
    pub updates: UpdatesConfig,
    pub pins: Vec<DockPin>,
    pub original: Option<OriginalSystemSnapshot>,
}

impl Default for MacDeskConfig {
    fn default() -> Self {
        Self {
            version: 2,
            first_run: true,
            theme: "auto".into(),
            glass_style: "frosted".into(),
            glass_blur: 60,
            glass_opacity: 76,
            icon_style: "macos".into(),
            solid_settings: true,
            settings_win_w: 960,
            settings_win_h: 720,
            brand_style: "clean".into(),
            renderer: "warp".into(),
            frame_rate_limits: HashMap::new(),
            launch_at_login: false,
            start_as_admin: true,
            dock: DockConfig::default(),
            menubar: MenuBarConfig::default(),
            taskbar: TaskbarConfig::default(),
            tray: TrayConfig::default(),
            launchpad: LaunchpadConfig::default(),
            stage_wall: StageWallConfig::default(),
            calendar: CalendarConfig::default(),
            osd: OsdConfig::default(),
            notifications: NotificationsConfig::default(),
            ai_quota: AiQuotaConfig::default(),
            island: IslandConfig::default(),
            subtitle_api: SubtitleApiConfig::default(),
            window_snap: WindowSnapConfig::default(),
            night_shift: NightShiftConfig::default(),
            live_wallpaper: LiveWallpaperConfig::default(),
            widgets: WidgetsConfig::default(),
            hot_corners: HotCornersConfig::default(),
            keys: KeysConfig::default(),
            compatibility: CompatibilityConfig::default(),
            logging: LoggingConfig::default(),
            updates: UpdatesConfig::default(),
            pins: Vec::new(),
            original: None,
        }
    }
}

impl MacDeskConfig {
    /// Selected cadence for one display (stable Windows display-source name).
    /// Missing or invalid entries follow that display's own refresh rate.
    pub fn frame_rate_limit_for_display(&self, device: &str) -> &str {
        self.frame_rate_limits
            .get(device)
            .map(String::as_str)
            .filter(|value| matches!(*value, "30" | "60" | "90" | "120" | "display"))
            .unwrap_or("display")
    }

    /// Explicit animation frame cap for one display. `None` follows that display.
    pub fn frame_rate_cap_for_display(&self, device: &str) -> Option<u32> {
        match self.frame_rate_limit_for_display(device) {
            "30" => Some(30),
            "60" => Some(60),
            "90" => Some(90),
            "120" => Some(120),
            _ => None,
        }
    }

    pub fn set_frame_rate_limit_for_display(&mut self, device: &str, value: &str) {
        let value = match value {
            "30" | "60" | "90" | "120" | "display" => value,
            _ => "display",
        };
        if value == "display" {
            self.frame_rate_limits.remove(device);
        } else {
            self.frame_rate_limits.insert(device.to_string(), value.to_string());
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DockPin {
    pub id: String,
    pub name: String,
    pub path: String,
    pub args: String,
    pub custom_icon: String,
}

impl Default for DockPin {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            path: String::new(),
            args: String::new(),
            custom_icon: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OriginalSystemSnapshot {
    pub taskbar_auto_hide: bool,
    pub taskbar_visible: bool,
    pub dark_mode: bool,
    pub desktop_icons_visible: bool,
    pub wallpaper_path: String,
}

impl Default for OriginalSystemSnapshot {
    fn default() -> Self {
        Self {
            taskbar_auto_hide: false,
            taskbar_visible: true,
            dark_mode: false,
            desktop_icons_visible: true,
            wallpaper_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DockConfig {
    pub enabled: bool,
    /// Render a Dock on every active non-primary monitor, independently of the primary Dock.
    pub secondary_enabled: bool,
    pub secondary: SecondaryDockConfig,
    pub launch_on_source_monitor: bool,
    pub meters: DockMetersConfig,
    pub icon_size: f32,
    pub magnify: bool,
    pub magnify_size: f32,
    pub hover_style: String, // wave | lift | pop | none
    pub magnify_range: f32,
    pub magnify_speed: f32,
    pub icon_gap: f32,
    pub bottom_offset: f32,
    pub bounce: bool,
    pub show_preview: bool,
    /// Keep a last visible frame for minimized apps so Dock hover previews stay informative.
    pub minimized_preview: bool,
    /// Opt-in experimental live preview for minimized Chromium/Electron windows in the Dock.
    /// Off by default; only runs while the user hovers that app's Dock preview.
    pub experimental_live_minimized: bool,
    /// Width in logical pixels of each minimized-window preview card in the Dock popover.
    pub minimized_preview_width: f32,
    /// Height in logical pixels of each minimized-window preview card in the Dock popover.
    pub minimized_preview_height: f32,
    /// Capture rate for the opt-in minimized-window live preview (2..30 fps).
    pub experimental_live_fps: u32,
    pub show_tooltip: bool,
    pub opacity: u8,
    pub hide_mode: String,          // never | dodge | always
    pub reveal_sensitivity: String, // sensitive | balanced | strict
    pub auto_hide: bool,
    pub reserve: bool,
    pub adaptive_backdrop: bool,
    pub show_running: bool,
    pub plate: bool,
    pub show_finder: bool,
    pub show_launchpad: bool,
    pub show_downloads: bool,
    pub show_trash: bool,
    pub show_settings: bool,
    // Preserve retired folder links when saving a pre-existing configuration.
    #[serde(rename = "customBoxes", skip_serializing_if = "Vec::is_empty")]
    legacy_boxes: Vec<serde_json::Value>,
    pub hidden_apps: Vec<String>,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            secondary_enabled: false,
            secondary: SecondaryDockConfig::default(),
            launch_on_source_monitor: true,
            meters: DockMetersConfig::default(),
            icon_size: 50.0,
            magnify: true,
            magnify_size: 84.0,
            hover_style: "wave".into(),
            magnify_range: 1.95,
            magnify_speed: 18.0,
            icon_gap: 8.0,
            bottom_offset: 6.0,
            bounce: true,
            show_preview: true,
            minimized_preview: true,
            experimental_live_minimized: false,
            minimized_preview_width: 224.0,
            minimized_preview_height: 142.0,
            experimental_live_fps: 10,
            show_tooltip: true,
            opacity: 76,
            hide_mode: "never".into(),
            reveal_sensitivity: "balanced".into(),
            auto_hide: false,
            reserve: true,
            adaptive_backdrop: true,
            show_running: true,
            plate: false,
            show_finder: true,
            show_launchpad: true,
            show_downloads: true,
            show_trash: true,
            show_settings: true,
            legacy_boxes: Vec::new(),
            hidden_apps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SecondaryDockConfig {
    pub icon_size: Option<f32>,
    pub bottom_offset: Option<f32>,
    pub hide_mode: Option<String>,
    pub show_preview: Option<bool>,
    pub show_running: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct DockMetersConfig {
    pub cpu: bool,
    pub memory: bool,
    pub style: DockMeterStyle,
    pub position: DockMeterPosition,
    pub displays: DockMeterDisplays,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DockMeterStyle {
    #[default]
    Rings,
    Bars,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DockMeterPosition {
    Left,
    #[default]
    Right,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DockMeterDisplays {
    #[default]
    Primary,
    Secondary,
    Both,
}

impl DockMetersConfig {
    pub fn shown_on(self, secondary: bool) -> bool {
        (self.cpu || self.memory)
            && match self.displays {
                DockMeterDisplays::Primary => !secondary,
                DockMeterDisplays::Secondary => secondary,
                DockMeterDisplays::Both => true,
            }
    }
}

impl DockConfig {
    pub fn for_secondary(&self) -> Self {
        let mut dock = self.clone();
        dock.enabled = self.secondary_enabled;
        dock.reserve = false;
        dock.icon_size = self.secondary.icon_size.unwrap_or(self.icon_size);
        dock.bottom_offset = self.secondary.bottom_offset.unwrap_or(self.bottom_offset);
        if let Some(mode) = &self.secondary.hide_mode {
            dock.hide_mode.clone_from(mode);
            dock.auto_hide = mode == "always";
        }
        dock.show_preview = self.secondary.show_preview.unwrap_or(self.show_preview);
        dock.show_running = self.secondary.show_running.unwrap_or(self.show_running);
        dock
    }

    /// The static last-frame capture and the experimental live preview are two mutually
    /// exclusive modes for minimized-window Dock cards: live on => static capture off;
    /// live off => the official static last-frame mode on. Normalizing legacy/hand-edited
    /// configs therefore also upgrades a "both off" config (which could only show the
    /// placeholder) to the static mode, while keeping live preview opt-in (default off).
    pub fn normalize_preview_modes(&mut self) {
        if self.experimental_live_minimized {
            self.minimized_preview = false;
        } else {
            self.minimized_preview = true;
        }
    }

    /// Flip one of the two minimized-preview mode switches while keeping them exclusive.
    /// Turning the active mode off selects the other, so there is always exactly one mode on
    /// and the Dock can never fall back to the bare "window minimized" placeholder.
    pub fn toggle_preview_mode(&mut self, live: bool) {
        if live {
            let new_live = !self.experimental_live_minimized;
            self.experimental_live_minimized = new_live;
            self.minimized_preview = !new_live;
        } else {
            let new_static = !self.minimized_preview;
            self.minimized_preview = new_static;
            self.experimental_live_minimized = !new_static;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct MenuBarConfig {
    pub enabled: bool,
    pub secondary: SecondaryMenuBarConfig,
    pub logo_style: String, // macdesk | win11 | sparkle | command | classic
    pub blur: bool,
    pub reserve: bool,
    pub hide_mode: String, // never | dodge | always
    pub adaptive_backdrop: bool,
    pub show_date: bool,
    pub show_week: bool,
    pub show_seconds: bool,
    pub hour24: bool,
    pub show_battery: bool,
    pub show_peripheral_battery: bool,
    pub low_battery_alert: bool,
    pub show_stats: bool,
    pub show_net_speed: bool,
    pub collapsed: bool,
}

impl Default for MenuBarConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            secondary: SecondaryMenuBarConfig::default(),
            logo_style: "macdesk".into(),
            blur: true,
            reserve: true,
            hide_mode: "never".into(),
            adaptive_backdrop: true,
            show_date: true,
            show_week: true,
            show_seconds: false,
            hour24: true,
            show_battery: true,
            show_peripheral_battery: true,
            low_battery_alert: true,
            show_stats: true,
            show_net_speed: true,
            collapsed: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SecondaryMenuBarConfig {
    pub enabled: bool,
    pub hide_mode: String,
    pub show_date: bool,
    pub show_stats: bool,
    pub show_net_speed: bool,
    pub show_battery: bool,
    pub show_ai: bool,
}

impl Default for SecondaryMenuBarConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hide_mode: "dodge".into(),
            show_date: true,
            show_stats: false,
            show_net_speed: false,
            show_battery: true,
            show_ai: false,
        }
    }
}

/// Top work area (32px) is ONLY reserved when MenuBar is enabled, `reserve == true`,
/// and `hide_mode == "never"`. In `"dodge"` or `"always"` auto-hide modes, all 32px are
/// reclaimed so maximized browsers/apps never lose vertical space or clash with MenuBar!
pub fn should_reserve_menubar_work_area(cfg: &MenuBarConfig) -> bool {
    cfg.enabled && cfg.reserve && cfg.hide_mode == "never"
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TaskbarConfig {
    pub mode: String, // normal | hidden | autohide
    pub secondary_mode: SecondaryTaskbarMode,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SecondaryTaskbarMode {
    #[default]
    WithDock,
    FollowPrimary,
    Show,
    Hide,
}

impl SecondaryTaskbarMode {
    pub fn hidden(self, secondary_dock_enabled: bool, primary_hidden: bool) -> bool {
        match self {
            Self::WithDock => secondary_dock_enabled,
            Self::FollowPrimary => primary_hidden,
            Self::Show => false,
            Self::Hide => true,
        }
    }
}

impl Default for TaskbarConfig {
    fn default() -> Self {
        Self {
            mode: "normal".into(),
            secondary_mode: SecondaryTaskbarMode::WithDock,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct TrayConfig {
    pub view_mode: String, // list | grid
    /// Durable tray pin keys (e.g. `exe:wechat`, `exe:clash-verge`) pinned onto the top MenuBar right wing.
    pub pinned_apps: Vec<String>,
    /// Enable the optional Explorer tray hook (`macdesk_trayhook.dll`) that captures real
    /// tray callback messages so background tray clicks work without UI Automation.
    pub hook_enabled: bool,
}

impl Default for TrayConfig {
    fn default() -> Self {
        Self {
            view_mode: "list".into(),
            pinned_apps: Vec::new(),
            hook_enabled: true,
        }
    }
}

impl TrayConfig {
    pub fn is_pinned(&self, key: &str) -> bool {
        self.pinned_apps.iter().any(|k| k.eq_ignore_ascii_case(key))
    }

    /// Toggles whether `key` is pinned in the top MenuBar; returns `true` if now pinned.
    pub fn toggle_pin(&mut self, key: String) -> bool {
        if let Some(pos) = self.pinned_apps.iter().position(|k| k.eq_ignore_ascii_case(&key)) {
            self.pinned_apps.remove(pos);
            false
        } else {
            if self.pinned_apps.len() >= 16 {
                self.pinned_apps.remove(0);
            }
            self.pinned_apps.push(key);
            true
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct LaunchpadCategory {
    pub id: String,
    pub name: String,
    pub app_paths: Vec<String>,
}

impl Default for LaunchpadCategory {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            app_paths: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct LaunchpadConfig {
    pub hotkey: String,
    pub hide_app_names: bool,
    pub categories: Vec<LaunchpadCategory>,
    pub custom_apps: Vec<String>,
    pub hidden_apps: Vec<String>,
}

impl Default for LaunchpadConfig {
    fn default() -> Self {
        Self {
            hotkey: "Alt+F1".into(),
            hide_app_names: false,
            categories: Vec::new(),
            custom_apps: Vec::new(),
            hidden_apps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct StageWallConfig {
    #[serde(alias = "experimentalLiveMinimized")]
    pub experimental_live_previews: bool,
    /// Experimental sub-option of `experimental_live_previews`: temporarily resize restored
    /// minimized windows to roughly the card aspect so Electron/Chromium re-layouts. Position is
    /// never moved and the original WINDOWPLACEMENT is restored on release unless the user
    /// touched the window. Default off.
    pub experimental_live_resize: bool,
    /// Process names (e.g. `discord.exe`) or full executable paths that must never be
    /// auto-resized by `experimental_live_resize`. Case-insensitive; trimmed; empty ignored.
    pub experimental_live_resize_blacklist: Vec<String>,

    pub enabled: bool,
    pub hotkey: String,
    pub default_mode: String, // spatial | focus | strip
    pub columns: u32,
    /// Focus right-rail growth: "single" = one frozen column then scroll;
    /// "double" = promote to two columns after exceeding the single-column length.
    pub focus_columns: String,
    /// Focus hero position on landscape workspace: "left" | "right".
    pub focus_hero_side: String,
    /// Focus hero position on portrait workspace: "top" | "bottom".
    pub focus_hero_vertical: String,
    /// Focus mode clock/status HUD + sub-bar placement on the primary monitor: "top" | "bottom".
    pub focus_hud_vertical: String,
    /// Focus mode clock/status HUD + sub-bar placement on secondary monitors: "top" | "bottom".
    pub focus_secondary_hud_vertical: String,
    /// Focus mode "remaining windows" rail docking side on the primary monitor: "top" | "bottom".
    pub focus_rail_header_vertical: String,
    /// Focus mode "remaining windows" rail docking side on secondary monitors: "top" | "bottom".
    pub focus_secondary_rail_header_vertical: String,
    /// Manual landscape Focus hero width as a fraction of the workspace (0.0 = automatic).
    pub focus_hero_width_ratio: f32,
    /// Manual portrait Focus hero height as a fraction of the workspace (0.0 = automatic).
    pub focus_hero_height_ratio: f32,
    /// Freeze the landscape Focus hero width at the user-adjusted size.
    pub focus_hero_width_locked: bool,
    /// Freeze the portrait Focus hero height at the user-adjusted size.
    pub focus_hero_height_locked: bool,
    /// Also open the Stage Wall cockpit on secondary monitors (orientation-aware).
    /// Legacy mirror kept for configs written by older builds:
    /// true only when `chain_mode` is `primary_all`.
    pub secondary_enabled: bool,
    /// Chain launch selector: `independent` | `primary_all` | `custom`.
    /// `None` means an older config that only has `secondary_enabled`; callers resolve it through
    /// `effective_chain_mode()` and `ConfigStore::load_from` normalizes it once on load.
    pub chain_mode: Option<String>,
    /// Directed custom chain rules (`from` launches `to`). Screen ids are stable display ids
    /// generated by the app from the monitor's Windows display device name.
    pub chain_rules: Vec<StageChainRule>,
    pub show_in_menu_bar: bool,
    pub show_proxy_in_menu_bar: bool,
    pub proxy_controller_url: String,
    pub proxy_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase", default)]
pub struct StageChainRule {
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
}

impl Default for StageChainRule {
    fn default() -> Self {
        Self {
            from: String::new(),
            to: String::new(),
        }
    }
}

impl StageWallConfig {
    /// Resolve the explicit selector while preserving the legacy boolean for upgrades.
    pub fn effective_chain_mode(&self) -> &'static str {
        match self.chain_mode.as_deref() {
            Some("primary_all") => "primary_all",
            Some("custom") => "custom",
            Some("independent") => "independent",
            _ if self.secondary_enabled => "primary_all",
            _ => "independent",
        }
    }

    pub fn set_chain_mode(&mut self, mode: &str) {
        let mode = match mode {
            "primary_all" => "primary_all",
            "custom" => "custom",
            _ => "independent",
        };
        self.chain_mode = Some(mode.into());
        self.secondary_enabled = mode == "primary_all";
        self.normalize_chain_settings();
    }

    /// Canonicalize after loading or editing. Rules pointing at sparse/unplugged displays are
    /// preserved (they are ignored until that display returns); only blank/self/duplicate edges
    /// are removed here.
    pub fn normalize_chain_settings(&mut self) {
        if !matches!(
            self.chain_mode.as_deref(),
            Some("independent" | "primary_all" | "custom")
        ) {
            self.chain_mode = Some(if self.secondary_enabled {
                "primary_all".into()
            } else {
                "independent".into()
            });
        }
        for rule in &mut self.chain_rules {
            rule.from = rule.from.trim().to_string();
            rule.to = rule.to.trim().to_string();
        }
        let mut seen = std::collections::HashSet::new();
        self.chain_rules.retain(|rule| {
            !rule.from.is_empty()
                && !rule.to.is_empty()
                && rule.from != rule.to
                && seen.insert((rule.from.clone(), rule.to.clone()))
        });
        self.secondary_enabled = self.effective_chain_mode() == "primary_all";
    }

    pub fn has_chain_rule(&self, from: &str, to: &str) -> bool {
        self.chain_rules
            .iter()
            .any(|rule| rule.from == from && rule.to == to)
    }
}

impl Default for StageWallConfig {
    fn default() -> Self {
        Self {
            experimental_live_previews: false,
            experimental_live_resize: false,
            experimental_live_resize_blacklist: Vec::new(),

            enabled: true,
            hotkey: "Alt+Space".into(),
            default_mode: "spatial".into(),
            columns: 4,
            focus_columns: "single".into(),
            focus_hero_side: "left".into(),
            focus_hero_vertical: "top".into(),
            focus_hud_vertical: "top".into(),
            focus_secondary_hud_vertical: "top".into(),
            focus_rail_header_vertical: "top".into(),
            focus_secondary_rail_header_vertical: "top".into(),
            focus_hero_width_ratio: 0.0,
            focus_hero_height_ratio: 0.0,
            focus_hero_width_locked: false,
            focus_hero_height_locked: false,
            secondary_enabled: false,
            chain_mode: None,
            chain_rules: Vec::new(),
            show_in_menu_bar: true,
            show_proxy_in_menu_bar: true,
            proxy_controller_url: String::new(),
            proxy_secret: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CalendarConfig {
    pub show_lunar: bool,
}

impl Default for CalendarConfig {
    fn default() -> Self {
        Self { show_lunar: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OsdConfig {
    pub enabled: bool,
    pub replace_native: bool,
    pub volume_step: u8,
    pub sound_feedback: bool,
}

impl Default for OsdConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            replace_native: true,
            volume_step: 2,
            sound_feedback: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct NotificationsConfig {
    pub enabled: bool,
    pub dnd: bool,
    pub island_alert: bool,
    pub suppress_native_toast: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dnd: false,
            island_alert: true,
            suppress_native_toast: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AiRelayConfig {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub enabled: bool,
}

impl Default for AiRelayConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct AiQuotaConfig {
    pub enabled: bool,
    pub show_in_menu_bar: bool,
    pub show_used_pct: bool,
    pub source: String, // auto | claude-code | codex
    pub status_file: String,
    pub codex_root: String,
    pub daily_budget_usd: f64,
    pub low_alert: bool,
    pub low_threshold: u8,
    pub refresh_sec: u32,
    pub relays: Vec<AiRelayConfig>,
    pub provider_order: Vec<String>,
    pub hidden_providers: Vec<String>,
    pub primary_provider: String,
    pub compact_mode: String, // full | quota | name
}

impl Default for AiQuotaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            show_in_menu_bar: true,
            show_used_pct: false,
            source: "auto".into(),
            status_file: String::new(),
            codex_root: String::new(),
            daily_budget_usd: 0.0,
            low_alert: true,
            low_threshold: 20,
            refresh_sec: 60,
            relays: Vec::new(),
            provider_order: Vec::new(),
            hidden_providers: Vec::new(),
            primary_provider: String::new(),
            compact_mode: "full".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct IslandModuleToggle {
    pub enabled: bool,
    pub display: String, // compact | expanded
}

impl Default for IslandModuleToggle {
    fn default() -> Self {
        Self {
            enabled: true,
            display: "compact".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct IslandModulesConfig {
    pub media: IslandModuleToggle,
    pub timer: IslandModuleToggle,
    pub notif: IslandModuleToggle,
    pub shelf: IslandModuleToggle,
    pub note: IslandModuleToggle,
    pub ai_quota: IslandModuleToggle,
    pub quick: IslandModuleToggle,
}

impl Default for IslandModulesConfig {
    fn default() -> Self {
        Self {
            media: IslandModuleToggle {
                enabled: true,
                display: "compact".into(),
            },
            timer: IslandModuleToggle {
                enabled: true,
                display: "compact".into(),
            },
            notif: IslandModuleToggle {
                enabled: true,
                display: "compact".into(),
            },
            shelf: IslandModuleToggle {
                enabled: true,
                display: "expanded".into(),
            },
            note: IslandModuleToggle {
                enabled: true,
                display: "expanded".into(),
            },
            ai_quota: IslandModuleToggle {
                enabled: false,
                display: "compact".into(),
            },
            quick: IslandModuleToggle {
                enabled: true,
                display: "expanded".into(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportantDotConfig {
    pub enabled: bool,
    pub apps: Vec<String>,
}

impl Default for ImportantDotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            apps: vec!["微信".into(), "QQ".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct QuickActionsConfig {
    pub order: Vec<String>,
    pub hidden: Vec<String>,
}

impl Default for QuickActionsConfig {
    fn default() -> Self {
        Self {
            order: vec![
                "screenSwitch".into(),
                "pad".into(),
                "color".into(),
                "awake".into(),
                "ns".into(),
                "dnd".into(),
                "desk".into(),
                "theme".into(),
                "lock".into(),
            ],
            hidden: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct IslandAppearance {
    pub width: u16,
    pub radius: u8,
    pub speed: u8,
    pub reduced_motion: bool,
}

impl Default for IslandAppearance {
    fn default() -> Self {
        Self { width: 284, radius: 24, speed: 100, reduced_motion: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct IslandConfig {
    pub appearance: IslandAppearance,
    pub hover_expand: bool,
    pub enabled: bool,
    pub auto_lyrics: bool,
    /// Only apps in `lyrics_whitelist` may trigger online lyric lookups.
    pub lyrics_whitelist_enabled: bool,
    /// Prompt in the island when an undecided app would trigger an online lookup.
    pub lyrics_ask_unknown: bool,
    /// SMTC source app ids explicitly allowed to send title/artist to lyric services.
    pub lyrics_whitelist: Vec<String>,
    /// SMTC source app ids explicitly denied; remembered so a denial is not re-asked.
    pub lyrics_blocked: Vec<String>,
    pub placement: String, // split | below | notch
    pub takeover_osd: bool,
    pub collapse_when_all_off: bool,
    pub notif_badge: bool,
    pub note: String,
    pub order: Vec<String>,
    pub modules: IslandModulesConfig,
    pub important_dot: ImportantDotConfig,
    pub quick_actions: QuickActionsConfig,
}

impl Default for IslandConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            appearance: IslandAppearance::default(),
            hover_expand: false,
            auto_lyrics: true,
            lyrics_whitelist_enabled: true,
            lyrics_ask_unknown: true,
            lyrics_whitelist: Vec::new(),
            lyrics_blocked: Vec::new(),
            placement: "split".into(),
            takeover_osd: true,
            collapse_when_all_off: true,
            notif_badge: true,
            note: String::new(),
            order: vec![
                "media".into(),
                "timer".into(),
                "notif".into(),
                "shelf".into(),
                "note".into(),
                "aiQuota".into(),
                "quick".into(),
            ],
            modules: IslandModulesConfig::default(),
            important_dot: ImportantDotConfig::default(),
            quick_actions: QuickActionsConfig::default(),
        }
    }
}

/// How an SMTC source app is treated before any online lyric request is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricsOnlineDecision {
    /// Allowed to query LRCLIB / NetEase automatically.
    Allowed,
    /// Undecided: show an explicit prompt before sending title/artist.
    Ask,
    /// Denied, unidentified, or unknown apps when prompting is disabled.
    Blocked,
    /// Global automatic lyric matching is switched off.
    Disabled,
}

impl IslandConfig {
    pub const LYRICS_APP_LIMIT: usize = 64;

    /// Canonicalize persisted app ids: trim, drop empties, dedupe case-insensitively.
    /// A whitelisted app always wins over a stale blocked entry.
    pub fn normalize_lyrics_apps(&mut self) {
        fn clean(list: &mut Vec<String>) {
            let mut seen: Vec<String> = Vec::new();
            list.retain_mut(|app| {
                let trimmed = app.trim();
                if trimmed.is_empty() || trimmed.len() > 260 {
                    return false;
                }
                if seen.iter().any(|existing| existing.eq_ignore_ascii_case(trimmed)) {
                    return false;
                }
                let owned = trimmed.to_string();
                if owned != *app {
                    *app = owned.clone();
                }
                seen.push(owned);
                seen.len() <= IslandConfig::LYRICS_APP_LIMIT
            });
        }
        clean(&mut self.lyrics_whitelist);
        clean(&mut self.lyrics_blocked);
        let allowed = self.lyrics_whitelist.clone();
        self.lyrics_blocked.retain(|blocked| {
            !allowed.iter().any(|app| app.eq_ignore_ascii_case(blocked))
        });
    }

    pub fn lyrics_online_decision(&self, app_name: &str) -> LyricsOnlineDecision {
        if !self.auto_lyrics {
            return LyricsOnlineDecision::Disabled;
        }
        if !self.lyrics_whitelist_enabled {
            return LyricsOnlineDecision::Allowed;
        }
        let app = app_name.trim();
        if app.is_empty() {
            return LyricsOnlineDecision::Blocked;
        }
        if self.lyrics_whitelist.iter().any(|entry| entry.trim().eq_ignore_ascii_case(app)) {
            return LyricsOnlineDecision::Allowed;
        }
        if self.lyrics_blocked.iter().any(|entry| entry.trim().eq_ignore_ascii_case(app)) {
            return LyricsOnlineDecision::Blocked;
        }
        if self.lyrics_ask_unknown {
            LyricsOnlineDecision::Ask
        } else {
            LyricsOnlineDecision::Blocked
        }
    }

    /// Remember "allow" for one source app. Returns true when the config changed.
    pub fn allow_lyrics_app(&mut self, app_name: &str) -> bool {
        let app = app_name.trim();
        if app.is_empty() || app.len() > 260 {
            return false;
        }
        let mut changed = false;
        let before = self.lyrics_blocked.len();
        self.lyrics_blocked.retain(|entry| !entry.trim().eq_ignore_ascii_case(app));
        changed |= self.lyrics_blocked.len() != before;
        if !self.lyrics_whitelist.iter().any(|entry| entry.trim().eq_ignore_ascii_case(app))
            && self.lyrics_whitelist.len() < Self::LYRICS_APP_LIMIT
        {
            self.lyrics_whitelist.push(app.to_string());
            changed = true;
        }
        changed
    }

    /// Remember "deny" for one source app. Returns true when the config changed.
    pub fn deny_lyrics_app(&mut self, app_name: &str) -> bool {
        let app = app_name.trim();
        if app.is_empty() || app.len() > 260 {
            return false;
        }
        let mut changed = false;
        let before = self.lyrics_whitelist.len();
        self.lyrics_whitelist.retain(|entry| !entry.trim().eq_ignore_ascii_case(app));
        changed |= self.lyrics_whitelist.len() != before;
        if !self.lyrics_blocked.iter().any(|entry| entry.trim().eq_ignore_ascii_case(app))
            && self.lyrics_blocked.len() < Self::LYRICS_APP_LIMIT
        {
            self.lyrics_blocked.push(app.to_string());
            changed = true;
        }
        changed
    }

    /// Forget an allow/deny decision so the app becomes unknown again.
    pub fn forget_lyrics_app(&mut self, app_name: &str) -> bool {
        let app = app_name.trim();
        if app.is_empty() {
            return false;
        }
        let before = self.lyrics_whitelist.len() + self.lyrics_blocked.len();
        self.lyrics_whitelist.retain(|entry| !entry.trim().eq_ignore_ascii_case(app));
        self.lyrics_blocked.retain(|entry| !entry.trim().eq_ignore_ascii_case(app));
        self.lyrics_whitelist.len() + self.lyrics_blocked.len() != before
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SubtitleApiConfig {
    /// Local loopback HTTP subtitle API. Off until the user opts in.
    pub enabled: bool,
    /// 0 lets the OS pick an ephemeral port; default is a stable high port.
    pub port: u16,
    /// Bearer token; the app generates a 64-hex token when empty and enabled.
    pub token: String,
}

impl Default for SubtitleApiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 47800,
            token: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct WindowSnapConfig {
    pub enabled: bool,
}

impl Default for WindowSnapConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct NightShiftConfig {
    pub enabled: bool,
    pub warmth: u8,
    pub auto_schedule: bool,
}

impl Default for NightShiftConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            warmth: 45,
            auto_schedule: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveWallpaperConfig {
    pub enabled: bool,
    pub active_id: String,
    pub active_file: String,
    pub fit: String,          // cover | contain | fill
    pub display_mode: String, // primary | all | span
    pub muted: bool,
    pub volume: u8,
    pub speed_pct: u16,
    pub pause_on_fullscreen: bool,
    pub pause_on_maximized: bool,
    pub pause_on_battery: bool,
}

impl Default for LiveWallpaperConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            active_id: String::new(),
            active_file: String::new(),
            fit: "cover".into(),
            display_mode: "primary".into(),
            muted: true,
            volume: 0,
            speed_pct: 100,
            pause_on_fullscreen: true,
            pause_on_maximized: true,
            pause_on_battery: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct WidgetItemConfig {
    pub id: String,
    pub kind: String,     // clock | calendar | stats | media | ai_quota | countdown | todo | note | weather
    pub size: String,     // small (1x1) | wide (2x1) | large (2x2)
    pub title: String,    // custom title (e.g. countdown name / note title / city)
    pub subtitle: String, // custom date YYYY-MM-DD / note text / todo items joined by '\n'
    pub checked_mask: u32,
    pub x: Option<i32>,   // independent physical desktop X (free positioning)
    pub y: Option<i32>,   // independent physical desktop Y (free positioning)
    pub accent: String,   // "" (glass) | blue | purple | green | amber | rose | teal
    pub font_family: String,
    pub font_size: f32,
    pub font_bold: bool,
}

impl Default for WidgetItemConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: "clock".into(),
            size: "small".into(),
            title: String::new(),
            subtitle: String::new(),
            checked_mask: 0,
            x: None,
            y: None,
            accent: String::new(),
            font_family: "Microsoft YaHei UI".into(),
            font_size: 14.0,
            font_bold: false,
        }
    }
}

pub fn default_widget_items() -> Vec<WidgetItemConfig> {
    vec![
        WidgetItemConfig {
            id: "w-clock".into(),
            kind: "clock".into(),
            size: "small".into(),
            title: "时钟".into(),
            ..Default::default()
        },
        WidgetItemConfig {
            id: "w-calendar".into(),
            kind: "calendar".into(),
            size: "small".into(),
            title: "农历日历".into(),
            ..Default::default()
        },
        WidgetItemConfig {
            id: "w-stats".into(),
            kind: "stats".into(),
            size: "wide".into(),
            title: "系统性能".into(),
            ..Default::default()
        },
        WidgetItemConfig {
            id: "w-media".into(),
            kind: "media".into(),
            size: "wide".into(),
            title: "正在播放".into(),
            ..Default::default()
        },
        WidgetItemConfig {
            id: "w-ai".into(),
            kind: "ai_quota".into(),
            size: "wide".into(),
            title: "AI 额度监控".into(),
            ..Default::default()
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct WidgetsConfig {
    pub position_scale: Option<f32>,
    pub on_secondary_display: bool,
    pub enabled: bool,
    pub locked: bool,
    pub items: Vec<WidgetItemConfig>,
    pub clock: bool,
    pub calendar: bool,
    pub stats: bool,
    pub media: bool,
    pub ai_quota: bool,
    pub note: bool,
    pub note_text: String,
    pub weather_city: String,
    pub x: Option<i32>,
    pub y: Option<i32>,
}

impl Default for WidgetsConfig {
    fn default() -> Self {
        Self {
            position_scale: None,
            on_secondary_display: false,
            enabled: true,
            locked: false,
            items: default_widget_items(),
            clock: true,
            calendar: true,
            stats: true,
            media: true,
            ai_quota: true,
            note: true,
            note_text: "MacDesk Native Rust 180Hz".into(),
            weather_city: "北京".into(),
            x: None,
            y: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct HotCornersConfig {
    pub enabled: bool,
    pub top_left: String,
    pub top_right: String,
    pub bottom_left: String,
    pub bottom_right: String,
}

impl Default for HotCornersConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            top_left: "none".into(),
            top_right: "none".into(),
            bottom_left: "launchpad".into(),
            bottom_right: "desktop".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct HotkeyBinding {
    pub enabled: bool,
    pub combo: String,
}

impl Default for HotkeyBinding {
    fn default() -> Self {
        Self {
            enabled: true,
            combo: String::new(),
        }
    }
}

impl HotkeyBinding {
    pub fn new(enabled: bool, combo: &str) -> Self {
        Self {
            enabled,
            combo: combo.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub win: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub vk: u16,
}

/// Parses a human-readable hotkey combo string like `"Alt+Space"`, `"Ctrl+Shift+C"`, `"Alt+`"`,
/// `"Win+Space"`, or `"F9"` into Win32 modifier flags + virtual key code.
pub fn parse_hotkey_combo(combo: &str) -> Option<ParsedHotkey> {
    let mut win = false;
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut vk: Option<u16> = None;

    for raw in combo.split('+') {
        let tok = raw.trim();
        if tok.is_empty() {
            continue;
        }
        match tok.to_ascii_lowercase().as_str() {
            "win" | "windows" | "meta" | "super" | "command" | "cmd" => win = true,
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" => alt = true,
            "shift" => shift = true,
            key => {
                let code = key_name_to_vk(key)?;
                vk = Some(code);
            }
        }
    }
    let vk = vk?;
    let is_fn = (0x70..=0x7B).contains(&vk);
    if !win && !ctrl && !alt && !shift && !is_fn {
        return None;
    }
    Some(ParsedHotkey {
        win,
        ctrl,
        alt,
        shift,
        vk,
    })
}

/// Formats Win32 modifier flags + virtual key code into a clean normalized combo string
/// (e.g. `"Ctrl+Shift+C"`, `"Alt+Space"`, `"Alt+`"`). Returns `None` for bare modifier keys
/// or unsafe bare typing keys.
pub fn format_hotkey_combo(ctrl: bool, alt: bool, shift: bool, vk: u16) -> Option<String> {
    format_hotkey_combo_with_win(false, ctrl, alt, shift, vk)
}

/// Formats Win32 modifier flags, including the Windows key, into a normalized combo string.
pub fn format_hotkey_combo_with_win(
    win: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
    vk: u16,
) -> Option<String> {
    if matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5 | 0x5B | 0x5C
    ) {
        return None;
    }
    let key_name = vk_to_key_name(vk)?;
    let is_fn = (0x70..=0x7B).contains(&vk);
    if !win && !ctrl && !alt && !shift && !is_fn {
        return None;
    }
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if win {
        parts.push("Win");
    }
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    parts.push(key_name);
    Some(parts.join("+"))
}

fn key_name_to_vk(key_low: &str) -> Option<u16> {
    if key_low.len() == 1 {
        let b = key_low.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some((b - b'a' + b'A') as u16);
        }
        if b.is_ascii_digit() {
            return Some(b as u16);
        }
    }
    match key_low {
        "space" => Some(0x20),
        "`" | "backquote" | "grave" | "~" => Some(0xC0),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "insert" | "ins" => Some(0x2D),
        "delete" | "del" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "-" | "minus" => Some(0xBD),
        "=" | "equal" => Some(0xBB),
        "[" => Some(0xDB),
        "]" => Some(0xDD),
        "\\" => Some(0xDC),
        ";" => Some(0xBA),
        "'" => Some(0xDE),
        "," => Some(0xBC),
        "." => Some(0xBE),
        "/" => Some(0xBF),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        _ => None,
    }
}

fn vk_to_key_name(vk: u16) -> Option<&'static str> {
    match vk {
        0x41 => Some("A"),
        0x42 => Some("B"),
        0x43 => Some("C"),
        0x44 => Some("D"),
        0x45 => Some("E"),
        0x46 => Some("F"),
        0x47 => Some("G"),
        0x48 => Some("H"),
        0x49 => Some("I"),
        0x4A => Some("J"),
        0x4B => Some("K"),
        0x4C => Some("L"),
        0x4D => Some("M"),
        0x4E => Some("N"),
        0x4F => Some("O"),
        0x50 => Some("P"),
        0x51 => Some("Q"),
        0x52 => Some("R"),
        0x53 => Some("S"),
        0x54 => Some("T"),
        0x55 => Some("U"),
        0x56 => Some("V"),
        0x57 => Some("W"),
        0x58 => Some("X"),
        0x59 => Some("Y"),
        0x5A => Some("Z"),
        0x30 => Some("0"),
        0x31 => Some("1"),
        0x32 => Some("2"),
        0x33 => Some("3"),
        0x34 => Some("4"),
        0x35 => Some("5"),
        0x36 => Some("6"),
        0x37 => Some("7"),
        0x38 => Some("8"),
        0x39 => Some("9"),
        0x20 => Some("Space"),
        0xC0 => Some("`"),
        0x09 => Some("Tab"),
        0x0D => Some("Enter"),
        0x25 => Some("Left"),
        0x26 => Some("Up"),
        0x27 => Some("Right"),
        0x28 => Some("Down"),
        0x2D => Some("Insert"),
        0x2E => Some("Delete"),
        0x24 => Some("Home"),
        0x23 => Some("End"),
        0x21 => Some("PageUp"),
        0x22 => Some("PageDown"),
        0xBD => Some("-"),
        0xBB => Some("="),
        0xDB => Some("["),
        0xDD => Some("]"),
        0xDC => Some("\\"),
        0xBA => Some(";"),
        0xDE => Some("'"),
        0xBC => Some(","),
        0xBE => Some("."),
        0xBF => Some("/"),
        0x70 => Some("F1"),
        0x71 => Some("F2"),
        0x72 => Some("F3"),
        0x73 => Some("F4"),
        0x74 => Some("F5"),
        0x75 => Some("F6"),
        0x76 => Some("F7"),
        0x77 => Some("F8"),
        0x78 => Some("F9"),
        0x79 => Some("F10"),
        0x7A => Some("F11"),
        0x7B => Some("F12"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct KeysConfig {
    pub win_key_action: String, // none | powermenu | launchpad
    pub intercept_win_a: bool,
    pub global_enabled: bool,
    pub launchpad: HotkeyBinding,
    pub switcher: HotkeyBinding,
    pub stage_wall: HotkeyBinding,
    pub color_picker: HotkeyBinding,
    pub toggle_taskbar: HotkeyBinding,
    pub window_snap_enabled: bool,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            win_key_action: "powermenu".into(),
            intercept_win_a: true,
            global_enabled: true,
            launchpad: HotkeyBinding::new(true, "Alt+F1"),
            switcher: HotkeyBinding::new(true, "Alt+`"),
            stage_wall: HotkeyBinding::new(true, "Alt+Space"),
            color_picker: HotkeyBinding::new(true, "Alt+Shift+C"),
            toggle_taskbar: HotkeyBinding::new(true, "Alt+T"),
            window_snap_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct LoggingConfig {
    pub debug: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self { debug: false }
    }
}

/// A reminder is only a preference. Always look up the release and its digest
/// again before resuming a deferred download. Never persist an install intent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReminder {
    pub version: String,
    pub sha256: [u8; 32],
    pub due_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct UpdatesConfig {
    pub auto_check: bool,
    pub skipped_version: String,
    #[serde(default, deserialize_with = "read_reminder", skip_serializing_if = "Option::is_none")]
    pub reminder: Option<UpdateReminder>,
    pub mirror: String,
}

// A malformed optional reminder must not roll back the entire profile.
fn read_reminder<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<UpdateReminder>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            skipped_version: String::new(),
            reminder: None,
            mirror: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CompatibilityConfig {
    pub enabled: bool,
    pub auto_glodon: bool,
    pub native_apps: Vec<String>,
    pub normal_apps: Vec<String>,
}

impl Default for CompatibilityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_glodon: true,
            native_apps: Vec::new(),
            normal_apps: Vec::new(),
        }
    }
}

pub struct ConfigStore {
    dir: PathBuf,
    file: PathBuf,
    orig_file: PathBuf,
    pub is_first_launch: bool,
    pub data: MacDeskConfig,
}

impl ConfigStore {
    pub fn default_data_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("MacDesk-RS")
    }

    pub fn load_from(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).with_context(|| format!("create config dir {}", dir.display()))?;
        let file = dir.join("config.json");
        let orig_file = dir.join("original.json");
        let is_first_launch = !file.exists() && !file.with_extension("json.bak").exists();

        let mut data = Self::read_config_with_fallback(&file);
        if orig_file.exists() {
            if let Ok(raw) = fs::read_to_string(&orig_file) {
                if let Ok(orig) = serde_json::from_str::<OriginalSystemSnapshot>(&raw) {
                    data.original = Some(orig);
                }
            }
        } else if let Some(orig) = &data.original {
            let _ = Self::write_original_once(&orig_file, orig);
        }

        // Migrate empty widget items list from older configs
        if data.widgets.items.is_empty() && data.widgets.enabled {
            data.widgets.items = default_widget_items();
        }

        // Sanitize glass tuning bounds & Launchpad custom categories (guards against corrupted manual edits)
        data.glass_blur = data.glass_blur.min(100);
        data.glass_opacity = data.glass_opacity.clamp(20, 100);
        data.island.normalize_lyrics_apps();
        data.subtitle_api.token = data.subtitle_api.token.trim().to_string();
        if data.subtitle_api.port != 0 && data.subtitle_api.port < 1024 {
            data.subtitle_api.port = SubtitleApiConfig::default().port;
        }
        data.launchpad
            .categories
            .retain(|c| !c.id.trim().is_empty() && !c.name.trim().is_empty());
        if data.launchpad.categories.len() > 8 {
            data.launchpad.categories.truncate(8);
        }

        // Normalize dock hideMode / autoHide coherence
        match data.dock.hide_mode.as_str() {
            "always" => data.dock.auto_hide = true,
            "dodge" | "never" => data.dock.auto_hide = false,
            _ => {
                data.dock.hide_mode = if data.dock.auto_hide {
                    "always".into()
                } else {
                    "never".into()
                };
            }
        }
        data.dock.normalize_preview_modes();
        // Normalize icon style & menubar hideMode / logoStyle
        data.stage_wall.normalize_chain_settings();
        if !matches!(data.icon_style.as_str(), "macos" | "win11") {
            data.icon_style = "macos".into();
        }
        if !matches!(data.menubar.hide_mode.as_str(), "never" | "dodge" | "always") {
            data.menubar.hide_mode = "never".into();
        }
        if !matches!(
            data.menubar.logo_style.as_str(),
            "macdesk" | "win11" | "sparkle" | "command" | "classic"
        ) {
            data.menubar.logo_style = "macdesk".into();
        }

        Ok(Self {
            dir,
            file,
            orig_file,
            is_first_launch,
            data,
        })
    }

    fn read_config_with_fallback(file: &Path) -> MacDeskConfig {
        if let Ok(raw) = fs::read_to_string(file) {
            if let Ok(parsed) = serde_json::from_str::<MacDeskConfig>(&raw) {
                return parsed;
            }
            let backup_corrupt = file.with_extension(format!(
                "json.corrupt-{}",
                chrono::Utc::now().timestamp_millis()
            ));
            let _ = fs::copy(file, backup_corrupt);
        }
        let bak = file.with_extension("json.bak");
        if let Ok(raw) = fs::read_to_string(&bak) {
            if let Ok(parsed) = serde_json::from_str::<MacDeskConfig>(&raw) {
                return parsed;
            }
        }
        MacDeskConfig::default()
    }

    pub fn save(&self) -> Result<()> {
        Self::save_config_to_file(&self.dir, &self.file, &self.data)
    }

    pub fn save_config_to_dir(dir: &Path, data: &MacDeskConfig) -> Result<()> {
        let file = dir.join("config.json");
        Self::save_config_to_file(dir, &file, data)
    }

    fn save_config_to_file(dir: &Path, file: &Path, data: &MacDeskConfig) -> Result<()> {
        let _guard = CONFIG_WRITE_LOCK.lock();
        let json = serde_json::to_vec_pretty(data)?;
        // Saving after fallback recovery must not rotate corrupt data into the backup.
        if let Ok(previous) = fs::read(file)
            && serde_json::from_slice::<MacDeskConfig>(&previous).is_ok()
        {
            write_state_file(&dir.join("config.json.bak"), &previous)
                .context("保存配置备份失败")?;
        }
        write_state_file(file, &json).context("保存配置失败")
    }

    pub fn save_original_once(&mut self, orig: OriginalSystemSnapshot) -> Result<()> {
        if self.data.original.is_none() {
            self.data.original = Some(orig.clone());
        }
        Self::write_original_once(&self.orig_file, &orig)
    }

    fn write_original_once(orig_file: &Path, orig: &OriginalSystemSnapshot) -> Result<()> {
        let _guard = CONFIG_WRITE_LOCK.lock();
        if orig_file.try_exists()? {
            return Ok(());
        }
        write_state_file(orig_file, &serde_json::to_vec_pretty(orig)?)?;
        Ok(())
    }

    pub fn data_dir(&self) -> &Path {
        &self.dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_secondary_dock_inherits_primary_settings_and_can_be_overridden() {
        let mut cfg: MacDeskConfig = serde_json::from_str(
            r#"{"dock":{"enabled":false,"secondaryEnabled":true,"iconSize":54},"taskbar":{"mode":"normal"}}"#,
        ).unwrap();
        let inherited = cfg.dock.for_secondary();
        assert!(inherited.enabled);
        assert_eq!(inherited.icon_size, 54.0);
        assert!(cfg.taskbar.secondary_mode.hidden(inherited.enabled, false));
        assert!(!cfg.taskbar.secondary_mode.hidden(false, true));

        cfg.dock.secondary.icon_size = Some(38.0);
        cfg.dock.secondary.show_preview = Some(false);
        cfg.dock.secondary.hide_mode = Some("always".into());
        let saved = serde_json::to_string(&cfg).unwrap();
        let loaded: MacDeskConfig = serde_json::from_str(&saved).unwrap();
        let secondary = loaded.dock.for_secondary();
        assert_eq!(secondary.icon_size, 38.0);
        assert!(!secondary.show_preview);
        assert!(secondary.auto_hide);
        assert!(!loaded.dock.auto_hide);
        assert_eq!(loaded.dock.icon_size, 54.0);
    }

    #[test]
    fn stage_chain_modes_migrate_legacy_boolean_and_roundtrip_custom_rules() {
        let mut legacy_on: MacDeskConfig = serde_json::from_str(
            r#"{"stageWall":{"secondaryEnabled":true}}"#,
        )
        .unwrap();
        assert_eq!(legacy_on.stage_wall.effective_chain_mode(), "primary_all");
        legacy_on.stage_wall.normalize_chain_settings();
        assert_eq!(legacy_on.stage_wall.chain_mode.as_deref(), Some("primary_all"));
        assert!(legacy_on.stage_wall.secondary_enabled);

        let mut legacy_off: MacDeskConfig = serde_json::from_str(
            r#"{"stageWall":{"secondaryEnabled":false}}"#,
        )
        .unwrap();
        legacy_off.stage_wall.normalize_chain_settings();
        assert_eq!(legacy_off.stage_wall.chain_mode.as_deref(), Some("independent"));
        assert!(!legacy_off.stage_wall.secondary_enabled);

        let mut cfg = StageWallConfig::default();
        cfg.set_chain_mode("custom");
        cfg.chain_rules = vec![
            StageChainRule { from: "display:A".into(), to: "display:B".into() },
            StageChainRule { from: " display:A ".into(), to: "display:B".into() },
            StageChainRule { from: "display:A".into(), to: "display:A".into() },
            StageChainRule { from: "".into(), to: "display:B".into() },
            StageChainRule { from: "display:B".into(), to: "display:C".into() },
        ];
        cfg.normalize_chain_settings();
        assert_eq!(cfg.chain_rules.len(), 2);
        assert!(cfg.has_chain_rule("display:A", "display:B"));
        assert!(cfg.has_chain_rule("display:B", "display:C"));
        assert!(!cfg.secondary_enabled);
        let loaded: StageWallConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(loaded.effective_chain_mode(), "custom");
        assert_eq!(loaded.chain_rules, cfg.chain_rules);

        cfg.set_chain_mode("primary_all");
        assert!(cfg.secondary_enabled);
        assert_eq!(cfg.effective_chain_mode(), "primary_all");
        cfg.set_chain_mode("independent");
        assert!(!cfg.secondary_enabled);
        assert_eq!(cfg.effective_chain_mode(), "independent");
    }

    #[test]
    fn malformed_reminder_does_not_reset_other_preferences() {
        let cfg: MacDeskConfig = serde_json::from_str(
            r#"{"theme":"dark","updates":{"autoCheck":false,"reminder":{"sha256":[1]}}}"#,
        ).unwrap();
        assert_eq!(cfg.theme, "dark");
        assert!(!cfg.updates.auto_check);
        assert!(cfg.updates.reminder.is_none());
    }

    #[test]
    fn update_reminders_round_trip_without_changing_legacy_preferences() {
        let legacy = r#"{"updates":{"autoCheck":true,"mirror":"direct"}}"#;
        let mut cfg: MacDeskConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.updates.reminder, None);
        assert_eq!(cfg.updates.mirror, "direct");
        cfg.updates.reminder = Some(UpdateReminder {
            version: "2.0.0".into(),
            sha256: [7; 32],
            due_unix_ms: 1_800_000_000_000,
        });
        let dir = std::env::temp_dir().join(format!("macdesk-reminder-{}", std::process::id()));
        ConfigStore::save_config_to_dir(&dir, &cfg).unwrap();
        let mut store = ConfigStore::load_from(&dir).unwrap();
        assert_eq!(store.data.updates, cfg.updates);
        store.data.updates.reminder = None;
        store.save().unwrap();
        assert_eq!(ConfigStore::load_from(&dir).unwrap().data.updates.reminder, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_save_and_corrupt_recovery() {
        let dir = std::env::temp_dir().join(format!(
            "macdesk-rs-cfg-test-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mut store = ConfigStore::load_from(&dir).unwrap();
        store.data.dock.icon_size = 62.0;
        store.data.theme = "dark".into();
        store.save().unwrap();

        // Save second time so .bak exists with icon_size=62
        store.data.dock.icon_size = 64.0;
        store.save().unwrap();

        // Corrupt main config.json
        fs::write(dir.join("config.json"), "{broken json").unwrap();
        let recovered = ConfigStore::load_from(&dir).unwrap();
        assert_eq!(recovered.data.dock.icon_size, 62.0);
        assert_eq!(recovered.data.theme, "dark");

        recovered.save().unwrap();
        let backup = fs::read(dir.join("config.json.bak")).unwrap();
        let cfg: MacDeskConfig = serde_json::from_slice(&backup).unwrap();
        assert_eq!(cfg.dock.icon_size, 62.0);

        // Write-once original snapshot
        let mut s2 = recovered;
        s2.save_original_once(OriginalSystemSnapshot {
            taskbar_auto_hide: false,
            taskbar_visible: true,
            dark_mode: false,
            desktop_icons_visible: true,
            wallpaper_path: "C:\\wall.jpg".into(),
        })
        .unwrap();
        s2.save_original_once(OriginalSystemSnapshot {
            taskbar_auto_hide: true,
            taskbar_visible: false,
            dark_mode: true,
            desktop_icons_visible: false,
            wallpaper_path: "C:\\other.jpg".into(),
        })
        .unwrap();
        let reloaded = ConfigStore::load_from(&dir).unwrap();
        assert_eq!(
            reloaded.data.original.unwrap().wallpaper_path,
            "C:\\wall.jpg"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotkey_combo_parser_and_formatter_roundtrip() {
        let p = parse_hotkey_combo("Alt+Space").expect("Alt+Space");
        assert!(p.alt && !p.ctrl && !p.shift && p.vk == 0x20);
        assert_eq!(
            format_hotkey_combo(p.ctrl, p.alt, p.shift, p.vk).as_deref(),
            Some("Alt+Space")
        );

        let p2 = parse_hotkey_combo("Ctrl + Shift + C").expect("Ctrl+Shift+C");
        assert!(p2.ctrl && p2.shift && !p2.alt && p2.vk == b'C' as u16);
        assert_eq!(
            format_hotkey_combo(p2.ctrl, p2.alt, p2.shift, p2.vk).as_deref(),
            Some("Ctrl+Shift+C")
        );

        assert!(parse_hotkey_combo("C").is_none());
        assert!(format_hotkey_combo(false, false, false, b'A' as u16).is_none());
        assert_eq!(
            format_hotkey_combo(false, false, false, 0x78).as_deref(),
            Some("F9")
        );

        let win = parse_hotkey_combo("Windows + Shift + Space").expect("Win+Shift+Space");
        assert!(win.win && win.shift && !win.ctrl && !win.alt && win.vk == 0x20);
        assert_eq!(
            format_hotkey_combo_with_win(true, false, false, true, 0x20).as_deref(),
            Some("Win+Shift+Space")
        );
        assert!(parse_hotkey_combo("Win").is_none());
    }

    #[test]
    fn glass_tuning_and_launchpad_categories_serde_roundtrip() {
        // Legacy JSON without new fields deserializes cleanly with defaults
        let legacy: MacDeskConfig = serde_json::from_str(r#"{"theme":"dark","glassStyle":"liquid"}"#).unwrap();
        assert_eq!(legacy.glass_blur, 60);
        assert_eq!(legacy.glass_opacity, 76);
        assert!(legacy.launchpad.categories.is_empty());

        // New materials + custom launchpad categories roundtrip cleanly
        let mut cfg = MacDeskConfig::default();
        cfg.glass_style = "acrylic".into();
        cfg.glass_blur = 85;
        cfg.glass_opacity = 52;
        cfg.launchpad.categories.push(LaunchpadCategory {
            id: "cat-1".into(),
            name: "开发工具".into(),
            app_paths: vec!["C:\\Tools\\Code.exe".into()],
        });
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: MacDeskConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.glass_style, "acrylic");
        assert_eq!(parsed.glass_blur, 85);
        assert_eq!(parsed.glass_opacity, 52);
        assert_eq!(parsed.launchpad.categories.len(), 1);
        assert_eq!(parsed.launchpad.categories[0].name, "开发工具");
        assert_eq!(parsed.launchpad.categories[0].app_paths, vec!["C:\\Tools\\Code.exe"]);
    }

    #[test]
    fn icon_style_solid_settings_and_concurrent_saves_are_atomic() {
        let legacy: MacDeskConfig = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert_eq!(legacy.icon_style, "macos");
        assert!(legacy.solid_settings);

        let dir = std::env::temp_dir().join(format!("macdesk_rs_conc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let handles: Vec<_> = (0..6)
            .map(|i| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    for j in 0..8 {
                        let mut c = MacDeskConfig::default();
                        c.dock.icon_size = 44.0 + (i * 2 + j) as f32;
                        c.icon_style = if j % 2 == 0 { "win11".into() } else { "macos".into() };
                        ConfigStore::save_config_to_dir(&d, &c).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let loaded = ConfigStore::load_from(&dir).unwrap();
        assert!(!loaded.is_first_launch);
        assert!(loaded.data.dock.icon_size >= 44.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tray_pin_toggle_and_first_launch_detection_work() {
        let dir = std::env::temp_dir().join(format!("macdesk_rs_traypin_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = ConfigStore::load_from(&dir).unwrap();
        assert!(store.is_first_launch);

        assert!(store.data.tray.toggle_pin("exe:wechat".into()));
        assert!(store.data.tray.is_pinned("exe:wechat"));
        assert!(store.data.tray.is_pinned("EXE:WECHAT"));
        store.save().unwrap();

        let reloaded = ConfigStore::load_from(&dir).unwrap();
        assert!(!reloaded.is_first_launch);
        assert_eq!(reloaded.data.tray.pinned_apps, vec!["exe:wechat"]);

        assert!(!store.data.tray.toggle_pin("exe:wechat".into()));
        assert!(!store.data.tray.is_pinned("exe:wechat"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tray_hook_enabled_defaults_on_and_disables_cleanly() {
        assert!(TrayConfig::default().hook_enabled);
        // Old configs predating the field still parse and keep the hook on.
        let legacy: TrayConfig =
            serde_json::from_str(r#"{"viewMode":"grid","pinnedApps":[]}"#).unwrap();
        assert!(legacy.hook_enabled);
        assert_eq!(legacy.view_mode, "grid");
        // Explicit opt-out round-trips.
        let off: TrayConfig =
            serde_json::from_str(r#"{"viewMode":"list","pinnedApps":[],"hookEnabled":false}"#)
                .unwrap();
        assert!(!off.hook_enabled);
        assert_eq!(serde_json::to_string(&off).unwrap().contains("\"hookEnabled\":false"), true);
    }

    #[test]
    fn lyrics_whitelist_defaults_gate_unknown_apps() {
        let legacy: IslandConfig = serde_json::from_str(r#"{"autoLyrics":true}"#).unwrap();
        assert!(legacy.lyrics_whitelist_enabled);
        assert!(legacy.lyrics_ask_unknown);
        assert_eq!(legacy.lyrics_online_decision("Spotify.exe"), LyricsOnlineDecision::Ask);
        assert_eq!(legacy.lyrics_online_decision("  "), LyricsOnlineDecision::Blocked);

        let mut cfg = legacy;
        cfg.lyrics_ask_unknown = false;
        assert_eq!(cfg.lyrics_online_decision("Spotify.exe"), LyricsOnlineDecision::Blocked);
        cfg.lyrics_whitelist_enabled = false;
        assert_eq!(cfg.lyrics_online_decision("Spotify.exe"), LyricsOnlineDecision::Allowed);
        cfg.auto_lyrics = false;
        assert_eq!(cfg.lyrics_online_decision("Spotify.exe"), LyricsOnlineDecision::Disabled);
    }

    #[test]
    fn lyrics_whitelist_decisions_are_trimmed_case_insensitive_and_roundtrip() {
        let mut cfg = IslandConfig::default();
        assert_eq!(cfg.lyrics_online_decision(" Chrome "), LyricsOnlineDecision::Ask);
        assert!(cfg.allow_lyrics_app(" Chrome "));
        assert!(!cfg.allow_lyrics_app("chrome"));
        assert_eq!(cfg.lyrics_whitelist, vec!["Chrome"]);
        assert_eq!(cfg.lyrics_online_decision("chrome"), LyricsOnlineDecision::Allowed);

        assert!(cfg.deny_lyrics_app("CHROME"));
        assert!(cfg.lyrics_whitelist.is_empty());
        assert_eq!(cfg.lyrics_blocked, vec!["CHROME"]);
        assert_eq!(cfg.lyrics_online_decision("Chrome"), LyricsOnlineDecision::Blocked);

        assert!(cfg.allow_lyrics_app("Chrome"));
        assert!(cfg.lyrics_blocked.is_empty());
        assert!(cfg.forget_lyrics_app("chrome"));
        assert_eq!(cfg.lyrics_online_decision("Chrome"), LyricsOnlineDecision::Ask);
        assert!(!cfg.forget_lyrics_app("Chrome"));
        assert!(!cfg.allow_lyrics_app("   "));

        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(saved.contains("\"lyricsWhitelistEnabled\":true"));
        assert!(saved.contains("\"lyricsAskUnknown\":true"));
        let loaded: MacDeskConfig = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.island, cfg);
    }

    #[test]
    fn lyrics_app_lists_normalize_and_stay_bounded() {
        let mut cfg = IslandConfig::default();
        cfg.lyrics_whitelist = vec![" Spotify.exe ".into(), "spotify.exe".into(), "".into(), "   ".into()];
        cfg.lyrics_blocked = vec!["SPOTIFY.EXE".into(), " QQMusic.exe ".into(), "qqmusic.exe".into()];
        cfg.normalize_lyrics_apps();
        assert_eq!(cfg.lyrics_whitelist, vec!["Spotify.exe"]);
        assert_eq!(cfg.lyrics_blocked, vec!["QQMusic.exe"]);

        cfg.lyrics_whitelist = (0..IslandConfig::LYRICS_APP_LIMIT + 10)
            .map(|i| format!("App{i}.exe"))
            .collect();
        cfg.normalize_lyrics_apps();
        assert_eq!(cfg.lyrics_whitelist.len(), IslandConfig::LYRICS_APP_LIMIT);
        for _ in 0..10 {
            cfg.deny_lyrics_app("Extra.exe");
        }
        assert!(cfg.lyrics_blocked.len() <= IslandConfig::LYRICS_APP_LIMIT);
    }

    #[test]
    fn subtitle_api_defaults_off_and_roundtrips() {
        let legacy: MacDeskConfig = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(legacy.subtitle_api, SubtitleApiConfig::default());
        assert!(!legacy.subtitle_api.enabled);
        assert_eq!(legacy.subtitle_api.port, 47800);
        assert!(legacy.subtitle_api.token.is_empty());

        let mut cfg = legacy;
        cfg.subtitle_api.enabled = true;
        cfg.subtitle_api.port = 47999;
        cfg.subtitle_api.token = "0123456789abcdef0123456789abcdef".into();
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(saved.contains("\"subtitleApi\""));
        assert!(saved.contains("\"port\":47999"));
        let loaded: MacDeskConfig = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.subtitle_api, cfg.subtitle_api);
    }

    #[test]
    fn frame_rate_limits_are_per_display_and_default_to_display() {
        let defaults = MacDeskConfig::default();
        assert!(defaults.frame_rate_limits.is_empty());
        assert_eq!(defaults.frame_rate_limit_for_display(r"\\.\DISPLAY1"), "display");
        assert_eq!(defaults.frame_rate_cap_for_display(r"\\.\DISPLAY1"), None);

        let legacy: MacDeskConfig = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert_eq!(legacy.frame_rate_limit_for_display(r"\\.\DISPLAY1"), "display");
        assert_eq!(legacy.frame_rate_cap_for_display(r"\\.\DISPLAY1"), None);

        let mut cfg = MacDeskConfig::default();
        for (device, limit, expected) in [
            (r"\\.\DISPLAY1", "30", Some(30)),
            (r"\\.\DISPLAY1", "60", Some(60)),
            (r"\\.\DISPLAY2", "90", Some(90)),
            (r"\\.\DISPLAY2", "120", Some(120)),
            (r"\\.\DISPLAY1", "display", None),
        ] {
            cfg.set_frame_rate_limit_for_display(device, limit);
            assert_eq!(cfg.frame_rate_cap_for_display(device), expected, "{device} {limit}");
        }
        assert_eq!(cfg.frame_rate_limit_for_display(r"\\.\DISPLAY1"), "display");
        assert_eq!(cfg.frame_rate_limit_for_display(r"\\.\DISPLAY2"), "120");

        cfg.set_frame_rate_limit_for_display(r"\\.\DISPLAY2", "unexpected");
        assert_eq!(cfg.frame_rate_limit_for_display(r"\\.\DISPLAY2"), "display");
        assert!(!cfg.frame_rate_limits.contains_key(r"\\.\DISPLAY2"));

        for (limit, expected) in [
            ("display", None),
            ("30", Some(30)),
            ("60", Some(60)),
            ("90", Some(90)),
            ("120", Some(120)),
        ] {
            cfg.set_frame_rate_limit_for_display(r"\\.\DISPLAY1", limit);
            let round_trip: MacDeskConfig =
                serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
            assert_eq!(round_trip.frame_rate_cap_for_display(r"\\.\DISPLAY1"), expected);
            assert_eq!(round_trip.frame_rate_limit_for_display(r"\\.\DISPLAY1"), limit);
            assert_eq!(round_trip.frame_rate_limit_for_display(r"\\.\DISPLAY9"), "display");
        }
    }

    #[test]
    fn minimized_preview_modes_are_mutually_exclusive_with_static_default() {
        let mut dock = DockConfig::default();
        assert!(dock.minimized_preview, "official static last-frame mode is the default");
        assert!(!dock.experimental_live_minimized, "experimental live preview stays opt-in");
        dock.normalize_preview_modes();
        assert!(dock.minimized_preview && !dock.experimental_live_minimized);

        // Legacy configs from when the switches were independent:
        // both off -> static mode (otherwise the Dock could only show a placeholder).
        dock.minimized_preview = false;
        dock.experimental_live_minimized = false;
        dock.normalize_preview_modes();
        assert!(dock.minimized_preview && !dock.experimental_live_minimized);
        // both on -> live wins and static capture is off.
        dock.minimized_preview = true;
        dock.experimental_live_minimized = true;
        dock.normalize_preview_modes();
        assert!(!dock.minimized_preview && dock.experimental_live_minimized);

        // Toggling live on disables static; toggling live off re-enables static.
        dock.minimized_preview = true;
        dock.experimental_live_minimized = false;
        dock.toggle_preview_mode(true);
        assert!(dock.experimental_live_minimized && !dock.minimized_preview);
        dock.toggle_preview_mode(true);
        assert!(!dock.experimental_live_minimized && dock.minimized_preview);
        // Toggling static off selects live; toggling static on returns to static.
        dock.toggle_preview_mode(false);
        assert!(!dock.minimized_preview && dock.experimental_live_minimized);
        dock.toggle_preview_mode(false);
        assert!(dock.minimized_preview && !dock.experimental_live_minimized);
        // Persisting keeps the exclusive pair intact.
        let cfg: MacDeskConfig = serde_json::from_str(&serde_json::to_string(&MacDeskConfig::default()).unwrap()).unwrap();
        assert!(cfg.dock.minimized_preview && !cfg.dock.experimental_live_minimized);
        let legacy: MacDeskConfig = serde_json::from_str(
            r#"{"dock":{"minimizedPreview":false,"experimentalLiveMinimized":false}}"#,
        )
        .unwrap();
        assert!(!legacy.dock.minimized_preview && !legacy.dock.experimental_live_minimized);

        // ConfigStore::load_from normalizes legacy/hand-edited files as well.
        let dir = std::env::temp_dir().join(format!(
            "macdesk-preview-modes-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"dock":{"minimizedPreview":false,"experimentalLiveMinimized":false}}"#,
        )
        .unwrap();
        let loaded = ConfigStore::load_from(&dir).unwrap();
        assert!(
            loaded.data.dock.minimized_preview && !loaded.data.dock.experimental_live_minimized,
            "both-off legacy config must load as static last-frame mode"
        );
        std::fs::write(
            dir.join("config.json"),
            r#"{"dock":{"minimizedPreview":true,"experimentalLiveMinimized":true}}"#,
        )
        .unwrap();
        let loaded = ConfigStore::load_from(&dir).unwrap();
        assert!(
            !loaded.data.dock.minimized_preview && loaded.data.dock.experimental_live_minimized,
            "both-on legacy config must load as exclusive live mode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod retired_box_tests {
    use super::*;

    #[test]
    fn old_box_records_survive_two_saves_without_interpreting_paths() {
        let records = serde_json::json!([
            {"id":"a", "path":"X:/fixture/one", "extra":{"items":[1,2]}},
            {"id":"b", "path":"X:/fixture/two", "name":"相同名称"}
        ]);
        let mut data = serde_json::json!({"dock":{"customBoxes":records}});
        for _ in 0..2 {
            let mut cfg: MacDeskConfig = serde_json::from_value(data).unwrap();
            cfg.island.enabled = !cfg.island.enabled;
            data = serde_json::to_value(cfg).unwrap();
            assert_eq!(data["dock"]["customBoxes"], records);
        }
    }
}
