use crate::actions::AppAction;
use macdesk_core::config::{HotkeyBinding, KeysConfig, parse_hotkey_combo};
use macdesk_win32::keyhook::window_snap_event;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HotkeySlot {
    Launchpad,
    Switcher,
    StageWall,
    ColorPicker,
    ToggleTaskbar,
}

impl HotkeySlot {
    pub(super) const ROWS: [(Self, &'static str); 5] = [
        (Self::Launchpad, "呼出悬浮启动台 (Launchpad)"),
        (Self::Switcher, "打开居中应用切换器 (App Switcher)"),
        (Self::StageWall, "打开台前控制台 (Stage Wall)"),
        (Self::ColorPicker, "启动 9x9 放大镜屏幕取色器"),
        (Self::ToggleTaskbar, "临时切换 Windows 原生任务栏"),
    ];

    pub(super) fn binding(self, keys: &KeysConfig) -> (&'static str, &HotkeyBinding) {
        match self {
            Self::Launchpad => ("启动台", &keys.launchpad),
            Self::Switcher => ("应用切换器", &keys.switcher),
            Self::StageWall => ("台前控制台", &keys.stage_wall),
            Self::ColorPicker => ("屏幕取色器", &keys.color_picker),
            Self::ToggleTaskbar => ("切换任务栏", &keys.toggle_taskbar),
        }
    }

    pub(super) fn binding_mut(self, keys: &mut KeysConfig) -> &mut HotkeyBinding {
        match self {
            Self::Launchpad => &mut keys.launchpad,
            Self::Switcher => &mut keys.switcher,
            Self::StageWall => &mut keys.stage_wall,
            Self::ColorPicker => &mut keys.color_picker,
            Self::ToggleTaskbar => &mut keys.toggle_taskbar,
        }
    }

    // The master switch only pauses dispatch. Keep the individual bindings usable on resume.
    fn conflict(self, keys: &KeysConfig, combo: &str) -> Option<&'static str> {
        let candidate = parse_hotkey_combo(combo)?;
        if keys.window_snap_enabled && window_snap_event(candidate).is_some() {
            return Some("窗口管理");
        }
        Self::ROWS.into_iter().find_map(|(other, _)| {
            let (name, binding) = other.binding(keys);
            (other != self
                && binding.enabled
                && parse_hotkey_combo(&binding.combo) == Some(candidate))
            .then_some(name)
        })
    }

    pub(super) fn current_conflict(self, keys: &KeysConfig) -> Option<String> {
        let (name, binding) = self.binding(keys);
        if !binding.enabled {
            return None;
        }
        let other = self.conflict(keys, &binding.combo)?;
        Some(format!("「{name}」与「{other}」冲突"))
    }
}

#[derive(Clone)]
pub(super) enum HotkeyEdit {
    Record(HotkeySlot, String),
    Toggle(HotkeySlot),
    ToggleSnap,
    ToggleAll,
}

impl HotkeyEdit {
    pub(super) fn apply(
        self,
        keys: &mut KeysConfig,
        actions: &mut Vec<AppAction>,
    ) -> Result<(), String> {
        match self {
            Self::Record(slot, combo) => {
                if let Some(owner) = slot.conflict(keys, &combo) {
                    return Err(format!(
                        "{combo} 已被「{owner}」使用，原设置已保留。请换个组合键或按 Esc 取消"
                    ));
                }
                *slot.binding_mut(keys) = HotkeyBinding {
                    enabled: true,
                    combo,
                };
            }
            Self::Toggle(slot) => {
                let (name, binding) = slot.binding(keys);
                if !binding.enabled
                    && let Some(owner) = slot.conflict(keys, &binding.combo)
                {
                    return Err(format!(
                        "「{name}」与「{owner}」冲突，未启用。请点击键位重新录制，或关闭占用项"
                    ));
                }
                slot.binding_mut(keys).enabled = !binding.enabled;
            }
            Self::ToggleSnap => {
                if !keys.window_snap_enabled {
                    for (slot, _) in HotkeySlot::ROWS {
                        let (name, binding) = slot.binding(keys);
                        if binding.enabled
                            && parse_hotkey_combo(&binding.combo)
                                .and_then(window_snap_event)
                                .is_some()
                        {
                            return Err(format!(
                                "窗口管理与「{name}」冲突，未启用。请先修改或关闭该快捷键"
                            ));
                        }
                    }
                }
                keys.window_snap_enabled = !keys.window_snap_enabled;
            }
            Self::ToggleAll => {
                if !keys.global_enabled
                    && let Some(conflict) = HotkeySlot::ROWS
                        .into_iter()
                        .find_map(|(slot, _)| slot.current_conflict(keys))
                {
                    return Err(format!(
                        "{conflict}，全局快捷键未启用。请重新录制或关闭其中一项"
                    ));
                }
                keys.global_enabled = !keys.global_enabled;
            }
        }
        actions.push(AppAction::SaveConfig);
        Ok(())
    }
}

#[cfg(test)]
mod hotkey_tests {
    use super::{AppAction, HotkeyEdit, HotkeySlot, KeysConfig};
    use HotkeySlot::*;

    #[test]
    fn every_slot_detects_equivalent_combos_but_ignores_itself_and_disabled_items() {
        let mut keys = KeysConfig::default();
        for (slot, _) in HotkeySlot::ROWS {
            assert_eq!(slot.current_conflict(&keys), None);
            let (name, binding) = slot.binding(&keys);
            let combo = binding.combo.clone();
            let other = if slot == Launchpad {
                Switcher
            } else {
                Launchpad
            };
            assert_eq!(other.conflict(&keys, &combo), Some(name));
            slot.binding_mut(&mut keys).enabled = false;
            assert_eq!(other.conflict(&keys, &combo), None);
            slot.binding_mut(&mut keys).enabled = true;
        }
        keys.switcher.combo = "unknown key".into();
        assert_eq!(Launchpad.conflict(&keys, "unknown key"), None);
    }

    #[test]
    fn recording_conflict_does_not_overwrite_or_save_and_can_be_retried() {
        let mut keys = KeysConfig::default();
        keys.launchpad.enabled = false;
        keys.color_picker.combo = "  SHift + option + c  ".into();
        let before = keys.clone();
        let mut actions = Vec::new();
        let notice = HotkeyEdit::Record(Launchpad, "Alt+Shift+C".into())
            .apply(&mut keys, &mut actions)
            .unwrap_err();
        assert!(notice.contains("Alt+Shift+C") && notice.contains("屏幕取色器"));
        assert_eq!(keys, before);
        assert!(actions.is_empty());

        HotkeyEdit::Record(Launchpad, "Ctrl+Shift+C".into())
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert!(keys.launchpad.enabled);
        assert_eq!(keys.launchpad.combo, "Ctrl+Shift+C");
        assert!(matches!(actions.as_slice(), [AppAction::SaveConfig]));
    }

    #[test]
    fn reenable_rejects_conflict_until_owner_is_disabled() {
        let mut keys = KeysConfig::default();
        keys.toggle_taskbar.enabled = false;
        keys.toggle_taskbar.combo = "option + grave".into();
        assert_eq!(ToggleTaskbar.current_conflict(&keys), None);
        assert_eq!(Switcher.current_conflict(&keys), None);
        let before = keys.clone();
        let mut actions = Vec::new();
        let notice = HotkeyEdit::Toggle(ToggleTaskbar)
            .apply(&mut keys, &mut actions)
            .unwrap_err();
        assert!(notice.contains("切换任务栏") && notice.contains("应用切换器"));
        assert_eq!(keys, before);
        assert!(actions.is_empty());

        HotkeyEdit::Toggle(Switcher)
            .apply(&mut keys, &mut actions)
            .unwrap();
        HotkeyEdit::Toggle(ToggleTaskbar)
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert!(!keys.switcher.enabled && keys.toggle_taskbar.enabled);
        assert_eq!(keys.toggle_taskbar.combo, before.toggle_taskbar.combo);
        assert!(matches!(
            actions.as_slice(),
            [AppAction::SaveConfig, AppAction::SaveConfig]
        ));
    }

    #[test]
    fn existing_duplicates_are_visible_and_repairable_while_paused() {
        let mut keys = KeysConfig::default();
        keys.stage_wall.combo = "option + f1".into();
        let mut actions = Vec::new();
        HotkeyEdit::ToggleAll
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert!(!keys.global_enabled);
        assert!(
            StageWall
                .current_conflict(&keys)
                .unwrap()
                .contains("启动台")
        );
        assert!(
            Launchpad
                .current_conflict(&keys)
                .unwrap()
                .contains("台前控制台")
        );
        assert!(
            HotkeyEdit::ToggleAll
                .apply(&mut keys, &mut actions)
                .is_err()
        );
        assert!(!keys.global_enabled);
        assert!(matches!(actions.as_slice(), [AppAction::SaveConfig]));

        HotkeyEdit::Record(StageWall, "F9".into())
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert_eq!(StageWall.current_conflict(&keys), None);
        assert_eq!(Launchpad.current_conflict(&keys), None);
        HotkeyEdit::ToggleAll
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert!(keys.global_enabled);
    }

    #[test]
    fn window_management_conflicts_in_both_directions() {
        let mut keys = KeysConfig {
            window_snap_enabled: true,
            ..KeysConfig::default()
        };
        let mut actions = Vec::new();
        let before = keys.clone();
        for key in ["Left", "Right", "Up", "Down", "C", "Enter", "T"] {
            let combo = format!("Ctrl+Alt+{key}");
            let error = HotkeyEdit::Record(Switcher, combo)
                .apply(&mut keys, &mut actions)
                .unwrap_err();
            assert!(error.contains("窗口管理"));
        }
        assert_eq!(before, keys);
        assert!(actions.is_empty());
        for combo in ["Ctrl+Alt+Shift+T", "Ctrl+T", "Ctrl+Alt+X"] {
            assert_eq!(Switcher.conflict(&keys, combo), None);
        }
        HotkeyEdit::ToggleSnap
            .apply(&mut keys, &mut actions)
            .unwrap();
        HotkeyEdit::Record(Switcher, "option + control + return".into())
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert!(
            HotkeyEdit::ToggleSnap
                .apply(&mut keys, &mut actions)
                .is_err()
        );
        assert!(!keys.window_snap_enabled);
        assert_eq!(actions.len(), 2);
        HotkeyEdit::Toggle(Switcher)
            .apply(&mut keys, &mut actions)
            .unwrap();
        HotkeyEdit::ToggleSnap
            .apply(&mut keys, &mut actions)
            .unwrap();
        assert!(
            HotkeyEdit::Toggle(Switcher)
                .apply(&mut keys, &mut actions)
                .is_err()
        );
        assert!(!keys.switcher.enabled);
    }
}
