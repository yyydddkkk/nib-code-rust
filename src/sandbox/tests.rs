use super::*;

fn record(code: &str) -> RunRecord {
    run(code, Arc::new(AtomicBool::new(false)))
}

fn limited(code: &str, limits: Limits) -> RunRecord {
    run_with(
        code,
        Arc::new(AtomicBool::new(false)),
        limits,
        Rc::new(NoCapabilities),
    )
}

#[test]
fn fresh_runtime_and_logs() {
    let first = record("globalThis.x = 42; console.log('hello', x); x");
    assert_eq!(first.end, End::Ok);
    assert_eq!(first.console.full, "hello 42\n");
    assert_eq!(first.value.as_deref(), Some("42"));
    assert_eq!(record("typeof x").value.as_deref(), Some("\"undefined\""));
    assert_eq!(
        record("const x = [1,2].map(v => v * 2); ({a:x})")
            .value
            .as_deref(),
        Some("{\"a\":[2,4]}")
    );
}

#[test]
fn no_host_capabilities() {
    for name in [
        "require",
        "process",
        "fetch",
        "std",
        "os",
        "__host",
        "__log",
        "__names",
        "__benchReceived",
    ] {
        assert_eq!(
            record(&format!("typeof {name}")).value.as_deref(),
            Some("\"undefined\"")
        );
    }
    assert_eq!(record("Object.keys(tools)").value.as_deref(), Some("[]"));
}

#[test]
fn promises_and_errors() {
    let r = record("console.log('hi', {n:1}); await Promise.resolve(7)");
    assert_eq!(r.value.as_deref(), Some("7"));
    assert_eq!(r.console.full, "hi {\"n\":1}\n");
    assert_eq!(record("Promise.resolve(5)").value.as_deref(), Some("5"));
    assert_eq!(record("undefined").value, None);
    for (code, message) in [
        ("throw new TypeError('boom')", "TypeError: boom"),
        ("await Promise.reject(new Error('later'))", "Error: later"),
        (
            "await new Promise(() => {})",
            "Error: script is still awaiting",
        ),
        ("(", "SyntaxError:"),
        ("throw 'plain'", "plain"),
    ] {
        let r = record(code);
        assert_eq!(r.end, End::Error, "{r:?}");
        assert!(r.error.unwrap().starts_with(message));
    }
    let r =
        record("Promise.resolve().then(() => console.warn('unawaited')); throw new Error('bad')");
    assert_eq!(r.end, End::Error);
    assert_eq!(r.console.full, "unawaited\n");
}

#[test]
fn bounded_output_and_full_record() {
    let r = record("console.log('head'+'蓝'.repeat(20000)+'tail'); console.info('label'); 'done'");
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.console.full.len(), 60015);
    let p = r.preview();
    assert!(p.truncated && p.ok);
    assert!(p.logs.contains("head") && p.logs.contains("tail") && p.logs.contains("label"));
    assert!(p.logs.contains("bytes omitted"));
    assert!(p.value.unwrap().contains("\"done\""));
    assert_eq!(r.value.as_deref(), Some("\"done\""));
    let r = record("for(let i=0;i<100;i++) console.log(i);");
    assert_eq!(r.preview().logs, r.console.full);
    let r = record("for(let i=0;i<100;i++) console.log(i, 'x'.repeat(1000)); 'end'");
    let p = r.preview();
    assert!(p.logs.contains("entries 32–68 of 101"));
    assert!(p.logs.contains("99 "));
    assert!(p.logs.len() + p.value.unwrap().len() + 8 <= OUTPUT_BYTES);
}

#[test]
fn capture_cap_and_line_ranges() {
    let r = record(
        "let s='x'.repeat(1024*1024); for (let i=0;i<17;i++) console.log(s); console.log('last'); 'done'",
    );
    assert_eq!(r.end, End::Ok);
    assert!(r.console.full_truncated);
    assert_eq!(r.console.full.len(), 16 * 1024 * 1024);
    assert_eq!(r.console.bytes, 17 * (1024 * 1024 + 1) + 5);
    let p = r.preview();
    assert!(p.truncated);
    assert!(p.logs.contains("last"));
    assert!(p.value.unwrap().contains("done"));

    // Raw and escaped line ranges are known only for complete captures.
    let r = record("console.log('line\\n'.repeat(10000))");
    assert!(r.preview().logs.contains(" · lines "));
    let r = record("console.log({text:'line\\n'.repeat(8000)})");
    assert!(r.preview().logs.contains(" · lines "));
    let r = record("console.log('line\\n'.repeat(20000))");
    assert!(!r.preview().logs.contains(" · lines "));
}

#[test]
fn limits_and_conversion_interrupt() {
    let limits = Limits {
        time: Duration::from_millis(50),
        ..Limits::default()
    };
    for code in [
        "for (;;) {}",
        "({ get x() { for (;;) {} } })",
        "throw { toString() { for (;;) {} } }",
        "throw { toString() { return 'bad' }, get stack() { for (;;) {} } }",
        "function loop() { Promise.resolve().then(loop) }; loop()",
    ] {
        let r = limited(code, limits);
        assert_eq!(r.end, End::Timeout, "{code}: {r:?}");
    }
    let r = limited(
        "let a=[]; for (;;) a.push(new Array(1e5).fill(1));",
        Limits {
            memory_bytes: 8 * 1024 * 1024,
            ..Limits::default()
        },
    );
    assert_eq!(r.end, End::Error, "{r:?}");
    assert_eq!(record(&" ".repeat(SOURCE_BYTES + 1)).end, End::Error);
    assert_eq!(record("21*2").value.as_deref(), Some("42"));
}

#[test]
fn cancellation_and_recovery() {
    let cancel = Arc::new(AtomicBool::new(true));
    let r = run("console.log('not executed')", cancel.clone());
    assert_eq!(r.end, End::Cancelled);
    assert!(r.console.full.is_empty());
    cancel.store(false, Ordering::Release);
    let thread_cancel = cancel.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        thread_cancel.store(true, Ordering::Release);
    });
    let r = run("while (true) {}", cancel);
    thread.join().unwrap();
    assert_eq!(r.end, End::Cancelled);
    assert_eq!(record("42").value.as_deref(), Some("42"));
}

struct Echo;
impl Capabilities for Echo {
    fn names(&self) -> &[&str] {
        &["echo", "fail"]
    }
    fn call(&self, name: &str, args: serde_json::Value) -> Result<serde_json::Value, String> {
        if name == "fail" {
            Err("nope".into())
        } else {
            Ok(serde_json::json!({"tool":name, "args":args}))
        }
    }
}

#[test]
fn capability_ownership_is_released_at_every_exit() {
    for (code, end) in [
        ("await tools.echo()", End::Ok),
        ("tools.echo(); throw new Error('bad')", End::Error),
        ("await new Promise(()=>{})", End::Error),
        ("tools.echo(); for (;;) {}", End::Timeout),
    ] {
        let host = Rc::new(Echo);
        let weak = Rc::downgrade(&host);
        let r = run_with(
            code,
            Arc::new(AtomicBool::new(false)),
            Limits {
                time: Duration::from_millis(100),
                ..Limits::default()
            },
            host,
        );
        assert_eq!(r.end, end, "{code}: {r:?}");
        assert!(
            weak.upgrade().is_none(),
            "record retained a live capability"
        );
    }
}

#[test]
fn mock_tools_route_and_count_full_data() {
    let run = |code| {
        run_with(
            code,
            Arc::new(AtomicBool::new(false)),
            Limits::default(),
            Rc::new(Echo),
        )
    };
    let r = run(
        "const [a,b] = await Promise.all([tools.echo({x:1}),tools.echo()]); let msg; try { await tools.fail() } catch(e) {msg=e.message}; ({a,b,msg,keys:Object.keys(tools)})",
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(
        r.value.as_deref(),
        Some(
            r#"{"a":{"args":{"x":1},"tool":"echo"},"b":{"args":{},"tool":"echo"},"msg":"fail: nope","keys":["echo","fail"]}"#
        )
    );
    assert_eq!(r.calls.count, 3);
    assert_eq!(r.calls.tool_bytes, 30 + 25 + 4);
    let r = run(
        "let s='蓝'.repeat(30000); let r=await tools.echo({s}); console.log(r.args.s); r.args.s===s",
    );
    assert_eq!(r.value.as_deref(), Some("true"));
    assert!(r.calls.tool_bytes > OUTPUT_BYTES);
    assert!(r.preview().truncated);
    for (code, end, text) in [
        (
            "({toJSON(){tools.echo({x:1}).then(r=>console.log('converted',r.args.x)); return 7}})",
            End::Ok,
            "7",
        ),
        (
            "throw {toString(){tools.echo({x:1}).then(r=>console.log('converted',r.args.x));return 'original'}}",
            End::Error,
            "original",
        ),
    ] {
        let r = run(code);
        assert_eq!(r.end, end);
        assert_eq!(r.value.or(r.error).as_deref(), Some(text));
        assert_eq!(r.console.full, "converted 1\n");
        assert_eq!(r.calls.count, 1);
    }
}
