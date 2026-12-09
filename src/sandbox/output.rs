use serde::Serialize;

const ENTRY_LIMIT: usize = 64;
const ENTRY_BYTES: usize = 64 * 1024;
const FULL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
pub(super) struct Entry {
    first: usize,
    last: usize,
    bytes: usize,
    head: String,
    tail: String,
}

impl Entry {
    fn new(index: usize, text: &str) -> Self {
        let (head, tail) = if text.len() <= ENTRY_BYTES {
            (text, "")
        } else {
            split(text, ENTRY_BYTES)
        };
        Self {
            first: index,
            last: index,
            bytes: text.len(),
            head: head.into(),
            tail: tail.into(),
        }
    }

    fn view(&self) -> EntryView<'_> {
        EntryView {
            first: self.first,
            last: self.last,
            bytes: self.bytes,
            head: &self.head,
            tail: &self.tail,
        }
    }
}

// Borrow captured data for rendering. Completion text is already owned by the
// Run record and must not go through the console's per-entry capture limit.
struct EntryView<'a> {
    first: usize,
    last: usize,
    bytes: usize,
    head: &'a str,
    tail: &'a str,
}

impl EntryView<'_> {
    fn heading(&self, total: usize, kind: &str) -> String {
        if self.first == self.last {
            format!("[entry {} of {total} ({kind})]\n", self.first)
        } else {
            format!(
                "[entries {}–{} of {total} ({kind})]\n",
                self.first, self.last
            )
        }
    }

    fn body(&self, keep: usize) -> String {
        if self.bytes == self.head.len() && self.bytes <= keep {
            return self.head.into();
        }
        let (head, tail) = if self.bytes == self.head.len() {
            split(self.head, keep)
        } else {
            let head_keep = self.head.len().min(keep - self.tail.len().min(keep / 2));
            let head = self.head.floor_char_boundary(head_keep);
            let tail = self
                .tail
                .ceil_char_boundary(self.tail.len().saturating_sub(keep - head));
            (&self.head[..head], &self.tail[tail..])
        };
        let omitted = self.bytes - head.len() - tail.len();
        let lines = if self.bytes == self.head.len() {
            omitted_lines(self.head, head.len(), self.bytes - tail.len())
        } else {
            String::new()
        };
        format!(
            "{head}{}[{omitted} of {} bytes omitted{lines}]\n{tail}",
            if head.is_empty() || head.ends_with('\n') {
                ""
            } else {
                "\n"
            },
            self.bytes
        )
    }
}

fn split(text: &str, keep: usize) -> (&str, &str) {
    let head = text.floor_char_boundary(keep.div_ceil(2).min(text.len()));
    let tail = text.ceil_char_boundary(text.len().saturating_sub(keep / 2).max(head));
    (&text[..head], &text[tail..])
}

fn omitted_lines(text: &str, start: usize, end: usize) -> String {
    if end <= start {
        return String::new();
    }
    let escaped = text.starts_with(['{', '[', '"']) && !text.trim_end_matches('\n').contains('\n');
    let count = |limit| {
        let bytes = text.as_bytes();
        let mut count = 0;
        let mut i = 0;
        while i < limit {
            if escaped && bytes[i] == b'\\' {
                if i + 1 >= limit {
                    break;
                }
                count += usize::from(bytes[i + 1] == b'n');
                i += 2;
            } else {
                count += usize::from(!escaped && bytes[i] == b'\n');
                i += 1;
            }
        }
        count
    };
    let first = count(start) + 1;
    let last = count(end - 1) + 1;
    if first < last {
        format!(" · lines {first}–{last}")
    } else {
        String::new()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Capture {
    pub full: String,
    pub bytes: usize,
    pub full_truncated: bool,
    pub count: usize,
    entries: Vec<Entry>,
    // Raw capture remains available for opted-in recording and legacy replay.
    // Allocate an independent presentation capture only on first redaction.
    #[serde(skip)]
    masked: Option<Box<Capture>>,
}

impl Capture {
    pub fn append(&mut self, text: &str) {
        use super::redaction::{Text, mask};
        let visible = mask(text, Text::Plain);
        if self.masked.is_none() && matches!(visible, std::borrow::Cow::Owned(_)) {
            self.masked = Some(Box::new(self.clone()));
        }
        if let Some(masked) = &mut self.masked {
            masked.append_raw(&visible);
        }
        self.append_raw(text);
    }

    pub fn presentation(&self) -> &Self {
        self.masked.as_deref().unwrap_or(self)
    }

    fn append_raw(&mut self, text: &str) {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(text.len());
        if self.full.len() < FULL_BYTES && self.bytes - text.len() == self.full.len() {
            let n = text.floor_char_boundary(text.len().min(FULL_BYTES - self.full.len()));
            self.full.push_str(&text[..n]);
        }
        self.full_truncated = self.full.len() != self.bytes;
        let entry = Entry::new(self.count, text);
        if self.entries.len() < ENTRY_LIMIT {
            self.entries.push(entry);
        } else {
            // Keep the first and most recent calls; collapse the intervening range.
            let middle = ENTRY_LIMIT / 2 - 1;
            let lost = self.entries.remove(middle + 1);
            let gap = &mut self.entries[middle];
            gap.last = lost.last;
            gap.bytes = gap.bytes.saturating_add(lost.bytes);
            gap.head.clear();
            gap.tail.clear();
            self.entries.push(entry);
        }
    }

    /// Render an immutable record for the caller's resolved byte budget.
    /// The budget covers text and the result prefix, not JSON serialization
    /// or Step metadata. Capture bounds are independent of presentation.
    pub fn preview(
        &self,
        completion: Option<(&str, &str)>,
        budget: usize,
        canonical: bool,
    ) -> (String, Option<String>, bool) {
        let result_prefix = completion
            .filter(|(kind, _)| *kind == "result")
            .map_or(0, |_| "result: ".len());
        let extra = completion.map_or(0, |(_, text)| text.len().saturating_add(result_prefix));
        if self.bytes == self.full.len() && self.bytes.saturating_add(extra) <= budget {
            return (
                self.full.clone(),
                completion.map(|(_, text)| text.into()),
                false,
            );
        }
        let total = self.count + usize::from(completion.is_some());
        let entries: Vec<_> = self
            .entries
            .iter()
            .map(|e| (e.view(), "console"))
            .chain(completion.map(|(kind, text)| {
                (
                    EntryView {
                        first: total,
                        last: total,
                        bytes: text.len(),
                        head: text,
                        tail: "",
                    },
                    kind,
                )
            }))
            .collect();
        // Reserve headings, omission markers (including line ranges), separators, and
        // the result prefix used by the current Session renderer.
        let prefix = if canonical { 0 } else { result_prefix };
        let overhead: usize = entries
            .iter()
            .map(|(e, kind)| {
                e.heading(total, kind).len()
                    + if canonical {
                        let line = e.bytes.saturating_add(1);
                        format!(
                            "[{} of {} bytes omitted · lines {line}–{line}]\n",
                            e.bytes, e.bytes
                        )
                        .len()
                            + 2
                    } else {
                        100
                    }
            })
            .sum::<usize>()
            + prefix;
        if overhead > budget {
            let marker = format!(
                "[Run output omitted: {} bytes]",
                self.bytes.saturating_add(extra)
            );
            return (
                marker[..marker.floor_char_boundary(marker.len().min(budget))].into(),
                None,
                true,
            );
        }
        let mut available = budget - overhead;
        let mut remaining = entries.len();
        let mut keeps = vec![None; remaining];
        // Keep short entries intact before sharing the rest.
        while remaining > 0 {
            let share = available / remaining;
            let mut progress = false;
            for (i, (e, _)) in entries.iter().enumerate() {
                let captured = e.head.len() + e.tail.len();
                if keeps[i].is_none() && captured <= share {
                    keeps[i] = Some(captured);
                    available -= captured;
                    remaining -= 1;
                    progress = true;
                }
            }
            if !progress {
                keeps
                    .iter_mut()
                    .filter(|k| k.is_none())
                    .for_each(|k| *k = Some(share));
                break;
            }
        }
        let mut logs = String::new();
        let mut value = None;
        for ((e, kind), keep) in entries.into_iter().zip(keeps) {
            let mut entry = e.heading(total, kind);
            entry.push_str(&e.body(keep.unwrap_or(0)));
            if !entry.ends_with('\n') {
                entry.push('\n');
            }
            if kind == "console" {
                logs.push_str(&entry);
            } else {
                value = Some(entry);
            }
        }
        debug_assert!(logs.len() + value.as_ref().map_or(0, String::len) + prefix <= budget);
        (logs, value, true)
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
