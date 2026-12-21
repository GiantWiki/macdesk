#[derive(Debug, Clone, Default)]
struct Line {
    start: i64,
    text: String,
    translation: Option<String>,
    // Time in milliseconds and UTF-16 end position, as used by DirectWrite.
    words: Vec<(i64, usize)>,
}

#[derive(Debug, Clone)]
pub struct Lyrics {
    lines: Vec<Line>,
}

fn timed_text(raw: &str, offset: i64) -> (String, Vec<(i64, usize)>) {
    let mut text = String::new();
    let mut words = Vec::new();
    let mut units = 0;
    for (index, part) in raw.split('<').enumerate() {
        if index > 0 {
            if let Some((time, content)) = part
                .split_once('>')
                .and_then(|(stamp, rest)| timestamp_ms(stamp).map(|t| (t, rest)))
            {
                text.push_str(content);
                units += content.encode_utf16().count();
                if !content.is_empty() {
                    words.push((time - offset, units));
                }
                continue;
            }
            text.push('<');
            units += 1;
        }
        text.push_str(part);
        units += part.encode_utf16().count();
    }
    if !words.windows(2).all(|w| w[0].0 <= w[1].0) {
        words.clear();
    }
    (text, words)
}

impl Lyrics {
    pub fn parse(input: &str) -> Option<Self> {
        let mut rows = Vec::new();
        let mut expanded_bytes = 0usize;
        let mut offset = 0i64;
        for raw in input.trim_start_matches('\u{feff}').lines() {
            let mut remaining = raw.trim();
            if let Some(value) = remaining
                .strip_prefix("[offset:")
                .and_then(|s| s.strip_suffix(']'))
            {
                offset = value.trim().parse::<i32>().map(i64::from).unwrap_or(0);
                continue;
            }
            let mut times = Vec::new();
            while let Some((stamp, rest)) =
                remaining.strip_prefix('[').and_then(|s| s.split_once(']'))
            {
                let Some(ms) = timestamp_ms(stamp) else { break };
                times.push(ms);
                remaining = rest;
            }
            // Repeated timestamps must not multiply a single long line without limit.
            expanded_bytes = expanded_bytes.checked_add(remaining.len().checked_mul(times.len())?)?;
            if expanded_bytes > 4 * 1024 * 1024 || rows.len() + times.len() > 65536 {
                return None;
            }
            for ms in times {
                rows.push((ms, remaining.trim()));
            }
        }
        rows.sort_by_key(|r| r.0);
        let mut lines: Vec<Line> = Vec::new();
        for (ms, raw) in rows {
            let start = ms - offset;
            let (text, words) = timed_text(raw, offset);
            if let Some(prev) = lines.last_mut().filter(|l| l.start == start) {
                if text.is_empty() {
                    continue;
                }
                if prev.text.is_empty() || (prev.words.is_empty() && !words.is_empty()) {
                    if !prev.text.is_empty() && text != prev.text {
                        prev.translation = Some(std::mem::take(&mut prev.text));
                    }
                    prev.text = text;
                    prev.words = words;
                } else if prev.text != text && prev.translation.is_none() {
                    prev.translation = Some(text);
                }
            } else {
                lines.push(Line {
                    start,
                    text,
                    words,
                    translation: None,
                });
            }
        }
        lines
            .iter()
            .any(|l| !l.text.is_empty())
            .then_some(Self { lines })
    }

    fn index(&self, seconds: f64) -> usize {
        let ms = (seconds * 1000.0).round() as i64;
        self.lines.partition_point(|l| l.start <= ms)
    }

    fn current(&self, seconds: f64) -> Option<&Line> {
        self.lines.get(self.index(seconds).checked_sub(1)?)
    }

    pub fn line_at(&self, seconds: f64) -> Option<&str> {
        Some(&self.current(seconds)?.text)
    }

    pub fn following_line(&self, seconds: f64) -> Option<&str> {
        self.current(seconds)?;
        self.lines.get(self.index(seconds)).map(|line| line.text.as_str()).filter(|t| !t.is_empty())
    }

    pub fn translation_at(&self, seconds: f64) -> Option<&str> {
        self.current(seconds)?.translation.as_deref()
    }

    pub fn highlighted_units(&self, seconds: f64) -> Option<usize> {
        let words = &self.current(seconds)?.words;
        if words.is_empty() {
            return None;
        }
        let n = words.partition_point(|w| w.0 <= (seconds * 1000.0).round() as i64);
        Some(if n == 0 { 0 } else { words[n - 1].1 })
    }

    pub fn next_line_time(&self, seconds: f64) -> Option<f64> {
        self.lines
            .get(self.index(seconds))
            .map(|l| l.start as f64 / 1000.0)
    }

    pub fn next_cue_time(&self, seconds: f64) -> Option<f64> {
        let next = self.next_line_time(seconds);
        if let Some(line) = self.current(seconds) {
            let n = line
                .words
                .partition_point(|w| w.0 <= (seconds * 1000.0).round() as i64);
            if let Some((time, _)) = line.words.get(n) {
                let t = *time as f64 / 1000.0;
                return Some(next.map_or(t, |end| end.min(t)));
            }
        }
        next
    }
}

fn timestamp_ms(stamp: &str) -> Option<i64> {
    let (minute, second) = stamp.split_once(':')?;
    let minute = minute.parse::<u16>().ok()?;
    let second = second.parse::<f64>().ok()?;
    if !(0.0..60.0).contains(&second) {
        return None;
    }
    Some(i64::from(minute) * 60_000 + (second * 1000.0).round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_bilingual_cues_seek_and_preserve_utf16_boundaries() {
        let l = Lyrics::parse(
            "[00:01]译文\n[00:01]<00:01>星🌟<00:01.50>光<00:02>\n[00:02]a < b\n[offset:100]",
        )
        .unwrap();
        assert_eq!(l.line_at(1.4), Some("星🌟光"));
        assert_eq!(l.translation_at(1.0), Some("译文"));
        assert_eq!(l.next_cue_time(1.0), Some(1.4));
        assert_eq!(l.highlighted_units(1.4), Some(4));
        assert_eq!(l.highlighted_units(0.9), Some(3));
        assert_eq!(l.line_at(2.0), Some("a < b"));
        assert_eq!(l.translation_at(2.0), None);
        assert_eq!(l.highlighted_units(2.0), None);
    }

    #[test]
    fn handles_offsets_repeated_tags_and_instrumental_breaks() {
        let lyrics =
            Lyrics::parse("\u{feff}[00:01.00][00:03.50]歌词\n[00:02.00]\n[offset:100]").unwrap();
        assert_eq!(lyrics.line_at(0.8), None);
        assert_eq!(lyrics.line_at(0.9), Some("歌词"));
        assert_eq!(lyrics.line_at(1.9), Some(""));
        assert_eq!(lyrics.next_line_time(1.9), Some(3.4));
        assert_eq!(lyrics.next_line_time(3.4), None);
        assert_eq!(lyrics.line_at(3.4), Some("歌词"));
        assert!(Lyrics::parse("[ar:Artist]\nNo timestamps").is_none());
    }
}

#[test]
fn next_line_does_not_invent_a_translation_or_a_word_clock() {
    let l = Lyrics::parse("[00:02]春天🌱\n[00:05]Summer\n[00:08]秋天").unwrap();
    assert_eq!(l.following_line(1.0), None);
    assert_eq!(l.following_line(5.0), Some("秋天"));
    assert_eq!(l.following_line(2.0), Some("Summer"));
    assert_eq!(l.following_line(9.0), None);
    assert_eq!(l.highlighted_units(3.0), None);
}
