use super::editor::clean;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::Stylize;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

// Wrap styled spans without cutting a grapheme or losing its style.
pub fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let mut rows = vec![Line::default()];
    let mut col = 0;
    for span in spans {
        for g in span.content.graphemes(true) {
            let g = if g == "\t" { "    " } else { g };
            let w = g.width();
            if g == "\n" || col > 0 && col + w > width {
                rows.push(Line::default());
                col = 0;
                if g == "\n" {
                    continue;
                }
            }
            if let Some(last) = rows.last_mut().unwrap().spans.last_mut()
                && last.style == span.style
            {
                last.content.to_mut().push_str(g);
            } else {
                rows.last_mut()
                    .unwrap()
                    .spans
                    .push(Span::styled(g.to_owned(), span.style));
            }
            col += w;
        }
    }
    rows
}

struct Layout {
    rows: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    width: usize,
    styles: Vec<Style>,
    prefix: String,
}
impl Layout {
    fn text(&mut self, text: &str) {
        let style = self
            .styles
            .iter()
            .fold(Style::default(), |s, x| s.patch(*x));
        if self.spans.is_empty() && !self.prefix.is_empty() {
            self.spans.push(Span::styled(self.prefix.clone(), dim()));
        }
        self.spans.push(Span::styled(clean(text), style));
    }
    fn flush(&mut self) {
        if !self.spans.is_empty() {
            self.rows
                .extend(wrap_spans(std::mem::take(&mut self.spans), self.width));
        }
    }
    fn gap(&mut self) {
        self.flush();
        if self.rows.last().is_some_and(|r| !r.spans.is_empty()) {
            self.rows.push(Line::default());
        }
    }
}

pub fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut l = Layout {
        rows: vec![],
        spans: vec![],
        width,
        styles: vec![],
        prefix: String::new(),
    };
    let mut code = false;
    let mut lists: Vec<Option<u64>> = vec![];
    let mut link = String::new();
    let mut table: Option<Vec<Vec<Vec<Span<'static>>>>> = None;
    for ev in Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH) {
        match ev {
            Event::Start(Tag::Heading { .. }) => {
                l.gap();
                l.styles.push(Style::default().bold());
            }
            Event::End(TagEnd::Heading(_)) => {
                l.styles.pop();
                l.flush();
            }
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                if lists.is_empty() && l.prefix.is_empty() {
                    l.gap();
                } else {
                    l.flush();
                }
            }
            Event::Start(Tag::Strong) => l.styles.push(Style::default().bold()),
            Event::Start(Tag::Emphasis) => l.styles.push(Style::default().italic()),
            Event::Start(Tag::Strikethrough) => l
                .styles
                .push(Style::default().add_modifier(Modifier::CROSSED_OUT)),
            Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough) => {
                l.styles.pop();
            }
            Event::Start(Tag::CodeBlock(_)) => {
                l.gap();
                code = true;
                l.prefix = "│ ".into();
            }
            Event::End(TagEnd::CodeBlock) => {
                l.flush();
                code = false;
                l.prefix.clear();
                l.gap();
            }
            Event::Start(Tag::BlockQuote(_)) => {
                l.flush();
                l.prefix = "│ ".into();
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                l.flush();
                l.prefix.clear();
                l.gap();
            }
            Event::Start(Tag::List(n)) => {
                l.flush();
                lists.push(n);
            }
            Event::End(TagEnd::List(_)) => {
                l.flush();
                lists.pop();
                if lists.is_empty() {
                    l.gap();
                }
            }
            Event::Start(Tag::Item) => {
                l.flush();
                let indent = "  ".repeat(lists.len().saturating_sub(1));
                let marker = match lists.last_mut() {
                    Some(Some(n)) => {
                        let s = format!("{n}. ");
                        *n += 1;
                        s
                    }
                    _ => "- ".into(),
                };
                l.text(&(indent + &marker));
            }
            Event::End(TagEnd::Item) => l.flush(),
            Event::Start(Tag::Link { dest_url, .. }) => link = dest_url.into_string(),
            Event::End(TagEnd::Link) => {
                l.styles.push(dim());
                l.text(&format!(" ({})", std::mem::take(&mut link)));
                l.styles.pop();
            }
            Event::Text(t) | Event::Code(t) | Event::Html(t) | Event::InlineHtml(t) => {
                if code {
                    for s in t.split_inclusive('\n') {
                        l.text(s.trim_end_matches('\n'));
                        if s.ends_with('\n') {
                            l.flush();
                        }
                    }
                } else {
                    l.text(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if lists.is_empty() && l.prefix.is_empty() && table.is_none() {
                    l.gap();
                } else {
                    l.flush();
                }
            }
            Event::Rule => {
                l.flush();
                l.rows.push(Line::styled("─".repeat(width), dim()));
                l.gap();
            }
            Event::Start(Tag::Table(_)) => {
                l.gap();
                table = Some(vec![]);
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                table.as_mut().unwrap().push(vec![]);
            }
            Event::End(TagEnd::TableCell) => {
                table
                    .as_mut()
                    .unwrap()
                    .last_mut()
                    .unwrap()
                    .push(std::mem::take(&mut l.spans));
            }
            Event::End(TagEnd::Table) => {
                l.rows.extend(render_table(table.take().unwrap(), width));
                l.gap();
            }
            _ => {}
        }
    }
    l.flush();
    while l.rows.last().is_some_and(|r| r.spans.is_empty()) {
        l.rows.pop();
    }
    l.rows
}

fn render_table(table: Vec<Vec<Vec<Span<'static>>>>, width: usize) -> Vec<Line<'static>> {
    let Some(header) = table.first() else {
        return vec![];
    };
    let n = header.len();
    if n == 0 {
        return vec![];
    }
    let mut rows = vec![];
    if n > 16 || width < n * 6 {
        for record in table.iter().skip(1) {
            for (i, heading) in header.iter().enumerate() {
                let mut spans = heading.clone();
                spans.push(Span::raw(": "));
                spans.extend(record.get(i).cloned().unwrap_or_default());
                rows.extend(wrap_spans(spans, width));
            }
            rows.push(Line::default());
        }
        return rows;
    }
    let mut widths = vec![1; n];
    for record in &table {
        for (i, cell) in record.iter().take(n).enumerate() {
            widths[i] = widths[i].max(cell.iter().map(|s| s.width()).sum());
        }
    }
    while widths.iter().sum::<usize>() + (n - 1) * 3 > width {
        let i = widths.iter().enumerate().max_by_key(|(_, w)| *w).unwrap().0;
        widths[i] -= 1;
    }
    for (r, record) in table.into_iter().enumerate() {
        let cells: Vec<_> = widths
            .iter()
            .enumerate()
            .map(|(i, w)| wrap_spans(record.get(i).cloned().unwrap_or_default(), *w))
            .collect();
        for y in 0..cells.iter().map(Vec::len).max().unwrap_or(0) {
            let mut spans = vec![];
            for (i, cell) in cells.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::styled(" │ ", dim()));
                }
                let row = cell.get(y).cloned().unwrap_or_default();
                let pad = widths[i].saturating_sub(row.width());
                spans.extend(row.spans);
                spans.push(Span::raw(" ".repeat(pad)));
            }
            let mut line = Line::from(spans);
            if r == 0 {
                line = line.style(Style::default().bold());
            }
            rows.push(line);
        }
        if r == 0 {
            rows.push(Line::styled(
                "─".repeat(widths.iter().sum::<usize>() + (n - 1) * 3),
                dim().fg(Color::DarkGray),
            ));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markdown_and_table() {
        let rows = render(
            "# Title\nplain **bold**\nnext\n\n| a | b |\n|---|---|\n| 中文 | x |",
            24,
        );
        let lines: Vec<_> = rows.iter().map(ToString::to_string).collect();
        assert_eq!(lines[0], "Title");
        assert!(lines.contains(&"plain bold".into()));
        assert!(lines.iter().any(|l| l.contains("中文 │ x")));
        assert!(rows.iter().all(|l| l.width() <= 24));
    }
}
