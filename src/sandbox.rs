mod output;

use output::Capture;
use rquickjs::{
    Coerced, Context, Ctx, Error, FromJs, Function, Object, Promise, Runtime, Value,
    context::EvalOptions,
};
use serde::Serialize;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const OUTPUT_BYTES: usize = 32 * 1024;
const MEMORY_BYTES: usize = 32 * 1024 * 1024;
const SOURCE_BYTES: usize = 64 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(1);
const MAX_CALL_RECORDS: usize = 256;

#[derive(Clone, Copy)]
struct Limits {
    source_bytes: usize,
    memory_bytes: usize,
    stack_bytes: usize,
    time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            source_bytes: SOURCE_BYTES,
            memory_bytes: MEMORY_BYTES,
            stack_bytes: 256 * 1024,
            time: TIME_LIMIT,
        }
    }
}

// This is the current CLI/model presentation envelope, not the Run's owned data.
#[derive(Debug, Serialize)]
pub struct RunResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub logs: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum End {
    Ok,
    Error,
    Timeout,
    Cancelled,
}

// In-memory Run record; Session owns durable identity, persistence, and policy.
#[derive(Debug, Serialize)]
pub struct RunRecord {
    source: String,
    source_bytes: usize,
    end: End,
    value: Option<String>,
    error: Option<String>,
    console: Capture,
    calls: CallRecords,
    elapsed_ms: u128,
}

impl RunRecord {
    pub fn preview(&self) -> RunResult {
        self.preview_with_budget(OUTPUT_BYTES)
    }

    fn preview_with_budget(&self, budget: usize) -> RunResult {
        let ok = self.end == End::Ok;
        let completion = self
            .value
            .as_deref()
            .map(|v| ("result", v))
            .or_else(|| self.error.as_deref().map(|e| ("error", e)));
        let (logs, completion, truncated) = self.console.preview(completion, budget);
        let (value, error) = if ok {
            (completion, None)
        } else {
            (None, completion)
        };
        RunResult {
            ok,
            logs,
            value,
            error,
            truncated,
        }
    }
}

// A synchronous, pure, bounded capability interface. No production host
// capabilities are installed. Worker scheduling and cancellation of blocking
// operations require a separate owned integration.
trait Capabilities {
    fn names(&self) -> &[&str];
    fn call(&self, name: &str, args: serde_json::Value) -> Result<serde_json::Value, String>;
}

struct NoCapabilities;
impl Capabilities for NoCapabilities {
    fn names(&self) -> &[&str] {
        &[]
    }
    fn call(&self, _: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
        Err("Capability unavailable".into())
    }
}

#[derive(Debug, Serialize)]
struct CallRecord {
    index: usize,
    name: String,
    ok: bool,
    result_bytes: usize,
}

#[derive(Debug, Default, Serialize)]
struct CallRecords {
    count: usize,
    tool_bytes: usize,
    entries: Vec<CallRecord>,
}

impl CallRecords {
    fn delivered(&mut self, name: String, ok: bool, bytes: usize) {
        self.count += 1;
        self.tool_bytes = self.tool_bytes.saturating_add(bytes);
        if self.entries.len() < MAX_CALL_RECORDS {
            self.entries.push(CallRecord {
                index: self.count - 1,
                name,
                ok,
                result_bytes: bytes,
            });
        }
    }
}

pub fn run(code: &str, cancel: Arc<AtomicBool>) -> RunRecord {
    run_with(code, cancel, Limits::default(), Rc::new(NoCapabilities))
}

fn run_with(
    code: &str,
    cancel: Arc<AtomicBool>,
    limits: Limits,
    capabilities: Rc<dyn Capabilities>,
) -> RunRecord {
    let started = Instant::now();
    let console = Rc::new(RefCell::new(Capture::default()));
    let calls = Rc::new(RefCell::new(CallRecords::default()));
    let result = if cancel.load(Ordering::Acquire) {
        Err("Run canceled".into())
    } else if code.len() > limits.source_bytes {
        Err(format!(
            "Run source exceeds {} KiB",
            limits.source_bytes / 1024
        ))
    } else {
        evaluate(
            code,
            cancel.clone(),
            started,
            limits,
            console.clone(),
            calls.clone(),
            capabilities,
        )
    };
    let (end, value, error) = if cancel.load(Ordering::Acquire) {
        (End::Cancelled, None, Some("Run canceled".into()))
    } else if started.elapsed() >= limits.time {
        (End::Timeout, None, Some("Run timed out".into()))
    } else {
        match result {
            Ok(value) => (End::Ok, value, None),
            Err(error) => (End::Error, None, Some(error)),
        }
    };
    RunRecord {
        source: code[..code.floor_char_boundary(code.len().min(limits.source_bytes))].into(),
        source_bytes: code.len(),
        end,
        value,
        error,
        console: std::mem::take(&mut *console.borrow_mut()),
        calls: std::mem::take(&mut *calls.borrow_mut()),
        elapsed_ms: started.elapsed().as_millis(),
    }
}

const PRELUDE: &str = r#"
(() => {
    const log = globalThis.__log, host = globalThis.__host;
    const names = JSON.parse(globalThis.__names);
    delete globalThis.__log; delete globalThis.__host; delete globalThis.__names;
    const stringify = JSON.stringify, str = String;
    const fmt = x => {
        if (typeof x === 'string') return x;
        try { return stringify(x) ?? str(x); } catch { return str(x); }
    };
    const out = (...args) => log(args.map(fmt).join(' ') + '\n');
    globalThis.console = Object.freeze({log:out, info:out, warn:out, error:out});
    globalThis.tools = Object.freeze(Object.fromEntries(names.map(name => [
        name, async args => {
            try { return host(name, stringify(args ?? {})); }
            catch (error) { throw new Error(name + ': ' + error.message); }
        }
    ])));
})();
"#;

fn evaluate(
    code: &str,
    cancel: Arc<AtomicBool>,
    started: Instant,
    limits: Limits,
    console: Rc<RefCell<Capture>>,
    calls: Rc<RefCell<CallRecords>>,
    capabilities: Rc<dyn Capabilities>,
) -> Result<Option<String>, String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_memory_limit(limits.memory_bytes);
    rt.set_max_stack_size(limits.stack_bytes);
    rt.set_interrupt_handler(Some(Box::new(move || {
        cancel.load(Ordering::Acquire) || started.elapsed() >= limits.time
    })));
    let context = Context::full(&rt).map_err(|e| e.to_string())?;
    context.with(|ctx| {
        let result = install(&ctx, console, calls, capabilities)
            .and_then(|()| {
                let mut options = EvalOptions::default();
                options.promise = true;
                options.filename = Some("<run>".into());
                let promise: Promise = ctx.eval_with_options(code, options)?;
                // Drain even on a rejected top-level promise or a fulfilled script
                // with unawaited microtasks.
                drain(&ctx)?;
                let completion: Object = promise.result().ok_or(Error::WouldBlock)??;
                let mut value: Value = completion.get("value")?;
                // Retain the prototype's implicit awaiting of a final Promise.
                if let Some(promise) = value.as_promise() {
                    value = promise.result().ok_or(Error::WouldBlock)??;
                }
                if value.is_undefined() {
                    return Ok(None);
                }
                match ctx.json_stringify(value.clone()) {
                    Ok(Some(text)) => Ok(Some(text.to_string()?)),
                    Ok(None) => Ok(Some(Coerced::<String>::from_js(&ctx, value)?.0)),
                    Err(Error::Exception) => {
                        // Match the reference's fallback for non-JSON values.
                        ctx.catch();
                        Ok(Some(Coerced::<String>::from_js(&ctx, value)?.0))
                    }
                    Err(e) => Err(e),
                }
            })
            .map_err(|e| describe_error(&ctx, e));
        // Conversion callbacks (toJSON, toString, stack getters) may have
        // queued further jobs. Preserve the original error if both fail.
        let after = drain(&ctx).map_err(|e| describe_error(&ctx, e));
        result.and_then(|value| after.map(|()| value))
    })
}

fn drain(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    ctx.drain_jobs().map_err(|e| match e.into_value(ctx) {
        Ok(value) => ctx.throw(value),
        Err(error) => error,
    })
}

fn describe_error(ctx: &Ctx<'_>, error: Error) -> String {
    if matches!(error, Error::WouldBlock) {
        return "Error: script is still awaiting something that can never settle".into();
    }
    if !matches!(error, Error::Exception) {
        return error.to_string();
    }
    let value = ctx.catch();
    let message = Coerced::<String>::from_js(ctx, value.clone())
        .map(|s| s.0)
        .unwrap_or_else(|_| {
            ctx.catch();
            "<unprintable>".into()
        });
    let stack = value
        .as_object()
        .and_then(|o| o.get::<_, Option<Coerced<String>>>("stack").ok().flatten());
    match stack {
        Some(stack) if !stack.0.is_empty() => {
            format!("{message}\n{}", stack.0.trim_end_matches('\n'))
        }
        _ => message,
    }
}

fn install<'js>(
    ctx: &Ctx<'js>,
    console: Rc<RefCell<Capture>>,
    calls: Rc<RefCell<CallRecords>>,
    capabilities: Rc<dyn Capabilities>,
) -> rquickjs::Result<()> {
    let log = Function::new(ctx.clone(), move |line: String| {
        console.borrow_mut().append(&line)
    })?;
    let names = serde_json::to_string(capabilities.names()).expect("serialize names");
    let host = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, name: String, args: String| {
            let result = if capabilities.names().contains(&name.as_str()) {
                serde_json::from_str(&args)
                    .map_err(|e| e.to_string())
                    .and_then(|args| capabilities.call(&name, args))
                    .and_then(|value| serde_json::to_string(&value).map_err(|e| e.to_string()))
            } else {
                Err("Capability unavailable".into())
            };
            match result {
                Ok(text) => {
                    let value = ctx.json_parse(text.as_bytes())?;
                    calls.borrow_mut().delivered(name, true, text.len());
                    Ok(value)
                }
                Err(text) => {
                    let exception = rquickjs::Exception::from_message(ctx.clone(), &text)?;
                    calls.borrow_mut().delivered(name, false, text.len());
                    Err(exception.throw())
                }
            }
        },
    )?;
    ctx.globals().set("__log", log)?;
    ctx.globals().set("__host", host)?;
    ctx.globals().set("__names", names)?;
    ctx.eval(PRELUDE)
}

#[cfg(test)]
mod tests;
