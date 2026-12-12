// The on-disk format is one line per task and one completion bit per line.
pub(crate) const CAPACITY: usize = u32::BITS as usize;
pub(super) const VISIBLE_ROWS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TodoLine {
    pub text: String,
    pub important: bool,
    pub done: bool,
}

pub(super) fn parse_todo_lines(subtitle: &str, checked_mask: u32) -> Vec<TodoLine> {
    subtitle
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, raw)| {
            let marked = raw
                .strip_prefix('!')
                .or_else(|| raw.strip_prefix("！ "))
                .map(str::trim)
                .filter(|text| !text.is_empty());
            let text = marked.unwrap_or_else(|| {
                raw.strip_prefix('\\')
                    .filter(|s| needs_escape(s))
                    .unwrap_or(raw)
            });
            TodoLine {
                text: text.to_owned(),
                important: marked.is_some(),
                done: i < CAPACITY && checked_mask & (1 << i) != 0,
            }
        })
        .collect()
}

fn needs_escape(text: &str) -> bool {
    // Escape only priority prefixes. Ordinary paths, including UNC paths, stay literal.
    let suffix = text.trim_start_matches('\\');
    suffix.starts_with('!') || suffix.starts_with("！ ")
}

pub(super) fn serialize_todo_lines(items: &[TodoLine]) -> (String, u32) {
    let mut lines = Vec::with_capacity(items.len());
    let mut mask = 0;
    // Preserve text from imported lists longer than the mask, without reusing bits.
    for item in items {
        let text = item.text.trim();
        if text.is_empty() {
            continue;
        }
        if item.done && lines.len() < CAPACITY {
            mask |= 1 << lines.len();
        }
        let prefix = if item.important {
            "! "
        } else if needs_escape(text) {
            "\\"
        } else {
            ""
        };
        lines.push(format!("{prefix}{text}"));
    }
    (lines.join("\n"), mask)
}

pub(crate) fn todo_delete_at(subtitle: &str, mask: u32, index: usize) -> (String, u32) {
    let mut items = parse_todo_lines(subtitle, mask);
    if index >= items.len() {
        return (subtitle.to_owned(), mask);
    }
    items.remove(index);
    serialize_todo_lines(&items)
}

pub(crate) fn todo_clear_done(subtitle: &str, mask: u32) -> (String, u32) {
    let mut items = parse_todo_lines(subtitle, mask);
    items.retain(|t| !t.done);
    serialize_todo_lines(&items)
}

#[derive(Default)]
pub(super) struct Editor {
    pub items: Vec<TodoLine>,
    pub input: String,
    pub important: bool,
    pub editing: Option<usize>,
    pub scroll: usize,
}

impl Editor {
    pub fn new(subtitle: &str, mask: u32) -> Self {
        Self {
            items: parse_todo_lines(subtitle, mask),
            ..Self::default()
        }
    }

    pub fn error(&self) -> Option<&'static str> {
        if self.editing.is_some() && self.input.trim().is_empty() {
            Some("待办内容不能为空，按 Esc 可取消修改")
        } else if self.editing.is_none()
            && self.items.len() >= CAPACITY
            && !self.input.trim().is_empty()
        {
            Some("清单已满，请先删除一项或清理已完成的待办")
        } else {
            None
        }
    }

    pub fn cancel(&mut self) {
        self.editing = None;
        self.input.clear();
        self.important = false;
    }

    pub fn commit(&mut self) -> bool {
        if self.error().is_some() {
            return false;
        }
        let text = self.input.trim();
        if let Some(index) = self.editing {
            let item = &mut self.items[index];
            item.text = text.to_owned();
            item.important = self.important;
        } else if !text.is_empty() {
            self.items.push(TodoLine {
                text: text.to_owned(),
                important: self.important,
                done: false,
            });
            self.scroll = self.items.len().saturating_sub(VISIBLE_ROWS);
        }
        self.cancel();
        true
    }

    pub fn edit(&mut self, index: usize) -> bool {
        if self.editing == Some(index) || index >= self.items.len() || !self.commit() {
            return false;
        }
        self.editing = Some(index);
        self.items[index].text.clone_into(&mut self.input);
        self.important = self.items[index].important;
        self.reveal(index);
        true
    }

    fn reveal(&mut self, index: usize) {
        self.scroll = self
            .scroll
            .clamp((index + 1).saturating_sub(VISIBLE_ROWS), index);
    }

    pub fn toggle_important(&mut self, index: usize) {
        if self.editing == Some(index) {
            self.important = !self.important;
        } else if let Some(item) = self.items.get_mut(index) {
            item.important = !item.important;
        }
    }

    pub fn move_by(&mut self, index: usize, delta: isize) {
        let target = index.saturating_add_signed(delta);
        if index >= self.items.len() || target >= self.items.len() || target == index {
            return;
        }
        if (target >= CAPACITY && self.items[index].done)
            || (index >= CAPACITY && self.items[target].done)
        {
            return;
        }
        self.items.swap(index, target);
        if self.editing == Some(index) {
            self.editing = Some(target);
        } else if self.editing == Some(target) {
            self.editing = Some(index);
        }
        self.reveal(target);
    }

    pub fn delete(&mut self, index: usize) {
        if index >= self.items.len() {
            return;
        }
        self.items.remove(index);
        if let Some(editing) = self.editing {
            if index == editing {
                self.cancel();
            } else if index < editing {
                self.editing = Some(editing - 1);
            }
        }
        self.scroll = self
            .scroll
            .min(self.items.len().saturating_sub(VISIBLE_ROWS));
    }

    pub fn clear_done(&mut self) {
        for index in (0..self.items.len()).rev() {
            if self.items[index].done {
                self.delete(index);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(n: usize) -> String {
        (1..=n)
            .map(|n| format!("待办{n}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn every_mask_bit_roundtrips_without_wrapping_or_truncation() {
        let text = lines(34);
        for i in 0..32 {
            let mask = 1u32 << i;
            let tasks = parse_todo_lines(&text, mask);
            assert_eq!(tasks.len(), 34);
            assert_eq!(tasks.iter().filter(|t| t.done).count(), 1);
            assert!(tasks[i].done);
            assert_eq!(serialize_todo_lines(&tasks), (text.clone(), mask));
        }
        let (remaining, mask) = todo_clear_done(&text, u32::MAX);
        assert_eq!(remaining, "待办33\n待办34");
        assert_eq!(mask, 0);
        assert_eq!(todo_delete_at(&text, 1, usize::MAX), (text, 1));
    }

    #[test]
    fn full_list_keeps_the_pending_task_until_there_is_room() {
        let mut editor = Editor::new(&lines(31), 1);
        editor.input = "最后一项".into();
        assert!(editor.commit());
        assert_eq!(editor.scroll, 32 - VISIBLE_ROWS);
        editor.input = "保留草稿".into();
        editor.important = true;
        assert!(!editor.commit());
        assert!(!editor.edit(3));
        assert_eq!(editor.input, "保留草稿");
        assert_eq!(editor.items.len(), 32);
        editor.clear_done();
        assert!(editor.commit());
        assert_eq!(editor.items[31].text, "保留草稿");
        assert!(editor.items[31].important);
        assert!(editor.edit(31));
        editor.input = "允许修改".into();
        assert!(editor.commit());
        assert_eq!(editor.items.len(), 32);
        assert_eq!(editor.items[31].text, "允许修改");
    }

    #[test]
    fn edit_tracks_the_same_item_through_reorder_cleanup_and_deletion() {
        let mut editor = Editor::new("甲\n乙\n! 丙\n丁\n戊", 0b00101);
        assert!(editor.edit(2));
        editor.input = "新丙".into();
        editor.move_by(2, 1);
        editor.move_by(4, -1);
        editor.delete(1);
        assert!(editor.commit());
        assert_eq!(
            serialize_todo_lines(&editor.items),
            ("甲\n丁\n戊\n! 新丙".into(), 0b1001)
        );
        assert!(editor.edit(2));
        editor.input = "下一个".into();
        editor.clear_done();
        assert_eq!(editor.editing, Some(1));
        assert!(editor.commit());
        assert_eq!(editor.items[1].text, "下一个");
        assert!(editor.edit(1));
        editor.delete(1);
        assert!(editor.commit());
        assert_eq!(editor.items.len(), 1);
    }

    #[test]
    fn switching_rows_applies_draft_and_escape_discards_only_current_edit() {
        let mut editor = Editor::new("A\nB", 2);
        assert!(editor.edit(0));
        editor.input = "修改 A".into();
        editor.toggle_important(0);
        assert!(editor.edit(1));
        editor.input.clear();
        assert!(!editor.commit());
        assert!(!editor.edit(0));
        editor.cancel();
        assert_eq!(
            serialize_todo_lines(&editor.items),
            ("! 修改 A\nB".into(), 2)
        );
    }

    #[test]
    fn priority_prefixes_and_literal_punctuation_survive_reload() {
        let old = parse_todo_lines("!急事\r\n\n！ 优先\n普通\n!", 2);
        assert!(old[0].important && old[1].important && old[1].done);
        assert_eq!(old[3].text, "!");
        let mut editor = Editor::default();
        for text in ["!原文", "！ 你好", "!", r"\!路径", r"\\server\share", "🌿"] {
            editor.input = text.into();
            assert!(editor.commit());
        }
        editor.items[1].done = true;
        let (text, mask) = serialize_todo_lines(&editor.items);
        assert_eq!(parse_todo_lines(&text, mask), editor.items);
        assert_eq!(
            parse_todo_lines(r"\\server\share", 0)[0].text,
            r"\\server\share"
        );
    }

    #[test]
    fn moving_across_mask_boundary_cannot_lose_checkmarks() {
        let mut editor = Editor::new(&lines(33), 1 << 31);
        editor.move_by(31, 1);
        editor.move_by(32, -1);
        assert!(editor.items[31].done);
        assert_eq!(editor.items[31].text, "待办32");
        editor.delete(0);
        assert_eq!(serialize_todo_lines(&editor.items).1, 1 << 30);
    }
}
