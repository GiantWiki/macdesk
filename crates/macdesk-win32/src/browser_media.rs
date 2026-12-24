use macdesk_core::state::{MediaKind, MediaState};
use std::path::Path;
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible,
};

const BROWSER_EXES: &[&str] = &[
    "msedge.exe",
    "chrome.exe",
    "firefox.exe",
    "brave.exe",
    "vivaldi.exe",
    "opera.exe",
    "opera_gx.exe",
    "chromium.exe",
    "arc.exe",
    "zen.exe",
];

const BROWSER_WINDOW_SUFFIXES: &[&str] = &[
    "Microsoft Edge",
    "Google Chrome",
    "Mozilla Firefox",
    "Brave",
    "Vivaldi",
    "Opera",
    "Chromium",
    "Arc",
    "Zen Browser",
    "Zen",
];

const NETEASE_MARKERS: &[&str] = &[
    "网易云音乐",
    "NetEase Cloud Music",
    "music.163.com",
];

fn exe_stem_from_path(exe_path: &str) -> &str {
    Path::new(exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(exe_path)
}

pub fn is_browser_exe_path(exe_path: &str) -> bool {
    let stem = exe_stem_from_path(exe_path);
    BROWSER_EXES
        .iter()
        .any(|browser| stem.eq_ignore_ascii_case(browser))
}

fn strip_invisible_chars(title: &str) -> String {
    title
        .chars()
        .filter(|c| !matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{00a0}'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_suffix_ignore_ascii_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    if text.len() < suffix.len() {
        return None;
    }
    let start = text.len() - suffix.len();
    text.get(start..)
        .filter(|tail| tail.eq_ignore_ascii_case(suffix))
        .map(|_| text[..start].trim_end_matches([' ', '-', '|', '—', '–']))
}

fn strip_browser_window_chrome(title: &str) -> String {
    let mut body = strip_invisible_chars(title);
    for suffix in BROWSER_WINDOW_SUFFIXES {
        if let Some(stripped) = strip_suffix_ignore_ascii_case(&body, suffix) {
            body = stripped.trim().to_string();
            break;
        }
    }
    body
}

fn strip_edge_tab_count(title: &str) -> String {
    let trimmed = title.trim();
    for marker in [" 和另外 ", " 和其他 "] {
        if let Some((head, rest)) = trimmed.split_once(marker) {
            if rest.contains("个页面") || rest.contains("个标签") {
                return head.trim().to_string();
            }
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    for marker in [" and ", " + "] {
        if let Some(idx) = lower.rfind(marker) {
            let rest = &lower[idx + marker.len()..];
            if rest.contains("other tab") || rest.contains("more page") || rest.contains("other page")
            {
                return trimmed[..idx].trim().to_string();
            }
        }
    }
    trimmed.to_string()
}

fn ends_with_netease_marker(title: &str) -> bool {
    NETEASE_MARKERS.iter().any(|marker| {
        title.eq_ignore_ascii_case(marker)
            || title.ends_with(&format!(" - {marker}"))
            || title.ends_with(&format!(" | {marker}"))
            || title.ends_with(&format!(" — {marker}"))
    })
}

fn drop_profile_suffix_if_needed(title: &str) -> String {
    if ends_with_netease_marker(title) || NETEASE_MARKERS.iter().any(|m| title.eq_ignore_ascii_case(m))
    {
        return title.to_string();
    }
    if let Some((head, _)) = title.rsplit_once(" - ") {
        let head = head.trim();
        if ends_with_netease_marker(head)
            || NETEASE_MARKERS.iter().any(|m| head.eq_ignore_ascii_case(m))
            || NETEASE_MARKERS.iter().any(|m| strip_edge_tab_count(head).eq_ignore_ascii_case(m))
        {
            return head.to_string();
        }
    }
    title.to_string()
}

fn is_generic_netease_title(body: &str) -> bool {
    let trimmed = body.trim();
    trimmed.is_empty()
        || NETEASE_MARKERS.iter().any(|m| trimmed.eq_ignore_ascii_case(m))
        || trimmed.contains("登录")
        || trimmed.contains("注册")
        || trimmed.contains("个页面")
        || trimmed.contains("个标签")
}

/// Parses common Chinese streaming site tab titles (网易云网页版 first).
pub fn parse_streaming_site_window_title(title: &str) -> Option<(String, String)> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut body = strip_browser_window_chrome(trimmed);
    body = drop_profile_suffix_if_needed(&body);
    body = strip_edge_tab_count(&body);
    if !NETEASE_MARKERS.iter().any(|m| body.contains(m)) {
        return None;
    }
    if !ends_with_netease_marker(&body) && !NETEASE_MARKERS.iter().any(|m| body.eq_ignore_ascii_case(m))
    {
        return None;
    }

    for suffix in [
        " - 网易云音乐",
        " | 网易云音乐",
        " — 网易云音乐",
        " - NetEase Cloud Music",
        " | NetEase Cloud Music",
        " - music.163.com",
    ] {
        if let Some(stripped) = body.strip_suffix(suffix) {
            body = stripped.trim().to_string();
            break;
        }
    }

    if is_generic_netease_title(&body) {
        return None;
    }

    let parts: Vec<&str> = body.split(" - ").map(str::trim).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [] => None,
        [song] if is_generic_netease_title(song) => None,
        [song] => Some((song.to_string(), String::new())),
        [song, artist, ..] if !is_generic_netease_title(song) => {
            Some((song.to_string(), artist.to_string()))
        }
        _ => None,
    }
}

fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            String::new()
        }
    }
}

fn query_exe_path(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if ok && len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

fn smtc_has_session(smtc: &MediaState) -> bool {
    smtc.active
        || smtc.playing
        || !smtc.title.trim().is_empty()
        || (smtc.dur_sec.is_finite() && smtc.dur_sec > 1.0)
}

/// Reads visible browser window titles when SMTC does not expose 网易云网页版 playback.
pub fn probe_browser_streaming_media() -> Option<MediaState> {
    struct Scan {
        fg: HWND,
        best: Option<(i32, MediaState)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
        let ctx = &mut *(lparam.0 as *mut Scan);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return BOOL(1);
        }
        let exe = query_exe_path(pid);
        if !is_browser_exe_path(&exe) {
            return BOOL(1);
        }
        let title = window_title(hwnd);
        let Some((song, artist)) = parse_streaming_site_window_title(&title) else {
            return BOOL(1);
        };
        let exe_name = exe_stem_from_path(&exe).to_string();
        let mut score = song.len() as i32;
        if !artist.is_empty() {
            score += 20;
        }
        if hwnd == ctx.fg {
            score += 200;
        }
        let state = MediaState {
            active: true,
            playing: true,
            kind: MediaKind::Music,
            title: song,
            artist,
            app_name: exe_name,
            ..MediaState::default()
        };
        match &ctx.best {
            Some((prev, _)) if score <= *prev => {}
            _ => ctx.best = Some((score, state)),
        }
        BOOL(1)
        }
    }

    let fg = unsafe { GetForegroundWindow() };
    let mut scan = Scan {
        fg,
        best: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut scan as *mut Scan as isize));
    }
    scan.best.map(|(_, state)| state)
}

pub fn merge_media_with_browser_fallback(smtc: MediaState) -> MediaState {
    merge_smtc_with_browser(smtc, probe_browser_streaming_media())
}

pub fn merge_smtc_with_browser(smtc: MediaState, browser: Option<MediaState>) -> MediaState {
    if smtc_has_session(&smtc) {
        if smtc.title.trim().is_empty() {
            if let Some(browser) = browser {
                if smtc.app_name.trim().is_empty()
                    || smtc.is_browser_source()
                    || app_names_match_browser(&smtc.app_name, &browser.app_name)
                {
                    return enrich_from_browser(smtc, browser);
                }
            }
        }
        return smtc;
    }

    browser.unwrap_or(smtc)
}

fn normalize_app_token(name: &str) -> String {
    name.rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_end_matches(".exe")
        .to_ascii_lowercase()
}

fn app_names_match_browser(smtc_app: &str, browser_app: &str) -> bool {
    let smtc = normalize_app_token(smtc_app);
    let browser = normalize_app_token(browser_app);
    !smtc.is_empty() && !browser.is_empty() && (smtc == browser || smtc.contains(&browser) || browser.contains(&smtc))
}

fn enrich_from_browser(mut smtc: MediaState, browser: MediaState) -> MediaState {
    if smtc.title.trim().is_empty() {
        smtc.title = browser.title;
    }
    if smtc.artist.trim().is_empty() {
        smtc.artist = browser.artist;
    }
    if smtc.kind == MediaKind::Unknown {
        smtc.kind = MediaKind::Music;
    }
    smtc.active = true;
    smtc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smtc_track(playing: bool) -> MediaState {
        MediaState {
            active: true,
            playing,
            seekable: true,
            kind: MediaKind::Music,
            title: "原点 (Stasis)".into(),
            artist: "TREEZY".into(),
            app_name: "msedge.exe".into(),
            pos_sec: 9.0,
            dur_sec: 160.0,
        }
    }

    fn browser_track() -> MediaState {
        MediaState {
            active: true,
            playing: true,
            kind: MediaKind::Music,
            title: "原点 (Stasis)".into(),
            artist: "TREEZY".into(),
            app_name: "msedge.exe".into(),
            ..MediaState::default()
        }
    }

    #[test]
    fn parses_netease_web_tab_titles() {
        assert_eq!(
            parse_streaming_site_window_title("时钟嘀嗒 - 哆啦慢 - 网易云音乐"),
            Some(("时钟嘀嗒".into(), "哆啦慢".into()))
        );
        assert_eq!(
            parse_streaming_site_window_title("时光洪流 - 网易云音乐"),
            Some(("时光洪流".into(), String::new()))
        );
        assert_eq!(
            parse_streaming_site_window_title("原点 (Stasis) - TREEZY - 网易云音乐 - 个人 - Microsoft Edge"),
            Some(("原点 (Stasis)".into(), "TREEZY".into()))
        );
        assert_eq!(
            parse_streaming_site_window_title("原点 (Stasis) - TREEZY - 网易云音乐 - Google Chrome"),
            Some(("原点 (Stasis)".into(), "TREEZY".into()))
        );
        assert_eq!(
            parse_streaming_site_window_title("原点 (Stasis) - TREEZY - 网易云音乐 - 个人 - Microsoft\u{200b} Edge"),
            Some(("原点 (Stasis)".into(), "TREEZY".into()))
        );
        assert!(parse_streaming_site_window_title("网易云音乐").is_none());
        assert!(parse_streaming_site_window_title("Google Chrome").is_none());
        assert!(parse_streaming_site_window_title("网易云音乐 - 个人 - Microsoft Edge").is_none());
        assert!(parse_streaming_site_window_title(
            "网易云音乐 和另外 2 个页面 - 个人 - Microsoft Edge"
        )
        .is_none());
        assert!(parse_streaming_site_window_title(
            "网易云音乐 和另外 2 个页面 - 个人 - Microsoft\u{200b} Edge"
        )
        .is_none());
    }

    #[test]
    fn merge_keeps_paused_smtc_timeline_and_identity() {
        let merged = merge_smtc_with_browser(
            smtc_track(false),
            Some(MediaState {
                active: true,
                playing: true,
                kind: MediaKind::Music,
                title: "网易云音乐 和另外 2 个页面".into(),
                artist: "个人".into(),
                app_name: "msedge.exe".into(),
                ..MediaState::default()
            }),
        );
        assert_eq!(merged.title, "原点 (Stasis)");
        assert_eq!(merged.artist, "TREEZY");
        assert!(!merged.playing);
        assert_eq!(merged.pos_sec, 9.0);
        assert_eq!(merged.dur_sec, 160.0);
        assert!(merged.seekable);
        assert_eq!(merged.app_name, "msedge.exe");
    }

    #[test]
    fn merge_does_not_clobber_playing_smtc() {
        let merged = merge_smtc_with_browser(smtc_track(true), Some(browser_track()));
        assert_eq!(merged.title, "原点 (Stasis)");
        assert!(merged.playing);
        assert_eq!(merged.dur_sec, 160.0);
    }

    #[test]
    fn merge_enriches_blank_smtc_title_from_browser_tab() {
        let mut smtc = smtc_track(true);
        smtc.title.clear();
        smtc.artist.clear();
        let merged = merge_smtc_with_browser(smtc, Some(browser_track()));
        assert_eq!(merged.title, "原点 (Stasis)");
        assert_eq!(merged.artist, "TREEZY");
        assert!(merged.playing);
        assert_eq!(merged.dur_sec, 160.0);
        assert_eq!(merged.pos_sec, 9.0);
    }

    #[test]
    fn merge_uses_browser_tab_only_when_smtc_is_empty() {
        let merged = merge_smtc_with_browser(MediaState::default(), Some(browser_track()));
        assert_eq!(merged.title, "原点 (Stasis)");
        assert_eq!(merged.artist, "TREEZY");
        assert!(merged.active);
    }
}
