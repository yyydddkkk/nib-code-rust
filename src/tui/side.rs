//! A single transient panel. Its worker never owns a Session or the Turn cancel flag.
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;

pub type Factory = Arc<dyn Fn(String, &AtomicBool) -> Result<String> + Send + Sync>;

struct Job {
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<Result<String>>,
}

struct Panel {
    question: String,
    answer: Option<Result<String, String>>,
    top: usize,
    area: Rect,
    lines: Vec<Line<'static>>,
}

#[derive(Default)]
pub(super) struct Side {
    pub factory: Option<Factory>,
    job: Option<Job>,
    panel: Option<Panel>,
}

pub(super) fn argument(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix("/btw")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

impl Side {
    pub fn start(&mut self, question: &str) -> Result<()> {
        anyhow::ensure!(!question.is_empty(), "Usage: /btw <question>");
        anyhow::ensure!(self.panel.is_none(), "Side request open · Esc to close");
        anyhow::ensure!(self.job.is_none(), "Side request canceling");
        let factory = self
            .factory
            .clone()
            .ok_or_else(|| anyhow::anyhow!("No provider"))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let prompt = question.to_owned();
        let thread = std::thread::Builder::new()
            .name("btw".into())
            .spawn(move || factory(prompt, &flag))?;
        self.job = Some(Job { cancel, thread });
        self.panel = Some(Panel {
            question: question.into(),
            answer: None,
            top: 0,
            area: Rect::default(),
            lines: Vec::new(),
        });
        Ok(())
    }

    pub fn poll(&mut self) -> bool {
        if !self
            .job
            .as_ref()
            .is_some_and(|job| job.thread.is_finished())
        {
            return false;
        }
        let result = self.job.take().unwrap().thread.join();
        let Some(panel) = &mut self.panel else {
            return false;
        };
        panel.answer = Some(match result {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(_) => Err("Worker panicked".into()),
        });
        true
    }

    fn dismiss(&mut self) {
        self.panel = None;
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
    }

    pub fn key(&mut self, code: KeyCode) -> bool {
        let Some(panel) = &mut self.panel else {
            return false;
        };
        let page = usize::from(panel.area.height).saturating_sub(4).max(1);
        match code {
            KeyCode::Esc => self.dismiss(),
            KeyCode::PageUp => panel.top = panel.top.saturating_sub(page),
            KeyCode::PageDown => panel.top = panel.top.saturating_add(page),
            _ => return false,
        }
        true
    }

    pub fn wheel(&mut self, row: u16, kind: MouseEventKind) -> bool {
        let Some(panel) = &mut self.panel else {
            return false;
        };
        if row < panel.area.y || row >= panel.area.bottom() {
            return false;
        }
        match kind {
            MouseEventKind::ScrollUp => panel.top = panel.top.saturating_sub(3),
            MouseEventKind::ScrollDown => panel.top = panel.top.saturating_add(3),
            _ => return false,
        }
        true
    }

    pub fn draw(&mut self, f: &mut ratatui::Frame<'_>, area: Rect) -> usize {
        let height = usize::from(area.height);
        let Some(panel) = &mut self.panel else {
            return height;
        };
        let size = (height / 2).min(height.saturating_sub(4));
        let start = height - size;
        // Reflow only on completion or resize, not on each main Turn update.
        if let Some(Ok(text) | Err(text)) = &panel.answer
            && (area.width != panel.area.width || panel.lines.is_empty())
        {
            panel.lines = markdown::render(&editor::clean(text), usize::from(area.width) - 2);
        }
        panel.area = Rect::new(0, start as u16, area.width, size as u16);
        if size == 0 {
            return height;
        }
        let width = usize::from(area.width) - 2;
        let row = |i: usize| Rect::new(1, (start + i) as u16, area.width - 2, 1);
        let title = match &panel.answer {
            None => "Side request · Waiting for model",
            Some(Ok(_)) => "Side request",
            Some(Err(_)) => "Side request failed",
        };
        f.render_widget(
            Line::styled(
                fit(title, width),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            row(0),
        );
        let head = if size >= 5 {
            f.render_widget(
                Line::styled(
                    fit(panel.question.lines().next().unwrap_or(""), width),
                    dim(),
                ),
                row(1),
            );
            2
        } else {
            1
        };
        if size > 1 {
            f.render_widget(Line::styled("─".repeat(width), dim()), row(size - 1));
        }
        let count = size.saturating_sub(head + 1);
        panel.top = panel.top.min(panel.lines.len().saturating_sub(count));
        for (i, line) in panel.lines.iter().skip(panel.top).take(count).enumerate() {
            f.render_widget(line, row(head + i));
        }
        start
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        self.dismiss();
        if let Some(job) = self.job.take() {
            let _ = job.thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_panel_owner_cancels_and_joins_worker() {
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = finished.clone();
        let mut side = Side::default();
        side.factory = Some(Arc::new(move |_, cancel| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            worker_finished.store(cancel.load(Ordering::Acquire), Ordering::Release);
            Ok("discarded".into())
        }));
        side.start("one").unwrap();
        assert!(side.start("two").is_err());
        drop(side);
        assert!(finished.load(Ordering::Acquire));
    }
}
