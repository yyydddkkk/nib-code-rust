//! Offline test binary only. No Session, provider, worker or host bindings.
use anyhow::{Result, ensure};
use nib::background::{Kind, Limits, Recovery, Status, TaskBook, TaskIds, Via};
use serde_json::{Value, json};
use std::io::{self, Read};

fn lifecycle() -> Result<Value> {
    let mut book = TaskBook::new(Limits::default(), TaskIds::default())?;
    let a = book.register(Kind::Agent, false)?;
    let b = book.register(Kind::Bash, true)?;
    book.start(&a.id)?;
    book.start(&b.id)?;
    let blocked = book.blocking();
    book.finish(&a.id, Status::Done, "你好🙂", None)?;
    let survives = book.blocking().is_empty() && book.status(&b.id) == Some(Status::Running);
    let blank_rejected = book.stop(&b.id, "  ").is_err();
    let unknown_rejected = book.stop("b999", "mock").is_err();
    let stop = book.stop(&b.id, "mock requested cancellation")?;
    let repeat = book.stop(&b.id, "mock requested cancellation")?;
    let insert = book.commit(Via::Insert, &[], false, 0, |_| Ok(()))?;
    let failed = book
        .commit(Via::Wait, &[], true, 5, |_| anyhow::bail!("mock failure"))
        .is_err();
    let fold = book.register(Kind::Run, false)?;
    book.start(&fold.id)?;
    book.finish(&fold.id, Status::Done, "fold", None)?;
    let folded = book.commit(Via::Fold, &[], true, 5, |_| Ok(()))?;
    let later = book.commit(Via::Wait, &[], true, 7, |_| Ok(()))?;
    let last = book.commit(Via::Wait, &[], true, 9, |_| Ok(()))?;
    Ok(
        json!({"starts":[a,b,fold],"blocked":blocked,"survives":survives,
        "blank_rejected":blank_rejected,"unknown_rejected":unknown_rejected,
        "stop":stop,"notice":stop.notice(),"repeat":repeat,"repeat_notice":repeat.notice(),
        "insert":insert,"failed":failed,"fold":folded,"later":later,"last":last}),
    )
}

fn recover() -> Result<Value> {
    let mut input = String::new();
    io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_string(&mut input)?;
    ensure!(input.len() <= 1024 * 1024, "fixture input too large");
    let recovery = Recovery::from_jsonl(&input)?;
    let mut book = TaskBook::resume(Limits::default(), &recovery)?;
    let lost = book.commit(Via::Insert, &[], false, 0, |_| Ok(()))?;
    Ok(
        json!({"ids":recovery.ids,"pending_bytes":recovery.pending_bytes,
        "needs_repair":recovery.needs_repair,"lost":lost,
        "repairs":recovery.repair_records(),"agent_sessions":recovery.agent_sessions}),
    )
}

fn main() -> Result<()> {
    let result = match std::env::args().nth(1).as_deref() {
        Some("lifecycle") => lifecycle()?,
        Some("recover") => recover()?,
        _ => anyhow::bail!("expected lifecycle or recover"),
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
