use macdesk_core::state::{DockAppEntry, TrayAppItem};
use macdesk_win32::windows::SnapLayout;

/// Each visible card owns one request. Pointer identity distinguishes reopen/resize
/// from a late capture of the same minimized HWND.
#[derive(Debug)]
pub struct StageCapture {
    pub pid: u32,
    pub bounds: (u32, u32),
}

pub const BEAUTIFY_PRESET_ID: &str = "macos_minimal";

pub fn is_known_beautify_preset(id: &str) -> bool {
    id == BEAUTIFY_PRESET_ID
}

/// Every user interaction across MenuBar, Dock, Island, Widgets, Popovers, Overlays, and Settings
/// emits a clean typed `AppAction` handled centrally by the app controller.
#[derive(Debug, Clone)]
pub enum AppAction {
    DockOnMonitor {
        monitor: macdesk_core::dock_metrics::ScreenRect,
        bottom_inset: i32,
        action: Box<AppAction>,
    },
    // Window & shell toggles
    OpenSettings(usize),
    /// Open or raise Preferences without resetting the page: resumes whatever tab the
    /// window was last showing (issue #26: the Dock entry always jumped back to page 1).
    OpenSettingsLast,
    OpenDockMeters,
    ToggleControlCenter(f32),
    ToggleCalendar(f32),
    ToggleNotifications(f32),
    ToggleTrayPopover(f32),
    ToggleBatteryPopover(f32),
    ToggleAiQuotaPopover(f32),
    ToggleDownloadsPopover(f32),
    TogglePowerMenu { centered: bool },
    ToggleAppMenu(f32),
    ToggleLaunchpad,
    ToggleSwitcher,
    RequestStagePreview { hwnd: isize, request: std::sync::Arc<StageCapture> },
    /// Toggle the cockpit on the display the action originated from (primary for legacy entry points).
    ToggleStageWall,
    /// Toggle the cockpit on one explicit physical display without affecting any other display.
    ToggleStageWallOn {
        monitor: macdesk_core::dock_metrics::ScreenRect,
    },
    /// Global stage hotkey: toggle the cockpit on the display currently under the pointer.
    ToggleStageWallAtCursor,
    /// Close one cockpit (idempotent, used by its own close / Esc / right-click exit paths).
    CloseStageWall {
        monitor: macdesk_core::dock_metrics::ScreenRect,
        secondary: bool,
    },
    /// Toggle one directed edge in the custom chain-launch graph.
    ToggleStageChainRule { from: String, to: String },
    /// Clear every custom chain-launch edge (the selected chain mode stays unchanged).
    ResetStageChainRules,
    /// Explicit user-initiated cross-monitor move of a Stage Wall card.
    TransferStageWindow {
        hwnd: isize,
        target: macdesk_core::dock_metrics::ScreenRect,
    },
    /// Focus-mode main-window size committed by a cockpit (ratio is the fraction of the
    /// workspace along the adjustable axis: width on landscape, height on portrait).
    SetStageFocusHeroGeometry {
        portrait: bool,
        ratio: f32,
        locked: bool,
    },
    /// Return the Focus-mode main window to its content-derived automatic size.
    ResetStageFocusHeroSize,
    StartColorPicker,
    StartScreenshot,
    ShowDockPreview {
        source_uid: String,
        anchor_x: f32,
        app_name: String,
        hwnds: Vec<(isize, String, bool)>,
    },
    ShowDockContextMenu { anchor_x: f32, entry: Option<DockAppEntry> },
    ShowWidgetContextMenu { widget_id: String, anchor_x_phys: i32, anchor_y_phys: i32 },
    ClosePopovers,

    // Tray interaction
    TrayClick { item: TrayAppItem, right_click: bool },
    /// Pointer entered / left a tray icon drawn by MacDesk (hover forwarding to the
    /// owning application, e.g. rich popups such as QQ's).
    TrayHover { item: TrayAppItem, entered: bool },
    /// Legacy tray callbacks receive repeated mouse-move messages while the pointer
    /// remains over the icon, matching the Windows shell's continuous hover stream.
    TrayHoverPulse { item: TrayAppItem },
    /// Second click of a double-click on a tray icon (real WM_LBUTTONDBLCLK
    /// forwarded to the app; apps like Steam treat single and double differently).
    TrayDoubleClick { item: TrayAppItem },
    SetTrayViewMode(String),
    TogglePinTrayItem(String),
    ClearPinnedTrayItems,
    OpenNativeTray,
    /// Dismiss the revealed overflow flyout and give the hidden taskbar back (issue #17).
    CloseNativeTray,

    // First-launch onboarding & quick presets
    ApplyStylePreset(String),
    /// Apply a user-facing desktop arrangement without making users understand
    /// individual taskbar, icon, Dock, and menu-bar switches.
    ApplyBeautifyPreset(String),
    SetIconStyle(String),
    CompleteOnboarding,

    // Wallpaper & Launchpad Studio
    ApplyWallpaper(String),
    DownloadWallpaper {
        id: String,
        url: String,
        target: String,
    },
    PickLocalWallpaper,
    PickLiveWallpaper,
    StopLiveWallpaper,
    RestoreOriginalWallpaper,
    OpenWallpapersFolder,
    PickCustomAppForDock,
    PickCustomAppForLaunchpad,
    RemoveLaunchpadApp(String),
    RestoreLaunchpadApps,
    ToggleDockSystemIcon(&'static str),
    RequestCatalogIcons(Vec<String>),
    LaunchpadCreateCategory(String),
    LaunchpadDeleteCategory(String),
    LaunchpadRenameCategory { id: String, name: String },
    LaunchpadToggleAppCategory { cat_id: String, app_path: String },

    // Customizable Desktop Widgets
    OpenWidgetGallery,
    OpenWidgetEditor(String),
    WidgetSetTypography { id: String, family: String, size: f32, bold: bool },
    OpenAiDisplaySettings,
    AiProviderDisplay { id: String, command: &'static str },
    WidgetAdd { kind: String, size: String, title: String, subtitle: String },
    WidgetUpdateContent { id: String, title: String, subtitle: String },
    WidgetRemove(String),
    WidgetMove { id: String, delta: i32 },
    WidgetToggleSize(String),
    WidgetSetSize { id: String, size: String },
    WidgetCycleAccent(String),
    WidgetSetAccent { id: String, accent: String },
    WidgetToggleLock,
    WidgetSaveLayoutOnly,
    WidgetToggleTodo { id: String, bit: u32 },
    WidgetTodoDeleteItem { id: String, index: usize },
    WidgetTodoClearDone(String),
    WidgetUpdateTodo { id: String, title: String, subtitle: String, checked_mask: u32 },
    WidgetResetPosition,

    // Dock & app actions
    OpenFinder,
    OpenDownloadsFolder,
    OpenRecycleBin,
    EmptyRecycleBin,
    LaunchPath(String),
    LaunchNewInstance(String),
    ShowInFolder(String),
    OpenWechatAlert(u32),
    FocusWindow(isize),
    MinimizeWindow(isize),
    MinimizeAllWindows(Vec<isize>),
    CloseWindow(isize),
    CloseAllWindows(Vec<isize>),
    CycleAppWindow { hwnds: Vec<isize>, delta: i32 },
    PinFileToDock(String),
    UnpinDockItem(String),
    HideAppFromDock(String),
    UnhideAppFromDock(String),
    MoveDockPin { uid: String, to_index: usize },
    RestoreRecommendedPins,
    ToggleDockAutoHide,
    ToggleAppCompatibility(String),

    // Media & Audio & Brightness
    SeekMedia(f64),
    MediaControl(&'static str),
    PickMediaLyrics,
    /// User explicitly allowed one SMTC source app to send track metadata for lyric lookup.
    LyricsAllowApp(String),
    /// User explicitly denied one SMTC source app; remembered so it is not asked again.
    LyricsDenyApp(String),
    /// Forget an allow/deny decision for one source app (it becomes unknown again).
    LyricsForgetApp(String),
    /// Copy the live local subtitle API endpoint and token as JSON for another app.
    CopySubtitleApiInfo,
    SetMasterVolume(u8),
    StepMasterVolume(i32),
    ToggleMasterMute,
    SetAudioDevice(String),
    SetAppVolume { key: String, volume: u8 },
    ToggleAppMute { key: String, muted: bool },
    SetBrightness(u8),

    // System tweaks & shortcuts
    ToggleDarkMode,
    SetThemeMode(String),
    ToggleGlassStyle,
    SetGlassBlur(u8),
    SetGlassOpacity(u8),
    RestartAsAdmin,
    ToggleNightShift,
    SetNightShiftWarmth(u8),
    ToggleKeepAwake,
    ToggleDnd,
    ToggleDesktopIcons,
    SetTaskbarMode(String),
    ToggleTaskbarTemp,
    ShowDesktop,
    SnapWindow(SnapLayout),
    PinActiveTop,
    PowerAction(&'static str),
    LaunchSystemTool(&'static str),

    // Island features
    IslandTimerToggle,
    IslandTimerReset(u32),
    IslandShelfAdd(Vec<String>),
    IslandShelfDragOut(String),
    IslandShelfRemove(usize),
    IslandShelfClear,
    CopyText(String),

    // Notifications
    NotifDismiss(i64),
    NotifClearAll,

    // AI Quota & Relay Billing
    ToggleAiShowUsedPct,
    OpenRelayEditor(Option<String>),
    SaveRelayConfig { id: Option<String>, name: String, base_url: String, api_key: String },
    ToggleRelayEnabled(String),
    DeleteRelayConfig(String),
    AutoDiscoverRelays,

    // GitHub, Updater & Diagnostic Logs
    OpenUrl(String),
    CheckUpdate,
    DownloadUpdate,
    /// User confirmed the popup: download the package (if needed) and then swap + restart.
    InstallUpdate,
    /// User picked 稍后: keep downloading in the background and offer the upgrade again later.
    DeferUpdate,
    OpenLogFolder,
    ClearLogs,
    CopyDiagnosticReport,
    ToggleDebugLogging,

    // Config & lifecycle
    /// Open the directory that contains config.json and its last-known-good backup.
    OpenConfigFolder,
    /// Copy the current configuration as formatted JSON for backup or inspection.
    CopyConfigJson,
    /// Restore the last-known-good config.json.bak through the normal save/sync path.
    RestoreConfigBackup,
    OsSettingChanged,
    DisplayMetricsChanged,
    ExplorerRestarted,
    SessionLocked(bool),
    PowerResume,
    PowerStatusChanged,
    DevicesChanged,
    RefreshPeripherals,
    EndSession,
    SaveConfig,
    RestoreWindowsDefaults,
    RefreshAll,
    Quit,
}

#[cfg(test)]
mod tests {
    use super::{is_known_beautify_preset, BEAUTIFY_PRESET_ID};

    #[test]
    fn beautify_preset_ids_cover_the_settings_homepage_actions() {
        assert_eq!(BEAUTIFY_PRESET_ID, "macos_minimal");
        assert!(is_known_beautify_preset(BEAUTIFY_PRESET_ID));
        assert!(!is_known_beautify_preset("unknown"));
    }
}
