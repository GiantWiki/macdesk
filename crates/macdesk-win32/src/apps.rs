use crate::icons::resolve_shortcut;
use macdesk_core::state::AppCatalogItem;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, IShellItem2, SHCreateItemFromParsingName,
    SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};

fn is_ignored_start_folder(dir_name_low: &str) -> bool {
    matches!(
        dir_name_low,
        "administrative tools"
            | "windows administrative tools"
            | "system tools"
            | "accessibility"
            | "maintenance"
            | "startup"
            | "windows powershell"
            | "windows system"
            | "管理工具"
            | "windows 管理工具"
            | "系统工具"
            | "轻松使用"
            | "维护"
            | "启动"
    )
}

fn is_junk_shortcut_name(low: &str) -> bool {
    const BLOCKLIST: &[&str] = &[
        "uninstall",
        "卸载",
        "readme",
        "help",
        "帮助",
        "manual",
        "手册",
        "文档",
        "guide",
        "license",
        "release notes",
        "changelog",
        "website",
        "官网",
        "主页",
        "feedback",
        "反馈",
        "updater",
        "update",
        "更新",
        "repair",
        "修复",
        "installer",
        "install ",
        "setup",
        "diagnostics",
        "诊断",
        "隐私浏览",
        "incognito",
        "safe mode",
        "安全模式",
        "command prompt",
        "developer powershell",
        "developer command",
        "x64 native",
        "x86 native",
        "cross tools",
        "crash",
        "reporter",
        "dfrgui",
        "iscsi",
        "fax",
        "wordpad",
        "character map",
        "speech recognition",
        "immersive control panel",
        "component services",
        "computer management",
        "disk cleanup",
        "event viewer",
        "memory diagnostics",
        "steps recorder",
        "quick assist",
        "windows media player",
        "live kernel",
        "macdesk",
    ];
    BLOCKLIST.iter().any(|kw| low.contains(kw))
}

fn is_featured_app_name(low: &str) -> bool {
    const FEATURED: &[&str] = &[
        "chrome",
        "edge",
        "firefox",
        "微信",
        "wechat",
        "weixin",
        "qq",
        "抖音",
        "douyin",
        "腾讯会议",
        "feishu",
        "飞书",
        "钉钉",
        "dingtalk",
        "telegram",
        "discord",
        "visual studio code",
        "vs code",
        "cursor",
        "antigravity",
        "trae",
        "windsurf",
        "windows terminal",
        "终端",
        "clash",
        "flclash",
        "v2ray",
        "steam",
        "网易云",
        "spotify",
        "bilibili",
        "哔哩哔哩",
        "剪映",
        "photoshop",
        "wps",
        "notion",
        "obsidian",
        "obs",
        "potplayer",
        "vlc",
        "7-zip",
        "wireshark",
        "notepad",
        "paint",
        "snipping",
    ];
    FEATURED.iter().any(|kw| low.contains(kw))
}

/// Scans Start Menu programs for Launchpad app catalog:
/// - Drops `.url` bookmarks & Windows Admin/System/Uninstall/Help clutter
/// - Resolves `.lnk` targets to deduplicate duplicate shortcuts & share GPU icon caches with Dock
/// - Ranks curated everyday apps & top-level Programs shortcuts onto Page 1!
pub fn scan_app_catalog() -> Vec<AppCatalogItem> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(pd) = std::env::var("ProgramData") {
        roots.push(PathBuf::from(pd).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }
    if let Ok(ad) = std::env::var("APPDATA") {
        roots.push(PathBuf::from(ad).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }

    let mut seen_names = HashSet::new();
    let mut seen_targets = HashSet::new();
    let mut ranked: Vec<(u8, AppCatalogItem)> = Vec::with_capacity(96);
    for root in roots {
        walk_shortcuts(&root, 0, &mut seen_names, &mut seen_targets, &mut ranked);
    }
    ranked.extend(packaged_catalog().into_iter().filter_map(|app| {
        let name = app.name.to_lowercase();
        if is_junk_shortcut_name(&name) || !seen_targets.insert(app.path.to_ascii_lowercase()) {
            return None;
        }
        Some((if is_featured_app_name(&name) { 0 } else { 2 }, app))
    }));
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
    });
    ranked.into_iter().map(|(_, item)| item).collect()
}

fn packaged_catalog() -> Vec<AppCatalogItem> {
    unsafe fn owned_text(value: PWSTR) -> Option<String> {
        if value.is_null() {
            return None;
        }
        unsafe {
            let text = value.to_string().ok();
            CoTaskMemFree(Some(value.0.cast()));
            text
        }
    }

    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let apps = (|| {
            let folder = crate::util::to_wide("shell:AppsFolder");
            let root: IShellItem = SHCreateItemFromParsingName(PCWSTR(folder.as_ptr()), None).ok()?;
            let list: IEnumShellItems = root.BindToHandler(None, &BHID_EnumItems).ok()?;
            let mut apps = Vec::new();
            loop {
                let mut batch = [None];
                let mut fetched = 0;
                if list.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                    break;
                }
                let Some(item) = batch[0].take() else { break };
                let identity = item.cast::<IShellItem2>().ok()
                    .and_then(|item| item.GetString(&crate::launch::APP_USER_MODEL_ID).ok())
                    .and_then(|id| owned_text(id))
                    .filter(|id| crate::launch::is_packaged_app_id(id))
                    .or_else(|| item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING).ok()
                        .and_then(|id| owned_text(id)));
                let Some(identity) = identity.filter(|id| crate::launch::is_packaged_app_id(id)) else {
                    continue;
                };
                let Some(name) = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok().and_then(|name| owned_text(name)) else {
                    continue;
                };
                let path = format!("shell:AppsFolder\\{identity}");
                apps.push(AppCatalogItem { name, icon_key: path.clone(), path });
            }
            Some(apps)
        })().unwrap_or_default();
        if initialized {
            CoUninitialize();
        }
        apps
    }
}

fn walk_shortcuts(
    dir: &Path,
    depth: usize,
    seen_names: &mut HashSet<String>,
    seen_targets: &mut HashSet<String>,
    out: &mut Vec<(u8, AppCatalogItem)>,
) {
    if depth >= 4 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let dir_low = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if is_ignored_start_folder(&dir_low) {
                continue;
            }
            walk_shortcuts(&p, depth + 1, seen_names, seen_targets, out);
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext != "lnk" && ext != "exe" {
            continue;
        }
        let name = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let low = name.to_ascii_lowercase();
        if is_junk_shortcut_name(&low) {
            continue;
        }
        let path_str = p.to_string_lossy().to_string();
        let mut icon_key = path_str.clone();
        if ext == "lnk" {
            if let Some(res) = resolve_shortcut(&path_str) {
                let t_low = res.target_path.to_ascii_lowercase();
                if !t_low.is_empty() {
                    if t_low.ends_with(".chm")
                        || t_low.ends_with(".pdf")
                        || t_low.ends_with(".txt")
                        || t_low.ends_with(".html")
                        || t_low.ends_with(".htm")
                        || t_low.ends_with(".url")
                        || t_low.ends_with(".bat")
                        || t_low.ends_with(".cmd")
                        || t_low.ends_with(".msc")
                        || t_low.ends_with(".cpl")
                        || t_low.contains("unins")
                        || t_low.contains("uninstall")
                    {
                        continue;
                    }
                    if t_low.ends_with(".exe") {
                        if !Path::new(&res.target_path).exists() {
                            continue;
                        }
                        // Skip duplicate shortcuts targeting the exact same exe (e.g. Firefox + Private mode)
                        if !seen_targets.insert(t_low) {
                            continue;
                        }
                        // Share cached GPU icon texture with Dock whenever no custom .ico override exists!
                        if res.icon_path.is_empty() {
                            icon_key = res.target_path;
                        }
                    }
                }
            }
        }
        if !seen_names.insert(low.clone()) {
            continue;
        }
        let tier = if is_featured_app_name(&low) {
            0
        } else if depth == 0 {
            1
        } else {
            2
        };
        out.push((
            tier,
            AppCatalogItem {
                name,
                icon_key,
                path: path_str,
            },
        ));
    }
}

/// Move without replacing an existing entry, even if the destination changes
/// between two attempts. Only collisions are eligible for a numbered retry.
pub fn move_into_box(src: &Path, dir: &Path) -> bool {
    use crate::util::to_wide;
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_COPY_ALLOWED};
    let Some(path) = src.to_str().filter(|p| !p.contains('\0')) else { return false };
    if !dir.is_dir() || dir == src.parent().unwrap_or(Path::new("")) {
        return false;
    }
    let from = to_wide(path);
    try_box_names(src, dir, |target| {
        let Some(path) = target.to_str().filter(|p| !p.contains('\0')) else { return Some(false) };
        let to = to_wide(path);
        // Deliberately omit MOVEFILE_REPLACE_EXISTING. A cross-volume move
        // can report success with the source still present; report it as incomplete.
        match unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_COPY_ALLOWED) } {
            Ok(()) => Some(matches!(src.try_exists(), Ok(false))),
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult()
                || e.code() == ERROR_FILE_EXISTS.to_hresult() => None,
            Err(_) => Some(false),
        }
    })
}

fn try_box_names(src: &Path, dir: &Path, mut attempt: impl FnMut(&Path) -> Option<bool>) -> bool {
    let Some(name) = src.file_name() else { return false };
    if let Some(done) = attempt(&dir.join(name)) {
        return done;
    }
    let stem = src.file_stem().unwrap_or(name);
    for n in 2..=501 {
        let mut candidate = stem.to_os_string();
        candidate.push(format!(" ({n})"));
        if let Some(ext) = src.extension() {
            candidate.push(".");
            candidate.push(ext);
        }
        if let Some(done) = attempt(&dir.join(candidate)) {
            return done;
        }
    }
    false
}

#[cfg(test)]
mod box_tests {
    use super::*;

    #[test]
    fn collisions_preserve_extension_and_stop_at_limit() {
        let src = Path::new("收纳.tar.gz");
        let dir = Path::new("box");
        let mut tried = Vec::new();
        assert!(try_box_names(src, dir, |path| {
            tried.push(path.to_owned());
            (tried.len() == 3).then_some(true)
        }));
        assert_eq!(tried, [dir.join(src), dir.join("收纳.tar (2).gz"), dir.join("收纳.tar (3).gz")]);
        let mut count = 0;
        assert!(!try_box_names(src, dir, |_| { count += 1; None }));
        assert_eq!(count, 501);
    }

    #[test]
    fn permanent_move_failure_never_retries_as_a_copy() {
        let mut calls = 0;
        assert!(!try_box_names(Path::new("file"), Path::new("box"), |_| {
            calls += 1;
            Some(false)
        }));
        assert_eq!(calls, 1);
    }
}

pub fn list_folder_entries_with_kind(dir_path: &str, limit: usize) -> Vec<(String, bool)> {
    if dir_path.is_empty() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir_path) else {
        return Vec::new();
    };
    let mut entries: Vec<(bool, std::time::SystemTime, String)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_name()?.to_str()?;
            if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") {
                return None;
            }
            let meta = e.metadata().ok()?;
            let is_dir = meta.is_dir();
            let mt = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            Some((is_dir, mt, p.to_string_lossy().to_string()))
        })
        .collect();
    // Folders first, then newest modified files/shortcuts first
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    entries
        .into_iter()
        .take(limit)
        .map(|(is_dir, _, p)| (p, is_dir))
        .collect()
}

pub fn list_folder_entries(dir_path: &str, limit: usize) -> Vec<String> {
    list_folder_entries_with_kind(dir_path, limit)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

pub fn list_recent_downloads(limit: usize) -> Vec<String> {
    let Some(dl) = dirs::download_dir() else {
        return Vec::new();
    };
    list_folder_entries(&dl.to_string_lossy(), limit)
}

/// Discovers recommended installed apps across standard paths AND Start Menu shortcuts (works on C:/D:/E: drives!).
pub fn discover_recommended_pins() -> Vec<macdesk_core::config::DockPin> {
    let local_app = dirs::data_local_dir().unwrap_or_default();
    let catalog = scan_app_catalog();

    // Helper: try direct candidate paths first, then match Start Menu shortcut names
    let find_app = |direct: &[PathBuf], keywords: &[&str]| -> Option<String> {
        for p in direct {
            if p.exists() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
        for kw in keywords {
            let kw_low = kw.to_ascii_lowercase();
            if let Some(item) = catalog.iter().find(|it| {
                let n = it.name.to_ascii_lowercase();
                n == kw_low || n.contains(&kw_low)
            }) {
                if Path::new(&item.path).exists() {
                    return Some(item.path.clone());
                }
            }
        }
        None
    };

    let specs: Vec<(&str, Vec<PathBuf>, Vec<&str>)> = vec![
        (
            "Microsoft Edge",
            vec![
                PathBuf::from("C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe"),
                PathBuf::from("C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe"),
            ],
            vec!["microsoft edge"],
        ),
        (
            "Google Chrome",
            vec![
                PathBuf::from("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"),
                PathBuf::from("C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe"),
            ],
            vec!["google chrome"],
        ),
        (
            "终端",
            vec![
                local_app.join("Microsoft\\WindowsApps\\wt.exe"),
                PathBuf::from("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
            ],
            vec!["windows terminal", "终端"],
        ),
        (
            "VS Code",
            vec![
                local_app.join("Programs\\Microsoft VS Code\\Code.exe"),
                PathBuf::from("C:\\Program Files\\Microsoft VS Code\\Code.exe"),
            ],
            vec!["visual studio code"],
        ),
        (
            "微信",
            vec![
                PathBuf::from("C:\\Program Files\\Tencent\\WeChat\\WeChat.exe"),
                PathBuf::from("C:\\Program Files (x86)\\Tencent\\WeChat\\WeChat.exe"),
                PathBuf::from("D:\\Program Files\\Tencent\\WeChat\\WeChat.exe"),
                PathBuf::from("C:\\Program Files\\Tencent\\Weixin\\Weixin.exe"),
            ],
            vec!["微信", "wechat", "weixin"],
        ),
        (
            "QQ",
            vec![
                PathBuf::from("C:\\Program Files\\Tencent\\QQNT\\QQ.exe"),
                PathBuf::from("D:\\Program Files\\Tencent\\QQNT\\QQ.exe"),
            ],
            vec!["qq"],
        ),
        (
            "记事本",
            vec![PathBuf::from("C:\\Windows\\System32\\notepad.exe")],
            vec!["记事本", "notepad"],
        ),
        (
            "计算器",
            vec![PathBuf::from("C:\\Windows\\System32\\calc.exe")],
            vec!["计算器", "calculator"],
        ),
    ];

    let mut pins = Vec::new();
    let mut seen_paths = HashSet::new();
    for (idx, (name, direct, kws)) in specs.into_iter().enumerate() {
        if let Some(p) = find_app(&direct, &kws) {
            let low = p.to_ascii_lowercase();
            if seen_paths.insert(low) {
                pins.push(macdesk_core::config::DockPin {
                    id: format!("pin-rec-{idx}"),
                    name: name.into(),
                    path: p,
                    args: String::new(),
                    custom_icon: String::new(),
                });
            }
        }
    }
    pins
}

/// Discovers Dock pins on first launch:
/// 1) Read-only imports user's existing Electron MacDesk pins (`%APPDATA%\macdesk\config.json`) if present,
/// 2) Falls back to discovering real installed apps across all drives & Start Menu shortcuts.
pub fn discover_default_pins() -> Vec<macdesk_core::config::DockPin> {
    if let Some(roaming) = dirs::config_dir() {
        let electron_cfg = roaming.join("macdesk").join("config.json");
        if let Ok(raw) = fs::read_to_string(electron_cfg) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(arr) = v.get("pins").and_then(|x| x.as_array()) {
                    let mut imported = Vec::new();
                    for (idx, item) in arr.iter().enumerate() {
                        let p = item.get("path").and_then(|x| x.as_str()).unwrap_or("").trim();
                        let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("").trim();
                        if !p.is_empty() && Path::new(p).exists() {
                            imported.push(macdesk_core::config::DockPin {
                                id: item
                                    .get("id")
                                    .and_then(|x| x.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| format!("pin-imp-{idx}")),
                                name: if name.is_empty() {
                                    crate::util::friendly_app_name(p, "应用")
                                } else {
                                    name.to_string()
                                },
                                path: p.to_string(),
                                args: item
                                    .get("args")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                custom_icon: String::new(),
                            });
                        }
                    }
                    if !imported.is_empty() {
                        return imported;
                    }
                }
            }
        }
    }

    discover_recommended_pins()
}
