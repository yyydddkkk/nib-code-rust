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

/// The scheduler can offer a waiting read-only Run to its owner once.
/// A refusal keeps the original authority and execution in the foreground.
pub struct RunHandoff {
    started: std::time::Instant,
    limit_ms: u64,
    offered: AtomicBool,
    adopted: AtomicBool,
    offer: Box<dyn Fn() -> bool + Send + Sync>,
}

impl RunHandoff {
    pub fn new(limit_ms: u64, offer: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            started: std::time::Instant::now(),
            limit_ms,
            offered: false.into(),
            adopted: false.into(),
            offer: Box::new(offer),
        }
    }
}

struct FileHost {
    handoff: Option<RunHandoff>,
    run: RunFiles,
    view: Option<ViewAccess>,
    fetch: Option<crate::tools::web::FetchOrigin>,
    mcp: Option<Arc<crate::extensions::mcp::SessionMcp>>,
    search: Option<Arc<dyn crate::tools::search::web::SearchCapability>>,
    images: Mutex<Vec<crate::image::Image>>,
    stop: Arc<AtomicBool>,
    undo: Option<Arc<Mutex<UndoTurn>>>,
    local_process_home: Option<PathBuf>,
    local_rust_toolchain: Option<PathBuf>,
    jobs: Option<Arc<crate::background::Jobs>>,
    scope: u64,
    query: Option<Arc<dyn crate::background::QueryCapability>>,
    query_usage: Mutex<crate::background::QueryUsage>,
    query_calls: std::sync::atomic::AtomicUsize,
    names: Vec<&'static str>,
}
pub(super) const FILE_NAMES: &[&str] = &["read", "write", "edit", "glob", "grep", "sleep"];
pub(super) fn capability_names(
    process: bool,
    background: bool,
    query: bool,
    view: bool,
    fetch: bool,
    mcp: bool,
    search: bool,
) -> Vec<&'static str> {
    let mut names = FILE_NAMES.to_vec();
    if process {
        names.push("bash");
    }
    if query {
        names.extend(["llm", "agent"]);
    }
    if background {
        names.extend(["wait", "stop"]);
    }
    if view {
        names.push("view");
    }
    if fetch {
        names.push("fetch");
    }
    if mcp {
        names.extend(["mcp", "mcp_schema"]);
    }
    if search {
        names.push("search");
    }
    names
}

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

impl FileHost {
    fn attach_mcp_image(&self, item: &Value, cancel: &AtomicBool) -> &'static str {
        use crate::image::{MAX_BYTES, MAX_PER_RUN, store};
        use base64::{Engine, engine::general_purpose::STANDARD};
        let Some(view) = self.view.as_ref().filter(|access| access.vision) else {
            return "[image omitted]";
        };
        // Share the limit and the lock with concurrent tools.view calls.
        let mut images = self.images.lock().unwrap();
        if cancel.load(Ordering::Acquire) {
            return "[image omitted]";
        }
        if images.len() >= MAX_PER_RUN {
            return "[image omitted: Run image limit]";
        }
        let Some(data) = item["data"].as_str() else {
            return "[image omitted: InvalidImage]";
        };
        if data.len() > MAX_BYTES.div_ceil(3) * 4 {
            return "[image omitted: ImageTooLarge]";
        }
        let Ok(bytes) = STANDARD.decode(data) else {
            return "[image omitted: InvalidImage]";
        };
        if bytes.len() > MAX_BYTES {
            return "[image omitted: ImageTooLarge]";
        }
        match store(&view.directory, "mcp", &bytes) {
            Ok(image) => {
                images.push(image);
                "[image attached]"
            }
            Err(_) => "[image omitted: InvalidImage]",
        }
    }
}

impl Capabilities for FileHost {
    fn names(&self) -> &[&str] {
        &self.names
    }
    fn waiting(&self, pending: usize) {
        if let Some(gate) = &self.handoff
            && !gate.offered.load(Ordering::Relaxed)
            && gate.started.elapsed().as_millis()
                >= crate::background::auto_background_threshold(gate.limit_ms, pending) as u128
        {
            gate.offered.store(true, Ordering::Relaxed);
            gate.adopted.store((gate.offer)(), Ordering::Release);
        }
    }

    fn admit(&self, name: &str, args: &str) -> Result<(), String> {
        // Admission and the waiting callback both run on the JS owner.
        // No nested Jobs, mutation, credentialed or network work crosses adoption.
        if let Some(gate) = &self.handoff
            && !matches!(name, "read" | "glob" | "grep" | "sleep")
        {
            if gate.adopted.load(Ordering::Acquire) {
                return Err("background Run allows only read, glob, grep and sleep".into());
            }
            gate.offered.store(true, Ordering::Relaxed);
        }
        match name {
            "llm" => self
                .query
                .as_ref()
                .ok_or_else(|| "tool-free query unavailable".to_owned())?
                .admit(args),
            "agent" => self
                .query
                .as_ref()
                .ok_or_else(|| "tool-free agent unavailable".to_owned())?
                .admit_agent(args),
            _ => Ok(()),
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
                "llm" if self.query.is_some() => {
                    let query = self.query.as_ref().unwrap();
                    self.query_calls.fetch_add(1, Ordering::Relaxed);
                    let outcome = query.call(args, cancel);
                    self.query_usage.lock().unwrap().add(&outcome.usage);
                    outcome.result.map_err(|error| anyhow::anyhow!(error))?
                }
                "agent" if self.query.is_some() && self.jobs.is_some() => {
                    use crate::background::{JobOutcome, Kind, Status};
                    let query = self.query.as_ref().unwrap().clone();
                    let jobs = self.jobs.as_ref().unwrap();
                    let background = args["background"].as_bool() == Some(true);
                    let mut args = args;
                    let unavailable = |id: &str| {
                        json!({"id":id,"ok":false,"text":"",
                        "error":"unknown, busy or unavailable tool-free agent",
                        "usage":crate::background::QueryUsage::default(),"changes":[]})
                    };
                    let resume = args.get("resume").is_some();
                    if resume {
                        // Syntax (including conflicting selectors) was checked at
                        // admission. Resolve ownership before reserving a job.
                        let fields = args.as_object_mut().unwrap();
                        let selector = fields.remove("resume").unwrap();
                        fields.insert("id".into(), selector);
                        if query.admit_agent(&args.to_string()).is_err() {
                            return Ok(unavailable(args["id"].as_str().unwrap()));
                        }
                    }
                    let reuse = args["id"].as_str().map(str::to_owned);
                    let job = move |id: &str, cancel: &AtomicBool| {
                        let result = query.agent(id, args, cancel);
                        let usage = result.query.usage;
                        let (status, text, error) = match result.query.result {
                            Ok(value) => (
                                Status::Done,
                                value["text"].as_str().unwrap_or("").to_owned(),
                                None,
                            ),
                            Err(error) => (
                                if cancel.load(Ordering::Acquire) {
                                    Status::Canceled
                                } else {
                                    Status::Failed
                                },
                                String::new(),
                                Some(error),
                            ),
                        };
                        let bound = |value: &str| {
                            let value =
                                super::redaction::mask(value, super::redaction::Text::Plain);
                            let n = value.floor_char_boundary(value.len().min(65536));
                            let mut text = value[..n].to_owned();
                            if n < value.len() {
                                text.push_str("\n[truncated]");
                            }
                            text
                        };
                        let text = bound(&text);
                        let error = error.as_deref().map(bound);
                        let mut agent = json!({"id":id,"ok":status==Status::Done,"text":text,"usage":usage,"changes":[]});
                        if let Some(error) = &error {
                            agent["error"] = json!(error);
                        }
                        let body = error.unwrap_or(text);
                        let execution = json!({"agent_result":agent,"agent_session":result.session,"fork":result.fork});
                        JobOutcome {
                            status,
                            body,
                            execution: Some(execution),
                        }
                    };
                    let id = if let Some(reuse) = reuse {
                        match jobs.submit_agent_reuse(&reuse, job) {
                            Ok(id) => id,
                            Err(e) if resume && e.is::<crate::background::AgentBusy>() => {
                                return Ok(unavailable(&reuse));
                            }
                            Err(e) => return Err(e),
                        }
                    } else {
                        jobs.submit_named(Kind::Agent, job)?
                    };
                    if background {
                        json!({"id":id,"background":true})
                    } else {
                        let waited = jobs.wait(Some(vec![id.clone()]), self.scope, cancel)?;
                        waited["results"][0]["agent"].as_object().map(|_|waited["results"][0]["agent"].clone())
                            .unwrap_or_else(||json!({"id":id,"ok":false,"text":"","usage":crate::background::QueryUsage::default(),"changes":[],"error":"Task canceled"}))
                    }
                }
                "bash" if self.local_process_home.is_some() => {
                    use crate::{
                        background::{JobOutcome, Kind, Status},
                        platform::local_command,
                    };
                    let args: local_command::LocalArgs = serde_json::from_value(args)?;
                    let background = args.background;
                    let prepared = local_command::prepare(
                        run.paths(),
                        self.local_process_home.as_deref(),
                        run.cwd(),
                        args,
                        self.local_rust_toolchain.as_deref(),
                    )?;
                    if background {
                        let jobs = self
                            .jobs
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("No background jobs in this Session"))?;
                        let paths = run.paths().clone();
                        let home = self.local_process_home.clone();
                        let id=jobs.submit(Kind::Bash,move|cancel|{
                            match local_command::execute_prepared(&paths,home.as_deref(),prepared,cancel) {
                                Ok(result)=>{
                                    let status=if result.timed_out {
                                        if cancel.load(Ordering::Acquire){Status::Canceled}else{Status::TimedOut}
                                    } else if result.exit_code==Some(0) {Status::Done}else{Status::Failed};
                                    JobOutcome{status,body:result.output,execution:Some(json!({"exit_code":result.exit_code,"timed_out":result.timed_out,"elapsed_ms":result.elapsed_ms}))}
                                }
                                Err(error)=>JobOutcome{status:Status::Failed,body:error.to_string(),execution:None}
                            }
                        })?;
                        json!({"id":id,"background":true})
                    } else {
                        json!(local_command::execute_prepared(
                            run.paths(),
                            self.local_process_home.as_deref(),
                            prepared,
                            cancel
                        )?)
                    }
                }
                "wait" if self.jobs.is_some() => {
                    let ids = match args {
                        Value::Array(values) => Some(
                            values
                                .into_iter()
                                .map(|value| {
                                    value
                                        .as_str()
                                        .map(str::to_owned)
                                        .ok_or_else(|| anyhow::anyhow!("task ids must be strings"))
                                })
                                .collect::<Result<Vec<_>>>()?,
                        ),
                        Value::Object(_) => None,
                        _ => anyhow::bail!("expected an optional array of task ids"),
                    };
                    self.jobs.as_ref().unwrap().wait(ids, self.scope, cancel)?
                }
                "stop" if self.jobs.is_some() => {
                    let id = args["id"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("task id required"))?;
                    let reason = args["reason"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("stop reason required"))?;
                    let stop = self.jobs.as_ref().unwrap().stop(id, reason)?;
                    let mut result = json!(stop);
                    if let Some(notice) = stop.notice() {
                        result["notice"] = json!(notice);
                    }
                    result
                }
                "mcp" | "mcp_schema" => self
                    .mcp
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("MCP unavailable"))?
                    .invoke_with_images(name, args, cancel, |item| {
                        self.attach_mcp_image(item, cancel)
                    })?,
                "search" => self
                    .search
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("search unavailable"))?
                    .search(args, cancel)?,
                "fetch" => {
                    let origin = self
                        .fetch
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("fetch unavailable"))?;
                    let options = serde_json::from_value(args).map_err(|_| {
                        anyhow::anyhow!(
                            "expected {{ url: string, raw?: boolean, timeout_ms?: number }}"
                        )
                    })?;
                    serde_json::to_value(origin.get(options, cancel)?)?
                }
                "view" if self.view.is_some() => {
                    let access = self.view.as_ref().unwrap();
                    // A Run can issue views concurrently. Keep the limit check,
                    // preparation and ownership transfer in one critical section.
                    let mut images = self.images.lock().unwrap();
                    if images.len() >= crate::image::MAX_PER_RUN {
                        json!({"ok": false, "error":format!("at most {} images per Run", crate::image::MAX_PER_RUN)})
                    } else {
                        let view = run.prepare_view(&args, access.vision, &access.directory)?;
                        let metadata = view.metadata();
                        if let crate::tools::files::PreparedView::Ready(image) = view {
                            images.push(image);
                        }
                        metadata
                    }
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

pub struct ViewAccess {
    pub directory: PathBuf,
    pub vision: bool,
}

pub struct RunAccess {
    pub handoff: Option<RunHandoff>,
    pub view: Option<ViewAccess>,
    pub fetch: Option<crate::tools::web::FetchOrigin>,
    pub mcp: Option<Arc<crate::extensions::mcp::SessionMcp>>,
    pub search: Option<Arc<dyn crate::tools::search::web::SearchCapability>>,
    pub output_directory: Option<PathBuf>,
    pub local_process_home: Option<PathBuf>,
    pub local_rust_toolchain: Option<PathBuf>,
    pub jobs: Option<Arc<crate::background::Jobs>>,
    pub scope: u64,
    pub query: Option<Arc<dyn crate::background::QueryCapability>>,
}

pub struct FileRun {
    pub images: Vec<crate::image::Image>,
    pub record: RunRecord,
    pub changes: Vec<Change>,
    pub query_usage: crate::background::QueryUsage,
    pub query_calls: u64,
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
    let names = capability_names(
        access.local_process_home.is_some(),
        access.jobs.is_some() && (access.local_process_home.is_some() || access.query.is_some()),
        access.query.is_some(),
        access.view.is_some(),
        access.fetch.is_some(),
        access.mcp.is_some(),
        access.search.is_some(),
    );
    let capabilities = Arc::new(FileHost {
        run: scope,
        handoff: access.handoff,
        view: access.view,
        fetch: access.fetch,
        mcp: access.mcp,
        search: access.search,
        images: Default::default(),
        stop,
        undo,
        local_process_home: access.local_process_home,
        local_rust_toolchain: access.local_rust_toolchain,
        jobs: access.jobs,
        scope: access.scope,
        query: access.query,
        query_usage: Default::default(),
        query_calls: 0.into(),
        names,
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
    let query_usage = capabilities.query_usage.lock().unwrap().clone();
    let query_calls = capabilities.query_calls.load(Ordering::Relaxed) as u64;
    let images = std::mem::take(&mut *capabilities.images.lock().unwrap());
    Ok(FileRun {
        images,
        record,
        changes,
        query_usage,
        query_calls,
    })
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
