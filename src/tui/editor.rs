use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone)]
struct Paste {
    start: usize,
    end: usize,
    original: String,
}

#[derive(Clone, Default)]
struct Snapshot {
    text: String,
    cursor: usize,
    pastes: Vec<Paste>,
    number: usize,
}

#[derive(Default)]
pub struct Editor {
    pub text: String,
    pub cursor: usize,
    history: Vec<Snapshot>,
    pastes: Vec<Paste>,
    number: usize,
    recalled: Option<usize>,
    draft: Snapshot,
    pub top: usize,
}

pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

pub fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut out = String::new();
    for g in text.graphemes(true) {
        if used + g.width() >= width {
            break;
        }
        used += g.width();
        out.push_str(g);
    }
    out.push('…');
    out
}

#[derive(Debug)]
pub struct Line {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

// Byte offsets refer to the original input; tabs occupy four display cells.
pub fn wrap(text: &str, width: usize) -> Vec<Line> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut row = Line {
        text: String::new(),
        start: 0,
        end: 0,
    };
    let mut col = 0;
    for (i, g) in text.grapheme_indices(true) {
        let g_width = if g == "\t" { 4 } else { g.width() };
        if g == "\n" || (col > 0 && col + g_width > width) {
            row.end = i;
            rows.push(row);
            row = Line {
                text: String::new(),
                start: i + usize::from(g == "\n"),
                end: i,
            };
            col = 0;
            if g == "\n" {
                continue;
            }
        }
        if g == "\t" {
            row.text.push_str("    ");
        } else {
            row.text.push_str(g);
        }
        col += g_width;
    }
    row.end = text.len();
    rows.push(row);
    rows
}

impl Editor {
    pub fn insert(&mut self, text: &str) {
        let text = clean(text);
        self.text.insert_str(self.cursor, &text);
        for p in &mut self.pastes {
            if p.start >= self.cursor {
                p.start += text.len();
                p.end += text.len();
            }
        }
        let target = self.cursor + text.len();
        // The end of the draft is always a grapheme boundary. Don't walk a
        // long draft again for every appended key.
        if target == self.text.len() {
            self.cursor = target;
            return;
        }
        self.cursor = self
            .text
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .find(|&i| i >= target)
            .unwrap_or(self.text.len());
        self.snap_forward();
    }
    pub fn paste(&mut self, text: &str) {
        let text = clean(text);
        let lines = 1 + text.bytes().filter(|&b| b == b'\n').count();
        let chars = text.chars().count();
        if lines <= 5 && chars <= 800 {
            self.insert(&text);
            return;
        }
        self.number += 1;
        let units = if lines > 1 {
            format!("{lines} lines")
        } else {
            format!("{chars} chars")
        };
        let label = format!(
            "[Pasted #{} · {} · {}]",
            self.number,
            units,
            fit(text.lines().next().unwrap_or(""), 32)
        );
        let start = self.cursor;
        self.insert(&label);
        self.pastes.push(Paste {
            start,
            end: start + label.len(),
            original: text,
        });
        self.pastes.sort_by_key(|p| p.start);
    }
    pub fn has_pastes(&self) -> bool {
        !self.pastes.is_empty()
    }
    pub fn is_plain(&self, start: usize) -> bool {
        !self
            .pastes
            .iter()
            .any(|p| start < p.end && self.cursor > p.start)
    }
    fn remove(&mut self, start: usize, end: usize) {
        self.text.drain(start..end);
        self.pastes.retain_mut(|p| {
            if p.start < end && p.end > start {
                return false;
            }
            if p.start >= end {
                p.start -= end - start;
                p.end -= end - start;
            }
            true
        });
    }
    pub fn replace(&mut self, start: usize, text: &str) {
        self.remove(start, self.cursor);
        self.cursor = start;
        self.insert(text);
    }
    fn prev(&self) -> usize {
        if let Some(p) = self.pastes.iter().find(|p| p.end == self.cursor) {
            return p.start;
        }
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    fn next(&self) -> usize {
        if let Some(p) = self.pastes.iter().find(|p| p.start == self.cursor) {
            return p.end;
        }
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }
    fn snap_forward(&mut self) {
        if let Some(p) = self
            .pastes
            .iter()
            .find(|p| p.start < self.cursor && self.cursor < p.end)
        {
            self.cursor = p.end;
        }
    }
    pub fn left(&mut self) {
        self.cursor = self.prev();
    }
    pub fn right(&mut self) {
        self.cursor = self.next();
    }
    pub fn backspace(&mut self) {
        let at = self.prev();
        self.remove(at, self.cursor);
        self.cursor = at;
    }
    pub fn delete(&mut self) {
        self.remove(self.cursor, self.next());
    }
    pub fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
    }
    pub fn end(&mut self) {
        self.cursor += self.text[self.cursor..]
            .find('\n')
            .unwrap_or(self.text.len() - self.cursor);
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.pastes.clear();
        self.number = 0;
        self.cursor = 0;
        self.top = 0;
        self.recalled = None;
    }
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            pastes: self.pastes.clone(),
            number: self.number,
        }
    }
    fn restore(&mut self, s: Snapshot) {
        self.text = s.text;
        self.cursor = s.cursor;
        self.pastes = s.pastes;
        self.number = s.number;
    }
    pub fn restore_history<'a>(&mut self, prompts: impl Iterator<Item = &'a str>) {
        self.history.clear();
        self.recalled = None;
        self.draft = Snapshot::default();
        for prompt in prompts {
            self.remember(prompt);
        }
    }
    pub fn remember(&mut self, text: &str) {
        if !text.trim().is_empty() {
            let mut restored = Self::default();
            restored.paste(text);
            self.history.push(restored.snapshot());
        }
    }
    fn expanded(&self) -> String {
        let mut text = self.text.clone();
        for p in self.pastes.iter().rev() {
            text.replace_range(p.start..p.end, &p.original);
        }
        text
    }
    pub fn restore_queued(&mut self, queued: impl Iterator<Item = String>) {
        let Some(mut text) = join_queued(queued) else {
            return;
        };
        if !self.text.is_empty() {
            text.push_str("\n\n");
            text.push_str(&self.expanded());
        }
        self.clear();
        self.draft = Snapshot::default();
        self.cursor = text.len();
        self.text = text;
    }
    pub fn take(&mut self) -> String {
        let text = self.expanded();
        if !text.trim().is_empty() {
            self.history.push(self.snapshot());
        }
        self.clear();
        text
    }
    pub fn position(&self, rows: &[Line]) -> (usize, usize) {
        let row = rows
            .partition_point(|r| r.start <= self.cursor)
            .saturating_sub(1);
        let col = self.text[rows[row].start..self.cursor]
            .replace('\t', "    ")
            .width();
        (row, col)
    }
    pub fn vertical(&mut self, width: usize, up: bool) {
        let rows = wrap(&self.text, width);
        let (row, col) = self.position(&rows);
        let target = if up {
            row.checked_sub(1)
        } else {
            (row + 1 < rows.len()).then_some(row + 1)
        };
        if let Some(target) = target {
            let line = &rows[target];
            let mut used = 0;
            self.cursor = line.start;
            for g in self.text[line.start..line.end].graphemes(true) {
                let w = if g == "\t" { 4 } else { g.width() };
                if used + w > col {
                    break;
                }
                used += w;
                self.cursor += g.len();
            }
            self.snap_forward();
        } else {
            self.recall(width, up);
        }
    }
    fn recall(&mut self, width: usize, up: bool) {
        let len = self.history.len();
        let index = self.recalled.unwrap_or(len);
        if up && index == 0 || !up && index == len {
            return;
        }
        if self.recalled.is_none() {
            self.draft = self.snapshot();
        }
        let next = if up { index - 1 } else { index + 1 };
        if next == len {
            self.restore(self.draft.clone());
            self.recalled = None;
        } else {
            self.restore(self.history[next].clone());
            if up {
                let rows = wrap(&self.text, width);
                self.cursor = if rows.len() == 1 {
                    self.text.len()
                } else {
                    rows[0].start
                };
            } else {
                self.cursor = self.text.len();
            }
            self.recalled = Some(next);
        }
    }
}

pub(super) fn join_queued(mut queued: impl Iterator<Item = String>) -> Option<String> {
    let mut text = queued.next()?;
    for message in queued {
        text.push_str("\n\n");
        text.push_str(&message);
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restore_queued_replaces_expanded_draft_without_recording_history() {
        let mut e = Editor::default();
        e.remember("previous");
        let payload = "文字\n".repeat(6);
        e.insert("draft ");
        e.paste(&payload);
        e.left();
        e.restore_queued(["one".into(), "two".into()].into_iter());
        assert_eq!(e.text, format!("one\n\ntwo\n\ndraft {payload}"));
        assert_eq!(e.cursor, e.text.len());
        assert!(!e.has_pastes());
        assert_eq!(e.history.len(), 1);

        e.clear();
        e.restore_queued(std::iter::once("alone".into()));
        assert_eq!(e.text, "alone");
        e.left();
        e.restore_queued(std::iter::empty());
        assert_eq!(e.cursor, 4);
    }
    #[test]
    fn graphemes_and_history() {
        let mut e = Editor::default();
        e.insert("a👩‍💻e\u{301}中文");
        e.left();
        e.left();
        e.backspace();
        assert_eq!(e.text, "a👩‍💻中文");
        e.backspace();
        assert_eq!(e.take(), "a中文");
        e.insert("draft");
        e.vertical(20, true);
        assert_eq!(e.text, "a中文");
        e.vertical(20, false);
        assert_eq!(e.text, "draft");
    }
    #[test]
    fn long_paste_atomic_and_history_expands_exactly() {
        let payload = "line 中文\n".repeat(6);
        let mut e = Editor::default();
        e.insert("before ");
        e.paste(&payload);
        assert!(e.text.contains("[Pasted #1 · 7 lines"));
        e.left();
        assert_eq!(e.cursor, 7);
        e.right();
        e.insert("after");
        assert_eq!(e.take(), format!("before {payload}after"));
        e.vertical(80, true);
        assert!(e.text.contains("[Pasted #1"));
        for _ in 0..5 {
            e.backspace();
        }
        e.backspace();
        assert_eq!(e.text, "before ");
    }
    #[test]
    fn wrap_and_cursor() {
        let mut e = Editor::default();
        e.insert("ab中文\nx");
        let rows = wrap(&e.text, 4);
        assert_eq!(
            rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            ["ab中", "文", "x"]
        );
        assert_eq!(e.position(&rows), (2, 1));
        assert_eq!(fit("中文ab", 4), "中…");
    }
}
