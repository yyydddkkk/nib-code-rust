//! Offline compatibility reader. No Session/Provider initialization or real tool dispatch.
mod engine;
mod logs;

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

fn read(path: &Path, limit: usize) -> Result<String> {
    ensure!(path.metadata()?.is_file(), "expected regular replay file");
    let f = File::open(path)?;
    ensure!(f.metadata()?.is_file(), "expected regular replay file");
    let mut bytes = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "replay input exceeds byte limit");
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

fn replay_one(run: Option<&Run>, rec: &Recording, script: Option<&str>) -> Report {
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
    if let Some(pure) = &rec.pure {
        // A native sidecar is evidence only for its exact committed Run.
        if run.recording_id.as_ref() != Some(&pure.id) {
            return report;
        }
        let (record, time, random) = crate::sandbox::replay(
            script.unwrap_or(&run.code),
            rec.start,
            rec.policy != 3,
            pure.result.file_tools,
            pure.result.process_tools,
            pure.result.background_tools,
            pure.result.llm_tools,
        );
        report.uses_time = time;
        report.uses_random = random;
        let reference = run.full_output.as_deref().filter(|_| script.is_none());
        let preview = if rec.policy == 3 {
            let Some(preview) = record.session_preview(rec.budget, reference) else {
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
        let mut content = if rec.policy == 3 {
            comparison.session_display(*record.end() != crate::sandbox::End::Ok)
        } else {
            serde_json::to_string(&comparison).expect("serialize Run preview")
        };
        if rec.policy == 3 && run.source_reference && script.is_none() {
            content.push_str(&format!(
                "\nSource: {} (rerun executes from the beginning; prior effects may repeat)",
                rec.key
            ));
        }
        if let Some(left) = run.remaining_steps.filter(|n| *n <= 3) {
            content.push_str(&format!("\n[{left} Steps left in this Turn]"));
        }
        if rec.policy == 3 {
            report.output = engine::mask(&content);
        }
        report.incomplete = rec.incomplete || record.incomplete() || run.expected.is_none();
        let end_equal = Some(record.end().as_str()) == rec.end.as_deref();
        if let Some(result) = record.into_pure_result() {
            if script.is_none() && !report.incomplete {
                let equal =
                    result == pure.result && end_equal && run.expected.as_ref() == Some(&content);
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
    if run.recording_id != rec.recording_id {
        return report;
    }
    let eval = engine::evaluate(script.unwrap_or(&run.code), rec, script.is_some());
    let canonical = eval.record.is_some();
    let summary = run
        .summary
        .as_deref()
        .filter(|s| script.is_none() && s.len() <= rec.budget / 3);
    let mut text = if let Some(record) = eval.record.as_ref() {
        let budget = rec
            .budget
            .saturating_sub(summary.map_or(0, |s| s.len() + 1))
            .saturating_sub(
                run.hook_payload
                    .as_ref()
                    .filter(|_| script.is_none())
                    .map_or(0, |s| s.len() + 1),
            );
        let reference = run.full_output.as_deref().filter(|_| script.is_none());
        let Some(preview) = record.session_preview(budget, reference) else {
            return report;
        };
        preview.session_display(*record.end() != crate::sandbox::End::Ok)
    } else {
        eval.output
    };
    if script.is_none()
        && let Some(summary) = &run.summary
        && summary.len() <= rec.budget / 3
    {
        text = format!("{summary}\n{text}");
    }
    if script.is_none()
        && let Some(payload) = &run.hook_payload
    {
        text.push('\n');
        text.push_str(payload);
    }
    if run.source_reference {
        text.push_str(&format!(
            "\nSource: {} (rerun executes from the beginning; prior effects may repeat)",
            rec.key
        ));
    }
    if let Some(left) = run.remaining_steps.filter(|n| *n <= 3) {
        text.push_str(&format!("\n[{left} Steps left in this Turn]"));
    }
    // The full pinned numbered-entry/artifact renderer is not yet integrated.
    let oversized = !canonical
        && (text.len() > rec.budget
            || run
                .expected
                .as_deref()
                .is_some_and(|s| s.contains("[full output")));
    report.incomplete = rec.incomplete || eval.incomplete || run.expected.is_none() || oversized;
    report.divergence = eval.divergence;
    report.uses_time = eval.uses_time;
    report.uses_random = eval.uses_random;
    // Legacy comparison takes place on raw text, but reports use masking.
    let mut masked = engine::mask(&text);
    if !canonical && masked.len() > rec.budget {
        let marker = "\n[bytes omitted]";
        masked.truncate(masked.floor_char_boundary(rec.budget - marker.len()));
        masked.push_str(marker);
    }
    if script.is_none() && !report.incomplete {
        let comparison = if rec.policy == 0 { &text } else { &masked };
        let equal = report.divergence.is_none() && run.expected.as_ref() == Some(comparison);
        report.r#match = Some(equal);
        if !equal && report.divergence.is_none() {
            report.divergence = Some("output differs".into());
        }
    }
    report.output = masked;
    report.divergence = report.divergence.map(|s| engine::mask(&s));
    report
}

pub fn cli(args: &[String], home: &Path) -> Result<()> {
    let opt = Options::parse(args)?;
    let dir = home.join("sessions");
    let runs = logs::load_main(&read(&dir.join(format!("{}.jsonl", opt.id)), MAX_LOG)?)?;
    let records = logs::load_calls(
        &read(&dir.join(format!("{}.calls.jsonl", opt.id)), MAX_LOG)
            .context("ReplayMetadataNotFound")?,
    )?;
    let script = opt
        .script
        .as_deref()
        .map(|p| read(p, MAX_SCRIPT))
        .transpose()?;
    if let Some(key) = opt.key {
        let run = runs.get(&key).context("ReplayRunNotFound")?;
        let rec = records
            .iter()
            .find(|r| r.key == key)
            .context("ReplayMetadataNotFound")?;
        let report = replay_one(Some(run), rec, script.as_deref());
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
            let report = replay_one(runs.get(&r.key), r, None);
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
