use serde::Serialize;
use std::path::{Path, PathBuf};

const MAX_LINES: usize = 200;
const MAX_BYTES: usize = 32 * 1024;
const BODY_BYTES: usize = MAX_BYTES - 32;

#[derive(Debug, Serialize)]
pub struct Change {
    pub path: PathBuf,
    pub added: usize,
    pub removed: usize,
    pub created: bool,
    pub diff: String,
}

#[derive(Default)]
struct Preview {
    text: String,
    shown: usize,
    omitted: usize,
}
impl Preview {
    fn gap(&mut self) {
        if !self.text.is_empty() && self.text.len() + 4 < BODY_BYTES && self.shown < MAX_LINES {
            self.text.push_str("…\n");
        }
    }
    fn line(&mut self, prefix: char, text: &[u8]) {
        if self.shown == MAX_LINES || self.text.len().saturating_add(6) > BODY_BYTES {
            self.omitted += 1;
            return;
        }
        let text = String::from_utf8_lossy(text);
        let cap = BODY_BYTES.saturating_sub(self.text.len() + 6);
        let end = text.floor_char_boundary(text.len().min(cap));
        self.text.push(prefix);
        self.text.push_str(&text[..end]);
        if end < text.len() {
            self.text.push('…');
        }
        self.text.push('\n');
        self.shown += 1;
    }
    fn format(self) -> String {
        if self.omitted == 0 {
            self.text
        } else {
            format!("{}… {} more lines\n", self.text, self.omitted)
        }
    }
}

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    if bytes.is_empty() {
        return vec![];
    }
    let end = bytes.iter().rposition(|b| *b != b'\n').map_or(0, |i| i + 1);
    bytes[..end].split(|b| *b == b'\n').collect()
}
fn compare(before: &[u8], after: &[u8]) -> (usize, usize, Preview) {
    let old = lines(before);
    let new = lines(after);
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let a = &old[prefix..old.len() - suffix];
    let b = &new[prefix..new.len() - suffix];
    let w = b.len() + 1;
    let mut ops = Vec::new();
    ops.extend(old[..prefix].iter().map(|l| (' ', *l)));
    if (a.len() + 1).saturating_mul(w) <= 1 << 20 {
        let mut table = vec![0u32; (a.len() + 1) * w];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                table[i * w + j] = if a[i] == b[j] {
                    1 + table[(i + 1) * w + j + 1]
                } else {
                    table[(i + 1) * w + j].max(table[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                ops.push((' ', a[i]));
                i += 1;
                j += 1;
            } else if i < a.len()
                && (j == b.len() || table[(i + 1) * w + j] >= table[i * w + j + 1])
            {
                ops.push(('-', a[i]));
                i += 1;
            } else {
                ops.push(('+', b[j]));
                j += 1;
            }
        }
    } else {
        ops.extend(a.iter().map(|l| ('-', *l)));
        ops.extend(b.iter().map(|l| ('+', *l)));
    }
    ops.extend(old[old.len() - suffix..].iter().map(|l| (' ', *l)));
    let mut preview = Preview::default();
    let (mut added, mut removed) = (0, 0);
    let mut last = None;
    for (i, (kind, text)) in ops.iter().enumerate() {
        added += usize::from(*kind == '+');
        removed += usize::from(*kind == '-');
        if ops[i.saturating_sub(1)..(i + 2).min(ops.len())]
            .iter()
            .all(|(k, _)| *k == ' ')
        {
            continue;
        }
        if last.is_some_and(|l| i > l + 1) {
            preview.gap();
        }
        preview.line(*kind, text);
        last = Some(i);
    }
    (added, removed, preview)
}

pub(super) fn preview(before: &[u8], after: &[u8]) -> (usize, usize, String) {
    let (added, removed, preview) = compare(before, after);
    (added, removed, preview.format())
}

#[derive(Default)]
pub(super) struct Tracker(Vec<(PathBuf, usize, usize, bool, Preview)>);
impl Tracker {
    pub fn record(&mut self, path: &Path, before: Option<&[u8]>, after: &[u8]) {
        let (added, removed, other) = compare(before.unwrap_or_default(), after);
        if added == 0 && removed == 0 && before.is_some() {
            return;
        }
        let i = self.0.iter().position(|e| e.0 == path).unwrap_or_else(|| {
            self.0
                .push((path.to_owned(), 0, 0, false, Preview::default()));
            self.0.len() - 1
        });
        let (_, a, r, c, p) = &mut self.0[i];
        *a += added;
        *r += removed;
        *c |= before.is_none();
        if other.shown > 0 {
            p.gap();
        }
        for line in other.text.split_terminator('\n') {
            if line == "…" {
                p.gap();
            } else if let Some(kind) = line.chars().next() {
                p.line(kind, &line.as_bytes()[kind.len_utf8()..]);
            }
        }
        p.omitted += other.omitted;
    }
    pub fn take(&mut self, cwd: &Path) -> Vec<Change> {
        std::mem::take(&mut self.0)
            .into_iter()
            .map(|(path, added, removed, created, p)| Change {
                path: path.strip_prefix(cwd).unwrap_or(&path).to_owned(),
                added,
                removed,
                created,
                diff: p.format(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cumulative_preview_bounds_lines_and_keeps_total_changes() {
        let mut tracker = Tracker::default();
        for _ in 0..250 {
            tracker.record(Path::new("/f"), Some(b"old\n"), b"new\n");
        }
        let changes = tracker.take(Path::new("/project"));
        assert_eq!((changes[0].added, changes[0].removed), (250, 250));
        assert_eq!(changes[0].diff.matches("+new\n").count(), 100);
        assert_eq!(changes[0].diff.matches("-old\n").count(), 100);
        assert!(changes[0].diff.ends_with("… 300 more lines\n"));
        let text = "line\n".repeat(250);
        tracker.record(Path::new("/f"), None, text.as_bytes());
        tracker.record(Path::new("/f"), Some(text.as_bytes()), b"");
        let change = &tracker.take(Path::new("/project"))[0];
        assert_eq!(
            (change.added, change.removed, change.created),
            (250, 250, true)
        );
        assert!(change.diff.ends_with("… 300 more lines\n"));
    }
    #[test]
    fn long_utf8_diff_respects_byte_bound_with_marker() {
        let original = "界".repeat(20000);
        let (_, _, text) = preview(original.as_bytes(), b"replacement");
        assert!(text.len() <= MAX_BYTES);
        assert!(text.contains('…'));
    }
}
