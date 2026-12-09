use super::*;

fn record(code: &str) -> RunRecord {
    run(code, Arc::new(AtomicBool::new(false)))
}

fn limited(code: &str, limits: Limits) -> RunRecord {
    run_with(
        code,
        Arc::new(AtomicBool::new(false)),
        limits,
        Arc::new(NoCapabilities),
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
    fn call(
        &self,
        name: &str,
        args: serde_json::Value,
        _: &Arc<AtomicBool>,
    ) -> Result<serde_json::Value, String> {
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
        let host = Arc::new(Echo);
        let weak = Arc::downgrade(&host);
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
            Arc::new(Echo),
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

struct Delayed {
    running: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}
impl Delayed {
    fn new() -> Self {
        Self {
            running: 0.into(),
            peak: 0.into(),
        }
    }
}
impl Capabilities for Delayed {
    fn names(&self) -> &[&str] {
        &["delay", "sleep"]
    }
    fn call(
        &self,
        _: &str,
        args: serde_json::Value,
        cancel: &Arc<AtomicBool>,
    ) -> Result<serde_json::Value, String> {
        let running = self.running.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak.fetch_max(running, Ordering::AcqRel);
        let deadline = Instant::now() + Duration::from_millis(args["ms"].as_u64().unwrap_or(10));
        while Instant::now() < deadline && !cancel.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.running.fetch_sub(1, Ordering::AcqRel);
        Ok(args["n"].clone())
    }
}

#[test]
fn mock_scheduler_bounds_concurrency_and_preserves_settlement_order() {
    let host = Arc::new(Delayed::new());
    let r = run_with(
        "const order=[]; const values=await Promise.all(Array.from({length:24},(_,n)=>tools.delay({n,ms:n===0?100:10}).then(v=>{order.push(v);return v}))); ({values,order})",
        Arc::new(AtomicBool::new(false)),
        Limits {
            time: Duration::from_millis(50),
            ..Limits::default()
        },
        host.clone(),
    );
    assert_eq!(r.end, End::Ok, "{r:?}");
    assert_eq!(r.calls.created, 24);
    assert_eq!(r.calls.count, 24);
    let peak = host.peak.load(Ordering::Acquire);
    assert!((2..=8).contains(&peak), "peak {peak}");
    assert_eq!(host.running.load(Ordering::Acquire), 0);
    let result: serde_json::Value = serde_json::from_str(r.value.as_deref().unwrap()).unwrap();
    assert_eq!(
        result["values"],
        serde_json::json!((0..24).collect::<Vec<_>>())
    );
    assert_ne!(result["order"][0], 0);
    assert_eq!(
        r.calls
            .entries
            .iter()
            .find(|entry| entry.seq == Some(0))
            .unwrap()
            .index,
        result["order"][0].as_u64().unwrap() as usize
    );
}

#[test]
fn mock_scheduler_cancel_joins_all_workers_and_drops_queued_results() {
    let host = Arc::new(Delayed::new());
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let host = host.clone();
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            while host.running.load(Ordering::Acquire) < 8
                && start.elapsed() < Duration::from_secs(1)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            cancel.store(true, Ordering::Release);
        })
    };
    let r = run_with(
        "await Promise.all(Array.from({length:24},(_,n)=>tools.delay({n,ms:1000})))",
        cancel,
        Limits::default(),
        host.clone(),
    );
    worker.join().unwrap();
    assert_eq!(r.end, End::Cancelled, "{r:?}");
    assert_eq!(r.calls.created, 24);
    assert_eq!(r.calls.count, 0);
    assert_eq!(host.peak.load(Ordering::Acquire), 8);
    assert_eq!(host.running.load(Ordering::Acquire), 0);
}

#[test]
fn mock_scheduler_records_only_bounded_delivery_metadata() {
    let r = run_with(
        "for(let n=0;n<205;n++) await tools.echo({n}); 7",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        Arc::new(Echo),
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.calls.created, 205);
    assert_eq!(r.calls.count, 205);
    assert_eq!(r.calls.entries.len(), 200);
    assert!(r.calls.tool_bytes > 200);
}

#[test]
fn timers_validate_and_exclude_waits_from_js_budget() {
    let host = Arc::new(Delayed::new());
    let r = run_with(
        "const bad=[undefined,null,true,'1',{},[],NaN,Infinity,-Infinity,-1,.5,2147483648]; const errors=await Promise.all(bad.map(ms=>tools.sleep(ms).then(()=>false,e=>e.message==='sleep: ms must be an integer in 0..2147483647'))); [errors.every(Boolean),await tools.sleep(0),await tools.sleep(-0),await tools.sleep(1)]",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        host.clone(),
    );
    assert_eq!(r.end, End::Ok, "{r:?}");
    assert_eq!(r.value.as_deref(), Some("[true,null,null,null]"));
    assert_eq!(r.calls.count, 3);
    assert_eq!(host.peak.load(Ordering::Acquire), 0);

    let r = run_with(
        "let settled=false;const p=tools.sleep(120).then(v=>{settled=true;return v});const before=settled;const value=await p;await tools.sleep(120);[before,settled,value]",
        Arc::new(AtomicBool::new(false)),
        Limits {
            time: Duration::from_millis(50),
            ..Limits::default()
        },
        host.clone(),
    );
    assert_eq!(r.end, End::Ok, "{r:?}");
    assert_eq!(r.value.as_deref(), Some("[false,true,null]"));
    assert!(r.elapsed_ms >= 240);
    assert_eq!(r.calls.tool_bytes, 8);

    let r = run_with(
        "const spin=()=>{const start=Date.now();while(Date.now()-start<65){}};spin();await tools.sleep(120);spin()",
        Arc::new(AtomicBool::new(false)),
        Limits {
            time: Duration::from_millis(100),
            ..Limits::default()
        },
        host.clone(),
    );
    assert_eq!(r.end, End::Timeout);
    assert_eq!(r.error.as_deref(), Some("Error: run timed out"));
}

#[test]
fn timers_do_not_take_worker_slots_and_rejected_scripts_discard_them() {
    let host = Arc::new(Delayed::new());
    let r = run_with(
        "const order=[]; const work=Promise.all(Array.from({length:8},(_,n)=>tools.delay({n,ms:120}))).then(()=>order.push('work')); const slow=tools.sleep(60).then(()=>order.push('slow')); const fast=tools.sleep(10).then(()=>order.push('fast')); await Promise.all([work,slow,fast]); order",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        host.clone(),
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.value.as_deref(), Some("[\"fast\",\"slow\",\"work\"]"));
    assert_eq!(r.calls.count, 10);
    assert_eq!(host.peak.load(Ordering::Acquire), 8);
    let r = run_with(
        "tools.sleep(2147483647);throw new Error('stop')",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        host.clone(),
    );
    assert_eq!(r.end, End::Error);
    assert!(r.elapsed_ms < 1000);
    assert_eq!(r.calls.count, 0);

    let r = run_with(
        "tools.sleep(10).then(()=>console.log('settled'));7",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        host.clone(),
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.console.full, "settled\n");
    assert_eq!(r.value.as_deref(), Some("7"));

    let cancel = Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        signal.store(true, Ordering::Release);
    });
    let r = run_with(
        "await tools.sleep(2147483647)",
        cancel,
        Limits::default(),
        host,
    );
    thread.join().unwrap();
    assert_eq!(r.end, End::Cancelled);
    assert_eq!(r.error.as_deref(), Some("Error: run canceled"));
    assert_eq!(r.calls.stopped, "[stopped before completion: sleep #0]");
    assert!(r.elapsed_ms < 1000);
}

#[test]
fn scheduler_records_actual_owned_results_in_delivery_order() {
    let recorder = Rc::new(RefCell::new(super::record::Recorder::new(true)));
    recorder.borrow_mut().begin(1, 0);
    let r = run_inner(
        "let values=await Promise.all([tools.delay({n:1,ms:100}),tools.delay({n:1,ms:10}),tools.delay({n:3,ms:10})]); values",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        Arc::new(Delayed::new()),
        None,
        Some(recorder.clone()),
        None,
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.value.as_deref(), Some("[1,1,3]"));
    recorder
        .borrow_mut()
        .finish(r.calls.created, &r.end, 42, 32768);
    let recorder = recorder.borrow();
    let rows: Vec<serde_json::Value> = std::str::from_utf8(recorder.rows())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 4);
    for (sequence, row) in rows.iter().take(3).enumerate() {
        let call = r
            .calls
            .entries
            .iter()
            .find(|call| call.seq == Some(sequence))
            .unwrap();
        assert_eq!(row["index"], call.index);
        assert_eq!(row["ok"], true);
    }
    assert_eq!(rows[2]["index"], 0);
    assert_eq!(
        rows[2]["result"]["same_as"],
        rows.iter().find(|row| row["index"] == 1).unwrap()["sha256"]
    );
    assert_eq!(rows[3]["meta"]["incomplete"], false);
}

#[test]
fn call_summary_uses_dispatched_calls_not_source_text_or_settlement_order() {
    let pure = record("false && tools.echo(); 7");
    assert_eq!(
        pure.tool_summary(MAX_CALL_RECORDS),
        serde_json::json!({"counts":[],"omitted":0,"failures":0,"files":[]})
    );
    let r = run_with(
        "await Promise.all([tools.echo({n:1}),tools.fail().catch(()=>null),tools.echo({n:3})]);7",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        Arc::new(Echo),
    );
    assert_eq!(r.end, End::Ok);
    let summary = r.tool_summary(MAX_CALL_RECORDS);
    assert_eq!(
        summary["counts"],
        serde_json::json!([{"name":"echo","count":2},{"name":"fail","count":1}])
    );
    assert_eq!(summary["failures"], 1);
    assert_eq!(summary["omitted"], 0);
    assert_eq!(summary["operations"][1]["failed"], true);
    let bounded = r.tool_summary(1);
    assert_eq!(bounded["omitted"], 2);
    assert_eq!(
        bounded["counts"],
        serde_json::json!([{"name":"echo","count":1}])
    );
    assert_eq!(r.call_records(2)[1]["run_index"], 2);
    assert_eq!(
        r.tool_bytes(),
        r.calls
            .entries
            .iter()
            .map(|c| c.result_bytes.unwrap())
            .sum::<usize>()
    );
}

#[test]
fn runtime_errors_retain_stack_and_source_excerpt() {
    let r = record("await Promise.resolve();\nconst value=null;\nvalue.missing();");
    assert_eq!(r.end, End::Error);
    let error = r.error.unwrap();
    assert!(error.starts_with("TypeError:"), "{error}");
    assert!(error.contains("<run>:3:"), "{error}");
    assert!(
        error.ends_with("source line 3: value.missing();"),
        "{error}"
    );
    let r = record("const ok=1;\nconst broken = \"oops\n\";");
    let error = r.error.unwrap();
    assert!(error.starts_with("SyntaxError:"), "{error}");
    assert!(error.contains("<run>:2:"), "{error}");
    assert!(
        error.contains("source line 2: const broken = \"oops"),
        "{error}"
    );
}

struct Denied;
impl Capabilities for Denied {
    fn names(&self) -> &[&str] {
        &["denied"]
    }
    fn admit(&self, _: &str, _: &str) -> Result<(), String> {
        Err("denied🙂".into())
    }
    fn call(
        &self,
        _: &str,
        _: serde_json::Value,
        _: &Arc<AtomicBool>,
    ) -> Result<serde_json::Value, String> {
        panic!("admission denial must not dispatch a worker")
    }
}

#[test]
fn rejected_admission_counts_only_returned_error_bytes_and_never_dispatches() {
    let recorder = Rc::new(RefCell::new(super::record::Recorder::new(true)));
    recorder.borrow_mut().begin(1, 0);
    let r = run_inner(
        "await tools.denied().catch(()=> 'caught')",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        Arc::new(Denied),
        None,
        Some(recorder.clone()),
        None,
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.value.as_deref(), Some("\"caught\""));
    assert_eq!(r.calls.tool_bytes, "denied🙂".len());
    assert!(!r.calls.entries[0].dispatched);
    assert!(!r.calls.entries[0].ok);
    assert_eq!(r.calls.entries[0].result_bytes, Some("denied🙂".len()));
    let row: serde_json::Value = serde_json::from_slice(recorder.borrow().rows()).unwrap();
    assert_eq!(row["error"], "denied🙂");
    assert_eq!(row["index"], 0);
    assert_eq!(row["seq"], 0);
}

#[test]
fn zero_sleep_does_not_starve_ready_workers_and_overdue_sleeps_use_deadline_order() {
    let host = Arc::new(Delayed::new());
    let r = run_with(
        "let done=false;const p=tools.delay({n:1,ms:20}).then(()=>done=true);while(!done) await tools.sleep(0);await p;done",
        Arc::new(AtomicBool::new(false)),
        Limits {
            time: Duration::from_millis(250),
            ..Limits::default()
        },
        host.clone(),
    );
    assert_eq!(r.end, End::Ok, "{:?}", r.error);
    assert_eq!(r.value.as_deref(), Some("true"));
    assert!(r.calls.entries.len() <= MAX_CALL_RECORDS);
    let r = run_with(
        "const order=[];const slow=tools.sleep(20).then(()=>order.push('slow'));const fast=tools.sleep(0).then(()=>order.push('fast'));const start=Date.now();while(Date.now()-start<40){};await Promise.all([slow,fast]);order",
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        host,
    );
    assert_eq!(r.end, End::Ok);
    assert_eq!(r.value.as_deref(), Some("[\"fast\",\"slow\"]"));
}

#[test]
fn stopped_facts_preserve_creation_indices_and_bound_queued_call_lists() {
    let host = Arc::new(Delayed::new());
    let r = run_with(
        "await tools.delay({n:1,ms:0}); const pending=Array.from({length:600},(_,n)=>tools.delay({n,ms:1000})); for(;;){};",
        Arc::new(AtomicBool::new(false)),
        Limits {
            time: Duration::from_millis(100),
            ..Limits::default()
        },
        host.clone(),
    );
    assert_eq!(r.end, End::Timeout);
    assert_eq!(r.calls.count, 1);
    assert!(
        r.calls
            .stopped
            .starts_with("[stopped before completion: delay #1, delay #2")
    );
    assert!(!r.calls.stopped.contains("delay #0"));
    assert!(r.calls.stopped.ends_with(" more]"));
    assert!(r.calls.stopped.len() <= 4096);
    let output = r
        .session_preview(16384, None)
        .unwrap()
        .session_display(true);
    assert!(output.contains(&r.calls.stopped));
    assert!(!output.contains("Run script failed"));
    assert!(output.len() <= 16384);
    assert_eq!(host.running.load(Ordering::Acquire), 0);
}

#[test]
fn pending_owned_arguments_are_bounded_outside_engine_heap() {
    let r = run_with(
        "let s='x'.repeat(800);const result=await Promise.all([tools.echo({s}).then(()=>true),tools.echo({s}).then(()=>false,e=>e.message.includes('pending argument byte limit'))]);result",
        Arc::new(AtomicBool::new(false)),
        Limits {
            pending_args: 1024,
            ..Limits::default()
        },
        Arc::new(Echo),
    );
    assert_eq!(r.end, End::Ok, "{:?}", r.error);
    assert_eq!(r.value.as_deref(), Some("[true,true]"));
    assert!(r.calls.entries[0].dispatched);
    assert!(!r.calls.entries[1].dispatched);
}
