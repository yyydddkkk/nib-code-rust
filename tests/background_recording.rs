//! Exercise the real file host, scheduler, recorder and receipt queue without
//! a provider, process capability or network access.
use nib::{
    background::{AgentOutcome, EventState, Jobs, QueryCapability, QueryOutcome, TaskBook, Via},
    sandbox::{End, RunAccess, record::Recorder, run_files},
    tools::files::Workspace,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

struct MockAgent;

impl QueryCapability for MockAgent {
    fn admit(&self, _: &str) -> Result<(), String> {
        unreachable!()
    }
    fn call(&self, _: Value, _: &AtomicBool) -> QueryOutcome {
        unreachable!()
    }
    fn admit_agent(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn agent(&self, _: &str, args: Value, cancel: &AtomicBool) -> AgentOutcome {
        let result = if args["prompt"] == "hold" {
            // Only stop can release this job. Bound a broken fixture as well.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::park_timeout(Duration::from_millis(1));
            }
            Err("interrupted fixture".into())
        } else {
            Ok(json!({"text":args["prompt"]}))
        };
        AgentOutcome {
            session: None,
            fork: false,
            query: QueryOutcome {
                result,
                usage: Default::default(),
            },
        }
    }
}

struct Fixture {
    jobs: Arc<Jobs>,
    recorder: Rc<RefCell<Recorder>>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            jobs: Arc::new(Jobs::new(
                TaskBook::new(Default::default(), Default::default()).unwrap(),
            )),
            recorder: Rc::new(RefCell::new(Recorder::new(true))),
        }
    }

    fn run(&self, run: usize, code: &str, names: &[&str]) -> Vec<Value> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let workspace = Workspace::new(&root, &tmp.path().join("state"), &[]).unwrap();
        self.recorder.borrow_mut().begin(1, run);
        let record = run_files(
            code,
            Arc::new(AtomicBool::new(false)),
            &workspace,
            Path::new("."),
            None,
            Some(self.recorder.clone()),
            RunAccess {
                output_directory: None,
                local_process_home: None,
                local_rust_toolchain: None,
                jobs: Some(self.jobs.clone()),
                scope: run as u64 + 1,
                query: Some(Arc::new(MockAgent)),
            },
        )
        .unwrap()
        .record;
        assert_eq!(record.end(), &End::Ok, "{}", record.preview().display());
        let calls = record.call_records(run);
        assert_eq!(calls.len(), names.len());
        let mut recorder = self.recorder.borrow_mut();
        recorder.finish_with_identity(
            record.created_calls(),
            record.end(),
            42,
            32768,
            Some("fixture"),
            (
                record.process_tools(),
                record.background_tools(),
                record.llm_tools(),
            ),
        );
        assert!(recorder.enabled());
        let mut rows: Vec<Value> = std::str::from_utf8(recorder.rows())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), names.len() + 1);
        for row in &rows {
            assert_eq!(row["step"], 1);
            assert_eq!(row["run"], run);
        }
        let end = rows.pop().unwrap();
        assert_eq!(end["meta"]["rust_recording_id"], "fixture");
        assert_eq!(end["meta"]["rust_background_tools"], true);
        assert_eq!(end["meta"]["incomplete"], false);
        assert_eq!(end["meta"]["end"], "ok");
        // Main observations are indexed by creation; sidecar rows by settlement.
        for (seq, row) in rows.iter().enumerate() {
            let index = row["index"].as_u64().unwrap() as usize;
            assert_eq!(row["seq"], seq);
            assert_eq!(calls[index]["seq"], seq);
            assert_eq!(calls[index]["name"], names[index]);
            assert_eq!(row["name"], names[index]);
            assert_eq!(row["ok"], calls[index]["ok"]);
            if let Some(bytes) = row["result"].as_str().or_else(|| row["error"].as_str()) {
                assert_eq!(calls[index]["result_bytes"], bytes.len());
            }
            assert_eq!(row["truncated"], false);
            if names[index] == "agent" {
                assert_eq!(calls[index]["background"], true);
                assert_eq!(row["args"]["background"], true);
            }
        }
        rows
    }
}

fn result(row: &Value) -> Value {
    assert_eq!(row["ok"], true);
    serde_json::from_str(row["result"].as_str().unwrap()).unwrap()
}

#[test]
fn pending_wait_is_recorded_on_settlement_and_cancellation_is_not_success() {
    let fixture = Fixture::new();
    let rows = fixture.run(
        0,
        r#"
        const slow = await tools.agent({prompt:"hold",background:true});
        const pending = tools.wait([slow.id]);
        const fast = await tools.agent({prompt:"verified ✓",background:true});
        await tools.wait([fast.id]);
        await tools.stop({id:slow.id,reason:"fixture teardown"});
        await pending;
        await tools.stop({id:slow.id,reason:"repeat"});
        await tools.wait([slow.id,fast.id])
    "#,
        &["agent", "wait", "agent", "wait", "stop", "stop", "wait"],
    );
    // Stop and the released wait may settle in either order.
    let order: Vec<_> = rows
        .iter()
        .map(|row| row["index"].as_u64().unwrap())
        .collect();
    assert!(
        matches!(
            order.as_slice(),
            [0, 2, 3, 4, 1, 5, 6] | [0, 2, 3, 1, 4, 5, 6]
        ),
        "{order:?}"
    );
    let mut calls = rows;
    calls.sort_by_key(|r| r["index"].as_u64().unwrap());
    for (start, id, ok, output) in [
        (0, "a1", false, "Task canceled"),
        (2, "a2", true, "verified ✓"),
    ] {
        assert_eq!(result(&calls[start]), json!({"background":true,"id":id}));
        let wait = &calls[start + 1];
        assert_eq!(wait["args"], json!([id]));
        let reply = result(wait);
        assert_eq!(reply["results"].as_array().unwrap().len(), 1);
        let task = &reply["results"][0];
        assert_eq!(task["id"], id);
        assert_eq!(task["ok"], ok);
        assert_eq!(task["output"], output);
    }
    assert_eq!(
        result(&calls[6]),
        json!({"ok":true,"results":[],"not_pending":["a1","a2"]})
    );

    let (events, stops) = fixture.jobs.drain_events().unwrap();
    use EventState::{Finished, Started};
    assert_eq!(
        events
            .iter()
            .map(|e| (e.id.as_str(), e.state, e.ok))
            .collect::<Vec<_>>(),
        [
            ("a1", Started, None),
            ("a2", Started, None),
            ("a2", Finished, Some(true)),
            ("a1", Finished, Some(false))
        ]
    );
    assert_eq!(stops.len(), 2);
    for (i, reason) in ["fixture teardown", "repeat"].iter().enumerate() {
        let call = &calls[4 + i];
        assert_eq!(call["args"], json!({"id":"a1","reason":reason}));
        let mut expected = json!({"id":"a1","reason":reason,"stopped":i==0});
        // The durable stop receipt stays compact. Only a successful tool
        // response includes the user-facing cancellation notice.
        assert_eq!(json!(stops[i]), expected);
        if i == 0 {
            expected["notice"] = json!(nib::background::STOP_NOTICE);
        }
        assert_eq!(result(call), expected);
    }
    assert_eq!(fixture.jobs.drain_events().unwrap(), (vec![], vec![]));
    let commit = || {
        fixture
            .jobs
            .commit(Via::Fold, &[1], true, 17, |_| Ok(()))
            .unwrap()
    };
    let batch = commit();
    assert_eq!(batch.output_bytes, Some(17));
    assert!(batch.fold_text.is_empty());
    assert_eq!(batch.deliveries.len(), 2);
    for (receipt, event) in batch.deliveries.iter().zip(&events[2..]) {
        assert_eq!(receipt.via, Via::Wait);
        assert_eq!(&receipt.event, event);
    }
    assert!(commit().deliveries.is_empty());
}

#[test]
fn rejected_stop_does_not_consume_or_duplicate_automatic_delivery() {
    let fixture = Fixture::new();
    let rows = fixture.run(
        0,
        r#"
        const job = await tools.agent({prompt:"automatic",background:true});
        await tools.stop({id:job.id,reason:" "}).catch(e => e.message)
        "#,
        &["agent", "stop"],
    );
    assert_eq!(result(&rows[0])["id"], "a1");
    assert_eq!(rows[1]["ok"], false);
    assert_eq!(rows[1]["error"], "nonblank stop reason required");
    assert!(rows[1].get("result").is_none());

    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.jobs.blocking().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "fixture did not finish");
        std::thread::park_timeout(Duration::from_millis(1));
    }
    let (events, stops) = fixture.jobs.drain_events().unwrap();
    assert!(stops.is_empty());
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].state, EventState::Started);
    assert_eq!(events[1].state, EventState::Finished);
    assert_eq!(events[1].ok, Some(true));

    let insert = || {
        fixture
            .jobs
            .commit(Via::Insert, &[], false, 0, |_| Ok(()))
            .unwrap()
    };
    let batch = insert();
    assert_eq!(batch.deliveries.len(), 1);
    assert_eq!(batch.deliveries[0].via, Via::Insert);
    assert_eq!(batch.deliveries[0].event, events[1]);
    assert_eq!(batch.messages.len(), 1);
    assert!(batch.messages[0].content.ends_with("automatic"));
    let next = insert();
    assert!(next.deliveries.is_empty() && next.messages.is_empty());
}

#[test]
fn reused_id_aliases_identical_payloads_not_calls_or_receipts() {
    let fixture = Fixture::new();
    let first = fixture.run(
        0,
        r#"
        const job = await tools.agent({prompt:"same",background:true});
        await tools.wait([job.id])
    "#,
        &["agent", "wait"],
    );
    let second = fixture.run(
        1,
        r#"
        const job = await tools.agent({id:"a1",prompt:"same",background:true});
        await tools.wait([job.id])
    "#,
        &["agent", "wait"],
    );
    assert_eq!(result(&first[0])["id"], "a1");
    assert_eq!(result(&first[1])["results"][0]["output"], "same");
    assert_eq!(second[0]["args"]["id"], "a1");
    for (original, repeated) in first.iter().zip(second) {
        assert_eq!(repeated["result"], json!({"same_as":original["sha256"]}));
        assert_eq!(repeated["sha256"], original["sha256"]);
    }
    let commit = |scope| {
        fixture
            .jobs
            .commit(Via::Wait, &[scope], true, 0, |_| Ok(()))
            .unwrap()
    };
    for scope in [1, 2] {
        let batch = commit(scope);
        assert_eq!(batch.deliveries.len(), 1);
        assert_eq!(batch.deliveries[0].event.id, "a1");
        assert!(commit(scope).deliveries.is_empty());
    }
}
