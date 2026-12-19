//! Caret helpers shared by every hand-drawn text field.
//!
//! The overlays edit plain `String`s, so a caret is just a byte index that must always sit on a
//! UTF-8 char boundary. These helpers keep that invariant and give the input fields real caret
//! editing (click to place, ←/→/Home/End, Delete) instead of append-only typing (issue #26, bug 2).

/// Largest valid caret position (end of `s`).
pub fn clamp_caret(s: &str, caret: usize) -> usize {
    let mut idx = caret.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Caret position moved one char to the left.
pub fn prev_boundary(s: &str, caret: usize) -> usize {
    let mut idx = clamp_caret(s, caret);
    if idx == 0 {
        return 0;
    }
    idx -= 1;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Caret position moved one char to the right.
pub fn next_boundary(s: &str, caret: usize) -> usize {
    let idx = clamp_caret(s, caret);
    if idx >= s.len() {
        return s.len();
    }
    let mut next = idx + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next.min(s.len())
}

/// Caret position moved one visual line up (multi-line notes).
pub fn line_up(s: &str, caret: usize) -> usize {
    let caret = clamp_caret(s, caret);
    let line_start = s[..caret].rfind('\n').map(|i| i + 1).unwrap_or(0);
    if line_start == 0 {
        return 0;
    }
    let column = s[line_start..caret].chars().count();
    let prev_start = s[..line_start - 1].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let target = s[prev_start..line_start - 1]
        .char_indices()
        .nth(column)
        .map(|(i, _)| prev_start + i)
        .unwrap_or(line_start - 1);
    clamp_caret(s, target)
}

/// Caret position moved one visual line down (multi-line notes).
pub fn line_down(s: &str, caret: usize) -> usize {
    let caret = clamp_caret(s, caret);
    let line_start = s[..caret].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let column = s[line_start..caret].chars().count();
    let Some(nl) = s[caret..].find('\n').map(|i| caret + i) else {
        return s.len();
    };
    let next_start = nl + 1;
    let next_end = s[next_start..]
        .find('\n')
        .map(|i| next_start + i)
        .unwrap_or(s.len());
    let target = s[next_start..next_end]
        .char_indices()
        .nth(column)
        .map(|(i, _)| next_start + i)
        .unwrap_or(next_end);
    clamp_caret(s, target)
}

/// Insert `text` at `caret` (replacing the whole field when `select_all` is set) and return the
/// caret position after the inserted text.
pub fn insert_at(s: &mut String, caret: usize, text: &str) -> usize {
    let caret = clamp_caret(s, caret);
    s.insert_str(caret, text);
    caret + text.len()
}

/// Remove the char before `caret`; returns the new caret (unchanged when already at the start).
pub fn backspace(s: &mut String, caret: usize) -> usize {
    let caret = clamp_caret(s, caret);
    if caret == 0 {
        return 0;
    }
    let prev = prev_boundary(s, caret);
    s.replace_range(prev..caret, "");
    prev
}

/// Remove the char after `caret`; returns the (unchanged) caret.
pub fn delete_forward(s: &mut String, caret: usize) -> usize {
    let caret = clamp_caret(s, caret);
    let next = next_boundary(s, caret);
    if next > caret {
        s.replace_range(caret..next, "");
    }
    caret
}

/// Nearest caret position for a horizontal click, given the x offset of every char boundary.
///
/// `boundaries` holds the x of the text start followed by the x after each char, so its length is
/// `chars + 1`. Returns a byte index.
pub fn caret_from_x(s: &str, boundaries: &[f32], x: f32) -> usize {
    if boundaries.len() < 2 {
        return s.len();
    }
    let mut best = 0usize;
    let mut best_dx = f32::MAX;
    for (i, bx) in boundaries.iter().enumerate() {
        let dx = (bx - x).abs();
        if dx < best_dx {
            best_dx = dx;
            best = i;
        }
    }
    // Index -> byte offset of that char boundary.
    s.char_indices()
        .map(|(byte, _)| byte)
        .chain(std::iter::once(s.len()))
        .nth(best)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_walks_utf8_boundaries() {
        let s = "启动台App";
        assert_eq!(prev_boundary(s, s.len()), "启动台Ap".len());
        assert_eq!(next_boundary(s, 0), "启".len());
        // A byte index in the middle of a multi-byte char snaps to its start.
        assert_eq!(clamp_caret(s, 1), 0);
        assert_eq!(clamp_caret(s, 4), 3);
    }

    #[test]
    fn insert_and_delete_respect_caret() {
        let mut s = String::from("启动台");
        let caret = insert_at(&mut s, "启".len(), "新");
        assert_eq!(s, "启新动台");
        assert_eq!(caret, "启新".len());

        let caret = backspace(&mut s, caret);
        assert_eq!(s, "启动台");
        assert_eq!(caret, "启".len());

        let caret = delete_forward(&mut s, caret);
        assert_eq!(s, "启台");
        assert_eq!(caret, "启".len());

        // Backspace at the start and Delete at the end are no-ops.
        assert_eq!(backspace(&mut s, 0), 0);
        assert_eq!(s, "启台");
        let end = s.len();
        assert_eq!(delete_forward(&mut s, end), end);
        assert_eq!(s, "启台");
    }

    #[test]
    fn line_moves_keep_the_column() {
        let s = "abc\ndefgh\nij";
        let caret = "abc\nde".len();
        let up = line_up(s, caret);
        assert_eq!(&s[..up], "ab");
        let down = line_down(s, up);
        assert_eq!(&s[..down], "abc\nde");
        assert_eq!(line_down(s, s.len()), s.len());
        assert_eq!(line_up(s, 0), 0);
    }

    #[test]
    fn click_picks_the_nearest_boundary() {
        let s = "abcd";
        let boundaries = [0.0, 10.0, 20.0, 30.0, 40.0];
        assert_eq!(caret_from_x(s, &boundaries, -5.0), 0);
        assert_eq!(caret_from_x(s, &boundaries, 12.0), 1);
        assert_eq!(caret_from_x(s, &boundaries, 29.0), 3);
        assert_eq!(caret_from_x(s, &boundaries, 999.0), 4);
        assert_eq!(caret_from_x("", &[], 10.0), 0);
    }
}