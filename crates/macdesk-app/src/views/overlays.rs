use super::launchpad::{self, COLS, ROWS, Selection};
use super::todo::{self, VISIBLE_ROWS, serialize_todo_lines};
use super::widgets::countdown_date;
use crate::actions::AppAction;
use macdesk_core::config::{AiRelayConfig, MacDeskConfig, WidgetItemConfig};
use macdesk_core::state::{AppCatalogItem, AppSnapshot};
use macdesk_gfx::canvas::{GlassCanvas, RectF};
use macdesk_gfx::device::{GpuDevice, TextAlign, TextWeight};
use macdesk_gfx::surface::{ComposedWindow, MouseButton, WindowEvent, WindowSpec};
use macdesk_gfx::theme::{Color, Theme};
use macdesk_gfx::widgets_ui::draw_pill_button;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum ActiveOverlay {
    None,
    Launchpad,
    Switcher { selected_idx: usize },
    ColorPicker,
    Osd { label: String, pct: u8, muted: bool, expires_at: Instant },
    Notice { title: String, subtitle: String, expires_at: Instant },
    Update { version: String, notes: String },
    WidgetEditor { widget_id: String, kind: String },
    RelayEditor { relay_id: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CatInputMode {
    None,
    Creating,
    Renaming { id: String },
}

#[derive(Clone)]
struct LaunchpadAppMenu {
    x: f32,
    y: f32,
    rect: RectF,
    app_path: String,
    app_name: String,
}

#[derive(Clone)]
enum OverlayHitKind {
    ActionAndClose(AppAction),
    ActionKeepOpen(AppAction),
    ClearSearch,
    PrevPage,
    NextPage,
    JumpPage(usize),
    SelectCategory(Option<String>),
    StartCreateCategory,
    ConfirmCategoryInput,
    CancelCategoryInput,
    DeleteCategory { id: String, name: String },
    MenuPinToDock { path: String, name: String },
    MenuToggleAppCategory {
        cat_id: String,
        cat_name: String,
        app_path: String,
        app_name: String,
        currently_in: bool,
    },
    MenuStartCreateCategory,
    EditorFocusField(bool), // false = title/city, true = body/subtitle
    EditorSetCityAndSave(String),
    EditorSetDatePreset(String),
    EditorClearBody,
    EditorSave,
    EditorFontFamily(&'static str),
    EditorFontSize(f32),
    EditorFontBold,
    TodoToggleImportantInput,
    TodoApply,
    TodoEdit(usize),
    TodoToggleDone(usize),
    TodoToggleImportant(usize),
    TodoMove(usize, isize),
    TodoDelete(usize),
    TodoClearDone,
    RelayFocusField(u8),
    RelayApplyPreset(&'static str, &'static str),
    RelayToggleMask,
    RelaySave,
    Close,
}

struct Hit {
    rect: RectF,
    kind: OverlayHitKind,
}

/// Hosts floating efficiency overlays lazily (0 VRAM when hidden!):
/// - Floating Liquid-Glass Launchpad sitting cleanly ABOVE the Dock (live search, `+` app picker, `< 1/N >` pagination!)
/// - App Switcher (Alt+` centered glass deck)
/// - 9x9 Magnifier Screen Color Picker (click to copy #RRGGBB)
/// - Standalone Volume/Brightness OSD
pub struct OverlayHost {
    pub win: ComposedWindow,
    pub active: ActiveOverlay,
    pub opened_at: Option<Instant>,
    needs_front: bool,
    screen_w: i32,
    screen_h: i32,
    search_query: String,
    active_category_id: Option<String>,
    cat_input_mode: CatInputMode,
    cat_input_buf: String,
    app_ctx_menu: Option<LaunchpadAppMenu>,
    ed_title: String,
    ed_body: String,
    ed_focus_body: bool,
    ed_font_family: String,
    ed_font_size: f32,
    ed_font_bold: bool,
    todo: todo::Editor,
    relay_name: String,
    relay_url: String,
    relay_key: String,
    relay_focus: u8, // 0 = name, 1 = base_url, 2 = api_key
    relay_show_key: bool,
    ime_preedit: String,
    select_all: bool,
    /// Byte caret inside the focused field (`None` = end of text). Lets ←/→/Home/End, Backspace,
    /// Delete and a mouse click edit in the middle instead of only appending (issue #26, bug 2).
    caret: Option<usize>,
    /// A click waiting to be converted into a caret once the focused field's rect is known.
    pending_caret_click: Option<(f32, f32)>,
    selection: Selection,
    status_toast: Option<(String, Instant)>,
    hits: Vec<Hit>,
    right_hits: Vec<(RectF, String, String)>, // (rect, path, app_name)
    cat_right_hits: Vec<(RectF, String, String)>, // (rect, cat_id, cat_name)
    hover_pos: Option<(f32, f32)>,
    last_hover_idx: Option<usize>,
    requested_icons: std::collections::HashSet<String>,
    picker_last_pos: Option<(i32, i32)>,
    picker_last_sample: Option<Instant>,
    picker_grid: [(u8, u8, u8); 81],
    pub dirty: bool,
}

impl OverlayHost {
    pub fn new(screen_w: i32, screen_h: i32) -> anyhow::Result<Self> {
        let win = ComposedWindow::new(
            "MacDesk Overlay",
            WindowSpec {
                x: 0,
                y: 0,
                width: 720,
                height: 468,
                topmost: true,
                no_activate: false,
                accept_drops: false,
                desktop_layer: false,
            },
        )?;
        Ok(Self {
            win,
            active: ActiveOverlay::None,
            opened_at: None,
            needs_front: false,
            screen_w,
            screen_h,
            search_query: String::new(),
            active_category_id: None,
            cat_input_mode: CatInputMode::None,
            cat_input_buf: String::new(),
            app_ctx_menu: None,
            ed_title: String::new(),
            ed_body: String::new(),
            ed_focus_body: false,
            ed_font_family: "Microsoft YaHei UI".into(),
            ed_font_size: 14.0,
            ed_font_bold: false,
            todo: todo::Editor::default(),
            relay_name: String::new(),
            relay_url: String::new(),
            relay_key: String::new(),
            relay_focus: 1,
            relay_show_key: false,
            ime_preedit: String::new(),
            select_all: false,
            caret: None,
            pending_caret_click: None,
            selection: Selection::default(),
            status_toast: None,
            hits: Vec::new(),
            right_hits: Vec::new(),
            cat_right_hits: Vec::new(),
            hover_pos: None,
            last_hover_idx: None,
            requested_icons: std::collections::HashSet::new(),
            picker_last_pos: None,
            picker_last_sample: None,
            picker_grid: [(0, 0, 0); 81],
            dirty: false,
        })
    }

    pub fn invalidate_requested_icons(&mut self, keys: &[String]) {
        for k in keys {
            self.requested_icons.remove(k);
        }
    }

    pub fn next_deadline_ms(&self) -> Option<u32> {
        match &self.active {
            ActiveOverlay::Osd { expires_at, .. } | ActiveOverlay::Notice { expires_at, .. } => {
                let rem = expires_at.saturating_duration_since(Instant::now());
                Some(rem.as_millis().clamp(16, 2000) as u32)
            }
            ActiveOverlay::ColorPicker => Some(16),
            _ => None,
        }
    }

    pub fn open_relay_editor(&mut self, existing: Option<&AiRelayConfig>) {
        if let Some(r) = existing {
            self.relay_name = r.name.clone();
            self.relay_url = r.base_url.clone();
            self.relay_key = r.api_key.clone();
            self.relay_focus = 2;
            self.relay_show_key = false;
            self.open(ActiveOverlay::RelayEditor {
                relay_id: Some(r.id.clone()),
            });
        } else {
            self.relay_name = "我的中转站".into();
            self.relay_url = "https://".into();
            self.relay_key.clear();
            self.relay_focus = 1;
            self.relay_show_key = false;
            self.open(ActiveOverlay::RelayEditor { relay_id: None });
        }
    }

    fn save_relay_editor(&mut self, actions: &mut Vec<AppAction>) {
        if let ActiveOverlay::RelayEditor { relay_id } = &self.active {
            let base_url = self.relay_url.trim().to_string();
            let api_key = self.relay_key.trim().to_string();
            if base_url.len() <= 8 || api_key.is_empty() {
                self.status_toast = Some((
                    "请填写完整的中转站地址和 API Key".into(),
                    Instant::now() + Duration::from_millis(2200),
                ));
                self.dirty = true;
                return;
            }
            actions.push(AppAction::SaveRelayConfig {
                id: relay_id.clone(),
                name: self.relay_name.trim().to_string(),
                base_url,
                api_key,
            });
            self.close();
        }
    }

    pub fn open_widget_editor(&mut self, item: &WidgetItemConfig) {
        self.ed_font_family = item.font_family.clone();
        self.ed_font_size = item.font_size.clamp(11.0, 22.0);
        self.ed_font_bold = item.font_bold;
        self.ed_title = item.title.clone();
        self.ed_body = item.subtitle.clone();
        if item.kind == "todo" {
            self.todo = todo::Editor::new(&item.subtitle, item.checked_mask);
        }
        // Focus quick-add / body directly for notes & todo lists so users can type immediately;
        // focus city/title for weather & countdown!
        self.ed_focus_body = matches!(item.kind.as_str(), "note" | "todo");
        self.open(ActiveOverlay::WidgetEditor {
            widget_id: item.id.clone(),
            kind: item.kind.clone(),
        });
    }

    fn save_widget_editor(&mut self, actions: &mut Vec<AppAction>) {
        if let ActiveOverlay::WidgetEditor { widget_id, kind } = self.active.clone() {
            if (kind == "todo" && !self.todo.commit())
                || (kind == "countdown" && countdown_date(&self.ed_body).is_none())
            {
                if !self.ed_focus_body {
                    self.reset_ime_input_state();
                    self.ed_focus_body = true;
                }
                self.dirty = true;
                return;
            }
            if matches!(kind.as_str(), "note" | "todo") {
                actions.push(AppAction::WidgetSetTypography { id: widget_id.clone(),
                    family: self.ed_font_family.clone(), size: self.ed_font_size, bold: self.ed_font_bold });
            }
            if kind == "todo" {
                let title = if self.ed_title.trim().is_empty() {
                    "今日待办".into()
                } else {
                    self.ed_title.trim().to_string()
                };
                let (subtitle, checked_mask) = serialize_todo_lines(&self.todo.items);
                actions.push(AppAction::WidgetUpdateTodo {
                    id: widget_id,
                    title,
                    subtitle,
                    checked_mask,
                });
                self.close();
                return;
            }
            let mut title = self.ed_title.trim().to_string();
            let subtitle = if kind == "countdown" {
                self.ed_body.trim().to_owned()
            } else {
                self.ed_body.trim_end().to_owned()
            };
            if kind == "weather" && title.is_empty() {
                title = "自动定位".into();
            }
            actions.push(AppAction::WidgetUpdateContent {
                id: widget_id,
                title,
                subtitle,
            });
            self.close();
        }
    }

    fn paste_text(&mut self, clip: &str) {
        if clip.trim().is_empty() {
            return;
        }
        match &self.active {
            ActiveOverlay::Launchpad => self.push_text_into_active_input(clip.trim()),
            ActiveOverlay::WidgetEditor { kind, .. } if self.ed_focus_body && kind == "note" => {
                self.push_text_into_active_input(&clip.replace("\r\n", "\n").replace('\r', "\n"));
            }
            ActiveOverlay::RelayEditor { .. } => {
                let clean: String = clip.chars().filter(|c| !c.is_control()).collect();
                let trimmed = clean.trim();
                if self.relay_focus == 1
                    && self.relay_url == "https://"
                    && (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                {
                    self.select_all = true;
                }
                self.push_text_into_active_input(trimmed);
            }
            ActiveOverlay::WidgetEditor { .. } => self.push_text_into_active_input(clip),
            _ => {}
        }
    }

    fn reset_ime_input_state(&mut self) {
        self.win.finish_ime_composition();
        self.ime_preedit.clear();
        self.select_all = false;
        // Every field switch starts a fresh caret at the end of the new text.
        self.caret = None;
    }

    fn clear_active_input_field(&mut self) {
        if matches!(self.active, ActiveOverlay::Launchpad) {
            if self.cat_input_mode != CatInputMode::None {
                self.cat_input_buf.clear();
            } else {
                self.search_query.clear();
                self.selection.reset();
            }
        } else if let ActiveOverlay::WidgetEditor { kind, .. } = &self.active {
            if self.ed_focus_body && kind == "todo" {
                self.todo.input.clear();
            } else if self.ed_focus_body && kind != "weather" {
                self.ed_body.clear();
            } else {
                self.ed_title.clear();
            }
        } else if matches!(self.active, ActiveOverlay::RelayEditor { .. }) {
            match self.relay_focus {
                0 => self.relay_name.clear(),
                1 => self.relay_url.clear(),
                _ => self.relay_key.clear(),
            }
        }
        self.caret = Some(0);
    }

    fn active_input_text(&self) -> Option<String> {
        if matches!(self.active, ActiveOverlay::Launchpad) {
            if self.cat_input_mode != CatInputMode::None {
                Some(self.cat_input_buf.clone())
            } else {
                Some(self.search_query.clone())
            }
        } else if let ActiveOverlay::WidgetEditor { kind, .. } = &self.active {
            if self.ed_focus_body && kind == "todo" {
                Some(self.todo.input.clone())
            } else if self.ed_focus_body && kind != "weather" {
                Some(self.ed_body.clone())
            } else {
                Some(self.ed_title.clone())
            }
        } else if matches!(self.active, ActiveOverlay::RelayEditor { .. }) {
            Some(match self.relay_focus {
                0 => self.relay_name.clone(),
                1 => self.relay_url.clone(),
                _ => self.relay_key.clone(),
            })
        } else {
            None
        }
    }

    /// The field that currently owns keyboard input: (buffer, char limit, allows newlines).
    fn active_field_mut(&mut self) -> Option<(&mut String, usize, bool)> {
        match &self.active {
            ActiveOverlay::Launchpad if self.cat_input_mode != CatInputMode::None => {
                Some((&mut self.cat_input_buf, 12usize, false))
            }
            ActiveOverlay::Launchpad => Some((&mut self.search_query, 32, false)),
            ActiveOverlay::WidgetEditor { kind, .. } => match kind.as_str() {
                "todo" if self.ed_focus_body => Some((&mut self.todo.input, 64, false)),
                "countdown" if self.ed_focus_body => Some((&mut self.ed_body, 16, false)),
                "note" if self.ed_focus_body => Some((&mut self.ed_body, 320, true)),
                _ => Some((&mut self.ed_title, 36, false)),
            },
            ActiveOverlay::RelayEditor { .. } => Some(match self.relay_focus {
                0 => (&mut self.relay_name, 32, false),
                1 => (&mut self.relay_url, 160, false),
                _ => (&mut self.relay_key, 256, false),
            }),
            _ => None,
        }
    }

    /// Byte caret of the focused field (`None` means "at the end").
    fn active_caret(&self) -> usize {
        match self.active_input_text() {
            Some(text) => self
                .caret
                .map(|c| crate::text_caret::clamp_caret(&text, c))
                .unwrap_or(text.len()),
            None => 0,
        }
    }

    /// Moves the caret for ←/→/Home/End/↑/↓ inside the focused field.
    fn move_caret(&mut self, vk: u16) {
        let Some(text) = self.active_input_text() else {
            return;
        };
        let caret = self.active_caret();
        let next = match vk {
            0x25 => crate::text_caret::prev_boundary(&text, caret),
            0x27 => crate::text_caret::next_boundary(&text, caret),
            0x24 => 0,
            0x23 => text.len(),
            0x26 => crate::text_caret::line_up(&text, caret),
            0x28 => crate::text_caret::line_down(&text, caret),
            _ => caret,
        };
        if next != caret || self.caret.is_none() {
            self.caret = Some(next);
            self.select_all = false;
            self.dirty = true;
        }
    }

    fn push_text_into_active_input(&mut self, text: &str) {
        let select_all = self.select_all;
        let caret = if select_all { 0 } else { self.active_caret() };
        let Some((field, limit, multiline)) = self.active_field_mut() else {
            return;
        };
        // An empty commit or unusable clipboard must leave the selection intact.
        let total = if select_all { 0 } else { field.chars().count() };
        let accepted: String = text
            .chars()
            .filter(|c| !c.is_control() || (multiline && *c == '\n'))
            .take(limit.saturating_sub(total))
            .collect();
        if accepted.is_empty() {
            return;
        }
        if select_all {
            field.clear();
        }
        let new_caret = crate::text_caret::insert_at(field, caret, &accepted);
        self.caret = Some(new_caret);
        if select_all {
            self.select_all = false;
        }
        if matches!(self.active, ActiveOverlay::Launchpad) && self.cat_input_mode == CatInputMode::None {
            self.app_ctx_menu = None;
            self.selection.reset();
        }
        self.dirty = true;
    }

    pub fn open(&mut self, next: ActiveOverlay) {
        self.reset_ime_input_state();
        self.search_query.clear();
        self.cat_input_mode = CatInputMode::None;
        self.cat_input_buf.clear();
        self.app_ctx_menu = None;
        self.selection.reset();
        self.status_toast = None;
        self.hover_pos = None;
        self.last_hover_idx = None;
        self.opened_at = Some(Instant::now());
        self.needs_front = !matches!(next, ActiveOverlay::Osd { .. } | ActiveOverlay::Notice { .. });
        self.active = next;
        self.dirty = true;
    }

    pub fn close(&mut self) {
        self.ime_preedit.clear();
        self.select_all = false;
        self.active = ActiveOverlay::None;
        self.opened_at = None;
        self.needs_front = false;
        self.cat_input_mode = CatInputMode::None;
        self.cat_input_buf.clear();
        self.app_ctx_menu = None;
        self.status_toast = None;
        self.hover_pos = None;
        self.last_hover_idx = None;
        self.win.hide_and_release();
        self.dirty = false;
    }

    pub fn update_screen_metrics(&mut self, screen_w: i32, screen_h: i32) {
        self.win.refresh_dpi_scale();
        self.screen_w = screen_w;
        self.screen_h = screen_h;
        if self.active != ActiveOverlay::None {
            self.dirty = true;
        }
    }

    pub fn contains_screen_point(&self, gx_phys: i32, gy_phys: i32) -> bool {
        if self.active == ActiveOverlay::None {
            return false;
        }
        let scale = self.win.dpi_scale.max(0.5);
        let pw = (self.win.width as f32 * scale).round() as i32;
        let ph = (self.win.height as f32 * scale).round() as i32;
        gx_phys >= self.win.x
            && gx_phys <= self.win.x + pw
            && gy_phys >= self.win.y
            && gy_phys <= self.win.y + ph
    }

    pub fn tick(&mut self) -> bool {
        if let Some((_, exp)) = &self.status_toast {
            if Instant::now() >= *exp {
                self.status_toast = None;
                self.dirty = true;
            }
        }
        match &self.active {
            ActiveOverlay::Osd { expires_at, .. } | ActiveOverlay::Notice { expires_at, .. } => {
                if Instant::now() >= *expires_at {
                    self.close();
                }
                false
            }
            ActiveOverlay::ColorPicker => {
                let pos = macdesk_win32::windows::get_cursor_pos();
                let due = self
                    .picker_last_sample
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(16));
                if self.picker_last_pos != Some(pos) && due {
                    self.picker_last_pos = Some(pos);
                    self.picker_last_sample = Some(Instant::now());
                    self.picker_grid = macdesk_win32::windows::sample_screen_grid_9x9(pos.0, pos.1);
                    self.dirty = true;
                }
                // Never spin 180Hz DwmFlush when cursor is stationary; next_deadline_ms paces to <=60Hz!
                false
            }
            _ => false,
        }
    }

    fn filter_catalog<'a>(&self, cfg: &MacDeskConfig, snap: &'a AppSnapshot) -> Vec<&'a AppCatalogItem> {
        launchpad::search(
            &snap.catalog,
            &cfg.launchpad,
            self.active_category_id.as_deref(),
            &self.search_query,
        )
    }

    fn navigate_launchpad(&mut self, vk: u16, cfg: &MacDeskConfig, snap: &AppSnapshot) {
        if self.cat_input_mode != CatInputMode::None || !self.ime_preedit.is_empty() {
            return;
        }
        let len = self.filter_catalog(cfg, snap).len();
        self.selection.navigate(vk, len);
        self.app_ctx_menu = None;
        self.dirty = true;
    }

    fn commit_category_input(&mut self, actions: &mut Vec<AppAction>) {
        let name = self.cat_input_buf.trim().to_string();
        let mode = std::mem::replace(&mut self.cat_input_mode, CatInputMode::None);
        self.cat_input_buf.clear();
        if name.is_empty() {
            self.dirty = true;
            return;
        }
        match mode {
            CatInputMode::Creating => {
                actions.push(AppAction::LaunchpadCreateCategory(name.clone()));
                self.status_toast = Some((
                    format!("已创建分类「{name}」，右键应用可归类"),
                    Instant::now() + Duration::from_millis(2400),
                ));
            }
            CatInputMode::Renaming { id } => {
                actions.push(AppAction::LaunchpadRenameCategory {
                    id,
                    name: name.clone(),
                });
                self.status_toast = Some((
                    format!("已重命名为「{name}」"),
                    Instant::now() + Duration::from_millis(1800),
                ));
            }
            CatInputMode::None => {}
        }
        self.dirty = true;
    }

    pub fn handle_events(&mut self, cfg: &MacDeskConfig, snap: &AppSnapshot, actions: &mut Vec<AppAction>) {
        self.process_events(self.win.drain_events(), cfg, snap, actions);
    }

    fn process_events(
        &mut self,
        events: Vec<WindowEvent>,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        actions: &mut Vec<AppAction>,
    ) {
        for ev in events {
            match ev {
                WindowEvent::Deactivated => {
                    if self.app_ctx_menu.take().is_some() {
                        self.dirty = true;
                    }
                    if matches!(self.active, ActiveOverlay::ColorPicker) {
                        self.close();
                    }
                }
                WindowEvent::KeyDown { vk: 0x1B } => {
                    if matches!(self.active, ActiveOverlay::Launchpad) {
                        if self.cat_input_mode != CatInputMode::None {
                            self.cat_input_mode = CatInputMode::None;
                            self.cat_input_buf.clear();
                            self.dirty = true;
                        } else if self.app_ctx_menu.is_some() {
                            self.app_ctx_menu = None;
                            self.dirty = true;
                        } else if !self.search_query.is_empty() {
                            self.search_query.clear();
                            self.selection.reset();
                            self.dirty = true;
                        } else {
                            self.close();
                        }
                    } else if matches!(&self.active, ActiveOverlay::WidgetEditor { kind, .. } if kind == "todo")
                        && self.todo.editing.is_some()
                    {
                        self.reset_ime_input_state();
                        self.todo.cancel();
                        self.dirty = true;
                    } else {
                        self.close();
                    }
                }
                WindowEvent::KeyDown { vk: 0x08 } => {
                    if self.select_all {
                        self.clear_active_input_field();
                        self.select_all = false;
                        self.caret = Some(0);
                        self.dirty = true;
                    } else {
                        let caret = self.active_caret();
                        let new_caret = self
                            .active_field_mut()
                            .map(|(field, _, _)| crate::text_caret::backspace(field, caret));
                        if let Some(new_caret) = new_caret {
                            self.caret = Some(new_caret);
                            if matches!(self.active, ActiveOverlay::Launchpad)
                                && self.cat_input_mode == CatInputMode::None
                            {
                                self.selection.reset();
                            }
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x2E } => {
                    // Delete key clears the selection, or removes the char after the caret.
                    if self.select_all {
                        self.clear_active_input_field();
                        self.select_all = false;
                        self.caret = Some(0);
                        self.dirty = true;
                    } else {
                        let caret = self.active_caret();
                        let new_caret = self
                            .active_field_mut()
                            .map(|(field, _, _)| crate::text_caret::delete_forward(field, caret));
                        if let Some(new_caret) = new_caret {
                            self.caret = Some(new_caret);
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x41 } => {
                    // Ctrl+A selects all text in the active input box
                    let (ctrl, _, _) = macdesk_win32::keyhook::current_modifier_state();
                    if ctrl && self.active_input_text().is_some_and(|t| !t.is_empty()) {
                        self.select_all = true;
                        self.dirty = true;
                    }
                }
                WindowEvent::KeyDown { vk: 0x43 } => {
                    // Ctrl+C copies the active input field text
                    let (ctrl, _, _) = macdesk_win32::keyhook::current_modifier_state();
                    if ctrl {
                        if let Some(txt) = self.active_input_text() {
                            if !txt.is_empty() {
                                actions.push(AppAction::CopyText(txt));
                            }
                        }
                    }
                }
                WindowEvent::KeyDown { vk: 0x09 } => {
                    self.reset_ime_input_state();
                    if let ActiveOverlay::WidgetEditor { kind, .. } = &self.active {
                        if kind != "weather" {
                            self.ed_focus_body = !self.ed_focus_body;
                            self.dirty = true;
                        }
                    } else if matches!(self.active, ActiveOverlay::RelayEditor { .. }) {
                        self.relay_focus = (self.relay_focus + 1) % 3;
                        self.dirty = true;
                    }
                }
                WindowEvent::KeyDown { vk: 0x56 } => {
                    if matches!(
                        self.active,
                        ActiveOverlay::Launchpad | ActiveOverlay::WidgetEditor { .. } | ActiveOverlay::RelayEditor { .. }
                    ) && macdesk_win32::keyhook::current_modifier_state().0
                        && let Some(clip) = macdesk_win32::windows::get_clipboard_text()
                    {
                        self.paste_text(&clip);
                    }
                }
                WindowEvent::KeyDown { vk: 0x0D } => {
                    if !self.ime_preedit.is_empty() {
                        continue;
                    }
                    if matches!(self.active, ActiveOverlay::Launchpad) {
                        if self.app_ctx_menu.is_some() {
                            continue;
                        }
                        if self.cat_input_mode != CatInputMode::None {
                            self.commit_category_input(actions);
                        } else {
                            let filtered = self.filter_catalog(cfg, snap);
                            if let Some(selected) = self.selection.selected(&filtered) {
                                actions.push(AppAction::LaunchPath(selected.path.clone()));
                                self.close();
                            }
                        }
                    } else if let ActiveOverlay::WidgetEditor { kind, .. } = self.active.clone() {
                        let (ctrl, _, _) = macdesk_win32::keyhook::current_modifier_state();
                        if ctrl || kind == "weather" {
                            self.save_widget_editor(actions);
                        } else if kind == "todo" {
                            if !self.ed_focus_body {
                                self.select_all = false;
                                self.ed_focus_body = true;
                                self.dirty = true;
                            } else if self.todo.editing.is_none() && self.todo.input.trim().is_empty() {
                                self.save_widget_editor(actions);
                            } else {
                                self.todo.commit();
                                self.select_all = false;
                                self.dirty = true;
                            }
                        } else if !self.ed_focus_body {
                            self.select_all = false;
                            self.ed_focus_body = true;
                            self.dirty = true;
                        } else if kind == "countdown" {
                            self.save_widget_editor(actions);
                        } else {
                            if self.ed_body.lines().count() < 10
                                && self.ed_body.chars().count() < 320
                            {
                                self.ed_body.push('\n');
                                self.dirty = true;
                            }
                        }
                    } else if matches!(self.active, ActiveOverlay::RelayEditor { .. }) {
                        let (ctrl, _, _) = macdesk_win32::keyhook::current_modifier_state();
                        if ctrl || self.relay_focus >= 2 {
                            self.save_relay_editor(actions);
                        } else {
                            self.select_all = false;
                            self.relay_focus += 1;
                            self.dirty = true;
                        }
                    } else if let ActiveOverlay::Switcher { selected_idx } = self.active {
                        if let Some(w) = snap.windows.get(selected_idx) {
                            actions.push(AppAction::FocusWindow(w.hwnd));
                        }
                        self.close();
                    }
                }
                WindowEvent::KeyDown { vk: vk @ 0x21..=0x28 } => {
                    let launchpad = matches!(self.active, ActiveOverlay::Launchpad);
                    let editing = matches!(
                        self.active,
                        ActiveOverlay::WidgetEditor { .. } | ActiveOverlay::RelayEditor { .. }
                    );
                    if launchpad {
                        // ←/→/Home/End edit the search text; ↑/↓ still walk the app grid.
                        if matches!(vk, 0x25 | 0x27 | 0x24 | 0x23) {
                            self.move_caret(vk);
                        } else {
                            self.navigate_launchpad(vk, cfg, snap);
                        }
                    } else if editing {
                        self.move_caret(vk);
                    } else if let ActiveOverlay::Switcher { selected_idx } = &mut self.active
                        && !snap.windows.is_empty()
                        && matches!(vk, 0x25 | 0x27)
                    {
                        let len = snap.windows.len();
                        let step = if vk == 0x25 { len - 1 } else { 1 };
                        *selected_idx = (*selected_idx + step) % len;
                        self.dirty = true;
                    }
                }
                WindowEvent::Wheel { delta, .. } => {
                    if matches!(self.active, ActiveOverlay::Launchpad) && delta != 0 {
                        self.navigate_launchpad(if delta < 0 { 0x22 } else { 0x21 }, cfg, snap);
                    } else if matches!(&self.active, ActiveOverlay::WidgetEditor { kind, .. } if kind == "todo") {
                        let max_scroll = self.todo.items.len().saturating_sub(VISIBLE_ROWS);
                        if delta < 0 && self.todo.scroll < max_scroll {
                            self.todo.scroll += 1;
                            self.dirty = true;
                        } else if delta > 0 && self.todo.scroll > 0 {
                            self.todo.scroll -= 1;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::Char { ch } => {
                    if !ch.is_control() {
                        let mut buf = [0u8; 4];
                        let s = ch.encode_utf8(&mut buf);
                        self.push_text_into_active_input(s);
                    }
                }
                WindowEvent::ImePreedit(pre) => {
                    // Keep selected text until the IME commits. Cancelling composition restores it.
                    if self.ime_preedit != pre {
                        self.ime_preedit = pre;
                        self.dirty = true;
                    }
                }
                WindowEvent::ImeCommit(committed) => {
                    if !self.ime_preedit.is_empty() {
                        self.ime_preedit.clear();
                        self.dirty = true;
                    }
                    self.push_text_into_active_input(&committed);
                }
                WindowEvent::PointerMove { x, y } => {
                    self.hover_pos = Some((x, y));
                    if matches!(self.active, ActiveOverlay::ColorPicker) {
                        self.dirty = true;
                    } else {
                        let next = self.hits.iter().rposition(|h| h.rect.contains(x, y));
                        if next != self.last_hover_idx {
                            self.last_hover_idx = next;
                            self.dirty = true;
                        }
                    }
                }
                WindowEvent::PointerLeave => {
                    self.hover_pos = None;
                    if self.last_hover_idx.take().is_some() {
                        self.dirty = true;
                    }
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                    ..
                } => {
                    if matches!(self.active, ActiveOverlay::ColorPicker) {
                        let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                        let (r, g, b) = macdesk_win32::windows::get_pixel_rgb(gx, gy);
                        let hex = format!("#{r:02X}{g:02X}{b:02X}");
                        actions.push(AppAction::CopyText(hex));
                        self.close();
                        continue;
                    }
                    // If the in-Launchpad app context menu is open, clicks outside its rect dismiss ONLY the menu,
                    // and clicks inside its rect NEVER pass through padding/dividers to app icons underneath!
                    let menu_open = self.app_ctx_menu.is_some();
                    if let Some(menu) = &self.app_ctx_menu {
                        if !menu.rect.contains(x, y) {
                            self.app_ctx_menu = None;
                            self.dirty = true;
                            continue;
                        }
                    }
                    let matched_hit = self
                        .hits
                        .iter()
                        .rev()
                        .find(|h| {
                            h.rect.contains(x, y)
                                && (!menu_open
                                    || matches!(
                                        h.kind,
                                        OverlayHitKind::MenuPinToDock { .. }
                                            | OverlayHitKind::MenuToggleAppCategory { .. }
                                            | OverlayHitKind::MenuStartCreateCategory
                                            | OverlayHitKind::ActionKeepOpen(AppAction::RemoveLaunchpadApp(_))
                                    ))
                        })
                        .map(|h| h.kind.clone());
                    if let Some(hit) = matched_hit {
                        match hit {
                            OverlayHitKind::ActionAndClose(act) => {
                                actions.push(act);
                                self.close();
                            }
                            OverlayHitKind::ActionKeepOpen(act) => {
                                if matches!(act, AppAction::RemoveLaunchpadApp(_)) {
                                    self.app_ctx_menu = None;
                                }
                                actions.push(act);
                                self.dirty = true;
                            }
                            OverlayHitKind::ClearSearch => {
                                self.search_query.clear();
                                self.selection.reset();
                                self.dirty = true;
                            }
                            OverlayHitKind::PrevPage => self.navigate_launchpad(0x21, cfg, snap),
                            OverlayHitKind::NextPage => self.navigate_launchpad(0x22, cfg, snap),
                            OverlayHitKind::JumpPage(p) => {
                                let len = self.filter_catalog(cfg, snap).len();
                                self.selection.select_page(p, len);
                                self.app_ctx_menu = None;
                                self.dirty = true;
                            }
                            OverlayHitKind::SelectCategory(cid) => {
                                self.active_category_id = cid;
                                self.selection.reset();
                                self.app_ctx_menu = None;
                                self.cat_input_mode = CatInputMode::None;
                                self.cat_input_buf.clear();
                                self.dirty = true;
                            }
                            OverlayHitKind::StartCreateCategory => {
                                self.app_ctx_menu = None;
                                if cfg.launchpad.categories.len() >= 8 {
                                    self.status_toast = Some((
                                        "最多可创建 8 个自定义分类".into(),
                                        Instant::now() + Duration::from_millis(2000),
                                    ));
                                } else {
                                    self.cat_input_mode = CatInputMode::Creating;
                                    self.cat_input_buf.clear();
                                }
                                self.dirty = true;
                            }
                            OverlayHitKind::ConfirmCategoryInput => {
                                self.commit_category_input(actions);
                            }
                            OverlayHitKind::CancelCategoryInput => {
                                self.cat_input_mode = CatInputMode::None;
                                self.cat_input_buf.clear();
                                self.dirty = true;
                            }
                            OverlayHitKind::DeleteCategory { id, name } => {
                                if self.active_category_id.as_deref() == Some(id.as_str()) {
                                    self.active_category_id = None;
                                    self.selection.reset();
                                }
                                self.app_ctx_menu = None;
                                actions.push(AppAction::LaunchpadDeleteCategory(id));
                                self.status_toast = Some((
                                    format!("已删除分类「{name}」"),
                                    Instant::now() + Duration::from_millis(1800),
                                ));
                                self.dirty = true;
                            }
                            OverlayHitKind::MenuPinToDock { path, name } => {
                                actions.push(AppAction::PinFileToDock(path));
                                self.app_ctx_menu = None;
                                self.status_toast = Some((
                                    format!("已固定「{name}」到程序坞"),
                                    Instant::now() + Duration::from_millis(1700),
                                ));
                                self.dirty = true;
                            }
                            OverlayHitKind::MenuToggleAppCategory {
                                cat_id,
                                cat_name,
                                app_path,
                                app_name,
                                currently_in,
                            } => {
                                actions.push(AppAction::LaunchpadToggleAppCategory {
                                    cat_id,
                                    app_path,
                                });
                                self.app_ctx_menu = None;
                                self.status_toast = Some((
                                    if currently_in {
                                        format!("已将「{app_name}」移出「{cat_name}」")
                                    } else {
                                        format!("已将「{app_name}」归入「{cat_name}」")
                                    },
                                    Instant::now() + Duration::from_millis(1800),
                                ));
                                self.dirty = true;
                            }
                            OverlayHitKind::MenuStartCreateCategory => {
                                self.app_ctx_menu = None;
                                self.cat_input_mode = CatInputMode::Creating;
                                self.cat_input_buf.clear();
                                self.dirty = true;
                            }
                            OverlayHitKind::EditorFocusField(body) => {
                                if self.ed_focus_body != body {
                                    self.reset_ime_input_state();
                                    self.ed_focus_body = body;
                                } else {
                                    self.select_all = false;
                                }
                                self.dirty = true;
                            }
                            OverlayHitKind::EditorSetCityAndSave(city) => {
                                self.ed_title = city;
                                self.save_widget_editor(actions);
                            }
                            OverlayHitKind::EditorSetDatePreset(date_str) => {
                                self.reset_ime_input_state();
                                self.ed_body = date_str;
                                self.ed_focus_body = true;
                                self.dirty = true;
                            }
                            OverlayHitKind::EditorClearBody => {
                                self.ed_body.clear();
                                self.ed_focus_body = true;
                                self.dirty = true;
                            }
                            OverlayHitKind::EditorSave => {
                                self.save_widget_editor(actions);
                            }
                            OverlayHitKind::EditorFontFamily(family) => { self.ed_font_family = family.into(); self.dirty = true; }
                            OverlayHitKind::EditorFontSize(delta) => { self.ed_font_size = (self.ed_font_size + delta).clamp(11.0, 22.0); self.dirty = true; }
                            OverlayHitKind::EditorFontBold => { self.ed_font_bold = !self.ed_font_bold; self.dirty = true; }
                            OverlayHitKind::TodoToggleImportantInput => {
                                self.todo.important = !self.todo.important;
                                self.ed_focus_body = true;
                                self.dirty = true;
                            }
                            OverlayHitKind::TodoApply => {
                                self.todo.commit();
                                self.select_all = false;
                                self.ed_focus_body = true;
                                self.dirty = true;
                            }
                            OverlayHitKind::TodoEdit(idx) => {
                                if self.todo.edit(idx) {
                                    self.reset_ime_input_state();
                                    self.ed_focus_body = true;
                                    self.select_all = true;
                                    self.dirty = true;
                                }
                            }
                            OverlayHitKind::TodoToggleDone(idx) => {
                                if idx < todo::CAPACITY && let Some(it) = self.todo.items.get_mut(idx) {
                                    it.done = !it.done;
                                    self.dirty = true;
                                }
                            }
                            OverlayHitKind::TodoToggleImportant(idx) => {
                                self.todo.toggle_important(idx);
                                self.dirty = true;
                            }
                            OverlayHitKind::TodoMove(idx, delta) => {
                                self.todo.move_by(idx, delta);
                                self.dirty = true;
                            }
                            OverlayHitKind::TodoDelete(idx) => {
                                self.todo.delete(idx);
                                self.dirty = true;
                            }
                            OverlayHitKind::TodoClearDone => {
                                self.todo.clear_done();
                                self.dirty = true;
                            }
                            OverlayHitKind::RelayFocusField(f) => {
                                let next = f.min(2);
                                if self.relay_focus != next {
                                    self.reset_ime_input_state();
                                    self.relay_focus = next;
                                } else {
                                    self.select_all = false;
                                }
                                self.dirty = true;
                            }
                            OverlayHitKind::RelayApplyPreset(name, url) => {
                                self.reset_ime_input_state();
                                self.relay_name = name.into();
                                self.relay_url = url.into();
                                self.relay_focus = 2;
                                self.dirty = true;
                            }
                            OverlayHitKind::RelayToggleMask => {
                                self.relay_show_key = !self.relay_show_key;
                                self.dirty = true;
                            }
                            OverlayHitKind::RelaySave => {
                                self.save_relay_editor(actions);
                            }
                            OverlayHitKind::Close => self.close(),
                        }
                    } else if matches!(self.active, ActiveOverlay::Switcher { .. }) {
                        self.close();
                    } else if matches!(
                        self.active,
                        ActiveOverlay::Launchpad
                            | ActiveOverlay::WidgetEditor { .. }
                            | ActiveOverlay::RelayEditor { .. }
                    ) {
                        // A plain click inside an editable overlay places the text caret.
                        self.pending_caret_click = Some((x, y));
                    }
                }
                WindowEvent::PointerDown {
                    button: MouseButton::Right,
                    ..
                } if matches!(self.active, ActiveOverlay::ColorPicker) => {
                    self.close();
                }
                WindowEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Right,
                    ..
                } => {
                    if matches!(self.active, ActiveOverlay::Launchpad) {
                        // Right-clicking a custom category tab enters inline rename mode!
                        if let Some((_, cat_id, cat_name)) =
                            self.cat_right_hits.iter().find(|(r, _, _)| r.contains(x, y)).cloned()
                        {
                            self.app_ctx_menu = None;
                            self.cat_input_mode = CatInputMode::Renaming { id: cat_id };
                            self.cat_input_buf = cat_name;
                            self.dirty = true;
                            continue;
                        }
                        // Right-clicking an app opens the inline category & pin context menu!
                        if let Some((_, path, name)) =
                            self.right_hits.iter().find(|(r, _, _)| r.contains(x, y)).cloned()
                        {
                            self.cat_input_mode = CatInputMode::None;
                            self.cat_input_buf.clear();
                            self.app_ctx_menu = Some(LaunchpadAppMenu {
                                x,
                                y,
                                rect: RectF::new(x, y, 186.0, 90.0),
                                app_path: path,
                                app_name: name,
                            });
                            self.dirty = true;
                            continue;
                        }
                        if self.app_ctx_menu.is_some() {
                            self.app_ctx_menu = None;
                            self.dirty = true;
                            continue;
                        }
                    } else if matches!(
                        self.active,
                        ActiveOverlay::WidgetEditor { .. } | ActiveOverlay::RelayEditor { .. }
                    ) {
                        continue;
                    }
                    self.close();
                }
                _ => {}
            }
        }
    }

    pub fn render(
        &mut self,
        gpu: &GpuDevice,
        cfg: &MacDeskConfig,
        snap: &AppSnapshot,
        theme: &Theme,
        actions: &mut Vec<AppAction>,
    ) {
        if self.active == ActiveOverlay::None {
            self.win.hide_and_release();
            self.dirty = false;
            return;
        }

        let scale = self.win.dpi_scale.max(0.5);
        let log_screen_w = (self.screen_w as f32 / scale).round();
        let log_screen_h = (self.screen_h as f32 / scale).round();

        let (x, y, w, h) = match &self.active {
            ActiveOverlay::None => return,
            ActiveOverlay::Launchpad => {
                // Sleek, compact macOS floating glass Launchpad cleanly centered above the Dock
                // (DPI-aware with room for the custom category tab strip + 6x4 app grid!)
                let max_w = (log_screen_w * 0.58).clamp(580.0, 764.0);
                let max_h = (log_screen_h - 156.0).clamp(432.0, 514.0);
                let lw = max_w.round() as i32;
                let lh = max_h.round() as i32;
                let pw = (lw as f32 * scale).round() as i32;
                let ph = (lh as f32 * scale).round() as i32;
                let px = (self.screen_w - pw) / 2;
                let bottom_gap = (88.0 * scale).round() as i32;
                let py = (self.screen_h - ph - bottom_gap).max((44.0 * scale).round() as i32);
                (px, py, lw, lh)
            }
            ActiveOverlay::Switcher { .. } => {
                let sw = (snap.windows.len().clamp(1, 8) as i32 * 102 + 40)
                    .min((log_screen_w as i32 - 80).max(240));
                let sh = 142;
                let pw = (sw as f32 * scale).round() as i32;
                let ph = (sh as f32 * scale).round() as i32;
                ((self.screen_w - pw) / 2, (self.screen_h - ph) / 2, sw, sh)
            }
            ActiveOverlay::ColorPicker => {
                // Keep the picker surface over the complete virtual desktop so a
                // click at any screen position reaches this window. The glass card
                // itself is positioned beside the cursor in the paint branch.
                (0, 0, log_screen_w as i32, log_screen_h as i32)
            }
            ActiveOverlay::Osd { .. } => {
                let ow = 212;
                let oh = 146;
                let pw = (ow as f32 * scale).round() as i32;
                let py = self.screen_h - (228.0 * scale).round() as i32;
                ((self.screen_w - pw) / 2, py.max(48), ow, oh)
            }
            ActiveOverlay::Notice { .. } => {
                let nw = 410;
                let nh = 74;
                let pw = (nw as f32 * scale).round() as i32;
                let py = self.screen_h - (168.0 * scale).round() as i32;
                ((self.screen_w - pw) / 2, py.max(54), nw, nh)
            }
            ActiveOverlay::Update { notes, .. } => {
                // Compact centred upgrade card: title + release notes + 稍后 / 立即升级.
                let lu = 470;
                let lines = notes.lines().filter(|l| !l.trim().is_empty()).count().clamp(2, 8);
                let lh = 168 + lines as i32 * 17;
                let pw = (lu as f32 * scale).round() as i32;
                let ph = (lh as f32 * scale).round() as i32;
                ((self.screen_w - pw) / 2, (self.screen_h - ph) / 2, lu, lh)
            }
            ActiveOverlay::WidgetEditor { kind, .. } => {
                let (ew, eh) = match kind.as_str() {
                    "weather" => (456, 316),
                    "countdown" => (456, 296),
                    "todo" => (492, 528),
                    _ => (456, 424),
                };
                let pw = (ew as f32 * scale).round() as i32;
                let ph = (eh as f32 * scale).round() as i32;
                ((self.screen_w - pw) / 2, (self.screen_h - ph) / 2, ew, eh)
            }
            ActiveOverlay::RelayEditor { .. } => {
                let ew = 476;
                let eh = 382;
                let pw = (ew as f32 * scale).round() as i32;
                let ph = (eh as f32 * scale).round() as i32;
                ((self.screen_w - pw) / 2, (self.screen_h - ph) / 2, ew, eh)
            }
        };

        self.win.set_bounds(x, y, w, h);
        self.win.set_click_through(matches!(
            self.active,
            ActiveOverlay::Osd { .. } | ActiveOverlay::Notice { .. }
        ));
        if self.needs_front {
            self.needs_front = false;
            self.win.bring_to_front();
        } else {
            self.win.show();
        }

        // Validate active category still exists
        if let Some(cid) = &self.active_category_id {
            if !cfg.launchpad.categories.iter().any(|c| &c.id == cid) {
                self.active_category_id = None;
                self.selection.reset();
            }
        }

        // Precompute filtered & paginated Launchpad apps + request missing icons lazily
        let mut lp_page_items = Vec::new();
        let mut total_pages = 1;
        if matches!(self.active, ActiveOverlay::Launchpad) {
            let filtered = self.filter_catalog(cfg, snap);
            total_pages = launchpad::page_count(filtered.len());
            let visible = self.selection.visible(filtered.len());
            let mut missing = Vec::new();
            for &app in &filtered[visible] {
                if !app.icon_key.is_empty()
                    && gpu.get_cached_bitmap(&app.icon_key).is_none()
                    && self.requested_icons.insert(app.icon_key.clone())
                {
                    missing.push(app.icon_key.clone());
                }
                lp_page_items.push(app);
            }
            // Add the next page to the same request, never start a second decoder
            // for the icons already requested by this visible page.
            if !missing.is_empty() && self.search_query.is_empty()
                && self.active_category_id.is_none() && self.selection.page() == 0
            {
                for key in launchpad::warm_catalog_keys(&snap.catalog, &cfg.launchpad) {
                    if gpu.get_cached_bitmap(&key).is_none() && self.requested_icons.insert(key.clone()) {
                        missing.push(key);
                    }
                }
            }
            if !missing.is_empty() {
                actions.push(AppAction::RequestCatalogIcons(missing));
            }
        }

        let active_clone = self.active.clone();
        let search_display = self.search_query.clone();
        let active_cat_id = self.active_category_id.clone();
        let cat_input_mode = self.cat_input_mode.clone();
        let cat_input_buf = self.cat_input_buf.clone();
        let mut app_ctx_menu = self.app_ctx_menu.clone();
        let categories = cfg.launchpad.categories.clone();
        let hover_pos = self.hover_pos;
        let cur_page = self.selection.page();
        let selected_cell = self.selection.cell();
        let ed_title = self.ed_title.clone();
        let ed_body = self.ed_body.clone();
        let ed_focus_body = self.ed_focus_body;
        let ed_font_family = self.ed_font_family.clone();
        let ed_font_size = self.ed_font_size;
        let ed_font_bold = self.ed_font_bold;
        let todo_items = &self.todo.items;
        let todo_input = self.todo.input.as_str();
        let todo_input_important = self.todo.important;
        let todo_scroll = self.todo.scroll;
        let editing = self.todo.editing;
        let todo_error = self.todo.error();
        let relay_name = self.relay_name.clone();
        let relay_url = self.relay_url.clone();
        let relay_key = self.relay_key.clone();
        let relay_focus = self.relay_focus;
        let relay_show_key = self.relay_show_key;
        let ime_preedit = self.ime_preedit.clone();
        let select_all = self.select_all;
        let toast = self.status_toast.as_ref().map(|(s, _)| s.clone());
        let mut ime_caret: Option<(f32, f32, f32)> = None;
        let mut hits = Vec::new();
        let mut right_hits = Vec::new();
        let mut cat_right_hits = Vec::new();
        // Caret state for the focused field: a click is turned into a caret index inside the
        // render pass (that is the only place with the text layout engine).
        let pending_click = self.pending_caret_click.take();
        let caret_cell: std::cell::Cell<Option<usize>> = std::cell::Cell::new(self.caret);
        let caret_resolved = std::cell::Cell::new(false);
        let resolve_caret = |c: &GlassCanvas<'_>,
                             text: &str,
                             rect: RectF,
                             size: f32,
                             weight: TextWeight,
                             wrap: bool,
                             v_center: bool| {
            let Some((px, py)) = pending_click else {
                return None;
            };
            if !rect.contains(px, py) {
                return None;
            }
            let bounds = c.text_boundaries(text, rect, size, weight, wrap, v_center);
            let caret = crate::text_caret::caret_from_x(text, &bounds, px);
            caret_cell.set(Some(caret));
            caret_resolved.set(true);
            Some(caret)
        };

        let _ = self.win.render(gpu, |c: &mut GlassCanvas<'_>| match &active_clone {
            ActiveOverlay::None => {}
            ActiveOverlay::Launchpad => {
                let panel = RectF::new(8.0, 8.0, w as f32 - 16.0, h as f32 - 16.0);
                // Refined theme-adaptive Liquid-Glass floating Launchpad card
                c.draw_liquid_glass(panel, 24.0, theme, true);

                let fg = theme.text;
                let muted = theme.text_muted;
                let chip_bg = if theme.dark {
                    Color::rgba(1.0, 1.0, 1.0, 0.10)
                } else {
                    Color::rgba(0.08, 0.12, 0.22, 0.06)
                };
                let chip_rim = if theme.dark {
                    Color::rgba(1.0, 1.0, 1.0, 0.20)
                } else {
                    Color::rgba(0.08, 0.12, 0.22, 0.12)
                };

                // Sleek Centered Search Pill + compact '+' add button
                let sb_w = 290.0f32.min(panel.w - 136.0);
                let sb_h = 32.0f32;
                let sb_x = panel.cx() - sb_w * 0.5 - 16.0;
                let sb_y = panel.y + 16.0;
                let sb = RectF::new(sb_x, sb_y, sb_w, sb_h);
                c.fill_rounded_rect(sb, 16.0, chip_bg);
                c.stroke_rounded_rect(
                    sb,
                    16.0,
                    if !search_display.is_empty() {
                        theme.accent.with_alpha(0.65)
                    } else {
                        chip_rim
                    },
                    1.0,
                );

                // Vector magnifying glass icon inside search pill
                let gx = sb.x + 17.0;
                let gy = sb.cy() - 1.0;
                c.stroke_circle(gx, gy, 4.6, muted, 1.4);
                c.draw_line(gx + 3.4, gy + 3.4, gx + 6.4, gy + 6.4, muted, 1.5);

                let lp_search_focused = cat_input_mode == CatInputMode::None;
                let sb_txt_r = RectF::new(
                    sb.x + 31.0,
                    sb.y,
                    sb.w - if search_display.is_empty() { 44.0 } else { 60.0 },
                    sb.h,
                );
                let lp_weight = if search_display.is_empty() {
                    TextWeight::Normal
                } else {
                    TextWeight::Medium
                };
                if lp_search_focused {
                    resolve_caret(c, &search_display, sb_txt_r, 12.2, lp_weight, false, true);
                }
                let lp_caret_u16 = caret_cell.get().map(|b| {
                    let b = crate::text_caret::clamp_caret(&search_display, b);
                    search_display[..b].encode_utf16().count()
                });
                if let Some(pos) = c.draw_editable_text_at(
                    &search_display,
                    if lp_search_focused { &ime_preedit } else { "" },
                    "搜索应用（方向键选择，Enter 打开）",
                    sb_txt_r,
                    12.2,
                    lp_weight,
                    fg,
                    muted,
                    theme.accent,
                    lp_search_focused,
                    false,
                    true,
                    lp_search_focused && select_all,
                    lp_caret_u16,
                ) {
                    ime_caret = Some(pos);
                }
                if !search_display.is_empty() {
                    let clr_r = RectF::new(sb.right() - 25.0, sb.cy() - 9.0, 18.0, 18.0);
                    let hov_clr = hover_pos.is_some_and(|(hx, hy)| clr_r.contains(hx, hy));
                    c.fill_circle(
                        clr_r.cx(),
                        clr_r.cy(),
                        8.0,
                        if hov_clr {
                            theme.accent.with_alpha(0.32)
                        } else {
                            chip_bg
                        },
                    );
                    c.draw_text("×", clr_r, 11.5, TextWeight::Bold, fg, TextAlign::Center);
                    hits.push(Hit {
                        rect: clr_r.inset(-3.0, -3.0),
                        kind: OverlayHitKind::ClearSearch,
                    });
                }

                // Add a local app to Launchpad.
                let plus_r = RectF::new(sb.right() + 10.0, sb.y + 1.0, 30.0, 30.0);
                let hov_plus = hover_pos.is_some_and(|(hx, hy)| plus_r.contains(hx, hy));
                c.fill_circle(
                    plus_r.cx(),
                    plus_r.cy(),
                    15.0,
                    if hov_plus {
                        theme.accent.with_alpha(0.24)
                    } else {
                        chip_bg
                    },
                );
                c.stroke_circle(plus_r.cx(), plus_r.cy(), 15.0, chip_rim, 1.0);
                c.draw_text("+", plus_r, 16.5, TextWeight::Normal, fg, TextAlign::Center);
                hits.push(Hit {
                    rect: plus_r,
                    kind: OverlayHitKind::ActionKeepOpen(AppAction::PickCustomAppForLaunchpad),
                });
                if !cfg.launchpad.hidden_apps.is_empty() {
                    let restore = RectF::new(plus_r.right() + 8.0, plus_r.y, 76.0, plus_r.h);
                    let hovered = hover_pos.is_some_and(|(x, y)| restore.contains(x, y));
                    draw_pill_button(c, restore, "恢复隐藏项", false, hovered, theme);
                    hits.push(Hit {
                        rect: restore,
                        kind: OverlayHitKind::ActionKeepOpen(AppAction::RestoreLaunchpadApps),
                    });
                }

                // Subtle top-right close button '×'
                let cls_r = RectF::new(panel.right() - 38.0, panel.y + 18.0, 24.0, 24.0);
                let hov_cls = hover_pos.is_some_and(|(hx, hy)| cls_r.contains(hx, hy));
                c.fill_circle(
                    cls_r.cx(),
                    cls_r.cy(),
                    12.0,
                    if hov_cls { theme.danger } else { chip_bg },
                );
                c.draw_text(
                    "×",
                    cls_r,
                    13.5,
                    TextWeight::Medium,
                    if hov_cls { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { muted },
                    TextAlign::Center,
                );
                hits.push(Hit {
                    rect: cls_r.inset(-3.0, -3.0),
                    kind: OverlayHitKind::Close,
                });

                // Custom Category Tab Strip (全部 + user custom tabs + "+ 分类" inline creator!)
                let tabs_y = sb.bottom() + 10.0;
                let tab_h = 26.0f32;
                let mut tab_x = panel.x + 22.0;
                let tabs_max_x = panel.right() - 22.0;

                // Helper to estimate crisp pill width for mixed CJK/ASCII category titles
                let est_text_w = |s: &str| -> f32 {
                    s.chars()
                        .map(|ch| if ch.is_ascii() { 7.0 } else { 12.2 })
                        .sum::<f32>()
                };

                // Built-in "全部" tab
                let all_active = active_cat_id.is_none();
                let all_r = RectF::new(tab_x, tabs_y, 56.0, tab_h);
                let hov_all = hover_pos.is_some_and(|(hx, hy)| all_r.contains(hx, hy));
                c.fill_rounded_rect(
                    all_r,
                    13.0,
                    if all_active {
                        theme.accent
                    } else if hov_all {
                        theme.accent.with_alpha(0.18)
                    } else {
                        chip_bg
                    },
                );
                if !all_active {
                    c.stroke_rounded_rect(all_r, 13.0, chip_rim, 0.85);
                }
                c.draw_text(
                    "全部",
                    all_r,
                    11.5,
                    if all_active { TextWeight::SemiBold } else { TextWeight::Medium },
                    if all_active { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { fg },
                    TextAlign::Center,
                );
                hits.push(Hit {
                    rect: all_r,
                    kind: OverlayHitKind::SelectCategory(None),
                });
                tab_x += all_r.w + 7.0;

                // Reserve space for the inline input or "+ 分类" button on the right
                let trail_reserve = if cat_input_mode != CatInputMode::None {
                    188.0
                } else {
                    74.0
                };
                for cat in &categories {
                    let is_act = active_cat_id.as_deref() == Some(cat.id.as_str());
                    let label = if cat.app_paths.is_empty() {
                        cat.name.clone()
                    } else {
                        format!("{} ({})", cat.name, cat.app_paths.len())
                    };
                    let show_del = is_act;
                    let tw = (est_text_w(&label) + if show_del { 34.0 } else { 22.0 }).clamp(56.0, 136.0);
                    if tab_x + tw > tabs_max_x - trail_reserve {
                        break;
                    }
                    let tr = RectF::new(tab_x, tabs_y, tw, tab_h);
                    let hov = hover_pos.is_some_and(|(hx, hy)| tr.contains(hx, hy));
                    c.fill_rounded_rect(
                        tr,
                        13.0,
                        if is_act {
                            theme.accent
                        } else if hov {
                            theme.accent.with_alpha(0.18)
                        } else {
                            chip_bg
                        },
                    );
                    if !is_act {
                        c.stroke_rounded_rect(tr, 13.0, chip_rim, 0.85);
                    }
                    let text_r = if show_del {
                        RectF::new(tr.x + 8.0, tr.y, tr.w - 26.0, tr.h)
                    } else {
                        tr.inset(6.0, 0.0)
                    };
                    c.draw_text_ex(
                        &label,
                        text_r,
                        11.3,
                        if is_act { TextWeight::SemiBold } else { TextWeight::Medium },
                        if is_act { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { fg },
                        if show_del { TextAlign::Left } else { TextAlign::Center },
                        false,
                        true,
                    );
                    hits.push(Hit {
                        rect: tr,
                        kind: OverlayHitKind::SelectCategory(Some(cat.id.clone())),
                    });
                    cat_right_hits.push((tr, cat.id.clone(), cat.name.clone()));
                    if show_del {
                        let del_r = RectF::new(tr.right() - 20.0, tr.cy() - 8.0, 16.0, 16.0);
                        let hov_del = hover_pos.is_some_and(|(hx, hy)| del_r.contains(hx, hy));
                        c.fill_circle(
                            del_r.cx(),
                            del_r.cy(),
                            7.5,
                            if hov_del {
                                theme.danger
                            } else {
                                Color::rgba(0.0, 0.0, 0.0, 0.22)
                            },
                        );
                        c.draw_text("×", del_r, 10.5, TextWeight::Bold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                        hits.push(Hit {
                            rect: del_r.inset(-2.0, -2.0),
                            kind: OverlayHitKind::DeleteCategory {
                                id: cat.id.clone(),
                                name: cat.name.clone(),
                            },
                        });
                    }
                    tab_x += tw + 7.0;
                }

                // Inline Category Creator / Renamer OR "+ 分类" Pill
                if cat_input_mode != CatInputMode::None {
                    let inp_w = (tabs_max_x - tab_x).clamp(146.0, 186.0);
                    let inp_r = RectF::new(tab_x, tabs_y, inp_w, tab_h);
                    c.fill_rounded_rect(inp_r, 13.0, theme.input_bg);
                    c.stroke_rounded_rect(inp_r, 13.0, theme.accent, 1.2);
                    let cat_ph = match cat_input_mode {
                        CatInputMode::Renaming { .. } => "输入新名称...",
                        _ => "输入分类名...",
                    };
                    let cat_txt_r = RectF::new(inp_r.x + 10.0, inp_r.y, inp_r.w - 50.0, inp_r.h);
                    resolve_caret(c, &cat_input_buf, cat_txt_r, 11.2, TextWeight::Medium, false, true);
                    let cat_caret_u16 = caret_cell.get().map(|b| {
                        let b = crate::text_caret::clamp_caret(&cat_input_buf, b);
                        cat_input_buf[..b].encode_utf16().count()
                    });
                    if let Some(pos) = c.draw_editable_text_at(
                        &cat_input_buf,
                        &ime_preedit,
                        cat_ph,
                        cat_txt_r,
                        11.2,
                        TextWeight::Medium,
                        fg,
                        muted,
                        theme.accent,
                        true,
                        false,
                        true,
                        select_all,
                        cat_caret_u16,
                    ) {
                        ime_caret = Some(pos);
                    }
                    let ok_r = RectF::new(inp_r.right() - 40.0, inp_r.cy() - 9.0, 18.0, 18.0);
                    let no_r = RectF::new(inp_r.right() - 20.0, inp_r.cy() - 9.0, 18.0, 18.0);
                    c.fill_circle(ok_r.cx(), ok_r.cy(), 8.0, theme.success.with_alpha(0.88));
                    c.draw_text("✓", ok_r, 10.5, TextWeight::Bold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                    c.fill_circle(no_r.cx(), no_r.cy(), 8.0, chip_bg);
                    c.draw_text("×", no_r, 10.5, TextWeight::Bold, muted, TextAlign::Center);
                    hits.push(Hit { rect: ok_r.inset(-2.0, -2.0), kind: OverlayHitKind::ConfirmCategoryInput });
                    hits.push(Hit { rect: no_r.inset(-2.0, -2.0), kind: OverlayHitKind::CancelCategoryInput });
                } else if categories.len() < 8 && tab_x + 68.0 <= tabs_max_x {
                    let add_r = RectF::new(tab_x, tabs_y, 68.0, tab_h);
                    let hov_add = hover_pos.is_some_and(|(hx, hy)| add_r.contains(hx, hy));
                    c.fill_rounded_rect(
                        add_r,
                        13.0,
                        if hov_add { theme.accent.with_alpha(0.22) } else { chip_bg },
                    );
                    c.stroke_rounded_rect(
                        add_r,
                        13.0,
                        if hov_add { theme.accent.with_alpha(0.65) } else { chip_rim },
                        0.9,
                    );
                    c.draw_text("+ 分类", add_r, 11.2, TextWeight::Medium, fg, TextAlign::Center);
                    hits.push(Hit {
                        rect: add_r,
                        kind: OverlayHitKind::StartCreateCategory,
                    });
                }

                // 6x4 Compact Crisp App Grid (24 apps/page, refined 46px icons!)
                let grid_x = panel.x + 22.0;
                let grid_y = tabs_y + tab_h + 10.0;
                let grid_w = panel.w - 44.0;
                let grid_h = (panel.bottom() - 40.0 - grid_y).max(160.0);
                let cell_w = grid_w / COLS as f32;
                let cell_h = (grid_h / ROWS as f32).min(92.0);

                if lp_page_items.is_empty() {
                    if let Some(cid) = &active_cat_id && search_display.trim().is_empty() {
                        let cat_name = categories
                            .iter()
                            .find(|cat| &cat.id == cid)
                            .map(|cat| cat.name.as_str())
                            .unwrap_or("当前分类");
                        c.draw_text(
                            &format!("分类「{cat_name}」暂无应用"),
                            RectF::new(panel.x, grid_y + grid_h * 0.28, panel.w, 24.0),
                            14.0,
                            TextWeight::SemiBold,
                            fg,
                            TextAlign::Center,
                        );
                        c.draw_text(
                            "切换到「全部」，右键任意应用图标即可归入此分类",
                            RectF::new(panel.x, grid_y + grid_h * 0.28 + 28.0, panel.w, 20.0),
                            11.5,
                            TextWeight::Normal,
                            muted,
                            TextAlign::Center,
                        );
                        let back_r = RectF::new(panel.cx() - 88.0, grid_y + grid_h * 0.28 + 58.0, 176.0, 30.0);
                        let hov_b = hover_pos.is_some_and(|(hx, hy)| back_r.contains(hx, hy));
                        c.fill_rounded_rect(
                            back_r,
                            15.0,
                            if hov_b { theme.accent } else { theme.accent.with_alpha(0.86) },
                        );
                        c.draw_text(
                            "前往「全部」挑选应用",
                            back_r,
                            11.8,
                            TextWeight::SemiBold,
                            Color::rgba(1.0, 1.0, 1.0, 0.98),
                            TextAlign::Center,
                        );
                        hits.push(Hit {
                            rect: back_r,
                            kind: OverlayHitKind::SelectCategory(None),
                        });
                    } else {
                        c.draw_text(
                            "未找到匹配的应用",
                            RectF::new(panel.x, grid_y + grid_h * 0.36, panel.w, 28.0),
                            13.5,
                            TextWeight::Medium,
                            muted,
                            TextAlign::Center,
                        );
                    }
                } else {
                    for (idx, app) in lp_page_items.iter().enumerate() {
                        let r = idx / COLS;
                        let col = idx % COLS;
                        let cell = RectF::new(
                            grid_x + col as f32 * cell_w + 3.0,
                            grid_y + r as f32 * cell_h + 2.0,
                            cell_w - 6.0,
                            cell_h - 4.0,
                        );
                        let hov = hover_pos.is_some_and(|(hx, hy)| cell.contains(hx, hy));
                        if hov {
                            c.fill_rounded_rect(
                                cell,
                                14.0,
                                if theme.dark {
                                    Color::rgba(1.0, 1.0, 1.0, 0.12)
                                } else {
                                    theme.accent.with_alpha(0.11)
                                },
                            );
                            c.stroke_rounded_rect(
                                cell,
                                14.0,
                                if theme.dark {
                                    Color::rgba(1.0, 1.0, 1.0, 0.22)
                                } else {
                                    theme.accent.with_alpha(0.28)
                                },
                                0.9,
                            );
                        }
                        if idx == selected_cell && lp_search_focused {
                            c.fill_rounded_rect(cell, 14.0, theme.accent.with_alpha(0.12));
                            c.stroke_rounded_rect(cell, 14.0, theme.accent.with_alpha(0.85), 1.6);
                        }
                        let base_icon = (cell_h - 38.0).clamp(40.0, 46.0);
                        let icon_sz = if hov { base_icon + 3.0 } else { base_icon };
                        let icon_r = RectF::new(
                            cell.cx() - icon_sz * 0.5,
                            cell.y + 8.0 - if hov { 1.5 } else { 0.0 },
                            icon_sz,
                            icon_sz,
                        );
                        // Subtle drop shadow under each icon for floating macOS polish
                        c.fill_rounded_rect(
                            RectF::new(icon_r.x + 2.0, icon_r.y + 4.0, icon_r.w - 4.0, icon_r.h - 2.0),
                            11.0,
                            Color::rgba(0.0, 0.0, 0.0, if theme.dark { 0.26 } else { 0.10 }),
                        );
                        if let Some(bmp) = gpu.get_cached_bitmap(&app.icon_key) {
                            c.draw_bitmap(&bmp, icon_r, 1.0);
                        } else {
                            // Subtle monochrome placeholder shimmer while background thread delivers crisp icon
                            c.fill_gradient_rounded_rect(
                                icon_r,
                                11.0,
                                theme.accent.with_alpha(0.82),
                                theme.purple.with_alpha(0.76),
                            );
                            let ch = app
                                .name
                                .chars()
                                .next()
                                .unwrap_or('A')
                                .to_uppercase()
                                .to_string();
                            c.draw_text(
                                &ch,
                                icon_r,
                                19.0,
                                TextWeight::SemiBold,
                                Color::rgba(1.0, 1.0, 1.0, 0.95),
                                TextAlign::Center,
                            );
                        }
                        c.draw_text_ex(
                            &app.name,
                            RectF::new(cell.x + 3.0, icon_r.bottom() + 5.0, cell.w - 6.0, 20.0),
                            11.0,
                            if hov { TextWeight::SemiBold } else { TextWeight::Medium },
                            fg,
                            TextAlign::Center,
                            false,
                            true,
                        );
                        hits.push(Hit {
                            rect: cell,
                            kind: OverlayHitKind::ActionAndClose(AppAction::LaunchPath(app.path.clone())),
                        });
                        right_hits.push((cell, app.path.clone(), app.name.clone()));
                    }
                }

                // Bottom macOS-Style Clickable Page Dots + Arrows
                let pag_y = panel.bottom() - 32.0;
                let dots = launchpad::page_dots(cur_page, total_pages);
                let dot_count = dots.len();
                let dot_gap = 13.0f32;
                let dots_w = if dot_count > 1 {
                    (dot_count as f32 - 1.0) * dot_gap + 16.0
                } else {
                    16.0
                };
                let dots_x0 = panel.cx() - dots_w * 0.5;

                if total_pages > 1 {
                    let prev_r = RectF::new(dots_x0 - 34.0, pag_y, 24.0, 22.0);
                    let next_r = RectF::new(dots_x0 + dots_w + 10.0, pag_y, 24.0, 22.0);
                    let hov_prev = hover_pos.is_some_and(|(hx, hy)| prev_r.contains(hx, hy));
                    let hov_next = hover_pos.is_some_and(|(hx, hy)| next_r.contains(hx, hy));
                    if hov_prev && cur_page > 0 {
                        c.fill_rounded_rect(prev_r, 11.0, chip_bg);
                    }
                    if hov_next && cur_page + 1 < total_pages {
                        c.fill_rounded_rect(next_r, 11.0, chip_bg);
                    }
                    c.draw_text(
                        "‹",
                        prev_r,
                        15.0,
                        TextWeight::SemiBold,
                        if cur_page > 0 { fg } else { muted.with_alpha(0.32) },
                        TextAlign::Center,
                    );
                    c.draw_text(
                        "›",
                        next_r,
                        15.0,
                        TextWeight::SemiBold,
                        if cur_page + 1 < total_pages { fg } else { muted.with_alpha(0.32) },
                        TextAlign::Center,
                    );
                    hits.push(Hit { rect: prev_r, kind: OverlayHitKind::PrevPage });
                    hits.push(Hit { rect: next_r, kind: OverlayHitKind::NextPage });

                    for (index, p) in dots.enumerate() {
                        let dcx = dots_x0 + 8.0 + index as f32 * dot_gap;
                        let dcy = pag_y + 11.0;
                        let active_dot = p == cur_page;
                        if active_dot {
                            c.fill_rounded_rect(
                                RectF::new(dcx - 7.0, dcy - 3.0, 14.0, 6.0),
                                3.0,
                                theme.accent,
                            );
                        } else {
                            c.fill_circle(dcx, dcy, 3.0, muted.with_alpha(0.42));
                        }
                        hits.push(Hit {
                            rect: RectF::new(dcx - 6.0, pag_y, 12.0, 22.0),
                            kind: OverlayHitKind::JumpPage(p),
                        });
                    }
                }

                if total_pages > 1 {
                    c.draw_text(
                        &format!("第 {} / {} 页", cur_page + 1, total_pages),
                        RectF::new(panel.x + 22.0, pag_y, 130.0, 22.0),
                        10.5, TextWeight::Medium, muted, TextAlign::Left,
                    );
                }
                let hint_x = (dots_x0 + dots_w + 38.0).max(panel.right() - 252.0);
                let tr = RectF::new(hint_x, pag_y, panel.right() - hint_x - 16.0, 22.0);
                if let Some(msg) = &toast {
                    c.fill_rounded_rect(tr, 11.0, theme.success.with_alpha(0.90));
                    c.draw_text_ex(
                        msg,
                        tr.inset(8.0, 0.0),
                        10.4,
                        TextWeight::SemiBold,
                        Color::rgba(1.0, 1.0, 1.0, 0.98),
                        TextAlign::Center,
                        false,
                        true,
                    );
                } else {
                    let hint = if categories.is_empty() {
                        "右键归类或固定 | 滚轮翻页"
                    } else {
                        "右键归类或固定 | 右键标签改名"
                    };
                    c.draw_text(
                        hint,
                        tr,
                        10.0,
                        TextWeight::Normal,
                        muted.with_alpha(0.58),
                        TextAlign::Right,
                    );
                }

                // Floating Right-Click Context Popover inside Launchpad (Pin to Dock + Assign Categories!)
                if let Some(ref mut menu) = app_ctx_menu {
                    let row_h = 28.0f32;
                    let extra_rows = if categories.is_empty() { 1 } else { categories.len().min(7) };
                    let mw = 192.0f32;
                    let mh = 12.0 + row_h * 2.0 + 7.0 + extra_rows as f32 * row_h + 6.0;
                    let mx = menu.x.clamp(panel.x + 12.0, (panel.right() - mw - 12.0).max(panel.x + 12.0));
                    let my = menu.y.clamp(panel.y + 12.0, (panel.bottom() - mh - 12.0).max(panel.y + 12.0));
                    let mr = RectF::new(mx, my, mw, mh);
                    menu.rect = mr;

                    c.draw_liquid_glass(mr, 14.0, theme, true);
                    let mut ry = mr.y + 6.0;

                    // Row 1: Pin to Dock
                    let pin_r = RectF::new(mr.x + 6.0, ry, mr.w - 12.0, row_h);
                    let hov_pin = hover_pos.is_some_and(|(hx, hy)| pin_r.contains(hx, hy));
                    if hov_pin {
                        c.fill_rounded_rect(pin_r, 8.0, theme.accent);
                    }
                    c.draw_text(
                        "固定到程序坞",
                        pin_r.inset(10.0, 0.0),
                        11.8,
                        TextWeight::Medium,
                        if hov_pin { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { fg },
                        TextAlign::Left,
                    );
                    hits.push(Hit {
                        rect: pin_r,
                        kind: OverlayHitKind::MenuPinToDock {
                            path: menu.app_path.clone(),
                            name: menu.app_name.clone(),
                        },
                    });
                    ry += row_h;
                    let remove = RectF::new(mr.x + 6.0, ry, mr.w - 12.0, row_h);
                    let hovered = hover_pos.is_some_and(|(x, y)| remove.contains(x, y));
                    if hovered {
                        c.fill_rounded_rect(remove, 8.0, theme.danger.with_alpha(0.18));
                    }
                    c.draw_text("从启动台移除", remove.inset(10.0, 0.0), 11.8,
                        TextWeight::Medium, theme.danger, TextAlign::Left);
                    hits.push(Hit {
                        rect: remove,
                        kind: OverlayHitKind::ActionKeepOpen(AppAction::RemoveLaunchpadApp(menu.app_path.clone())),
                    });
                    ry += row_h + 3.0;

                    c.draw_line(mr.x + 10.0, ry, mr.right() - 10.0, ry, theme.glass_divider, 0.8);
                    ry += 4.0;

                    if categories.is_empty() {
                        let cr = RectF::new(mr.x + 6.0, ry, mr.w - 12.0, row_h);
                        let hov_c = hover_pos.is_some_and(|(hx, hy)| cr.contains(hx, hy));
                        if hov_c {
                            c.fill_rounded_rect(cr, 8.0, theme.accent);
                        }
                        c.draw_text(
                            "+ 新建自定义分类...",
                            cr.inset(10.0, 0.0),
                            11.5,
                            TextWeight::Medium,
                            if hov_c { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.accent },
                            TextAlign::Left,
                        );
                        hits.push(Hit {
                            rect: cr,
                            kind: OverlayHitKind::MenuStartCreateCategory,
                        });
                    } else {
                        for cat in categories.iter().take(7) {
                            let in_cat = cat
                                .app_paths
                                .iter()
                                .any(|p| p.eq_ignore_ascii_case(&menu.app_path));
                            let cr = RectF::new(mr.x + 6.0, ry, mr.w - 12.0, row_h);
                            let hov_c = hover_pos.is_some_and(|(hx, hy)| cr.contains(hx, hy));
                            if hov_c {
                                c.fill_rounded_rect(cr, 8.0, theme.accent);
                            }
                            let lbl = if in_cat {
                                format!("✓  {}", cat.name)
                            } else {
                                format!("    {}", cat.name)
                            };
                            c.draw_text_ex(
                                &lbl,
                                cr.inset(8.0, 0.0),
                                11.6,
                                if in_cat { TextWeight::SemiBold } else { TextWeight::Medium },
                                if hov_c {
                                    Color::rgba(1.0, 1.0, 1.0, 0.98)
                                } else if in_cat {
                                    theme.accent
                                } else {
                                    fg
                                },
                                TextAlign::Left,
                                false,
                                true,
                            );
                            hits.push(Hit {
                                rect: cr,
                                kind: OverlayHitKind::MenuToggleAppCategory {
                                    cat_id: cat.id.clone(),
                                    cat_name: cat.name.clone(),
                                    app_path: menu.app_path.clone(),
                                    app_name: menu.app_name.clone(),
                                    currently_in: in_cat,
                                },
                            });
                            ry += row_h;
                        }
                    }
                }
            }
            ActiveOverlay::Switcher { selected_idx } => {
                let panel = RectF::new(6.0, 6.0, w as f32 - 12.0, h as f32 - 12.0);
                c.draw_liquid_glass(panel, 22.0, theme, true);
                for (idx, win) in snap.windows.iter().take(8).enumerate() {
                    let card = RectF::new(22.0 + idx as f32 * 106.0, 20.0, 96.0, 108.0);
                    let sel = idx == *selected_idx;
                    if sel {
                        c.fill_rounded_rect(card, 14.0, theme.accent.with_alpha(0.28));
                        c.stroke_rounded_rect(card, 14.0, theme.accent, 1.5);
                    }
                    let ir = RectF::new(card.cx() - 26.0, card.y + 12.0, 52.0, 52.0);
                    if let Some(bmp) = gpu.get_cached_bitmap(&win.exe_path) {
                        c.draw_bitmap(&bmp, ir, 1.0);
                    } else {
                        c.fill_rounded_rect(ir, 12.0, theme.accent);
                    }
                    c.draw_text_ex(
                        &win.app_name,
                        RectF::new(card.x + 4.0, ir.bottom() + 8.0, card.w - 8.0, 22.0),
                        11.5,
                        TextWeight::Medium,
                        theme.text,
                        TextAlign::Center,
                        false,
                        true,
                    );
                    hits.push(Hit {
                        rect: card,
                        kind: OverlayHitKind::ActionAndClose(AppAction::FocusWindow(win.hwnd)),
                    });
                }
            }
            ActiveOverlay::ColorPicker => {
                let (gx, gy) = macdesk_win32::windows::get_cursor_pos();
                if self.picker_last_pos != Some((gx, gy)) {
                    self.picker_last_pos = Some((gx, gy));
                    self.picker_last_sample = Some(Instant::now());
                    self.picker_grid = macdesk_win32::windows::sample_screen_grid_9x9(gx, gy);
                }
                let grid = self.picker_grid;
                let center = grid[40];
                let hex = format!("#{:02X}{:02X}{:02X}", center.0, center.1, center.2);

                let panel_w = 176.0;
                let panel_h = 204.0;
                let cursor_x = gx as f32 / scale;
                let cursor_y = gy as f32 / scale;
                let panel_x = (cursor_x + 20.0).min((w as f32 - panel_w - 8.0).max(8.0));
                let panel_y = (cursor_y + 20.0).min((h as f32 - panel_h - 8.0).max(8.0));
                let panel = RectF::new(panel_x, panel_y, panel_w, panel_h);
                c.draw_liquid_glass(panel, 18.0, theme, true);

                let cell_sz = 16.0;
                let ox = panel.x + (panel.w - cell_sz * 9.0) * 0.5;
                let oy = panel.y + 14.0;
                for row in 0..9 {
                    for col in 0..9 {
                        let (r, g, b) = grid[row * 9 + col];
                        let rc = RectF::new(
                            ox + col as f32 * cell_sz,
                            oy + row as f32 * cell_sz,
                            cell_sz,
                            cell_sz,
                        );
                        c.fill_rect(rc, Color::rgb_u8(r, g, b, 1.0));
                        if row == 4 && col == 4 {
                            c.stroke_rounded_rect(rc, 2.0, Color::rgba(1.0, 1.0, 1.0, 0.96), 2.0);
                        }
                    }
                }
                c.fill_circle(panel.x + 20.0, panel.bottom() - 24.0, 8.0, Color::rgb_u8(center.0, center.1, center.2, 1.0));
                c.draw_text(
                    &format!("{hex}  点击复制"),
                    RectF::new(panel.x + 34.0, panel.bottom() - 36.0, panel.w - 42.0, 24.0),
                    12.0,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Left,
                );
            }
            ActiveOverlay::Osd { label, pct, muted, .. } => {
                let panel = RectF::new(6.0, 6.0, w as f32 - 12.0, h as f32 - 12.0);
                c.draw_liquid_glass(panel, 24.0, theme, true);
                let icon_txt = if *muted { "🔇" } else if label == "亮度" { "☀" } else { "🔊" };
                c.draw_text(icon_txt, RectF::new(0.0, 22.0, w as f32, 46.0), 34.0, TextWeight::Bold, theme.text, TextAlign::Center);
                c.draw_text(
                    &format!("{label}  {}%", if *muted { 0 } else { *pct }),
                    RectF::new(0.0, 76.0, w as f32, 24.0),
                    14.0,
                    TextWeight::SemiBold,
                    theme.text,
                    TextAlign::Center,
                );
                let bar = RectF::new(28.0, 112.0, w as f32 - 56.0, 8.0);
                c.fill_rounded_rect(bar, 4.0, theme.slider_track);
                let fill_w = bar.w * (if *muted { 0.0 } else { *pct as f32 / 100.0 });
                c.fill_rounded_rect(
                    RectF::new(bar.x, bar.y, fill_w.max(4.0), bar.h),
                    4.0,
                    if *muted { theme.danger } else { theme.accent },
                );
            }
            ActiveOverlay::Notice { title, subtitle, .. } => {
                let panel = RectF::new(6.0, 6.0, w as f32 - 12.0, h as f32 - 12.0);
                c.draw_liquid_glass(panel, 18.0, theme, true);
                c.draw_text_ex(
                    title,
                    RectF::new(panel.x + 16.0, panel.y + 11.0, panel.w - 32.0, 22.0),
                    13.0,
                    TextWeight::SemiBold,
                    theme.text,
                    TextAlign::Center,
                    false,
                    true,
                );
                c.draw_text_ex(
                    subtitle,
                    RectF::new(panel.x + 16.0, panel.y + 34.0, panel.w - 32.0, 19.0),
                    11.0,
                    TextWeight::Normal,
                    theme.text_muted,
                    TextAlign::Center,
                    false,
                    true,
                );
            }
            ActiveOverlay::Update { version, notes } => {
                let panel = RectF::new(8.0, 8.0, w as f32 - 16.0, h as f32 - 16.0);
                c.draw_liquid_glass(panel, 22.0, theme, true);
                // Extra scrim: release notes must stay readable over busy editor content behind.
                c.fill_rounded_rect(
                    panel.inset(1.0, 1.0),
                    21.0,
                    if theme.dark {
                        Color::rgba(0.07, 0.07, 0.09, 0.72)
                    } else {
                        Color::rgba(0.99, 0.99, 1.0, 0.74)
                    },
                );
                let muted = theme.text_muted;
                c.draw_text_ex(
                    &format!("发现新版本 v{version}"),
                    RectF::new(panel.x + 22.0, panel.y + 18.0, panel.w - 44.0, 26.0),
                    16.5,
                    TextWeight::Bold,
                    theme.text,
                    TextAlign::Left,
                    false,
                    true,
                );
                let hint = if snap.update.downloading {
                    "选「后台下载」后将继续下载，30 分钟后提醒"
                } else if !snap.update.downloaded_path.is_empty() {
                    "更新包已就绪，选「稍后」将在 30 分钟后提醒"
                } else {
                    "选「稍后」将后台下载，30 分钟后提醒"
                };
                c.draw_text_ex(
                    &format!("当前版本 v{}    {hint}", snap.update.current_version),
                    RectF::new(panel.x + 22.0, panel.y + 46.0, panel.w - 44.0, 18.0),
                    11.0,
                    TextWeight::Normal,
                    muted,
                    TextAlign::Left,
                    false,
                    true,
                );
                let mut note_y = panel.y + 72.0;
                for line in notes.lines().filter(|l| !l.trim().is_empty()).take(8) {
                    let text: String = line.chars().take(52).collect();
                    c.draw_text_ex(
                        &text,
                        RectF::new(panel.x + 22.0, note_y, panel.w - 44.0, 16.0),
                        11.4,
                        TextWeight::Normal,
                        theme.text_tertiary,
                        TextAlign::Left,
                        false,
                        true,
                    );
                    note_y += 17.0;
                }
                let foot_y = panel.bottom() - 46.0;
                let later_r = RectF::new(panel.right() - 190.0, foot_y, 76.0, 30.0);
                let install_r = RectF::new(panel.right() - 106.0, foot_y, 94.0, 30.0);
                let busy = snap.update.downloading || snap.update.checking || snap.update.installing;
                draw_pill_button(
                    c,
                    later_r,
                    if snap.update.downloading { "后台下载" } else { "稍后" },
                    false,
                    hover_pos.is_some_and(|(hx, hy)| later_r.contains(hx, hy)),
                    theme,
                );
                draw_pill_button(
                    c,
                    install_r,
                    if snap.update.installing { "安装中..." } else if snap.update.checking { "检查中..." } else if busy { "下载中..." } else { "立即升级" },
                    true,
                    hover_pos.is_some_and(|(hx, hy)| install_r.contains(hx, hy)),
                    theme,
                );
                // Deferring an in-flight install cancels auto-install and keeps the reminder.
                hits.push(Hit {
                    rect: later_r,
                    kind: OverlayHitKind::ActionAndClose(AppAction::DeferUpdate),
                });
                if !busy {
                    hits.push(Hit {
                        rect: install_r,
                        kind: OverlayHitKind::ActionAndClose(AppAction::InstallUpdate),
                    });
                }
            }
            ActiveOverlay::WidgetEditor { kind, .. } => {
                let panel = RectF::new(8.0, 8.0, w as f32 - 16.0, h as f32 - 16.0);
                c.draw_liquid_glass(panel, 22.0, theme, true);

                let fg = theme.text;
                let muted = theme.text_muted;
                let hdr_title = match kind.as_str() {
                    "weather" => "设置天气城市",
                    "todo" => "编辑待办清单",
                    "countdown" => "编辑倒数日",
                    _ => "编辑桌面备忘录",
                };
                c.draw_text(
                    hdr_title,
                    RectF::new(panel.x + 20.0, panel.y + 16.0, panel.w - 72.0, 26.0),
                    16.5,
                    TextWeight::Bold,
                    fg,
                    TextAlign::Left,
                );
                let cls_r = RectF::new(panel.right() - 42.0, panel.y + 16.0, 24.0, 24.0);
                let hov_cls = hover_pos.is_some_and(|(hx, hy)| cls_r.contains(hx, hy));
                c.fill_circle(
                    cls_r.cx(),
                    cls_r.cy(),
                    12.0,
                    if hov_cls { theme.danger } else { theme.surface_card },
                );
                c.draw_text(
                    "×",
                    cls_r,
                    13.5,
                    TextWeight::Medium,
                    if hov_cls { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { muted },
                    TextAlign::Center,
                );
                hits.push(Hit { rect: cls_r.inset(-3.0, -3.0), kind: OverlayHitKind::Close });

                let inner_x = panel.x + 20.0;
                let inner_w = panel.w - 40.0;

                // Field 1: City / Title Input Box
                let f1_label = match kind.as_str() {
                    "weather" => "城市名称（支持中文、拼音或英文，输入后按 Enter 立即生效）",
                    "todo" => "清单标题",
                    "countdown" => "目标事件名称",
                    _ => "便签标题",
                };
                c.draw_text(
                    f1_label,
                    RectF::new(inner_x, panel.y + 50.0, inner_w, 18.0),
                    11.2,
                    TextWeight::SemiBold,
                    muted,
                    TextAlign::Left,
                );
                let f1_box = RectF::new(inner_x, panel.y + 72.0, inner_w, 34.0);
                let f1_focused = !ed_focus_body || kind == "weather";
                c.fill_rounded_rect(f1_box, 10.0, theme.input_bg);
                c.stroke_rounded_rect(
                    f1_box,
                    10.0,
                    if f1_focused { theme.accent } else { theme.glass_divider },
                    if f1_focused { 1.5 } else { 0.9 },
                );
                let f1_ph = if kind == "weather" {
                    "例如：上海 / 深圳 / 杭州 / 自动定位"
                } else {
                    "点击输入标题..."
                };
                if f1_focused {
                    resolve_caret(c, &ed_title, f1_box.inset(12.0, 0.0), 12.8, TextWeight::Medium, false, true);
                }
                let title_caret = caret_cell.get().map(|b| {
                    let b = crate::text_caret::clamp_caret(&ed_title, b);
                    ed_title[..b].encode_utf16().count()
                });
                if let Some(pos) = c.draw_editable_text_at(
                    &ed_title,
                    if f1_focused { &ime_preedit } else { "" },
                    f1_ph,
                    f1_box.inset(12.0, 0.0),
                    12.8,
                    TextWeight::Medium,
                    fg,
                    muted,
                    theme.accent,
                    f1_focused,
                    false,
                    true,
                    f1_focused && select_all,
                    title_caret,
                ) {
                    ime_caret = Some(pos);
                }
                hits.push(Hit {
                    rect: f1_box,
                    kind: OverlayHitKind::EditorFocusField(false),
                });

                if kind == "weather" {
                    // Quick City Grid (12 one-click cities including Auto-Detect!)
                    c.draw_text(
                        "常用城市快捷切换（点击即刻更新天气）",
                        RectF::new(inner_x, f1_box.bottom() + 14.0, inner_w, 18.0),
                        11.2,
                        TextWeight::SemiBold,
                        muted,
                        TextAlign::Left,
                    );
                    let cities = [
                        "自动定位", "北京", "上海", "广州", "深圳", "杭州",
                        "成都", "武汉", "西安", "南京", "苏州", "重庆",
                    ];
                    let cols = 4usize;
                    let gap = 8.0f32;
                    let bw = (inner_w - gap * (cols as f32 - 1.0)) / cols as f32;
                    let bh = 28.0f32;
                    let gy0 = f1_box.bottom() + 38.0;
                    for (i, city) in cities.iter().enumerate() {
                        let r = i / cols;
                        let col = i % cols;
                        let cr = RectF::new(
                            inner_x + col as f32 * (bw + gap),
                            gy0 + r as f32 * (bh + gap),
                            bw,
                            bh,
                        );
                        let is_cur = ed_title.trim() == *city
                            || (*city == "自动定位" && ed_title.trim().is_empty());
                        let hov = hover_pos.is_some_and(|(hx, hy)| cr.contains(hx, hy));
                        draw_pill_button(c, cr, city, is_cur, hov, theme);
                        hits.push(Hit {
                            rect: cr,
                            kind: OverlayHitKind::EditorSetCityAndSave((*city).into()),
                        });
                    }
                } else if kind == "countdown" {
                    let valid_date = countdown_date(&ed_body).is_some();
                    c.draw_text(
                        if valid_date { "目标日期（格式 YYYY-MM-DD）" } else { "请输入有效日期，格式为 YYYY-MM-DD" },
                        RectF::new(inner_x, f1_box.bottom() + 14.0, inner_w, 18.0),
                        11.2,
                        TextWeight::SemiBold,
                        if valid_date { muted } else { theme.danger },
                        TextAlign::Left,
                    );
                    let f2_box = RectF::new(inner_x, f1_box.bottom() + 36.0, inner_w, 34.0);
                    c.fill_rounded_rect(f2_box, 10.0, theme.input_bg);
                    c.stroke_rounded_rect(
                        f2_box,
                        10.0,
                        if !valid_date { theme.danger } else if ed_focus_body { theme.accent } else { theme.glass_divider },
                        if ed_focus_body { 1.5 } else { 0.9 },
                    );
                    if ed_focus_body {
                        resolve_caret(c, &ed_body, f2_box.inset(12.0, 0.0), 12.8, TextWeight::Medium, false, true);
                    }
                    let countdown_caret = caret_cell.get().map(|b| {
                        let b = crate::text_caret::clamp_caret(&ed_body, b);
                        ed_body[..b].encode_utf16().count()
                    });
                    if let Some(pos) = c.draw_editable_text_at(
                        &ed_body,
                        if ed_focus_body { &ime_preedit } else { "" },
                        "YYYY-MM-DD",
                        f2_box.inset(12.0, 0.0),
                        12.8,
                        TextWeight::Medium,
                        fg,
                        muted,
                        theme.accent,
                        ed_focus_body,
                        false,
                        true,
                        ed_focus_body && select_all,
                        countdown_caret,
                    ) {
                        ime_caret = Some(pos);
                    }
                    hits.push(Hit {
                        rect: f2_box,
                        kind: OverlayHitKind::EditorFocusField(true),
                    });

                    let today = chrono::Local::now().date_naive();
                    let presets = [
                        ("+7 天", (today + chrono::Duration::days(7)).format("%Y-%m-%d").to_string()),
                        ("+30 天", (today + chrono::Duration::days(30)).format("%Y-%m-%d").to_string()),
                        ("+100 天", (today + chrono::Duration::days(100)).format("%Y-%m-%d").to_string()),
                        ("明年元旦", format!("{}-01-01", chrono::Datelike::year(&today) + 1)),
                    ];
                    let pw = (inner_w - 24.0) / 4.0;
                    let py = f2_box.bottom() + 14.0;
                    for (i, (lbl, ds)) in presets.iter().enumerate() {
                        let pr = RectF::new(inner_x + i as f32 * (pw + 8.0), py, pw, 26.0);
                        let hov = hover_pos.is_some_and(|(hx, hy)| pr.contains(hx, hy));
                        draw_pill_button(c, pr, lbl, ed_body.trim() == ds, hov, theme);
                        hits.push(Hit {
                            rect: pr,
                            kind: OverlayHitKind::EditorSetDatePreset(ds.clone()),
                        });
                    }
                } else if kind == "todo" {
                    // Dedicated Interactive macOS Reminders Checklist Manager!
                    let qy = f1_box.bottom() + 12.0;
                    c.draw_text(
                        todo_error.unwrap_or(if editing.is_some() {
                            "修改待办（Enter 应用，Esc 取消本次修改）"
                        } else {
                            "Enter 添加待办，点击文字修改，点击圆圈标记完成"
                        }),
                        RectF::new(inner_x, qy, inner_w, 16.0),
                        10.6,
                        TextWeight::SemiBold,
                        if todo_error.is_some() { theme.danger } else { muted },
                        TextAlign::Left,
                    );
                    let add_y = qy + 20.0;
                    let imp_w = 54.0;
                    let add_btn_w = 62.0;
                    let inp_w = inner_w - imp_w - add_btn_w - 12.0;
                    let inp_box = RectF::new(inner_x, add_y, inp_w, 34.0);
                    c.fill_rounded_rect(inp_box, 10.0, theme.input_bg);
                    c.stroke_rounded_rect(
                        inp_box,
                        10.0,
                        if ed_focus_body { theme.accent } else { theme.glass_divider },
                        if ed_focus_body { 1.5 } else { 0.9 },
                    );
                    if ed_focus_body {
                        resolve_caret(c, todo_input, inp_box.inset(12.0, 0.0), 12.4, TextWeight::Medium, false, true);
                    }
                    let todo_caret = caret_cell.get().map(|b| {
                        let b = crate::text_caret::clamp_caret(todo_input, b);
                        todo_input[..b].encode_utf16().count()
                    });
                    if let Some(pos) = c.draw_editable_text_at(
                        todo_input,
                        if ed_focus_body { &ime_preedit } else { "" },
                        if editing.is_some() { "输入待办内容" } else { "输入新的待办事项…" },
                        inp_box.inset(12.0, 0.0),
                        12.4,
                        TextWeight::Medium,
                        fg,
                        muted,
                        theme.accent,
                        ed_focus_body,
                        false,
                        true,
                        ed_focus_body && select_all,
                        todo_caret,
                    ) {
                        ime_caret = Some(pos);
                    }
                    hits.push(Hit {
                        rect: inp_box,
                        kind: OverlayHitKind::EditorFocusField(true),
                    });

                    let imp_r = RectF::new(inp_box.right() + 6.0, add_y + 2.0, imp_w, 30.0);
                    let hov_imp = hover_pos.is_some_and(|(hx, hy)| imp_r.contains(hx, hy));
                    c.fill_rounded_rect(
                        imp_r,
                        10.0,
                        if todo_input_important {
                            theme.warn
                        } else if hov_imp {
                            theme.surface_card_hover
                        } else {
                            theme.surface_card
                        },
                    );
                    c.draw_text(
                        "! 重要",
                        imp_r,
                        10.8,
                        TextWeight::SemiBold,
                        if todo_input_important { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { muted },
                        TextAlign::Center,
                    );
                    hits.push(Hit {
                        rect: imp_r,
                        kind: OverlayHitKind::TodoToggleImportantInput,
                    });

                    let add_r = RectF::new(imp_r.right() + 6.0, add_y + 2.0, add_btn_w, 30.0);
                    let hov_add = hover_pos.is_some_and(|(hx, hy)| add_r.contains(hx, hy));
                    draw_pill_button(c, add_r, if editing.is_some() { "应用" } else { "+ 添加" }, true, hov_add, theme);
                    hits.push(Hit {
                        rect: add_r,
                        kind: OverlayHitKind::TodoApply,
                    });

                    let list_y = add_y + 44.0;
                    let list_h = 208.0;
                    let list_bg = RectF::new(inner_x, list_y, inner_w, list_h);
                    c.fill_rounded_rect(list_bg, 12.0, theme.surface_card);
                    c.stroke_rounded_rect(list_bg, 12.0, theme.glass_divider.with_alpha(0.5), 0.8);

                    let done_cnt = todo_items.iter().filter(|t| t.done).count();
                    if todo_items.is_empty() {
                        c.draw_text(
                            "清单还是空的\n在上方输入任务后按 Enter 即可逐条添加",
                            list_bg,
                            12.0,
                            TextWeight::Normal,
                            muted,
                            TextAlign::Center,
                        );
                    } else {
                        let max_vis = VISIBLE_ROWS;
                        let start = todo_scroll.min(todo_items.len().saturating_sub(max_vis));
                        let row_h = 32.0f32;
                        for (vis_i, it) in todo_items.iter().enumerate().skip(start).take(max_vis) {
                            let idx = vis_i;
                            let is_editing = editing == Some(idx);
                            let important = if is_editing { todo_input_important } else { it.important };
                            let ry = list_y + 7.0 + (vis_i - start) as f32 * (row_h + 1.5);
                            let row = RectF::new(inner_x + 8.0, ry, inner_w - 16.0, row_h);
                            let row_hov = hover_pos.is_some_and(|(hx, hy)| row.contains(hx, hy));
                            if is_editing || row_hov {
                                let fill = if is_editing { theme.accent.with_alpha(0.12) } else { theme.surface_card_hover };
                                c.fill_rounded_rect(row, 8.0, fill);
                            }

                            // Checkbox toggle
                            let chk_r = RectF::new(row.x + 4.0, row.cy() - 9.0, 18.0, 18.0);
                            c.fill_circle(
                                chk_r.cx(),
                                chk_r.cy(),
                                7.5,
                                if it.done { theme.success } else { theme.input_bg },
                            );
                            if !it.done {
                                c.stroke_rounded_rect(
                                    RectF::new(chk_r.cx() - 7.5, chk_r.cy() - 7.5, 15.0, 15.0),
                                    7.5,
                                    if important { theme.warn } else { muted.with_alpha(0.6) },
                                    1.2,
                                );
                            } else {
                                c.draw_text("✓", chk_r, 9.5, TextWeight::Bold, Color::rgba(1.0, 1.0, 1.0, 0.98), TextAlign::Center);
                            }
                            if idx < todo::CAPACITY {
                                hits.push(Hit {
                                    rect: RectF::new(row.x, row.y, 26.0, row.h),
                                    kind: OverlayHitKind::TodoToggleDone(idx),
                                });
                            }

                            let txt_x = row.x + 28.0;
                            let txt_w = row.w - 138.0;
                            hits.push(Hit {
                                rect: RectF::new(txt_x, row.y, txt_w, row.h),
                                kind: OverlayHitKind::TodoEdit(idx),
                            });
                            c.draw_text_ex(
                                &it.text,
                                RectF::new(txt_x, row.y, txt_w, row.h),
                                12.0,
                                if important && !it.done { TextWeight::SemiBold } else { TextWeight::Medium },
                                if it.done { theme.text_tertiary } else { fg },
                                TextAlign::Left,
                                false,
                                true,
                            );

                            // Per-item controls: [!] [↑] [↓] [×]
                            let b_imp = RectF::new(row.right() - 102.0, row.cy() - 10.0, 22.0, 20.0);
                            let b_up = RectF::new(row.right() - 76.0, row.cy() - 10.0, 22.0, 20.0);
                            let b_dn = RectF::new(row.right() - 50.0, row.cy() - 10.0, 22.0, 20.0);
                            let b_rm = RectF::new(row.right() - 24.0, row.cy() - 10.0, 22.0, 20.0);

                            c.fill_rounded_rect(
                                b_imp,
                                6.0,
                                if important { theme.warn.with_alpha(0.24) } else { theme.input_bg },
                            );
                            c.draw_text("!", b_imp, 10.8, TextWeight::Bold, if important { theme.warn } else { muted }, TextAlign::Center);
                            hits.push(Hit { rect: b_imp, kind: OverlayHitKind::TodoToggleImportant(idx) });

                            c.fill_rounded_rect(b_up, 6.0, theme.input_bg);
                            c.draw_text("↑", b_up, 10.5, TextWeight::Bold, if idx > 0 { fg } else { muted.with_alpha(0.4) }, TextAlign::Center);
                            hits.push(Hit { rect: b_up, kind: OverlayHitKind::TodoMove(idx, -1) });

                            c.fill_rounded_rect(b_dn, 6.0, theme.input_bg);
                            c.draw_text("↓", b_dn, 10.5, TextWeight::Bold, if idx + 1 < todo_items.len() { fg } else { muted.with_alpha(0.4) }, TextAlign::Center);
                            hits.push(Hit { rect: b_dn, kind: OverlayHitKind::TodoMove(idx, 1) });

                            let hov_rm = hover_pos.is_some_and(|(hx, hy)| b_rm.contains(hx, hy));
                            c.fill_rounded_rect(b_rm, 6.0, if hov_rm { theme.danger } else { theme.danger.with_alpha(0.16) });
                            c.draw_text("×", b_rm, 11.5, TextWeight::Bold, if hov_rm { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { theme.danger }, TextAlign::Center);
                            hits.push(Hit { rect: b_rm, kind: OverlayHitKind::TodoDelete(idx) });
                        }
                    }

                    let hint = if todo_items.len() > todo::CAPACITY {
                        "超出 32 项的内容仅保留文字和重要标记"
                    } else if todo_items.len() > VISIBLE_ROWS {
                        "滚轮查看更多"
                    } else {
                        "Ctrl+Enter 快速保存"
                    };
                    let stat_txt = format!("共 {}/{} 项 | 已完成 {done_cnt} 项 | {hint}", todo_items.len(), todo::CAPACITY);
                    c.draw_text(
                        &stat_txt,
                        RectF::new(inner_x, list_bg.bottom() + 6.0, inner_w, 16.0),
                        10.4,
                        TextWeight::Normal,
                        muted,
                        TextAlign::Left,
                    );
                } else {
                    // Multiline Note Editor Box
                    let f2_label = "便签正文（支持中文输入，Enter 换行，Ctrl+V 粘贴）";
                    c.draw_text(
                        f2_label,
                        RectF::new(inner_x, f1_box.bottom() + 14.0, inner_w, 18.0),
                        11.2,
                        TextWeight::SemiBold,
                        muted,
                        TextAlign::Left,
                    );
                    let f2_box = RectF::new(inner_x, f1_box.bottom() + 36.0, inner_w, 138.0);
                    c.fill_rounded_rect(f2_box, 12.0, theme.input_bg);
                    c.stroke_rounded_rect(
                        f2_box,
                        12.0,
                        if ed_focus_body { theme.accent } else { theme.glass_divider },
                        if ed_focus_body { 1.5 } else { 0.9 },
                    );
                    if ed_focus_body {
                        resolve_caret(c, &ed_body, f2_box.inset(12.0, 10.0), 12.2, TextWeight::Normal, true, false);
                    }
                    let note_caret = caret_cell.get().map(|b| {
                        let b = crate::text_caret::clamp_caret(&ed_body, b);
                        ed_body[..b].encode_utf16().count()
                    });
                    if let Some(pos) = c.draw_editable_text_at(
                        &ed_body,
                        if ed_focus_body { &ime_preedit } else { "" },
                        "点击此处自由输入便签内容...",
                        f2_box.inset(12.0, 10.0),
                        12.2,
                        TextWeight::Normal,
                        fg,
                        muted,
                        theme.accent,
                        ed_focus_body,
                        true,
                        false,
                        ed_focus_body && select_all,
                        note_caret,
                    ) {
                        ime_caret = Some(pos);
                    }
                    hits.push(Hit {
                        rect: f2_box,
                        kind: OverlayHitKind::EditorFocusField(true),
                    });

                    c.draw_text(
                        "Tab 切换输入框 | Ctrl+A 全选 | Ctrl+V 粘贴 | Ctrl+Enter 保存",
                        RectF::new(inner_x, f2_box.bottom() + 6.0, inner_w, 16.0),
                        10.2,
                        TextWeight::Normal,
                        muted.with_alpha(0.75),
                        TextAlign::Left,
                    );
                }

                // Bottom Action Bar
                let foot_y = panel.bottom() - 44.0;
                if matches!(kind.as_str(), "note" | "todo") {
                    let style_y = foot_y - 40.0;
                    let mut x = inner_x;
                    for (label, family) in [("雅黑", "Microsoft YaHei UI"), ("系统", "Segoe UI"), ("等宽", "Consolas")] {
                        let button = RectF::new(x, style_y, 56.0, 26.0);
                        draw_pill_button(c, button, label, ed_font_family == family,
                            hover_pos.is_some_and(|(hx,hy)| button.contains(hx,hy)), theme);
                        hits.push(Hit { rect: button, kind: OverlayHitKind::EditorFontFamily(family) });
                        x += 62.0;
                    }
                    for (label, delta) in [("−", -1.0), ("+", 1.0)] {
                        let button = RectF::new(x, style_y, 26.0, 26.0);
                        draw_pill_button(c, button, label, false, hover_pos.is_some_and(|(hx,hy)| button.contains(hx,hy)), theme);
                        hits.push(Hit { rect: button, kind: OverlayHitKind::EditorFontSize(delta) });
                        x += 32.0;
                        if delta < 0.0 {
                            c.draw_text(&format!("{ed_font_size:.0}"), RectF::new(x, style_y, 28.0, 26.0), 12.0, TextWeight::Medium, fg, TextAlign::Center);
                            x += 34.0;
                        }
                    }
                    let bold = RectF::new(x + 4.0, style_y, 56.0, 26.0);
                    draw_pill_button(c, bold, "加粗", ed_font_bold, hover_pos.is_some_and(|(hx,hy)| bold.contains(hx,hy)), theme);
                    hits.push(Hit { rect: bold, kind: OverlayHitKind::EditorFontBold });
                }
                if kind == "note" {
                    let clr_r = RectF::new(inner_x, foot_y, 78.0, 30.0);
                    let hov_clr = hover_pos.is_some_and(|(hx, hy)| clr_r.contains(hx, hy));
                    draw_pill_button(c, clr_r, "清空内容", false, hov_clr, theme);
                    hits.push(Hit { rect: clr_r, kind: OverlayHitKind::EditorClearBody });
                } else if kind == "todo" && todo_items.iter().any(|t| t.done) {
                    let clr_r = RectF::new(inner_x, foot_y, 92.0, 30.0);
                    let hov_clr = hover_pos.is_some_and(|(hx, hy)| clr_r.contains(hx, hy));
                    draw_pill_button(c, clr_r, "清理已完成", false, hov_clr, theme);
                    hits.push(Hit { rect: clr_r, kind: OverlayHitKind::TodoClearDone });
                }
                let cancel_r = RectF::new(panel.right() - 196.0, foot_y, 76.0, 30.0);
                let save_r = RectF::new(panel.right() - 112.0, foot_y, 92.0, 30.0);
                let hov_can = hover_pos.is_some_and(|(hx, hy)| cancel_r.contains(hx, hy));
                let hov_sav = hover_pos.is_some_and(|(hx, hy)| save_r.contains(hx, hy));
                draw_pill_button(c, cancel_r, "取消", false, hov_can, theme);
                draw_pill_button(
                    c,
                    save_r,
                    if kind == "weather" { "保存并刷新" } else { "完成保存" },
                    true,
                    hov_sav,
                    theme,
                );
                hits.push(Hit { rect: cancel_r, kind: OverlayHitKind::Close });
                hits.push(Hit { rect: save_r, kind: OverlayHitKind::EditorSave });
            }
            ActiveOverlay::RelayEditor { relay_id } => {
                let panel = RectF::new(8.0, 8.0, w as f32 - 16.0, h as f32 - 16.0);
                c.draw_liquid_glass(panel, 22.0, theme, true);
                let fg = theme.text;
                let muted = theme.text_muted;
                let inner_x = panel.x + 20.0;
                let inner_w = panel.w - 40.0;

                let header = if relay_id.is_some() {
                    "编辑 API 中转站 / 余额源"
                } else {
                    "添加 API 中转站 / 官方余额源"
                };
                c.draw_text(
                    header,
                    RectF::new(inner_x, panel.y + 14.0, inner_w - 36.0, 24.0),
                    15.0,
                    TextWeight::Bold,
                    fg,
                    TextAlign::Left,
                );
                let close_r = RectF::new(panel.right() - 42.0, panel.y + 13.0, 26.0, 26.0);
                let hov_close = hover_pos.is_some_and(|(hx, hy)| close_r.contains(hx, hy));
                c.fill_circle(
                    close_r.cx(),
                    close_r.cy(),
                    11.0,
                    if hov_close { theme.danger } else { theme.surface_card_hover },
                );
                c.draw_text(
                    "×",
                    close_r,
                    13.0,
                    TextWeight::Bold,
                    if hov_close { Color::rgba(1.0, 1.0, 1.0, 0.98) } else { muted },
                    TextAlign::Center,
                );
                hits.push(Hit { rect: close_r, kind: OverlayHitKind::Close });

                // Quick preset pills
                c.draw_text(
                    "快捷填充常用平台（或直接填写任意 New-API / One-API / Sub2API 地址）",
                    RectF::new(inner_x, panel.y + 44.0, inner_w, 16.0),
                    10.5,
                    TextWeight::Normal,
                    muted,
                    TextAlign::Left,
                );
                let presets: &[(&str, &str, &str)] = &[
                    ("New-API 中转", "我的中转站", "https://"),
                    ("DeepSeek", "DeepSeek 官方", "https://api.deepseek.com"),
                    ("硅基流动", "硅基流动", "https://api.siliconflow.cn"),
                    ("OpenRouter", "OpenRouter", "https://openrouter.ai"),
                    ("Kimi", "Moonshot Kimi", "https://api.moonshot.cn"),
                ];
                let mut px = inner_x;
                let py = panel.y + 66.0;
                for &(lbl, pname, purl) in presets {
                    let pw = (lbl.chars().count() as f32 * 9.5 + 18.0).clamp(54.0, 112.0);
                    let pr = RectF::new(px, py, pw, 24.0);
                    let active_p = relay_url.trim().eq_ignore_ascii_case(purl) && purl != "https://";
                    let hov = hover_pos.is_some_and(|(hx, hy)| pr.contains(hx, hy));
                    draw_pill_button(c, pr, lbl, active_p, hov, theme);
                    hits.push(Hit {
                        rect: pr,
                        kind: OverlayHitKind::RelayApplyPreset(pname, purl),
                    });
                    px += pw + 6.0;
                }

                // Field 0: Name
                let y0 = py + 34.0;
                c.draw_text("显示名称", RectF::new(inner_x, y0, inner_w, 16.0), 11.0, TextWeight::SemiBold, muted, TextAlign::Left);
                let b0 = RectF::new(inner_x, y0 + 20.0, inner_w, 32.0);
                c.fill_rounded_rect(b0, 10.0, theme.input_bg);
                c.stroke_rounded_rect(b0, 10.0, if relay_focus == 0 { theme.accent } else { theme.glass_divider }, if relay_focus == 0 { 1.5 } else { 0.9 });
                if relay_focus == 0 {
                    resolve_caret(c, &relay_name, b0.inset(12.0, 0.0), 12.2, TextWeight::Medium, false, true);
                }
                let relay_name_caret = caret_cell.get().map(|b| {
                    let b = crate::text_caret::clamp_caret(&relay_name, b);
                    relay_name[..b].encode_utf16().count()
                });
                if let Some(pos) = c.draw_editable_text_at(
                    &relay_name,
                    if relay_focus == 0 { &ime_preedit } else { "" },
                    "例如：我的 New-API 中转",
                    b0.inset(12.0, 0.0),
                    12.2,
                    TextWeight::Medium,
                    fg,
                    muted,
                    theme.accent,
                    relay_focus == 0,
                    false,
                    true,
                    relay_focus == 0 && select_all,
                    relay_name_caret,
                ) {
                    ime_caret = Some(pos);
                }
                hits.push(Hit { rect: b0, kind: OverlayHitKind::RelayFocusField(0) });

                // Field 1: Base URL
                let y1 = b0.bottom() + 12.0;
                c.draw_text("接口地址 Base URL（支持粘贴完整 https://域名 或 /v1）", RectF::new(inner_x, y1, inner_w, 16.0), 11.0, TextWeight::SemiBold, muted, TextAlign::Left);
                let b1 = RectF::new(inner_x, y1 + 20.0, inner_w, 32.0);
                c.fill_rounded_rect(b1, 10.0, theme.input_bg);
                c.stroke_rounded_rect(b1, 10.0, if relay_focus == 1 { theme.accent } else { theme.glass_divider }, if relay_focus == 1 { 1.5 } else { 0.9 });
                if relay_focus == 1 {
                    resolve_caret(c, &relay_url, b1.inset(12.0, 0.0), 12.0, TextWeight::Medium, false, true);
                }
                let relay_url_caret = caret_cell.get().map(|b| {
                    let b = crate::text_caret::clamp_caret(&relay_url, b);
                    relay_url[..b].encode_utf16().count()
                });
                if let Some(pos) = c.draw_editable_text_at(
                    &relay_url,
                    if relay_focus == 1 { &ime_preedit } else { "" },
                    "https://api.example.com",
                    b1.inset(12.0, 0.0),
                    12.0,
                    TextWeight::Medium,
                    fg,
                    muted,
                    theme.accent,
                    relay_focus == 1,
                    false,
                    true,
                    relay_focus == 1 && select_all,
                    relay_url_caret,
                ) {
                    ime_caret = Some(pos);
                }
                hits.push(Hit { rect: b1, kind: OverlayHitKind::RelayFocusField(1) });

                // Field 2: API Key (masked by default + show/hide toggle)
                let y2 = b1.bottom() + 12.0;
                c.draw_text("API Key（支持 Ctrl+V 粘贴，仅保存在本机 config.json）", RectF::new(inner_x, y2, inner_w - 64.0, 16.0), 11.0, TextWeight::SemiBold, muted, TextAlign::Left);
                let mask_r = RectF::new(inner_x + inner_w - 58.0, y2 - 2.0, 58.0, 20.0);
                draw_pill_button(c, mask_r, if relay_show_key { "隐藏" } else { "显示" }, false, hover_pos.is_some_and(|(hx, hy)| mask_r.contains(hx, hy)), theme);
                hits.push(Hit { rect: mask_r, kind: OverlayHitKind::RelayToggleMask });

                let b2 = RectF::new(inner_x, y2 + 20.0, inner_w, 32.0);
                c.fill_rounded_rect(b2, 10.0, theme.input_bg);
                c.stroke_rounded_rect(b2, 10.0, if relay_focus == 2 { theme.accent } else { theme.glass_divider }, if relay_focus == 2 { 1.5 } else { 0.9 });
                let key_committed = if relay_key.is_empty() || relay_show_key {
                    relay_key.clone()
                } else {
                    let chars: Vec<char> = relay_key.chars().collect();
                    if chars.len() <= 8 {
                        "*".repeat(chars.len())
                    } else {
                        let head: String = chars[..4].iter().collect();
                        let tail: String = chars[chars.len() - 4..].iter().collect();
                        format!("{head}••••••••{tail}")
                    }
                };
                if relay_focus == 2 {
                    resolve_caret(c, &key_committed, b2.inset(12.0, 0.0), 12.0, TextWeight::Medium, false, true);
                }
                let relay_key_caret = caret_cell.get().map(|b| {
                    let b = crate::text_caret::clamp_caret(&key_committed, b);
                    key_committed[..b].encode_utf16().count()
                });
                if let Some(pos) = c.draw_editable_text_at(
                    &key_committed,
                    if relay_focus == 2 { &ime_preedit } else { "" },
                    "sk-...",
                    b2.inset(12.0, 0.0),
                    12.0,
                    TextWeight::Medium,
                    fg,
                    muted,
                    theme.accent,
                    relay_focus == 2,
                    false,
                    true,
                    relay_focus == 2 && select_all,
                    relay_key_caret,
                ) {
                    ime_caret = Some(pos);
                }
                hits.push(Hit { rect: b2, kind: OverlayHitKind::RelayFocusField(2) });

                if let Some((msg, until)) = &self.status_toast {
                    if Instant::now() < *until {
                        c.draw_text(msg, RectF::new(inner_x, b2.bottom() + 8.0, inner_w, 16.0), 11.0, TextWeight::SemiBold, theme.danger, TextAlign::Left);
                    }
                } else {
                    c.draw_text(
                        "Tab 切换输入框 | Ctrl+V 直接粘贴 | 自动兼容 One-API / New-API / DeepSeek / 硅基流动 / OpenRouter",
                        RectF::new(inner_x, b2.bottom() + 8.0, inner_w, 16.0),
                        10.0,
                        TextWeight::Normal,
                        muted.with_alpha(0.8),
                        TextAlign::Left,
                    );
                }

                let foot_y = panel.bottom() - 44.0;
                let cancel_r = RectF::new(panel.right() - 216.0, foot_y, 76.0, 30.0);
                let save_r = RectF::new(panel.right() - 132.0, foot_y, 112.0, 30.0);
                draw_pill_button(c, cancel_r, "取消", false, hover_pos.is_some_and(|(hx, hy)| cancel_r.contains(hx, hy)), theme);
                draw_pill_button(c, save_r, "保存并查余额", true, hover_pos.is_some_and(|(hx, hy)| save_r.contains(hx, hy)), theme);
                hits.push(Hit { rect: cancel_r, kind: OverlayHitKind::Close });
                hits.push(Hit { rect: save_r, kind: OverlayHitKind::RelaySave });
            }
        });

        if caret_resolved.get() {
            self.caret = caret_cell.get();
        }
        if let Some((cx, cy, lh)) = ime_caret {
            self.win.set_ime_caret(cx, cy, lh);
        } else {
            self.win.clear_ime_caret();
        }
        self.app_ctx_menu = app_ctx_menu;
        self.hits = hits;
        self.right_hits = right_hits;
        self.cat_right_hits = cat_right_hits;
        self.dirty = false;
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    fn selected_todo() -> OverlayHost {
        let mut host = OverlayHost::new(1280, 720).unwrap();
        host.open_widget_editor(&WidgetItemConfig {
            kind: "todo".into(),
            subtitle: "! 原来的待办".into(),
            checked_mask: 1,
            ..Default::default()
        });
        assert!(host.todo.edit(0));
        host.select_all = true;
        host
    }

    fn send(host: &mut OverlayHost, events: Vec<WindowEvent>) {
        let mut actions = Vec::new();
        host.process_events(events, &MacDeskConfig::default(), &AppSnapshot::default(), &mut actions);
        assert!(actions.is_empty());
    }

    #[test]
    fn ime_cancellation_preserves_text_and_commit_replaces_it_once() {
        let mut host = selected_todo();
        send(&mut host, vec![WindowEvent::ImePreedit("xin".into())]);
        assert_eq!(host.ime_preedit, "xin");
        assert_eq!(host.todo.input, "原来的待办");
        send(&mut host, vec![WindowEvent::ImePreedit(String::new())]);
        assert!(host.ime_preedit.is_empty() && host.select_all);
        assert_eq!(host.todo.input, "原来的待办");
        send(
            &mut host,
            vec![
                WindowEvent::ImePreedit("xin".into()),
                WindowEvent::KeyDown { vk: 0x0D },
                WindowEvent::ImeCommit("新".into()),
                WindowEvent::ImePreedit(String::new()),
                WindowEvent::ImeCommit("待办".into()),
            ],
        );
        assert!(host.ime_preedit.is_empty() && !host.select_all);
        assert!(host.todo.commit());
        assert_eq!(serialize_todo_lines(&host.todo.items), ("! 新待办".into(), 1));
    }

    #[test]
    fn unusable_paste_keeps_selection_until_valid_text_arrives() {
        let mut host = selected_todo();
        for text in ["", "  ", "\r\n", "\0\t"] {
            host.paste_text(text);
            assert!(host.select_all);
            assert_eq!(host.todo.input, "原来的待办");
        }
        host.paste_text(&format!("替换\r\n{}", "🌿".repeat(70)));
        assert!(!host.select_all);
        assert_eq!(host.todo.input, format!("替换{}", "🌿".repeat(62)));
        host.push_text_into_active_input("满");
        assert_eq!(host.todo.input.chars().count(), 64);
    }

    #[test]
    fn paste_keeps_note_line_breaks_and_replaces_default_url_prefix() {
        let mut host = OverlayHost::new(1280, 720).unwrap();
        host.open_widget_editor(&WidgetItemConfig {
            kind: "note".into(),
            ..Default::default()
        });
        host.paste_text("甲\r\n乙\r丙");
        assert_eq!(host.ed_body, "甲\n乙\n丙");
        host.open_relay_editor(None);
        host.relay_focus = 1;
        host.relay_url = "https://".into();
        host.paste_text("  https://example.com/  ");
        assert_eq!(host.relay_url, "https://example.com/");
    }
}
