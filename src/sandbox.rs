use rquickjs::{CatchResultExt, Context, Function, Runtime, Value};
use serde::Serialize;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

const OUTPUT_BYTES: usize = 32 * 1024;
const MEMORY_BYTES: usize = 32 * 1024 * 1024;
const SOURCE_BYTES: usize = 64 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(1);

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

#[derive(Default)]
struct Output {
    text: String,
    truncated: bool,
}

impl Output {
    fn append(&mut self, text: &str) {
        let n =
            text.floor_char_boundary(OUTPUT_BYTES.saturating_sub(self.text.len()).min(text.len()));
        self.text.push_str(&text[..n]);
        self.truncated |= n < text.len();
    }
}

pub fn run(code: &str) -> RunResult {
    let output = Rc::new(RefCell::new(Output::default()));
    let result = evaluate(code, output.clone());
    let mut output = output.borrow_mut();
    let mut value = None;
    let mut error = None;
    let ok = result.is_ok();
    match result {
        Ok(Some(mut text)) => {
            let n = text.floor_char_boundary(
                OUTPUT_BYTES
                    .saturating_sub(output.text.len())
                    .min(text.len()),
            );
            output.truncated |= n < text.len();
            text.truncate(n);
            value = Some(text);
        }
        Ok(None) => {}
        Err(mut text) => {
            let n = text.floor_char_boundary(OUTPUT_BYTES.min(text.len()));
            output.truncated |= n < text.len();
            text.truncate(n);
            error = Some(text);
        }
    }
    RunResult {
        ok,
        logs: std::mem::take(&mut output.text),
        value,
        error,
        truncated: output.truncated,
    }
}

fn evaluate(code: &str, output: Rc<RefCell<Output>>) -> Result<Option<String>, String> {
    if code.len() > SOURCE_BYTES {
        return Err("Run source exceeds 64 KiB".into());
    }
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_memory_limit(MEMORY_BYTES);
    rt.set_max_stack_size(256 * 1024);
    let started = Instant::now();
    rt.set_interrupt_handler(Some(Box::new(move || started.elapsed() >= TIME_LIMIT)));
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    let result = ctx.with(|ctx| {
        let log = Function::new(ctx.clone(), move |line: String| {
            let mut output = output.borrow_mut();
            output.append(&line);
            output.append("\n");
        }).map_err(|e| e.to_string())?;
        ctx.globals().set("__log", log).map_err(|e| e.to_string())?;
        ctx.eval::<(), _>(r#"globalThis.console = {log: (...args) => __log(args.map(x => typeof x === 'string' ? x : JSON.stringify(x) ?? String(x)).join(' '))};"#).catch(&ctx).map_err(|e| e.to_string())?;
        let mut value: Value = ctx.eval(code).catch(&ctx).map_err(|e| e.to_string())?;
        if let Some(promise) = value.as_promise() {
            value = promise.finish().catch(&ctx).map_err(|e| e.to_string())?;
        }
        let serialized = ctx.json_stringify(value).catch(&ctx).map_err(|e| e.to_string())?;
        serialized.map(|s| s.to_string().map_err(|e| e.to_string())).transpose()
    });
    if started.elapsed() >= TIME_LIMIT {
        return Err("Run timed out".into());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_runtime_and_logs() {
        let first = run("globalThis.x = 42; console.log('hello', x); x");
        assert!(first.ok);
        assert_eq!(first.logs, "hello 42\n");
        assert_eq!(first.value.as_deref(), Some("42"));
        assert_eq!(run("typeof x").value.as_deref(), Some("\"undefined\""));
    }

    #[test]
    fn no_host_capabilities() {
        for name in ["require", "process", "fetch", "std", "os"] {
            assert_eq!(
                run(&format!("typeof {name}")).value.as_deref(),
                Some("\"undefined\"")
            );
        }
    }

    #[test]
    fn promises_and_errors() {
        assert_eq!(run("Promise.resolve(5)").value.as_deref(), Some("5"));
        assert!(!run("new Promise(() => {})").ok);
        assert!(!run("throw new Error('bad')").ok);
        assert!(!run("(").ok);
    }

    #[test]
    fn bounded_output() {
        let result = run("console.log('蓝'.repeat(20000)); 'done'");
        assert!(result.ok && result.truncated);
        assert!(result.logs.len() <= OUTPUT_BYTES);
    }

    #[test]
    fn interrupt_nonterminating_script() {
        assert_eq!(
            run("while (true) {}").error.as_deref(),
            Some("Run timed out")
        );
    }
}
