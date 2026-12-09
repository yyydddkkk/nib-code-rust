//! Opt-in scheduler benchmark with actual worker and JS bridge timestamps.
use super::{Capabilities, Limits, record::Recorder, run_inner};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io::Write,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Default, Serialize)]
struct Slot {
    enqueued: u64,
    dispatch: u64,
    spawn_begin: u64,
    spawn_end: u64,
    worker_enter: u64,
    tool_begin: u64,
    tool_end: u64,
    join_begin: u64,
    join_end: u64,
    deliver: u64,
    record_begin: u64,
    record_end: u64,
    bridge_begin: u64,
    bridge_end: u64,
    received: u64,
}

pub(super) struct Probe {
    start: Instant,
    traced: bool,
    slots: Mutex<Vec<Slot>>,
    invalid_ack: AtomicBool,
}

impl Probe {
    fn new(count: usize, traced: bool) -> Self {
        Self {
            start: Instant::now(),
            traced,
            slots: Mutex::new(vec![Slot::default(); count]),
            invalid_ack: false.into(),
        }
    }
    fn now(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64 + 1
    }
    pub(super) fn mark(&self, index: usize, stage: &str) {
        if !self.traced {
            return;
        }
        let now = self.now();
        let mut slots = self.slots.lock().unwrap();
        let Some(s) = slots.get_mut(index) else {
            self.invalid_ack.store(true, Ordering::Relaxed);
            return;
        };
        let field = match stage {
            "enqueued" => &mut s.enqueued,
            "dispatch" => &mut s.dispatch,
            "spawn_begin" => &mut s.spawn_begin,
            "spawn_end" => &mut s.spawn_end,
            "worker_enter" => &mut s.worker_enter,
            "tool_begin" => &mut s.tool_begin,
            "tool_end" => &mut s.tool_end,
            "join_begin" => &mut s.join_begin,
            "join_end" => &mut s.join_end,
            "deliver" => &mut s.deliver,
            "record_begin" => &mut s.record_begin,
            "record_end" => &mut s.record_end,
            "bridge_begin" => &mut s.bridge_begin,
            "bridge_end" => &mut s.bridge_end,
            "received" => {
                if s.received != 0 {
                    self.invalid_ack.store(true, Ordering::Relaxed);
                }
                &mut s.received
            }
            _ => unreachable!("unknown benchmark stage"),
        };
        *field = now;
    }
    fn validate(&self, recorded: bool) -> anyhow::Result<Vec<Slot>> {
        anyhow::ensure!(
            !self.invalid_ack.load(Ordering::Relaxed),
            "invalid benchmark acknowledgement"
        );
        let slots = self.slots.lock().unwrap();
        if !self.traced {
            return Ok(Vec::new());
        }
        for s in &*slots {
            anyhow::ensure!(
                s.enqueued > 0
                    && s.enqueued <= s.dispatch
                    && s.dispatch <= s.spawn_begin
                    && s.spawn_begin <= s.spawn_end
                    && s.spawn_begin <= s.worker_enter
                    && s.worker_enter <= s.tool_begin
                    && s.tool_begin <= s.tool_end
                    && s.tool_end <= s.join_begin
                    && s.spawn_end <= s.join_begin
                    && s.join_begin <= s.join_end
                    && s.join_end <= s.deliver
                    && s.deliver <= s.bridge_begin
                    && s.bridge_begin <= s.bridge_end
                    && s.bridge_end <= s.received,
                "invalid scheduler stage order"
            );
            anyhow::ensure!(
                if recorded {
                    s.deliver <= s.record_begin
                        && s.record_begin <= s.record_end
                        && s.record_end <= s.bridge_begin
                } else {
                    s.record_begin == 0 && s.record_end == 0
                },
                "invalid record stage order"
            );
        }
        Ok(slots.clone())
    }
}

struct Mock(usize);
impl Capabilities for Mock {
    fn names(&self) -> &[&str] {
        &["short", "wait", "large"]
    }
    fn call(&self, name: &str, args: Value, _: &Arc<AtomicBool>) -> Result<Value, String> {
        if name == "wait" {
            std::thread::sleep(Duration::from_millis(20));
        }
        if name == "large" {
            let nonce = self.0 * 16 + args.as_u64().ok_or("expected index")? as usize;
            let mut s = format!("{nonce:016}");
            s.push_str(&"x".repeat(262144 - s.len()));
            return Ok(Value::String(s));
        }
        Ok(json!(1))
    }
}

fn evaluate(
    code: &str,
    nonce: usize,
    probe: Arc<Probe>,
    recorder: Option<Rc<RefCell<Recorder>>>,
) -> super::RunRecord {
    run_inner(
        code,
        Arc::new(AtomicBool::new(false)),
        Limits::default(),
        Arc::new(Mock(nonce)),
        None,
        recorder,
        Some(probe),
    )
}

pub fn run(
    mut output: impl Write,
    samples: usize,
    warmups: usize,
    smoke: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(samples > 0, "empty samples");
    let pairs = if smoke { 20 } else { 10000 };
    let rounds = if smoke { 2 } else { 100 };
    let batch_calls = if smoke { 100 } else { 100000 };
    let probe = Arc::new(Probe::new(1, true));
    let mut clock = Vec::new();
    let mut marks = Vec::new();
    for _ in 0..pairs {
        let begin = probe.now();
        clock.push(probe.now() - begin);
        probe.mark(0, "enqueued");
        probe.mark(0, "dispatch");
        let slots = probe.slots.lock().unwrap();
        marks.push(slots[0].dispatch - slots[0].enqueued);
    }
    let mut ack_ns = vec![0; rounds];
    let mut loop_ns = vec![0; rounds];
    for round in 0..rounds {
        for offset in 0..2 {
            let ack = (round + offset) % 2 == 1;
            let code = format!(
                "let n=0;for(let i=0;i<{batch_calls};i++){{{}n++;}}n",
                if ack { "__benchReceived(0);" } else { "" }
            );
            let start = Instant::now();
            let r = evaluate(&code, 0, Arc::new(Probe::new(0, false)), None);
            let ns = start.elapsed().as_nanos();
            anyhow::ensure!(
                r.end == super::End::Ok
                    && r.value == Some(batch_calls.to_string())
                    && r.calls.count == 0,
                "invalid calibration"
            );
            if ack {
                ack_ns[round] = ns;
            } else {
                loop_ns[round] = ns;
            }
        }
    }
    writeln!(
        output,
        "{}",
        json!({"kind":"calibration","clock_pair_ns":clock,"mark_pair_ns":marks,"ack_batch_ns":ack_ns,"loop_batch_ns":loop_ns,"ack_batch_calls":batch_calls})
    )?;
    let mut file = tempfile::tempfile()?;
    let recorder = Rc::new(RefCell::new(Recorder::new(true)));
    let workloads = [
        (
            "serial",
            "for(let i=0;i<128;i++){const r=await tools.short(i);__benchReceived(i);if(r!==1)throw Error('value');}128",
            128,
        ),
        (
            "parallel",
            "await Promise.all(Array.from({length:128},(_,i)=>tools.short(i).then(r=>{__benchReceived(i);if(r!==1)throw Error('value');})));128",
            128,
        ),
        (
            "mixed",
            "await Promise.all(Array.from({length:128},(_,i)=>(i<4?tools.wait(i):tools.short(i)).then(r=>{__benchReceived(i);if(r!==1)throw Error('value');})));128",
            128,
        ),
        (
            "large",
            "await Promise.all(Array.from({length:16},(_,i)=>tools.large(i).then(r=>{__benchReceived(i);if(r.length!==262144)throw Error('size');})));16",
            16,
        ),
    ];
    let mut nonce = 0;
    for round in 0..samples + warmups {
        for offset in 0..16 {
            let config = (offset + round) % 16;
            let (workload, code, count) = workloads[config / 4];
            let recorded = config % 4 >= 2;
            let traced = config % 2 == 1;
            let probe = Arc::new(Probe::new(count, traced));
            nonce += 1;
            let run_begin = Instant::now();
            if recorded {
                recorder.borrow_mut().begin(nonce, 0);
            }
            let start = Instant::now();
            let r = evaluate(
                code,
                nonce,
                probe.clone(),
                recorded.then(|| recorder.clone()),
            );
            let eval_ns = start.elapsed().as_nanos();
            let start = Instant::now();
            if recorded {
                let mut recorder = recorder.borrow_mut();
                recorder.finish(r.calls.created, &r.end, 0, 32768);
                anyhow::ensure!(
                    recorder.enabled() && recorder.count() == count,
                    "recording failed"
                );
                file.write_all(recorder.rows())?;
                file.sync_data()?;
            }
            let record_finish_ns = start.elapsed().as_nanos();
            let run_ns = run_begin.elapsed().as_nanos();
            anyhow::ensure!(
                r.end == super::End::Ok
                    && r.value == Some(count.to_string())
                    && r.calls.count == count
                    && r.calls.created == count,
                "invalid Run result: {:?}",
                r.error
            );
            let slots = probe.validate(recorded)?;
            if round >= warmups {
                writeln!(
                    output,
                    "{}",
                    json!({"kind":"run","round":round-warmups,"workload":workload,"recorded":recorded,
                "traced":traced,"run_ns":run_ns,"eval_ns":eval_ns,"record_finish_ns":record_finish_ns,"slots":slots})
                )?;
            }
        }
    }
    Ok(())
}
