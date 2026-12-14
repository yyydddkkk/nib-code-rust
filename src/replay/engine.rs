use super::logs::Recording;
use crate::sandbox::{self, Capture, RunRecord};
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
    pub record: Option<RunRecord>,
    pub divergence: Option<String>,
    pub incomplete: bool,
    pub uses_time: bool,
    pub uses_random: bool,
}

const PRELUDE: &str = include_str!("virtual.js");

pub(super) fn evaluate(code: &str, rec: &Recording, script: bool) -> Evaluation {
    let mut result = Evaluation {
        output: String::new(),
        record: None,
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
    let logs = Rc::new(RefCell::new(Capture::default()));
    let canonical = rec.recording_id.is_some();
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
                capture.borrow_mut().append(&line);
            })?)?;
            let entries = serde_json::to_string(&rec.entries).map_err(|_| rquickjs::Error::Unknown)?;
            ctx.globals().set("__entries", entries)?;
            ctx.globals().set("__start", rec.start as f64)?;
            ctx.globals().set("__script", script)?;
            ctx.globals().set("__nativeFileTools",canonical)?;
            ctx.globals().set("__nativeProcessTools",rec.process_tools)?;
            ctx.globals().set("__nativeBackgroundTools",rec.background_tools)?;
            ctx.globals().set("__nativeLlmTools",rec.llm_tools)?;
            let driver: Object = ctx.eval(PRELUDE)?;
            let settle: Function = driver.get("settle")?;
            let status: Function = driver.get("status")?;
            let mut options = EvalOptions::default();
            options.promise = true;
            options.filename = Some("<run>".into());
            let completion = ctx.eval_with_options::<Promise, _>(code, options);
            // Each recorded delivery is separated by a complete microtask drain.
            let drain = || -> rquickjs::Result<()> {
                loop {
                    ctx.drain_jobs().map_err(|e| match e.into_value(&ctx) {
                        Ok(v) => ctx.throw(v),
                        Err(e) => e,
                    })?;
                    if !settle.call::<_, bool>(())? {
                        return Ok(());
                    }
                }
            };
            drain()?;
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
            let blocked = matches!(answer, Err(rquickjs::Error::WouldBlock));
            let (value, error) = match answer {
                Ok(value) => (value, None),
                Err(rquickjs::Error::WouldBlock) => (None, None),
                Err(e) if canonical => (None, Some(sandbox::describe_error(&ctx, e))),
                Err(e) => (None, Some(describe(&ctx, e))),
            };
            // toJSON, toString and error conversion may enqueue more calls.
            // Take the final status only after those continuations have run.
            drain()?;
            let state: Object = status.call(())?;
            result.divergence = state.get("divergence")?;
            result.uses_time = state.get("uses_time")?;
            result.uses_random = state.get("uses_random")?;
            if blocked && (canonical || result.divergence.is_none()) {
                result.incomplete = true;
            }
            if canonical {
                if !blocked {
                    let capture = std::mem::take(&mut *logs.borrow_mut());
                    result.incomplete |= capture.full_truncated;
                    result.record = Some(RunRecord::from_virtual(code, capture, value, error));
                }
                return Ok(());
            }
            let mut text = logs.borrow().full.trim_end_matches('\n').to_owned();
            if let Some(value) = value {
                append(&mut text, &format!("result: {value}"));
            }
            if let Some(message) = error {
                append(&mut text, &message);
                append(&mut text, "[Run script failed. Correct the script and continue the task; this error is not a reason to end the Turn.]");
            }
            if text.is_empty() { text = "(no output)".into(); }
            result.output = text;
            Ok(())
        })
    })();
    if run.is_err() || start.elapsed() >= Duration::from_secs(1) || logs.borrow().full_truncated {
        result.incomplete = true;
        if result.output.is_empty() {
            result.output = logs.borrow().full.clone();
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
    crate::sandbox::redaction::mask(text, crate::sandbox::redaction::Text::Rendered).into_owned()
}
