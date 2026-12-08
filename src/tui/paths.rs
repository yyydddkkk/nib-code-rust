use ignore::WalkBuilder;
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub dir: bool,
}
impl Entry {
    pub fn label(&self) -> String {
        format!("{}{}", self.path, if self.dir { "/" } else { "" })
    }
    pub fn insertion(&self) -> String {
        let quote = self.path.contains([' ', '\t']);
        format!(
            "@{}{}{}",
            if quote { "\"" } else { "" },
            self.path,
            if self.dir {
                "/"
            } else if quote {
                "\" "
            } else {
                " "
            }
        )
    }
}

pub fn mention(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = &text[..cursor];
    if let Some(i) = before.rfind("@\"")
        && (i == 0 || before[..i].ends_with(char::is_whitespace))
        && !before[i + 2..].contains(['"', '\n'])
    {
        return Some((i, &before[i + 2..]));
    }
    let i = before
        .rfind(char::is_whitespace)
        .map_or(0, |i| i + before[i..].chars().next().unwrap().len_utf8());
    before[i..].strip_prefix('@').map(|q| (i, q))
}

fn tier(path: &str, query: &str) -> Option<u8> {
    let p = path.to_lowercase();
    let q = query.to_lowercase();
    if p.rsplit('/').next()?.starts_with(&q) {
        return Some(0);
    }
    if p.starts_with(&q) {
        return Some(1);
    }
    let mut chars = p.chars();
    q.chars()
        .all(|c| chars.by_ref().any(|p| p == c))
        .then_some(2)
}
pub fn hits(entries: &[Entry], query: &str) -> Vec<Entry> {
    let mut ranked: Vec<_> = entries
        .iter()
        .filter_map(|e| tier(&e.path, query).map(|t| (t, e)))
        .collect();
    ranked.sort_unstable_by_key(|(t, e)| (*t, e.path.len(), &e.path));
    ranked.into_iter().take(8).map(|(_, e)| e.clone()).collect()
}

fn list(root: &Path, denied: &[PathBuf]) -> Vec<Entry> {
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .git_exclude(true)
        .filter_entry({
            let denied = denied.to_vec();
            move |e| {
                let name = e.file_name().to_string_lossy();
                name != ".git"
                    && name != ".env"
                    && !name.starts_with(".env.")
                    && !matches!(
                        name.as_ref(),
                        "credentials.json" | "auth.json" | "id_rsa" | "id_ed25519"
                    )
                    && !name.ends_with(".pem")
                    && !name.ends_with(".key")
                    && !denied.iter().any(|p| e.path().starts_with(p))
            }
        })
        .build()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let ty = e.file_type()?;
            if e.depth() == 0 || !(ty.is_file() || ty.is_dir()) {
                return None;
            }
            let path = e
                .path()
                .strip_prefix(root)
                .ok()?
                .to_str()?
                .replace(std::path::MAIN_SEPARATOR, "/");
            if path.chars().any(char::is_control) || path.contains('"') {
                return None;
            }
            Some(Entry {
                path,
                dir: ty.is_dir(),
            })
        })
        .take(50_000)
        .collect()
}

#[derive(Default)]
pub struct Index {
    pub entries: Vec<Entry>,
    built: Option<Instant>,
    pending: Option<mpsc::Receiver<Vec<Entry>>>,
}
impl Index {
    pub fn refresh(&mut self, root: PathBuf, denied: Vec<PathBuf>) {
        if self.pending.is_some()
            || self
                .built
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(list(&root, &denied));
        });
        self.pending = Some(rx);
    }
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(entries) => {
                self.entries = entries;
                self.built = Some(Instant::now());
                self.pending = None;
                true
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                false
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mentions_and_ranking() {
        assert_eq!(mention("a@b.com", 7), None);
        assert_eq!(mention("see @\"my dir/fi", 15), Some((4, "my dir/fi")));
        assert_eq!(mention("see @src", 8), Some((4, "src")));
        let entries = [
            "docs/session.md",
            "src/session.zig",
            "src",
            "session",
            "a/s/e/s/s/ion",
            "src/tools/search.zig",
        ]
        .map(|path| Entry {
            path: path.into(),
            dir: !path.contains('.'),
        });
        assert_eq!(
            hits(&entries, "SES")
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            [
                "session",
                "docs/session.md",
                "src/session.zig",
                "a/s/e/s/s/ion"
            ]
        );
        assert_eq!(
            Entry {
                path: "my dir".into(),
                dir: true
            }
            .insertion(),
            "@\"my dir/"
        );
        assert_eq!(
            Entry {
                path: "my file.txt".into(),
                dir: false
            }
            .insertion(),
            "@\"my file.txt\" "
        );
    }
}
