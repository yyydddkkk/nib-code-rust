//! Offline compatibility reader. No Session/Provider initialization or real tool dispatch.
mod engine;
mod logs;
mod output;

use anyhow::{Context, Result, bail, ensure};
use logs::{Key, Recording, Run};
use serde::Serialize;
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_LOG: usize = 64 * 1024 * 1024;
const MAX_SCRIPT: usize = 64 * 1024;
const MISSING_RECORDING: &str = "ReplayMetadataNotFound: No replay recording found for this Run; \
    recording must be enabled when the original Run executes.";

struct Options {
    id: String,
    key: Option<Key>,
    script: Option<PathBuf>,
    json: bool,
}
impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let id = args.first().context("InvalidReplayArguments")?.clone();
        ensure!(
            id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "InvalidSessionId"
        );
        let mut opt = Self {
            id,
            key: None,
            script: None,
            json: false,
        };
        let mut all = false;
        let mut args = args[1..].iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--all" if !all && opt.key.is_none() => all = true,
                "--run" if !all && opt.key.is_none() => {
                    let s = args.next().context("InvalidReplayArguments")?;
                    let (step, run) = s.split_once(':').context("InvalidReplayArguments")?;
                    let decimal = |s: &str| -> Result<usize> {
                        ensure!(
                            !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                            "InvalidReplayArguments"
                        );
                        Ok(s.parse()?)
                    };
                    let step = decimal(step)?;
                    ensure!(step > 0, "InvalidReplayArguments");
                    opt.key = Some(Key(step, decimal(run)?));
                }
                "--script" if opt.script.is_none() => {
                    let s = args.next().context("InvalidReplayArguments")?;
                    ensure!(
                        !s.is_empty() && !s.starts_with("--"),
                        "InvalidReplayArguments"
                    );
                    opt.script = Some(s.into());
                }
                "--json" if !opt.json => opt.json = true,
                _ => bail!("InvalidReplayArguments"),
            }
        }
        ensure!(
            (all || opt.key.is_some()) && !(all && opt.script.is_some()),
            "InvalidReplayArguments"
        );
        Ok(opt)
    }
}

fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    ensure!(path.metadata()?.is_file(), "expected regular replay file");
    let f = File::open(path)?;
    ensure!(f.metadata()?.is_file(), "expected regular replay file");
    let mut bytes = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "replay input exceeds byte limit");
    Ok(bytes)
}

fn read_log(path: &Path) -> Result<String> {
    let mut bytes = read(path, MAX_LOG)?;
    // A crash can split a UTF-8 code point. Apply the JSONL commit boundary
    // before decoding, without relaxing UTF-8 checks on records or scripts.
    let committed = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    bytes.truncate(committed);
    Ok(String::from_utf8(bytes)?)
}

#[derive(Serialize)]
struct Report {
    run: String,
    r#match: Option<bool>,
    divergence: Option<String>,
    incomplete: bool,
    uses_time: bool,
    uses_random: bool,
    output: String,
    end: Option<String>,
}

fn replay_one(run: Option<&Run>, rec: &Recording, script: Option<&str>, outputs: &Path) -> Report {
    let mut report = Report {
        run: rec.key.to_string(),
        r#match: None,
        divergence: None,
        incomplete: true,
        uses_time: false,
        uses_random: false,
        output: String::new(),
        end: rec.end.clone(),
    };
    let Some(run) = run else { return report };
    let summary = run
        .summary
        .as_deref()
        .filter(|s| script.is_none() && s.len() <= rec.budget / 3);
    let payload = run.hook_payload.as_deref().filter(|_| script.is_none());
    let budget = rec
        .budget
        .saturating_sub(summary.map_or(0, |s| s.len() + 1))
        .saturating_sub(payload.map_or(0, |s| s.len() + 1));
    let decorate = |mut text: String| {
        if let Some(summary) = summary {
            text = format!("{summary}\n{text}");
        }
        if let Some(payload) = payload {
            text.push('\n');
            text.push_str(payload);
        }
        if run.source_reference && (rec.pure.is_none() || script.is_none()) {
            text.push_str(&format!(
                "\nSource: {} (rerun executes from the beginning; prior effects may repeat)",
                rec.key
            ));
        }
        if let Some(left) = run.remaining_steps.filter(|n| *n <= 3) {
            text.push_str(&format!("\n[{left} Steps left in this Turn]"));
        }
        text
    };
    let status_matches = run
        .completion_ok
        .is_none_or(|ok| ok == (rec.end.as_deref() == Some("ok")));
    if let Some(pure) = &rec.pure {
        // A native sidecar is evidence only for its exact committed Run.
        if run.recording_id.as_ref() != Some(&pure.id) {
            return report;
        }
        let (record, time, random) = crate::sandbox::replay(
            script.unwrap_or(&run.code),
            rec.start,
            rec.policy != 3,
            &pure.result,
        );
        report.uses_time = time;
        report.uses_random = random;
        let saved = run
            .full_output
            .as_ref()
            .filter(|_| script.is_none())
            .map(|_| output::native_footer(outputs, &record));
        let reference = saved.as_deref();
        let preview = if rec.policy == 3 {
            let Some(preview) = record.session_preview(budget, reference) else {
                return report;
            };
            preview
        } else if let Some(reference) = reference {
            let Some(preview) = record.preview_with_reference(rec.budget, reference) else {
                return report;
            };
            preview
        } else {
            record.preview_with_budget(rec.budget)
        };
        report.output = engine::mask(&preview.display());
        let comparison = if rec.policy == 0 {
            record.preview_with_policy(rec.budget, false)
        } else {
            preview
        };
        let content = if rec.policy == 3 {
            let content =
                decorate(comparison.session_display(*record.end() != crate::sandbox::End::Ok));
            report.output = engine::mask(&content);
            content
        } else {
            let mut content = serde_json::to_string(&comparison).expect("serialize Run preview");
            if let Some(left) = run.remaining_steps.filter(|n| *n <= 3) {
                content.push_str(&format!("\n[{left} Steps left in this Turn]"));
            }
            content
        };
        report.incomplete = rec.incomplete || record.incomplete() || run.expected.is_none();
        let end_equal = Some(record.end().as_str()) == rec.end.as_deref();
        if let Some(result) = record.into_pure_result() {
            if script.is_none() && !report.incomplete {
                let equal = result == pure.result
                    && end_equal
                    && status_matches
                    && run.expected.as_ref() == Some(&content);
                report.r#match = Some(equal);
                if !equal {
                    report.divergence = Some("output differs".into());
                }
            }
        } else {
            report.incomplete = true;
        }
        return report;
    }
    // A native host recording has to belong to the exact committed Run.
    if run.recording_id != rec.recording_id || (rec.policy == 3 && rec.recording_id.is_none()) {
        return report;
    }
    let eval = engine::evaluate(script.unwrap_or(&run.code), rec, script.is_some());
    let save = run
        .expected
        .as_deref()
        .filter(|s| s.contains("[full output"))
        .map(|_| outputs);
    let text = if let Some(record) = eval.record.as_ref() {
        let saved = run
            .full_output
            .as_ref()
            .filter(|_| script.is_none())
            .map(|_| output::native_footer(outputs, record));
        let reference = saved.as_deref();
        let Some(preview) = record.session_preview(budget, reference) else {
            return report;
        };
        preview.session_display(*record.end() != crate::sandbox::End::Ok)
    } else {
        eval.outcome.render(budget, save, true)
    };
    report.output = engine::mask(&decorate(text));
    report.incomplete = rec.incomplete || eval.incomplete || run.expected.is_none();
    report.divergence = eval.divergence;
    report.uses_time = eval.uses_time;
    report.uses_random = eval.uses_random;
    if script.is_none() && !report.incomplete {
        // Historic recordings compare privately before redaction, including
        // their original byte allocation and content-addressed footer.
        let raw;
        let comparison = if rec.policy == 0 && eval.record.is_none() {
            raw = decorate(eval.outcome.render(budget, save, false));
            &raw
        } else {
            &report.output
        };
        let end_equal = eval
            .record
            .as_ref()
            .is_none_or(|record| Some(record.end().as_str()) == rec.end.as_deref());
        let equal = report.divergence.is_none()
            && end_equal
            && status_matches
            && run.expected.as_ref() == Some(comparison);
        report.r#match = Some(equal);
        if !equal && report.divergence.is_none() {
            report.divergence = Some("output differs".into());
        }
    }
    report.divergence = report.divergence.map(|s| engine::mask(&s));
    report
}

pub fn cli(args: &[String], home: &Path) -> Result<()> {
    let opt = Options::parse(args)?;
    let dir = home.join("sessions");
    let outputs = dir.join(format!("{}.outputs", opt.id));
    let runs = logs::load_main(&read_log(&dir.join(format!("{}.jsonl", opt.id)))?)?;
    let calls = read_log(&dir.join(format!("{}.calls.jsonl", opt.id))).map_err(|err| {
        if err
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            err.context(MISSING_RECORDING)
        } else {
            err
        }
    })?;
    let records = logs::load_calls(&calls, &runs)?;
    let script = opt
        .script
        .as_deref()
        .map(|p| read(p, MAX_SCRIPT))
        .transpose()?
        .map(String::from_utf8)
        .transpose()?;
    if let Some(key) = opt.key {
        let run = runs.get(&key).context("ReplayRunNotFound")?;
        let rec = records
            .iter()
            .find(|r| r.key == key)
            .context(MISSING_RECORDING)?;
        let report = replay_one(Some(run), rec, script.as_deref(), &outputs);
        if opt.json {
            println!("{}", serde_json::to_string(&report)?);
        } else {
            println!("{}", report.output);
            eprintln!(
                "replay {}: {}{}",
                report.run,
                match report.r#match {
                    Some(true) => "match",
                    Some(false) => "diff",
                    None => "undetermined",
                },
                if report.incomplete {
                    " (incomplete)"
                } else {
                    ""
                }
            );
            if let Some(end @ ("timeout" | "cancelled")) = report.end.as_deref() {
                eprintln!("end={end}");
            }
            if let Some(d) = report.divergence {
                eprintln!("{d}");
            }
        }
    } else {
        let mut reports = Vec::new();
        let mut report_bytes = 0usize;
        for r in &records {
            let report = replay_one(runs.get(&r.key), r, None, &outputs);
            report_bytes = report_bytes.saturating_add(
                report.output.len() + report.divergence.as_ref().map_or(0, String::len),
            );
            ensure!(report_bytes <= MAX_LOG, "replay report exceeds byte limit");
            reports.push(report);
        }
        let matched = reports.iter().filter(|r| r.r#match == Some(true)).count();
        let divergences = reports.iter().filter(|r| r.r#match == Some(false)).count();
        let undetermined = reports.len() - matched - divergences;
        if opt.json {
            let differences: Vec<_> = reports
                .iter()
                .filter_map(|r| {
                    r.divergence
                        .as_ref()
                        .map(|d| serde_json::json!({"run":r.run,"divergence":d}))
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({"total":reports.len(),"matched":matched,"divergences":divergences,"undetermined":undetermined,"differences":differences,"reports":reports})
            );
        } else {
            println!(
                "total: {}, matched: {matched}, divergences: {divergences}, undetermined: {undetermined}",
                reports.len()
            );
            for r in reports {
                if let Some(d) = r.divergence {
                    println!("replay {}: diff: {d}", r.run);
                }
                if let Some(end @ ("timeout" | "cancelled")) = r.end.as_deref() {
                    println!("replay {}: end={end} (incomplete)", r.run);
                }
            }
        }
    }
    Ok(())
}
