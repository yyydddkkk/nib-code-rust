use super::*;
use serde_json::json;

fn book() -> TaskBook {
    TaskBook::new(
        Limits {
            agent: 1,
            ..Limits::default()
        },
        TaskIds::default(),
    )
    .unwrap()
}
fn register_running(b: &mut TaskBook, kind: Kind, detached: bool) -> String {
    let e = b.register(kind, detached).unwrap();
    b.start(&e.id).unwrap();
    e.id
}
fn commit(b: &mut TaskBook, via: Via, scopes: &[u64], step: bool, bytes: u64) -> Batch {
    b.commit(via, scopes, step, bytes, |_| Ok(())).unwrap()
}
fn ids(batch: &Batch) -> Vec<&str> {
    batch
        .deliveries
        .iter()
        .map(|d| d.event.id.as_str())
        .collect()
}

#[test]
fn only_busy_agent_reservations_are_contention() {
    let mut b = book();
    let id = register_running(&mut b, Kind::Agent, false);
    assert!(b.register_agent_reuse(&id).unwrap_err().is::<AgentBusy>());
    b.finish(&id, Status::Done, "done", None).unwrap();
    assert!(b.register_agent_reuse(&id).unwrap_err().is::<AgentBusy>());
    assert!(!b.register_agent_reuse("a2").unwrap_err().is::<AgentBusy>());
    commit(&mut b, Via::Insert, &[], false, 0);
    assert_eq!(b.register_agent_reuse(&id).unwrap().id, id);
}

#[test]
fn separate_counters_and_concurrency() {
    let mut b = book();
    let a1 = register_running(&mut b, Kind::Agent, false);
    let a2 = b.register(Kind::Agent, false).unwrap().id;
    assert!(b.start(&a2).is_err());
    assert!(b.finish(&a2, Status::Done, "not started", None).is_err());
    for n in 1..=8 {
        assert_eq!(register_running(&mut b, Kind::Bash, false), format!("b{n}"));
    }
    assert!(b.register(Kind::Bash, false).is_err());
    assert_eq!(b.ids().bash, 8);
    assert!(b.register(Kind::Run, true).is_err());
    assert_eq!(b.ids().run, 0);
    assert_eq!(register_running(&mut b, Kind::Run, false), "r1");
    b.finish(&a1, Status::Failed, "mock failure", None).unwrap();
    b.start(&a2).unwrap();
    assert!(b.finish(&a1, Status::Done, "duplicate", None).is_err());
    assert_eq!(b.queued().next().unwrap().event.ok, Some(false));
    b.finish("b1", Status::TimedOut, "mock timeout", None)
        .unwrap();
    assert_eq!(register_running(&mut b, Kind::Bash, false), "b9");
}

#[test]
fn detached_lifecycle_and_stop() {
    let mut b = book();
    let service = register_running(&mut b, Kind::Bash, true);
    let ordinary = register_running(&mut b, Kind::Run, false);
    assert_eq!(b.blocking(), std::slice::from_ref(&ordinary));
    b.finish(&ordinary, Status::Done, "pass", None).unwrap();
    assert!(b.blocking().is_empty());
    assert_eq!(b.status(&service), Some(Status::Running));
    assert!(b.stop(&service, " \t\n ").is_err());
    assert!(b.stop("b999", "mock reason").is_err());
    assert_eq!(b.status(&service), Some(Status::Running));
    let first = b.stop(&service, "mock reason").unwrap();
    assert!(first.stopped);
    assert_eq!(first.notice(), Some(STOP_NOTICE));
    let next = b.stop(&service, "again").unwrap();
    assert!(!next.stopped);
    assert_eq!(next.notice(), None);
    assert_eq!(b.status(&service), Some(Status::Canceled));
    let queued = commit(&mut b, Via::Insert, &[], false, 0);
    assert_eq!(ids(&queued), ["r1", "b1"]);
    assert_eq!(queued.deliveries[1].event.ok, Some(false));
    assert!(
        commit(&mut b, Via::Insert, &[], false, 0)
            .deliveries
            .is_empty()
    );
    let other = register_running(&mut b, Kind::Bash, true);
    assert_eq!(b.cancel_all(), std::slice::from_ref(&other));
    assert_eq!(b.status(&other), Some(Status::Canceled));
    assert!(b.queued().next().is_none());
}

#[test]
fn completion_order_and_rollback_and_byte_carry() {
    let mut b = book();
    let one = register_running(&mut b, Kind::Bash, true);
    let two = register_running(&mut b, Kind::Bash, false);
    b.finish(&two, Status::Done, "你好🙂", None).unwrap();
    b.finish(&one, Status::Failed, "nonzero", None).unwrap();
    let failed = b.commit(Via::Insert, &[], false, 0, |_| {
        anyhow::bail!("synthetic append failure")
    });
    assert!(failed.is_err());
    assert_eq!(b.pending_bytes(), 0);
    let insert = commit(&mut b, Via::Insert, &[], false, 0);
    assert_eq!(ids(&insert), ["b2", "b1"]);
    assert!(insert.output_bytes.is_none());
    let bytes: u64 = insert.messages.iter().map(|m| m.content.len() as u64).sum();
    assert_eq!(b.pending_bytes(), bytes);
    // Failed/canceled receiving Step: no new billing record.
    assert!(
        b.commit(Via::Wait, &[], true, 3, |_| anyhow::bail!("failed Step"))
            .is_err()
    );
    assert_eq!(b.pending_bytes(), bytes);
    let three = register_running(&mut b, Kind::Run, false);
    b.finish(&three, Status::Done, "own run", None).unwrap();
    let fold = commit(&mut b, Via::Fold, &[], true, 3);
    assert_eq!(fold.output_bytes, Some(bytes + 3));
    assert!(fold.messages.is_empty());
    assert_eq!(fold.fold_text, "\n\n[background run r1 finished]\nown run");
    assert_eq!(b.pending_bytes(), fold.deliveries[0].output_bytes);
    let charged = commit(&mut b, Via::Wait, &[], true, 7);
    assert_eq!(
        charged.output_bytes,
        Some(fold.deliveries[0].output_bytes + 7)
    );
    assert_eq!(
        commit(&mut b, Via::Wait, &[], true, 9).output_bytes,
        Some(9)
    );
}

#[test]
fn wait_receipts_follow_nested_runs() {
    let mut b = book();
    let first = register_running(&mut b, Kind::Bash, false);
    b.finish(&first, Status::Done, "first", None).unwrap();
    assert!(b.claim(&first, 1).is_some());
    assert!(b.claim(&first, 1).is_none());
    let inner = register_running(&mut b, Kind::Run, false);
    b.finish(&inner, Status::Done, "inner", Some(1)).unwrap();
    assert!(b.claim(&inner, 2).is_some());
    assert!(
        commit(&mut b, Via::Wait, &[1], false, 0)
            .deliveries
            .is_empty()
    );
    let outer = register_running(&mut b, Kind::Run, false);
    b.finish(&outer, Status::Done, "outer", Some(2)).unwrap();
    let abandoned = register_running(&mut b, Kind::Bash, false);
    b.finish(&abandoned, Status::Done, "abandoned", None)
        .unwrap();
    b.claim(&abandoned, 3).unwrap();
    b.discard_aborted_waits();
    let batch = commit(&mut b, Via::Insert, &[], false, 0);
    assert_eq!(ids(&batch), ["r2", "b1", "r1"]);
    assert_eq!(
        batch.deliveries.iter().map(|d| d.via).collect::<Vec<_>>(),
        [Via::Insert, Via::Wait, Via::Wait]
    );
    assert_eq!(b.pending_bytes(), batch.deliveries[0].output_bytes);
    assert!(
        commit(&mut b, Via::Wait, &[2, 3], false, 0)
            .deliveries
            .is_empty()
    );
}

#[test]
fn bounded_utf8_and_task_capacity() {
    let mut b = TaskBook::new(
        Limits {
            tasks: 1,
            output_bytes: 128,
            ..Limits::default()
        },
        TaskIds::default(),
    )
    .unwrap();
    let id = register_running(&mut b, Kind::Agent, false);
    b.finish(&id, Status::Done, &"🙂".repeat(100), None)
        .unwrap();
    let result = b.queued().next().unwrap();
    assert!(result.text.len() <= 128);
    assert!(result.text.ends_with("[truncated]"));
    assert_eq!(result.event.ok, Some(true));
    assert!(b.register(Kind::Agent, false).is_err());
}

#[test]
fn recovery_legacy_fifo_and_structured_receipts() {
    let mut r = Recovery::default();
    let events = [
        json!({"messages":[{"role":"system", "content":"s"}]}),
        json!({"background":{"id":"a1","kind":"agent","state":"started"}}),
        json!({"background":{"id":"b9","kind":"bash","state":"started"}}),
        json!({"background":{"id":"a1","kind":"agent","state":"started"}}),
        json!({"agent_session":{"id":"a1","session":"child","fork":true}}),
        json!({"from":1,"messages":[{"role":"user","content":"你好🙂","source":"background","background_id":"a1","background_ok":true}]}),
        json!({"calls":[{"id":"r7"}],"task_ids":{"agent":201,"bash":10,"run":6},"from":2,"messages":[]}),
    ];
    for event in events {
        r.observe(&event).unwrap();
    }
    assert_eq!(r.pending_bytes, 10);
    assert_eq!(
        r.ids,
        TaskIds {
            agent: 201,
            bash: 10,
            run: 7
        }
    );
    assert_eq!(r.agent_sessions[0]["fork"], true);
    assert_eq!(r.repairs()[0].ok, Some(true));
    assert_eq!(
        r.lost()
            .iter()
            .map(|c| c.event.id.as_str())
            .collect::<Vec<_>>(),
        ["b9", "a1"]
    );
    for repair in r.repair_records() {
        r.observe(&repair).unwrap();
    }
    assert!(r.repairs().is_empty());
    let mut book = TaskBook::resume(Limits::default(), &r).unwrap();
    assert!(book.blocking().is_empty());
    assert_eq!(book.register(Kind::Agent, false).unwrap().id, "a202");
    let batch = commit(&mut book, Via::Insert, &[], false, 0);
    assert_eq!(ids(&batch), ["b9", "a1"]);
    assert_eq!(
        batch.messages[0].content,
        "[background bash b9 lost: process ended]"
    );
    r.observe(&json!({"from":2,"messages":batch.messages,"deliveries":batch.deliveries}))
        .unwrap();
    assert!(r.lost().is_empty());
    assert_eq!(r.pending_bytes, book.pending_bytes());
    r.observe(&json!({"from":4,"model_ms":0,"messages":[],"deliveries":[]}))
        .unwrap();
    assert_eq!(r.pending_bytes, 0);
}

#[test]
fn recovery_torn_and_explicit_empty_and_compaction() {
    let start = "{\"messages\":[{\"role\":\"system\"}]}\n{\"background\":{\"id\":\"b1\",\"kind\":\"bash\",\"state\":\"started\"}}\n";
    let record = r#"{"from":1,"messages":[{"source":"background","background_id":"b1","content":"old"}],"deliveries":[]}"#;
    let r = Recovery::from_jsonl(&format!("{start}{record}")).unwrap();
    assert!(r.needs_repair);
    assert_eq!(r.lost().len(), 1);
    let mut r = Recovery::from_jsonl(&format!("{start}{record}\n")).unwrap();
    assert_eq!(r.lost().len(), 1);
    assert_eq!(r.pending_bytes, 0);
    r.observe(&json!({"from":2,"messages":[],"deliveries":[{"event":{"id":"b1","kind":"bash","state":"finished","ok":true},"via":"fold","output_bytes":12}],"model_ms":0})).unwrap();
    assert!(r.lost().is_empty());
    assert_eq!(r.pending_bytes, 12);
    r.observe(&json!({"from":1,"messages":[{"source":"background","content":"ignored"}]}))
        .unwrap();
    r.observe(&json!({"diagnostic":{},"model_ms":0})).unwrap();
    assert_eq!(r.pending_bytes, 12);
    assert!(Recovery::from_jsonl(&format!("{start}{{\n{record}\n")).is_err());
    assert!(Recovery::from_jsonl(&format!("{start}{{\n{{\"repair\":true}}\n{record}\n")).is_ok());
}

#[test]
fn replay_wait_bytes_are_not_billed_and_fork_inherited_bytes_are_not_new() {
    let mut r = Recovery::default();
    r.observe(&json!({"from":0,"forked_from":{"session":"p","message_count":1},"messages":[{"source":"background","content":"old"}]})).unwrap();
    r.observe(&json!({"from":1,"model_ms":0,"messages":[],"deliveries":[{"via":"wait","output_bytes":40,"event":{"id":"r3","kind":"run","state":"finished","completion":{"output":"original","run_index":0}}}]})).unwrap();
    assert_eq!(r.pending_bytes, 0);
    assert_eq!(r.ids.run, 3);
}

#[test]
fn mixed_fifo_user_interjections_and_completions_commit_transactionally() {
    let mut book = TaskBook::new(Limits::default(), TaskIds::default()).unwrap();
    book.queue_user("first".into()).unwrap();
    let id = book.register(Kind::Bash, false).unwrap().id;
    book.start(&id).unwrap();
    book.finish(&id, Status::Done, "done", None).unwrap();
    book.queue_user("last".into()).unwrap();
    assert!(
        book.commit(Via::Insert, &[], false, 0, |_| anyhow::bail!(
            "commit failed"
        ))
        .is_err()
    );
    let batch = book.commit(Via::Insert, &[], false, 0, |_| Ok(())).unwrap();
    assert_eq!(
        batch
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        [
            "first",
            "[background bash b1 finished · done]\ndone",
            "last"
        ]
    );
    assert!(batch.messages[0].interjection && batch.messages[2].interjection);
    assert_eq!(batch.deliveries.len(), 1);
    assert_eq!(book.pending_bytes(), batch.deliveries[0].output_bytes);
    book.queue_user("next Turn".into()).unwrap();
    let id = book.register(Kind::Run, false).unwrap().id;
    book.start(&id).unwrap();
    book.finish(&id, Status::Done, "run done", None).unwrap();
    let flushed = book.commit_background_only(|_| Ok(())).unwrap();
    assert_eq!(flushed.messages.len(), 1);
    assert_eq!(
        book.commit(Via::Fold, &[], true, 3, |_| Ok(()))
            .unwrap()
            .fold_text,
        "\n\n[user message]\nnext Turn"
    );
}

#[test]
fn completion_text_is_masked_before_utf8_clipping_and_tasks_keep_creation_order() {
    let mut book = TaskBook::new(
        Limits {
            agent: 1,
            output_bytes: 128,
            ..Limits::default()
        },
        TaskIds::default(),
    )
    .unwrap();
    for _ in 0..12 {
        book.register(Kind::Agent, false).unwrap();
    }
    assert_eq!(
        book.blocking(),
        (1..=12).map(|i| format!("a{i}")).collect::<Vec<_>>()
    );
    book.start("a1").unwrap();
    let token = format!("ghp_{}", "a".repeat(36));
    book.finish(
        "a1",
        Status::Done,
        &format!("{token} {}", "界".repeat(100)),
        None,
    )
    .unwrap();
    let result = book.queued().next().unwrap();
    assert!(result.text.contains("[REDACTED]"));
    assert!(!result.text.contains(&token));
    assert!(result.text.len() <= 128);
    assert!(result.text.ends_with("[truncated]"));
}
