//! Reconstruct the saved-output footer from virtual output alone. A recorded
//! path is never a capability to read (or write) an artifact.
use crate::sandbox::{
    Capture, RunRecord, RunResult,
    redaction::{Text, mask},
};
use sha2::{Digest, Sha256};
use std::path::Path;

const MAX_SAVED: usize = 16 * 1024 * 1024;
const FAILURE: &str = "\n[Run script failed. Correct the script and continue the task; this error is not a reason to end the Turn.]";

fn footer(dir: &Path, bytes: &[u8], partial: bool) -> String {
    let digest = Sha256::digest(bytes);
    let path = dir.join(format!(
        "{:032x}.txt",
        u128::from_be_bytes(digest[..16].try_into().unwrap())
    ));
    let qualifier = if partial { " (first 16 MiB)" } else { "" };
    format!("[full output{qualifier}: {}]", path.display())
}

pub(super) fn native_footer(dir: &Path, record: &RunRecord) -> String {
    let (text, partial) = record.archive_output();
    footer(dir, text.as_bytes(), partial)
}

#[derive(Default)]
pub(super) struct Outcome {
    pub logs: Capture,
    pub value: Option<String>,
    pub error: Option<String>,
}

impl Outcome {
    pub fn render(&self, budget: usize, save: Option<&Path>, redact: bool) -> String {
        let logs = if redact {
            self.logs.presentation()
        } else {
            &self.logs
        };
        let failed = self.error.is_some();
        let budget = budget.saturating_sub(if failed { FAILURE.len() } else { 0 });
        let completion = self
            .error
            .as_deref()
            .or(self.value.as_deref())
            .unwrap_or("");
        let (kind, mode) = if failed {
            ("error", Text::Plain)
        } else {
            ("result", Text::Rendered)
        };
        let completion = if redact {
            mask(completion, mode)
        } else {
            completion.into()
        };
        let value = completion.as_ref();
        let label = if !failed && !value.is_empty() {
            "result: "
        } else {
            ""
        };
        let console = logs.full.trim_end_matches('\n');
        let sep = if !console.is_empty() && !value.is_empty() {
            "\n"
        } else {
            ""
        };
        let parts = [console, sep, label, value];
        let size = parts.iter().map(|s| s.len()).sum::<usize>();
        // The fast path counts trimmed logs, unlike the individual entries
        // (whose terminal newlines are part of their omission byte counts).
        if logs.bytes <= 64 * 1024 && size <= budget {
            let mut text = if size == 0 {
                "(no output)".into()
            } else {
                parts.concat()
            };
            if failed {
                text.push_str(FAILURE);
            }
            return text;
        }

        let reference = save
            .map(|dir| {
                let mut data = String::with_capacity(size.saturating_add(1).min(MAX_SAVED));
                for part in parts {
                    let n = part.floor_char_boundary((MAX_SAVED - data.len()).min(part.len()));
                    data.push_str(&part[..n]);
                    if n < part.len() {
                        break;
                    }
                }
                if !data.is_empty() && data.len() < MAX_SAVED && !data.ends_with('\n') {
                    data.push('\n');
                }
                footer(
                    dir,
                    data.as_bytes(),
                    logs.full_truncated || size > MAX_SAVED,
                )
            })
            .filter(|s| s.len() + 2 < budget / 2);
        let available = budget - reference.as_ref().map_or(0, |s| s.len() + 2);
        let (logs, completion, truncated) = logs.preview(
            (!value.is_empty()).then_some((kind, value)),
            available,
            true,
        );
        let (value, error) = if failed {
            (None, completion)
        } else {
            (completion, None)
        };
        RunResult {
            ok: !failed,
            logs,
            value,
            error,
            truncated,
            full_output: reference,
            stopped: None,
        }
        .session_display(failed)
    }
}
