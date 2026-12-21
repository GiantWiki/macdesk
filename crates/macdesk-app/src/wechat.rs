//! Use existing snapshots only. Keep counters and icon identities, never message text.
use macdesk_win32::trayhook::HookRecord;
use macdesk_win32::windows::{is_wechat_process, tray_chat_group_for_exe_path};
use std::collections::HashMap;
use std::time::{Duration, Instant};

fn unread(text: &str) -> Option<u32> {
    let text = text.trim();
    let branded = |s: &str| matches!(s.trim(), "微信" | "Weixin" | "WeChat");
    if branded(text) { return Some(0); }
    let body = ["微信", "Weixin", "WeChat"].iter()
        .find_map(|brand| text.strip_prefix(brand))
        .map(|rest| rest.trim_start_matches([' ', '·', ':', '：', '-']));
    let raw = body.unwrap_or(text);
    for (open, close) in [('(', ')'), ('（', '）'), ('[', ']'), ('【', '】')] {
        if let Some(rest) = raw.strip_prefix(open) {
            let (digits, suffix) = rest.split_once(close)?;
            if (body.is_some() && suffix.trim().is_empty()) || (body.is_none() && branded(suffix)) {
                return number(digits);
            }
        }
    }
    for end in ["条新消息", "条未读消息", "条未读通知", " new messages", " unread messages"] {
        if let Some(digits) = raw.strip_suffix(end) { return number(digits); }
    }
    None
}

fn number(text: &str) -> Option<u32> {
    let digits = text.trim().trim_end_matches('+');
    if digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    digits.parse().ok()
}

#[derive(Default)]
pub struct Badges {
    counts: HashMap<(u32, isize), u32>,
}

impl Badges {
    pub fn update<'a>(&mut self, items: impl Iterator<Item = (u32, isize, &'a str, &'a str)>) -> Option<u32> {
        let mut next = HashMap::new();
        let mut signal = None;
        for (pid, hwnd, path, text) in items {
            if pid == 0 || hwnd == 0 || tray_chat_group_for_exe_path(path) != Some("wechat") { continue; }
            let key = (pid, hwnd);
            let last = self.counts.get(&key).copied();
            let Some(count) = unread(text).or(last) else { continue };
            if last.is_some_and(|n| count > n) { signal = Some(pid); }
            next.insert(key, count);
        }
        self.counts = next;
        signal
    }
}

#[derive(Default)]
struct Blink {
    current: u32,
    previous: u32,
    flips: u8,
    changed: Option<Instant>,
}

impl Blink {
    fn observe(&mut self, icon: u32, now: Instant) -> bool {
        if icon == self.current { return false; }
        let quick = self.changed.is_some_and(|at| {
            (Duration::from_millis(90)..=Duration::from_millis(1800)).contains(&now.duration_since(at))
        });
        self.flips = if self.current == 0 || icon == 0 { 0 }
            else if quick && self.previous == icon { self.flips.saturating_add(1) }
            else { 1 };
        self.previous = self.current;
        self.current = icon;
        self.changed = Some(now);
        // Require A → B → A → B. A one-off theme or status change is silent.
        self.flips == 3
    }
}

#[derive(Default)]
pub struct TrayBlink {
    signature: u64,
    icons: HashMap<(u32, u32, u32), Blink>,
}

impl TrayBlink {
    pub fn changed(&mut self) -> Option<u32> {
        let sig = macdesk_win32::trayhook::signature();
        if sig == 0 || sig == self.signature { return None; }
        self.signature = sig;
        let rows = macdesk_win32::trayhook::snapshot();
        self.observe(&rows, Instant::now())
    }

    fn observe(&mut self, rows: &[HookRecord], now: Instant) -> Option<u32> {
        let key = |r: &HookRecord| (r.pid, r.hwnd, r.uid);
        self.icons.retain(|id, _| rows.iter().any(|r| key(r) == *id));
        let mut signal = None;
        for r in rows {
            if self.icons.entry(key(r)).or_default().observe(r.h_icon, now)
                && is_wechat_process(r.pid) && !macdesk_win32::windows::is_process_foreground(r.pid)
            {
                signal = Some(r.pid);
            }
        }
        signal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_badge_only() {
        for t in ["(3) 微信", "WeChat [3]", "微信（3）", "微信 · 3条新消息", "3 条未读消息", "Weixin: 3 new messages"] {
            assert_eq!(unread(t), Some(3), "{t}");
        }
        for t in ["微信支付 2026", "(3) 文件", "微信文件传输助手", "(5) Bob", "张三发来3条新消息", "微信 2", "WeChatHelper (4)"] {
            assert_eq!(unread(t), None, "{t}");
        }
        assert_eq!(unread("微信 (99+)"), Some(99));
    }

    #[test]
    fn baseline_changes_resets_and_reuse() {
        let mut badges = Badges::default();
        let mut sample = |pid, name: &'static str, title: &'static str| {
            badges.update(std::iter::once((pid, 55, name, title)))
        };
        assert_eq!(sample(1,"Weixin.exe","(5) 微信"), None);
        assert_eq!(sample(1,"Weixin.exe","(5) 微信"), None);
        assert_eq!(sample(1,"Weixin.exe","(6) 微信"), Some(1));
        assert_eq!(sample(1,"Weixin.exe","(1) 微信"), None);
        assert_eq!(sample(1,"Weixin.exe","微信"), None);
        assert_eq!(sample(1,"Weixin.exe","微信 (1)"), Some(1));
        assert_eq!(sample(2,"Weixin.exe","微信 (4)"), None);
        assert_eq!(sample(2,"WeChatHelper.exe","微信 (5)"), None);
        assert_eq!(sample(2,"WeChat.exe","微信 (6)"), None);
    }

    #[test]
    fn only_repeated_alternation_triggers_once() {
        let start = Instant::now();
        let check = |seq: &[u32], gap| {
            let mut blink = Blink::default();
            seq.iter().enumerate().map(|(i, &id)| blink.observe(id, start + Duration::from_millis(gap * i as u64)))
                .filter(|hit| *hit).count()
        };
        assert_eq!(check(&[1,2,1,2,1,2], 400), 1);
        assert_eq!(check(&[1,2,1,2], 2800), 0);
        assert_eq!(check(&[1,2,3,4,5], 500), 0);
        assert_eq!(check(&[1,0,1,0], 400), 0);
        assert_eq!(check(&[1,2,1], 400), 0);
    }
}
