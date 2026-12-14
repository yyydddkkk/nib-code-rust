//! Read-only navigation for both Lite modes. Live prompts use a separate
//! worker, never an evaluator or a Session log writer in this process.
mod live;
use super::Resume;
use crate::session::log::{self, Log};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};

const HELP: &str = "/help       List commands
/status     Read current saved Session settings and Run status
/run N      Read current saved output for Run N
/quit       Exit
Offline only: select a saved Session with -c or --resume ID. Live Turns are unavailable.";

pub fn run(selection: Option<Resume>, live: bool) -> Result<()> {
    if live {
        return live::run(selection);
    }
    // Preserve startup validation, but never serve this potentially stale view.
    // Like Lite's showRun, retain the selector: -c means latest at lookup time.
    if let Some(selected) = &selection {
        Snapshot::load(selected)?;
    }
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    const LIMIT: usize = 16 * 1024;
    let mut bytes = Vec::new();
    loop {
        write!(out, "nib > ")?;
        out.flush()?;
        bytes.clear();
        if (&mut input)
            .take(LIMIT as u64 + 1)
            .read_until(b'\n', &mut bytes)?
            == 0
        {
            return Ok(());
        }
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        } else if bytes.len() > LIMIT {
            input.skip_until(b'\n')?;
            writeln!(out, "nib: Prompt exceeds the line limit")?;
            continue;
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            writeln!(out, "nib: Prompt is not valid UTF-8")?;
            continue;
        };
        let line = line.trim_matches([' ', '\t', '\r']);
        let (cmd, arg) = line.split_once([' ', '\t']).unwrap_or((line, ""));
        match cmd {
            "" => (),
            "/quit" if arg.is_empty() => return Ok(()),
            "/help" => writeln!(out, "{HELP}")?,
            "/status" if !arg.is_empty() => writeln!(out, "nib: Use /status")?,
            "/status" => match &selection {
                Some(selected) => {
                    if let Some(s) = Snapshot::refresh(selected, &mut out)? {
                        s.status(&mut out)?;
                    }
                }
                None => writeln!(out, "nib: No saved Session selected; use -c or --resume ID")?,
            },
            "/run" => {
                let number = arg.trim_start_matches([' ', '\t']);
                if number.len() > 20
                    || !number.bytes().all(|b| b.is_ascii_digit())
                    || number.bytes().all(|b| b == b'0')
                {
                    writeln!(out, "nib: Use /run N (for example, /run 1)")?;
                } else if let Some(selected) = &selection {
                    let Some(s) = Snapshot::refresh(selected, &mut out)? else {
                        continue;
                    };
                    let n = number.parse::<usize>().unwrap_or(usize::MAX);
                    s.show(n, &mut out)?;
                } else {
                    writeln!(out, "nib: No runs in this session yet")?;
                }
            }
            _ => bail!("Offline Lite does not support live Turns or other commands; use /help"),
        }
    }
}

fn open_regular(path: &Path) -> Result<File> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "Expected a regular saved file"
    );
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use nix::libc;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "Expected a regular saved file");
    Ok(file)
}

struct Snapshot {
    id: String,
    outputs: PathBuf,
    provider: String,
    model: String,
    effort: String,
    runs: Vec<SavedRun>,
}

struct SavedRun {
    key: (u64, u64),
    origin: Origin,
    ok: Option<bool>,
    output: Option<String>,
}

// Keep the registration even after completion: later receipts can update
// the same Step/index, but must still match its original background ID.
enum Origin {
    Legacy,
    Foreground,
    Background(String),
}

impl Snapshot {
    // A failed lookup must neither expose stale output nor end navigation.
    fn refresh(selection: &Resume, out: &mut impl Write) -> Result<Option<Self>> {
        match Self::load(selection) {
            Ok(s) => Ok(Some(s)),
            Err(e) => {
                writeln!(out, "nib: Cannot refresh saved Session: {e}")?;
                Ok(None)
            }
        }
    }

    fn load(selection: &Resume) -> Result<Self> {
        let home = env::var_os("NIB_HOME")
            .filter(|v| !v.is_empty())
            .context("Offline Lite requires explicit NIB_HOME")?;
        Self::load_at(selection, &PathBuf::from(home))
    }

    fn load_at(selection: &Resume, home: &Path) -> Result<Self> {
        let dir = std::path::absolute(home)?.join("sessions");
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "Invalid sessions directory"
        );
        let id = match selection {
            Resume::Id(id) => id.clone(),
            Resume::Latest => Log::latest(&dir, &env::current_dir()?)?,
        };
        let file =
            open_regular(&dir.join(format!("{id}.jsonl"))).context("Cannot read saved Session")?;
        ensure!(
            file.metadata()?.len() <= log::RECORD_LIMIT as u64,
            "Offline Lite Session exceeds 64 MiB"
        );
        let mut snapshot = Self {
            outputs: dir.join(format!("{id}.outputs")),
            id,
            provider: "unknown".into(),
            model: "unknown".into(),
            effort: "unknown".into(),
            runs: Vec::new(),
        };
        // Bound the whole in-memory snapshot as well as individual JSONL records.
        let mut reader = BufReader::new(file.take(log::RECORD_LIMIT as u64 + 1));
        let mut line = Vec::new();
        let (mut total, mut length, mut step) = (0, 0, 0);
        let mut header = true;
        let mut folded = false;
        while log::read_record(&mut reader, &mut line)? != 0 {
            total += line.len();
            ensure!(
                total <= log::RECORD_LIMIT,
                "Offline Lite Session exceeds 64 MiB"
            );
            if !line.ends_with(b"\n") {
                break;
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let row: Value = serde_json::from_slice(&line).context("Invalid saved Session")?;
            ensure!(row.is_object(), "Invalid saved Session");
            if !row["background"].is_null() {
                let event = &row["background"];
                if event["state"].is_null() || event["state"] == "finished" {
                    snapshot.complete(event["id"].as_str(), &event["completion"])?;
                }
                continue;
            }
            // Auxiliary log records carry the writer's default from=0 and
            // empty messages. They are not history replacements.
            if row["repair"] == true
                || [
                    "source",
                    "hook",
                    "agent_session",
                    "bash",
                    "task_stop",
                    "diagnostic",
                    "sandbox_unavailable",
                    "transport_fallback",
                ]
                .iter()
                .any(|key| !row[*key].is_null())
                    && row["messages"].as_array().is_none_or(Vec::is_empty)
                || (row.get("messages").is_none() && row.get("from").is_none())
            {
                continue;
            }
            let messages = if row["messages"].is_null() {
                &[][..]
            } else {
                row["messages"]
                    .as_array()
                    .context("Invalid Session messages")?
                    .as_slice()
            };
            let from = match row.get("from") {
                None => 0,
                Some(v) => usize::try_from(v.as_u64().context("Invalid Session offset")?)?,
            };
            ensure!(from <= length, "Invalid Session offset");
            if header {
                folded = row["tuning"]["delivery"] == "tool";
                header = false;
            }
            if let Some(provider) = log::service_identity(&row) {
                snapshot.provider = provider.into();
            }
            if let Some(model) = row["model"].as_str() {
                snapshot.model = model.into();
            }
            if let Some(effort) = row.get("selected_effort").or(row.get("effort")) {
                snapshot.effort = effort.as_str().unwrap_or("default").into();
            }
            // History replacements and inherited fork messages are not new Runs.
            let appended = from == length;
            length = from + messages.len();
            if !appended || !row["forked_from"].is_null() {
                continue;
            }
            snapshot.append_runs(&row, messages, &mut step, folded)?;
        }
        ensure!(!header, "No committed Session history");
        Ok(snapshot)
    }

    fn append_runs(
        &mut self,
        row: &Value,
        messages: &[Value],
        step: &mut u64,
        folded: bool,
    ) -> Result<()> {
        let mut results = HashMap::new();
        if !row["run_results"].is_null() {
            for item in row["run_results"]
                .as_array()
                .context("Invalid Run results")?
            {
                let id = item["tool_call_id"]
                    .as_str()
                    .context("Missing Run result ID")?;
                ensure!(results.insert(id, item).is_none(), "Duplicate Run result");
            }
        }
        // Never copy a large saved result repeatedly for a malformed call list.
        let mut seen = HashSet::new();
        for (m, msg) in messages.iter().enumerate() {
            if row["deliveries"].is_null() {
                self.complete(msg["background_id"].as_str(), &msg["background_run"])?;
            }
            if msg["role"] != "assistant" {
                continue;
            }
            *step += 1;
            if msg["tool_calls"].is_null() {
                continue;
            }
            let calls = msg["tool_calls"]
                .as_array()
                .context("Invalid Session calls")?;
            let tools: HashMap<_, _> = messages[m + 1..]
                .iter()
                .take_while(|v| v["role"] != "assistant")
                .filter(|v| v["role"] == "tool")
                .filter_map(|v| Some((v["tool_call_id"].as_str()?, v)))
                .collect();
            for (index, call) in calls.iter().enumerate() {
                // Include failed calls with malformed arguments, just like Lite.
                if !matches!(call["function"]["name"].as_str(), Some("run" | "rerun")) {
                    continue;
                }
                let id = call["id"].as_str().context("Missing tool call ID")?;
                ensure!(seen.insert(id), "Duplicate Run ID in Session record");
                let tool = tools.get(id);
                let result = results.get(id).copied().unwrap_or(&Value::Null);
                let background = result["background_id"].as_str();
                let mut output = result["output"]
                    .as_str()
                    .or_else(|| tool?.get("content")?.as_str());
                if background.is_some() {
                    output = None;
                } else if folded
                    && row.get("deliveries").is_none()
                    && result["output"].is_null()
                    && let (Some(text), Some(n)) = (output, result["output_bytes"].as_u64())
                {
                    output =
                        Some(&text[..text.floor_char_boundary(n.min(text.len() as u64) as usize)]);
                }
                self.runs.push(SavedRun {
                    key: (*step, index as u64),
                    origin: match background {
                        Some(id) => Origin::Background(id.to_owned()),
                        None if result.is_null() => Origin::Legacy,
                        None => Origin::Foreground,
                    },
                    ok: result["ok"]
                        .as_bool()
                        .or_else(|| tool?.get("run_ok")?.as_bool()),
                    output: output.map(str::to_owned),
                });
            }
        }
        if !row["deliveries"].is_null() {
            for delivery in row["deliveries"]
                .as_array()
                .context("Invalid Run deliveries")?
            {
                let event = &delivery["event"];
                if event["kind"] == "run" && event["state"] == "finished" {
                    let id = event["id"].as_str().context("Missing Run delivery ID")?;
                    self.complete(Some(id), &event["completion"])?;
                }
            }
        }
        Ok(())
    }

    fn complete(&mut self, id: Option<&str>, completion: &Value) -> Result<()> {
        if completion.is_null() {
            return Ok(());
        }
        let key = (
            completion["step"]
                .as_u64()
                .context("Invalid completion Step")?,
            completion["run_index"]
                .as_u64()
                .context("Invalid completion Run index")?,
        );
        let Ok(i) = self.runs.binary_search_by_key(&key, |r| r.key) else {
            return Ok(());
        };
        let run = &mut self.runs[i];
        match &run.origin {
            Origin::Foreground => return Ok(()),
            Origin::Background(want) if id.is_some_and(|actual| actual != want) => return Ok(()),
            _ => {}
        }
        run.output = Some(
            completion["output"]
                .as_str()
                .context("Missing Run completion output")?
                .to_owned(),
        );
        run.ok = completion["ok"].as_bool();
        Ok(())
    }

    fn show(&self, n: usize, out: &mut impl Write) -> Result<()> {
        match self.runs.get(n - 1) {
            None => writeln!(out, "nib: No such Run in this session")?,
            Some(SavedRun { output: None, .. }) => {
                writeln!(out, "nib: No saved output for this Run")?
            }
            Some(SavedRun {
                output: Some(text), ..
            }) => {
                writeln!(out, "Run {n} output")?;
                show_output(out, &self.outputs, text)?;
            }
        }
        Ok(())
    }

    fn status(&self, out: &mut impl Write) -> Result<()> {
        writeln!(out, "Saved Session: {}", self.id)?;
        for (name, value) in [
            ("Provider", &self.provider),
            ("Model", &self.model),
            ("Effort", &self.effort),
        ] {
            write!(out, "{name}: ")?;
            escaped(out, value, false)?;
            writeln!(out)?;
        }
        writeln!(out, "Runs: {}", self.runs.len())?;
        for (i, run) in self.runs.iter().enumerate() {
            let state = match (
                matches!(run.origin, Origin::Background(_)) && run.output.is_none(),
                run.ok,
                run.output.is_some(),
            ) {
                (true, _, _) => "background (no saved completion)",
                (_, Some(false), _) => "failed",
                (_, Some(true), _) => "completed",
                (_, _, true) => "saved",
                _ => "no saved output",
            };
            writeln!(out, "Run {} · {state}", i + 1)?;
        }
        Ok(())
    }
}

fn escaped(out: &mut impl Write, text: &str, multiline: bool) -> Result<()> {
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c.is_control() && !(multiline && matches!(c, '\n' | '\t')) {
            write!(out, "{}\\x{:02x}", &text[start..i], c as u32)?;
            start = i + c.len_utf8();
        }
    }
    write!(out, "{}", &text[start..])?;
    if multiline && !text.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

// Never follow a path supplied by the log. Only open a verified, local
// content-addressed file; otherwise retain the saved preview.
fn artifact(dir: &Path, path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    let hash = name.strip_suffix(".txt")?;
    if super::validate_session_id(hash).is_err()
        || dir.join(name).to_str()? != path
        || !dir.symlink_metadata().ok()?.is_dir()
    {
        return None;
    }
    let file = open_regular(&dir.join(name)).ok()?;
    const MAX: u64 = 16 * 1024 * 1024;
    let mut text = String::new();
    file.take(MAX + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX
        || !format!("{:x}", Sha256::digest(text.as_bytes())).starts_with(hash)
    {
        return None;
    }
    Some(text)
}

fn show_output(out: &mut impl Write, dir: &Path, saved: &str) -> Result<()> {
    let mut found = false;
    for line in saved.lines() {
        let Some(line) = line.strip_suffix(']') else {
            continue;
        };
        let partial = line.strip_prefix("[full output (first 16 MiB): ");
        if let Some(path) = partial.or_else(|| line.strip_prefix("[full output: "))
            && let Some(text) = artifact(dir, path)
        {
            escaped(out, &text, true)?;
            if partial.is_some() {
                writeln!(out, "[Only the first 16 MiB were saved]")?;
            }
            found = true;
        }
    }
    if !found {
        escaped(out, saved, true)?;
    }
    Ok(())
}
