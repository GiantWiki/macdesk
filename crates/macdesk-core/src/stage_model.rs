use crate::dock_metrics::ScreenRect;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageCategory {
    Ai,
    Dev,
    Chat,
    Browser,
    Proxy,
    App,
}

impl StageCategory {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Ai => "AI",
            Self::Dev => "开发",
            Self::Chat => "通讯",
            Self::Browser => "浏览",
            Self::Proxy => "代理",
            Self::App => "应用",
        }
    }

    pub fn color_rgb(self) -> (f32, f32, f32) {
        match self {
            Self::Ai => (0.655, 0.545, 0.980),      // #a78bfa
            Self::Dev => (0.220, 0.741, 0.973),     // #38bdf8
            Self::Chat => (0.204, 0.827, 0.600),    // #34d399
            Self::Browser => (0.376, 0.647, 0.980), // #60a5fa
            Self::Proxy => (0.133, 0.827, 0.933),   // #22d3ee
            Self::App => (0.580, 0.639, 0.722),     // #94a3b8
        }
    }
}

pub const STAGE_QUICK_PROMPTS: &[&str] = &[
    "继续",
    "检查一下报错原因",
    "跑一下测试验证",
    "总结当前进度",
];

pub fn classify_stage_window(exe_path: &str, title: &str) -> StageCategory {
    let base = Path::new(exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let title_low = title.to_ascii_lowercase();

    const AI_EXES: &[&str] = &[
        "antigravity.exe",
        "claude.exe",
        "codex.exe",
        "cursor.exe",
        "windsurf.exe",
        "chatgpt.exe",
        "deepseek.exe",
        "kimi.exe",
        "cherrystudio.exe",
        "cherry-studio.exe",
        "lmstudio.exe",
        "ollama.exe",
        "trae.exe",
        "doubao.exe",
        "qwen.exe",
    ];
    const AI_KEYWORDS: &[&str] = &[
        "antigravity",
        "claude",
        "codex",
        "cursor",
        "windsurf",
        "chatgpt",
        "deepseek",
        "copilot",
        "aider",
        "cline",
    ];
    if AI_EXES.contains(&base.as_str()) || AI_KEYWORDS.iter().any(|k| title_low.contains(k)) {
        return StageCategory::Ai;
    }

    const PROXY_EXES: &[&str] = &[
        "flclash.exe",
        "clash-verge.exe",
        "clash verge.exe",
        "clash.exe",
        "mihomo party.exe",
        "v2rayn.exe",
        "nekoray.exe",
        "nekobox.exe",
        "hiddify.exe",
        "sing-box.exe",
    ];
    if PROXY_EXES.contains(&base.as_str())
        || ["flclash", "clash verge", "mihomo", "v2rayn", "hiddify"]
            .iter()
            .any(|k| title_low.contains(k))
    {
        return StageCategory::Proxy;
    }

    const DEV_EXES: &[&str] = &[
        "code.exe",
        "code-insiders.exe",
        "windowsterminal.exe",
        "wt.exe",
        "powershell.exe",
        "pwsh.exe",
        "cmd.exe",
        "warp.exe",
        "wezterm-gui.exe",
        "alacritty.exe",
        "idea64.exe",
        "pycharm64.exe",
        "webstorm64.exe",
        "goland64.exe",
        "rider64.exe",
        "clion64.exe",
        "devenv.exe",
        "postman.exe",
        "apifox.exe",
        "docker desktop.exe",
        "sublime_text.exe",
        "notepad++.exe",
    ];
    if DEV_EXES.contains(&base.as_str()) {
        return StageCategory::Dev;
    }

    const CHAT_EXES: &[&str] = &[
        "wechat.exe",
        "weixin.exe",
        "qq.exe",
        "qqnt.exe",
        "tim.exe",
        "dingtalk.exe",
        "feishu.exe",
        "lark.exe",
        "telegram.exe",
        "discord.exe",
        "discorddevelopment.exe",
        "discordptb.exe",
        "discordcanary.exe",
        "slack.exe",
        "teams.exe",
        "ms-teams.exe",
        "outlook.exe",
        "wxwork.exe",
    ];
    if CHAT_EXES.contains(&base.as_str()) {
        return StageCategory::Chat;
    }

    const BROWSER_EXES: &[&str] = &[
        "chrome.exe",
        "msedge.exe",
        "firefox.exe",
        "brave.exe",
        "arc.exe",
        "opera.exe",
        "vivaldi.exe",
        "qqbrowser.exe",
    ];
    if BROWSER_EXES.contains(&base.as_str()) {
        return StageCategory::Browser;
    }

    StageCategory::App
}

pub fn extract_unread_badge(title: &str) -> u32 {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return 0;
    }
    // Leading (N) or [N] or （N）
    if let Some(first) = trimmed.chars().next() {
        if matches!(first, '(' | '[' | '（' | '【') {
            let digits: String = trimmed
                .chars()
                .skip(1)
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(v) = digits.parse::<u32>() {
                return v.min(99);
            }
        }
    }
    if let Some(idx) = trimmed.find("条新消息") {
        let prefix = &trimmed[..idx];
        let digits: String = prefix
            .trim_end()
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Ok(v) = digits.parse::<u32>() {
            return v.min(99);
        }
    }
    0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileMode {
    Focus,
    Strip,
    Grid,
}

/// Computes pixel-exact native window tiling rects inside `work_area` for 1..=9 windows.
pub fn compute_desktop_tile_rects(
    mode: TileMode,
    count: usize,
    work_area: ScreenRect,
    gap: i32,
) -> Vec<ScreenRect> {
    let n = count.min(9);
    if n == 0 || work_area.width() < 200 || work_area.height() < 160 {
        return Vec::new();
    }
    let g = gap.clamp(0, 24);
    let inner_x = work_area.left + g;
    let inner_y = work_area.top + g;
    let inner_w = work_area.width() - g * 2;
    let inner_h = work_area.height() - g * 2;

    if n == 1 {
        return vec![ScreenRect {
            left: inner_x,
            top: inner_y,
            right: inner_x + inner_w,
            bottom: inner_y + inner_h,
        }];
    }

    match mode {
        TileMode::Focus => {
            let primary_w = ((inner_w - g) as f32 * 0.66).round() as i32;
            let side_w = inner_w - g - primary_w;
            let side_x = inner_x + primary_w + g;
            let mut rects = vec![ScreenRect {
                left: inner_x,
                top: inner_y,
                right: inner_x + primary_w,
                bottom: inner_y + inner_h,
            }];
            let side_count = (n - 1) as i32;
            let each_h = (inner_h - g * (side_count - 1)) / side_count;
            for i in 0..side_count {
                let y = inner_y + i * (each_h + g);
                let h = if i == side_count - 1 {
                    inner_y + inner_h - y
                } else {
                    each_h
                };
                rects.push(ScreenRect {
                    left: side_x,
                    top: y,
                    right: side_x + side_w,
                    bottom: y + h,
                });
            }
            rects
        }
        TileMode::Strip => {
            let cols = n.min(4);
            let rows = n.div_ceil(cols);
            let cell_h = (inner_h - g * (rows as i32 - 1)) / rows as i32;
            let mut rects = Vec::with_capacity(n);
            for i in 0..n {
                let r = i / cols;
                let c = i % cols;
                let row_cols = if r == rows - 1 { n - r * cols } else { cols };
                let eff_w = (inner_w - g * (row_cols as i32 - 1)) / row_cols as i32;
                let x = inner_x + c as i32 * (eff_w + g);
                let w = if c == row_cols - 1 {
                    inner_x + inner_w - x
                } else {
                    eff_w
                };
                let y = inner_y + r as i32 * (cell_h + g);
                let h = if r == rows - 1 {
                    inner_y + inner_h - y
                } else {
                    cell_h
                };
                rects.push(ScreenRect {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                });
            }
            rects
        }
        TileMode::Grid => {
            let cols = if n <= 2 {
                n
            } else if n <= 4 {
                2
            } else {
                3
            };
            let rows = n.div_ceil(cols);
            let cell_h = (inner_h - g * (rows as i32 - 1)) / rows as i32;
            let mut rects = Vec::with_capacity(n);
            for i in 0..n {
                let r = i / cols;
                let c = i % cols;
                let row_cols = if r == rows - 1 { n - r * cols } else { cols };
                let eff_w = (inner_w - g * (row_cols as i32 - 1)) / row_cols as i32;
                let x = inner_x + c as i32 * (eff_w + g);
                let w = if c == row_cols - 1 {
                    inner_x + inner_w - x
                } else {
                    eff_w
                };
                let y = inner_y + r as i32 * (cell_h + g);
                let h = if r == rows - 1 {
                    inner_y + inner_h - y
                } else {
                    cell_h
                };
                rects.push(ScreenRect {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                });
            }
            rects
        }
    }
}

pub struct WindowActivityTracker {
    seen: HashMap<isize, (String, i64)>,
}

impl Default for WindowActivityTracker {
    fn default() -> Self {
        Self {
            seen: HashMap::new(),
        }
    }
}

impl WindowActivityTracker {
    pub fn mark_and_is_recent(&mut self, hwnd: isize, title: &str, now_ms: i64) -> bool {
        match self.seen.get_mut(&hwnd) {
            Some((prev_title, changed_at)) => {
                if prev_title != title {
                    *prev_title = title.to_string();
                    *changed_at = now_ms;
                    true
                } else {
                    *changed_at > 0 && (now_ms - *changed_at) <= 25_000
                }
            }
            None => {
                self.seen.insert(hwnd, (title.to_string(), 0));
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_and_tiles_windows() {
        assert_eq!(
            classify_stage_window("C:\\Apps\\Cursor.exe", "main.rs"),
            StageCategory::Ai
        );
        assert_eq!(
            classify_stage_window("C:\\Apps\\WeChat.exe", "(5) 微信"),
            StageCategory::Chat
        );
        for exe in [
            "C:\\Apps\\Discord.exe",
            "C:\\Apps\\DiscordDevelopment.exe",
            "C:\\Apps\\DiscordPTB.exe",
            "C:\\Apps\\DiscordCanary.exe",
        ] {
            assert_eq!(classify_stage_window(exe, "Discord"), StageCategory::Chat, "{exe}");
        }
        assert_eq!(extract_unread_badge("(5) 微信"), 5);
        assert_eq!(extract_unread_badge("QQ · 12条新消息"), 12);

        let rects = compute_desktop_tile_rects(
            TileMode::Focus,
            3,
            ScreenRect {
                left: 0,
                top: 32,
                right: 1920,
                bottom: 1000,
            },
            8,
        );
        assert_eq!(rects.len(), 3);
        assert!(rects[0].width() > rects[1].width());
    }
}
