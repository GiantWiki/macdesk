use crate::config::IslandConfig;
use crate::state::IslandRuntimeState;

#[derive(Debug, Clone, PartialEq)]
pub struct CompactSlot {
    pub slot: String,
    pub width: f32,
    pub tab: String,
    pub badge_text: String,
    pub is_alert: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IslandTab {
    pub id: String,
    pub label: String,
}

pub fn format_net_speed_short(bps: u64) -> String {
    if bps < 1024 {
        format!("{bps}B")
    } else if bps < 1_048_576 {
        let kb = bps as f64 / 1024.0;
        if bps < 10240 {
            format!("{kb:.1}K")
        } else {
            format!("{kb:.0}K")
        }
    } else {
        format!("{:.1}M", bps as f64 / 1_048_576.0)
    }
}

/// Space shared by the top menu bar and the centered Dynamic Island, in DIPs.
pub const ISLAND_MAX_WIDTH: f32 = 444.0;
pub const ISLAND_EDGE_GAP: f32 = 12.0;

pub fn centered_island_lane(screen_width: f32) -> f32 {
    // Leave room for the left menu and right controls on higher scaling factors.
    if screen_width < 560.0 {
        return 0.0;
    }
    (screen_width - 460.0).clamp(144.0, ISLAND_MAX_WIDTH + ISLAND_EDGE_GAP * 2.0)
}

/// Compact pill width estimate for one external-subtitle line. The island view
/// uses the same formula when deciding whether the text fits without expanding.
pub fn subtitle_compact_width(text: &str) -> f32 {
    let chars = text.chars().count() as f32;
    (chars * 14.5 + 52.0).clamp(176.0, 320.0)
}

pub fn is_island_visible(cfg: &IslandConfig) -> bool {
    if !cfg.enabled {
        return false;
    }
    if cfg.collapse_when_all_off {
        let m = &cfg.modules;
        if !m.media.enabled
            && !m.timer.enabled
            && !m.notif.enabled
            && !m.shelf.enabled
            && !m.note.enabled
            && !m.ai_quota.enabled
            && !m.quick.enabled
        {
            return false;
        }
    }
    true
}

pub fn get_visible_tabs(cfg: &IslandConfig) -> Vec<IslandTab> {
    let mut tabs = Vec::new();
    let mut seen_focus = false;

    for id in &cfg.order {
        match id.as_str() {
            "media" if cfg.modules.media.enabled => tabs.push(IslandTab {
                id: "media".into(),
                label: "媒体".into(),
            }),
            "timer" | "note" => {
                if !seen_focus && (cfg.modules.timer.enabled || cfg.modules.note.enabled) {
                    seen_focus = true;
                    let label = match (cfg.modules.timer.enabled, cfg.modules.note.enabled) {
                        (true, true) => "专注",
                        (true, false) => "计时",
                        (false, true) => "速记",
                        _ => unreachable!(),
                    };
                    tabs.push(IslandTab {
                        id: "focus".into(),
                        label: label.into(),
                    });
                }
            }
            "notif" if cfg.modules.notif.enabled => tabs.push(IslandTab {
                id: "notif".into(),
                label: "通知".into(),
            }),
            "shelf" if cfg.modules.shelf.enabled => tabs.push(IslandTab {
                id: "shelf".into(),
                label: "暂存架".into(),
            }),
            "aiQuota" if cfg.modules.ai_quota.enabled => tabs.push(IslandTab {
                id: "ai".into(),
                label: "AI 额度".into(),
            }),
            "quick" if cfg.modules.quick.enabled => tabs.push(IslandTab {
                id: "quick".into(),
                label: "快捷".into(),
            }),
            _ => {}
        }
    }

    if tabs.is_empty() {
        tabs.push(IslandTab {
            id: "quick".into(),
            label: "快捷".into(),
        });
    }
    tabs
}

pub fn resolve_compact_slot(cfg: &IslandConfig, st: &IslandRuntimeState) -> CompactSlot {
    // External subtitle pushes (local HTTP API) own the compact pill unless a
    // privacy indicator is active; they do not depend on any media session.
    let privacy_visible = cfg.modules.notif.enabled && (st.cam_in_use || st.mic_in_use);
    if st.subtitle_active && !st.subtitle_text.trim().is_empty() && !privacy_visible {
        return CompactSlot {
            slot: "subtitle".into(),
            width: subtitle_compact_width(&st.subtitle_text),
            tab: "media".into(),
            badge_text: st.subtitle_text.clone(),
            is_alert: false,
        };
    }
    for id in &cfg.order {
        let mod_cfg = match id.as_str() {
            "media" => &cfg.modules.media,
            "timer" => &cfg.modules.timer,
            "notif" => &cfg.modules.notif,
            "shelf" => &cfg.modules.shelf,
            "note" => &cfg.modules.note,
            "aiQuota" => &cfg.modules.ai_quota,
            "quick" => &cfg.modules.quick,
            _ => continue,
        };
        if !mod_cfg.enabled || mod_cfg.display != "compact" {
            continue;
        }

        match id.as_str() {
            "media" if st.media.active && !st.media.title.is_empty() => {
                return CompactSlot {
                    slot: "media".into(),
                    width: 244.0,
                    tab: "media".into(),
                    badge_text: st.media.title.clone(),
                    is_alert: false,
                };
            }
            "timer" if st.timer_running => {
                let mins = st.timer_remaining_sec / 60;
                let secs = st.timer_remaining_sec % 60;
                return CompactSlot {
                    slot: "timer".into(),
                    width: 174.0,
                    tab: "focus".into(),
                    badge_text: format!("{mins:02}:{secs:02}"),
                    is_alert: false,
                };
            }
            "aiQuota" => {
                let text = if !st.ai_compact_text.is_empty() {
                    st.ai_compact_text.clone()
                } else {
                    "AI 监控".into()
                };
                return CompactSlot {
                    slot: "aiQuota".into(),
                    width: if st.ai_has_data { 196.0 } else { 162.0 },
                    tab: "ai".into(),
                    badge_text: text,
                    is_alert: st.ai_is_low,
                };
            }
            "notif" => {
                if st.cam_in_use || st.mic_in_use {
                    return CompactSlot {
                        slot: "privacy".into(),
                        width: 174.0,
                        tab: "notif".into(),
                        badge_text: if st.cam_in_use {
                            "摄像头使用中".into()
                        } else {
                            "麦克风使用中".into()
                        },
                        is_alert: true,
                    };
                }
                if cfg.notif_badge && !st.dnd && st.notif_unread > 0 {
                    return CompactSlot {
                        slot: "notif".into(),
                        width: 168.0,
                        tab: "notif".into(),
                        badge_text: format!("{} 条通知", st.notif_unread),
                        is_alert: false,
                    };
                }
            }
            "shelf" if !st.shelf_files.is_empty() => {
                return CompactSlot {
                    slot: "shelf".into(),
                    width: 174.0,
                    tab: "shelf".into(),
                    badge_text: format!("{} 个文件", st.shelf_files.len()),
                    is_alert: false,
                };
            }
            "note" => {
                let first = st.note.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    let short: String = first.chars().take(16).collect();
                    return CompactSlot {
                        slot: "note".into(),
                        width: 190.0,
                        tab: "focus".into(),
                        badge_text: short,
                        is_alert: false,
                    };
                }
            }
            "quick" => {
                if st.keep_awake {
                    return CompactSlot {
                        slot: "keepAwake".into(),
                        width: 162.0,
                        tab: "quick".into(),
                        badge_text: "常亮中".into(),
                        is_alert: false,
                    };
                }
                if st.net_rx_bps >= 262_144 {
                    return CompactSlot {
                        slot: "net".into(),
                        width: 166.0,
                        tab: "quick".into(),
                        badge_text: format!("↓{}", format_net_speed_short(st.net_rx_bps)),
                        is_alert: false,
                    };
                }
            }
            _ => {}
        }
    }

    CompactSlot {
        slot: "idle".into(),
        width: 136.0,
        tab: String::new(),
        badge_text: String::new(),
        is_alert: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_media_before_timer_by_order() {
        let cfg = IslandConfig::default();
        let mut st = IslandRuntimeState::default();
        st.media.active = true;
        st.media.title = "Night Drive".into();
        st.timer_running = true;
        st.timer_remaining_sec = 900;
        let slot = resolve_compact_slot(&cfg, &st);
        assert_eq!(slot.slot, "media");
        assert_eq!(slot.width, 244.0);
    }

    #[test]
    fn privacy_indicator_takes_notif_slot() {
        let cfg = IslandConfig::default();
        let mut st = IslandRuntimeState::default();
        st.mic_in_use = true;
        let slot = resolve_compact_slot(&cfg, &st);
        assert_eq!(slot.slot, "privacy");
        assert!(slot.is_alert);
    }

    #[test]
    fn external_subtitle_takes_compact_slot_but_yields_to_privacy() {
        let cfg = IslandConfig::default();
        let mut st = IslandRuntimeState::default();
        st.subtitle_active = true;
        st.subtitle_text = "这是一句外部字幕".into();
        let slot = resolve_compact_slot(&cfg, &st);
        assert_eq!(slot.slot, "subtitle");
        assert_eq!(slot.badge_text, "这是一句外部字幕");
        assert!(slot.width >= 176.0 && slot.width <= 320.0);

        st.mic_in_use = true;
        let slot = resolve_compact_slot(&cfg, &st);
        assert_eq!(slot.slot, "privacy");

        st.mic_in_use = false;
        st.subtitle_active = false;
        let slot = resolve_compact_slot(&cfg, &st);
        assert_eq!(slot.slot, "idle");
    }
}
