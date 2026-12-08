use super::logs::Recording;
use rquickjs::{
    Coerced, Context, Ctx, FromJs, Function, Object, Promise, Runtime, Value, context::EvalOptions,
};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

pub(super) struct Evaluation {
    pub output: String,
    pub divergence: Option<String>,
    pub incomplete: bool,
    pub uses_time: bool,
    pub uses_random: bool,
}

const CAPTURE: usize = 16 * 1024 * 1024;
const PRELUDE: &str = include_str!("virtual.js");

pub(super) fn evaluate(code: &str, rec: &Recording, script: bool) -> Evaluation {
    let mut result = Evaluation {
        output: String::new(),
        divergence: None,
        incomplete: false,
        uses_time: false,
        uses_random: false,
    };
    if code.len() > super::MAX_SCRIPT {
        result.incomplete = true;
        result.output = "Replay source exceeds byte limit".into();
        return result;
    }
    let logs = Rc::new(RefCell::new((String::new(), false)));
    let start = Instant::now();
    let run = (|| -> rquickjs::Result<()> {
        let rt = Runtime::new()?;
        rt.set_memory_limit(64 * 1024 * 1024);
        rt.set_max_stack_size(256 * 1024);
        rt.set_interrupt_handler(Some(Box::new(move || {
            start.elapsed() >= Duration::from_secs(1)
        })));
        let ctx = Context::full(&rt)?;
        ctx.with(|ctx| {
            let capture = logs.clone();
            ctx.globals().set("__log", Function::new(ctx.clone(), move |line: String| {
                let mut buf = capture.borrow_mut();
                let n = line.floor_char_boundary(line.len().min(CAPTURE.saturating_sub(buf.0.len())));
                buf.0.push_str(&line[..n]);
                buf.1 |= n != line.len();
            })?)?;
            let entries = serde_json::to_string(&rec.entries).map_err(|_| rquickjs::Error::Unknown)?;
            ctx.globals().set("__entries", entries)?;
            ctx.globals().set("__start", rec.start as f64)?;
            ctx.globals().set("__script", script)?;
            let driver: Object = ctx.eval(PRELUDE)?;
            let settle: Function = driver.get("settle")?;
            let status: Function = driver.get("status")?;
            let mut options = EvalOptions::default();
            options.promise = true;
            options.filename = Some("<run>".into());
            let completion = ctx.eval_with_options::<Promise, _>(code, options);
            // Each recorded delivery is separated by a complete microtask drain.
            loop {
                ctx.drain_jobs().map_err(|e| match e.into_value(&ctx) { Ok(v) => ctx.throw(v), Err(e) => e })?;
                if !settle.call::<_, bool>(())? { break; }
            }
            let state: Object = status.call(())?;
            result.divergence = state.get("divergence")?;
            result.uses_time = state.get("uses_time")?;
            result.uses_random = state.get("uses_random")?;
            let answer: rquickjs::Result<Option<String>> = (|| {
                let promise = completion?;
                let object: Object = promise.result().ok_or(rquickjs::Error::WouldBlock)??;
                let mut value: Value = object.get("value")?;
                if let Some(p) = value.as_promise() { value = p.result().ok_or(rquickjs::Error::WouldBlock)??; }
                if value.is_undefined() { return Ok(None); }
                match ctx.json_stringify(value.clone()) {
                    Ok(Some(s)) => Ok(Some(s.to_string()?)),
                    Ok(None) => Ok(Some(Coerced::<String>::from_js(&ctx, value)?.0)),
                    Err(rquickjs::Error::Exception) => { ctx.catch(); Ok(Some(Coerced::<String>::from_js(&ctx,value)?.0)) },
                    Err(e) => Err(e),
                }
            })();
            let mut text = logs.borrow().0.trim_end_matches('\n').to_owned();
            match answer {
                Ok(Some(value)) => append(&mut text, &format!("result: {value}")),
                Ok(None) => {}
                Err(e) => {
                    if matches!(e, rquickjs::Error::WouldBlock) {
                        if result.divergence.is_none() { result.incomplete = true; }
                    } else {
                        let message = describe(&ctx, e);
                        append(&mut text, &message);
                        append(&mut text, "[Run script failed. Correct the script and continue the task; this error is not a reason to end the Turn.]");
                    }
                }
            }
            if text.is_empty() { text = "(no output)".into(); }
            result.output = text;
            Ok(())
        })
    })();
    if run.is_err() || start.elapsed() >= Duration::from_secs(1) || logs.borrow().1 {
        result.incomplete = true;
        if result.output.is_empty() {
            result.output = logs.borrow().0.clone();
        }
    }
    result
}

fn append(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}
fn describe(ctx: &Ctx<'_>, e: rquickjs::Error) -> String {
    if matches!(e, rquickjs::Error::Exception) {
        let value = ctx.catch();
        Coerced::<String>::from_js(ctx, value)
            .map(|s| s.0)
            .unwrap_or_else(|_| "<unprintable error>".into())
    } else {
        e.to_string()
    }
}

pub(super) fn mask(text: &str) -> String {
    // Conservatively mask known credential families, including escaped JSON text.
    // The pinned exact token boundary/diagnostic location algorithm is deferred.
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?:gh[pous]_[A-Za-z0-9]{36}|sk-(?:proj|svcacct)-[A-Za-z0-9_-]{24,})")
            .unwrap()
    })
    .replace_all(text, "[REDACTED]")
    .into_owned()
}
