//! Explicit workspace capability binding, with optional approved isolated developer commands.
//! No ambient filesystem, unrestricted shell or network authority.
use super::{CallDetail, Capabilities, Limits, RunRecord, run_inner};
use crate::tools::{
    files::{Change, ReadOptions, RunFiles, Workspace},
    search::{self, GrepOptions},
    undo::UndoTurn,
};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

struct FileHost {
    run: RunFiles,
    stop: Arc<AtomicBool>,
    undo: Option<Arc<Mutex<UndoTurn>>>,
    local_process_home: Option<PathBuf>,
    local_rust_toolchain: Option<PathBuf>,
}
pub(super) const FILE_NAMES: &[&str] = &["read", "write", "edit", "glob", "grep", "sleep"];
pub(super) const PROCESS_NAMES: &[&str] =
    &["read", "write", "edit", "glob", "grep", "sleep", "bash"];

#[derive(Deserialize)]
struct ReadArgs {
    path: PathBuf,
    #[serde(flatten)]
    options: ReadOptions,
}
#[derive(Deserialize)]
struct WriteArgs {
    path: PathBuf,
    content: String,
}
#[derive(Deserialize)]
struct EditArgs {
    path: PathBuf,
    old_text: String,
    new_text: String,
    #[serde(default)]
    all: bool,
}
fn dot() -> PathBuf {
    PathBuf::from(".")
}
fn glob_limit() -> usize {
    1000
}
fn grep_limit() -> usize {
    100
}
#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default = "dot")]
    path: PathBuf,
    #[serde(default = "glob_limit")]
    limit: usize,
}
#[derive(Deserialize)]
struct SearchArgs {
    pattern: String,
    #[serde(default = "dot")]
    path: PathBuf,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    context: usize,
    #[serde(default = "grep_limit")]
    limit: usize,
}

impl Capabilities for FileHost {
    fn names(&self) -> &[&str] {
        if self.local_process_home.is_some() {
            PROCESS_NAMES
        } else {
            FILE_NAMES
        }
    }
    fn stop_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(self.stop.clone())
    }
    fn detail(&self, name: &str, args: &str) -> CallDetail {
        #[derive(Deserialize)]
        struct Observation {
            path: Option<String>,
            pattern: Option<String>,
            command: Option<String>,
        }
        let Ok(args) = serde_json::from_str::<Observation>(args) else {
            return CallDetail::default();
        };
        let prefix = |text: &str, limit: usize| {
            let text = super::redaction::mask(text, super::redaction::Text::Plain);
            text[..text.floor_char_boundary(text.len().min(limit))].to_owned()
        };
        if name == "bash" {
            return CallDetail {
                command: args.command.as_deref().map(|text| prefix(text, 1024)),
                ..Default::default()
            };
        }
        if matches!(name, "write" | "edit") {
            let edit_path = args
                .path
                .and_then(|path| {
                    self.run
                        .paths()
                        .resolve(self.run.cwd(), Path::new(&path))
                        .ok()
                })
                .map(|path| {
                    prefix(
                        &path
                            .strip_prefix(self.run.paths().root())
                            .unwrap_or(&path)
                            .to_string_lossy(),
                        512,
                    )
                });
            CallDetail {
                edit_path,
                ..Default::default()
            }
        } else {
            let path = args
                .path
                .as_deref()
                .or_else(|| matches!(name, "glob" | "grep").then_some("."))
                .map(|path| prefix(path, 512));
            let search_query = args.pattern.as_deref().map(|query| prefix(query, 256));
            CallDetail {
                path,
                search_query,
                ..Default::default()
            }
        }
    }
    fn call(&self, name: &str, args: Value, cancel: &Arc<AtomicBool>) -> Result<Value, String> {
        let result = (|| -> Result<Value> {
            let run = &self.run;
            anyhow::ensure!(!cancel.load(Ordering::Acquire), "canceled");
            Ok(match name {
                "bash" if self.local_process_home.is_some() => {
                    let args: crate::platform::local_command::LocalArgs =
                        serde_json::from_value(args)?;
                    json!(crate::platform::local_command::execute(
                        run.paths(),
                        self.local_process_home.as_deref(),
                        run.cwd(),
                        args,
                        cancel,
                        self.local_rust_toolchain.as_deref()
                    )?)
                }
                "read" => {
                    let args: ReadArgs = serde_json::from_value(args)?;
                    json!(run.read(&args.path, args.options)?)
                }
                "write" => {
                    let args: WriteArgs = serde_json::from_value(args)?;
                    json!(run.write(&args.path, &args.content, self.undo.as_deref())?)
                }
                "edit" => {
                    let args: EditArgs = serde_json::from_value(args)?;
                    json!(run.edit(
                        &args.path,
                        &args.old_text,
                        &args.new_text,
                        args.all,
                        self.undo.as_deref()
                    )?)
                }
                "glob" => {
                    let args: GlobArgs = serde_json::from_value(args)?;
                    json!(search::glob(run, &args.pattern, &args.path, args.limit)?)
                }
                "grep" => {
                    let args: SearchArgs = serde_json::from_value(args)?;
                    json!(search::grep(
                        run,
                        GrepOptions {
                            pattern: &args.pattern,
                            path: &args.path,
                            glob: args.glob.as_deref(),
                            ignore_case: args.ignore_case,
                            literal: args.literal,
                            context: args.context,
                            limit: args.limit
                        }
                    )?)
                }
                _ => anyhow::bail!("Capability unavailable"),
            })
        })();
        result.map_err(|e| format!("{e:#}"))
    }
}

pub struct RunAccess {
    pub output_directory: Option<PathBuf>,
    pub local_process_home: Option<PathBuf>,
    pub local_rust_toolchain: Option<PathBuf>,
}

pub struct FileRun {
    pub record: RunRecord,
    pub changes: Vec<Change>,
}

/// Bind only the caller-supplied workspace, Run cwd and active Turn.
pub fn run_files(
    code: &str,
    cancel: Arc<AtomicBool>,
    workspace: &Arc<Workspace>,
    cwd: &Path,
    undo: Option<Arc<Mutex<UndoTurn>>>,
    recorder: Option<Rc<RefCell<super::record::Recorder>>>,
    access: RunAccess,
) -> Result<FileRun> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut scope = workspace.run(cwd, stop.clone())?;
    scope.set_output_directory(access.output_directory);
    let capabilities = Arc::new(FileHost {
        run: scope,
        stop,
        undo,
        local_process_home: access.local_process_home,
        local_rust_toolchain: access.local_rust_toolchain,
    });
    let record = run_inner(
        code,
        cancel,
        Limits::default(),
        capabilities.clone(),
        None,
        recorder,
        None,
    );
    let changes = capabilities.run.take_changes();
    Ok(FileRun { record, changes })
}

/// Summarize confirmed changes on a script failure, independently of raw
/// diff display. Only the first four masked path labels enter model context.
pub fn completion_summary(changes: &[Change]) -> Option<String> {
    if changes.is_empty() {
        return None;
    }
    let mut text = "Confirmed file changes (write/edit):".to_owned();
    for change in changes.iter().take(4) {
        let path = change.path.to_string_lossy();
        let path = super::redaction::mask(&path, super::redaction::Text::Plain);
        let end = path.floor_char_boundary(path.len().min(160));
        text.push_str(&format!(
            "\n- {} {}{}",
            if change.created { "created" } else { "changed" },
            json!(&path[..end]),
            if end < path.len() { "…" } else { "" }
        ));
    }
    if changes.len() > 4 {
        text.push_str(&format!("\n- {} more", changes.len() - 4));
    }
    Some(text)
}
